use super::{
    AgyError, Result,
    config::{AgyConfig, MAX_PROJECTS, Project},
    database::Database,
    ownership::{AgyOwnership, Owner},
};
use crate::mirror_transport::{MirrorChannel, MirrorTransport};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, RwLock},
};
use twilight_model::channel::ChannelType;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Room {
    Project(String),
    Session(u64),
    Unsupported,
}

pub(super) struct Rooms {
    pub category: u64,
    projects: RwLock<HashMap<String, u64>>,
    known: RwLock<HashMap<u64, Room>>,
}

fn poisoned() -> AgyError {
    AgyError::Invalid("AGY room index lock poisoned".into())
}

impl Rooms {
    #[cfg(test)]
    pub async fn prepare(
        config: &AgyConfig,
        store: &Database,
        remote: &Arc<dyn MirrorTransport>,
        guild: u64,
        mirror_db: &Path,
        ownership: &Arc<AgyOwnership>,
    ) -> Result<Self> {
        Self::prepare_cancellable(
            &mut config.clone(),
            store,
            remote,
            guild,
            mirror_db,
            ownership,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await
    }
    /// Provisions every configured room, then restores projects that the AGY
    /// database still binds to a confirmed room (a live `!project add` whose
    /// `codex-agy.json` save failed) into `config`, up to `MAX_PROJECTS`.
    pub async fn prepare_cancellable(
        config: &mut AgyConfig,
        store: &Database,
        remote: &Arc<dyn MirrorTransport>,
        guild: u64,
        mirror_db: &Path,
        ownership: &Arc<AgyOwnership>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Self> {
        let category = ensure_container(
            store,
            remote,
            guild,
            "category",
            None,
            ChannelType::GuildCategory,
            "AGY",
            None,
            mirror_db,
            config.category_id,
            ownership,
            cancel,
        )
        .await?;
        let rooms = Self {
            category,
            projects: RwLock::default(),
            known: RwLock::new(HashMap::from([(category, Room::Unsupported)])),
        };
        for project in &config.projects {
            let id = rooms
                .ensure_project(project, store, remote, guild, mirror_db, ownership, cancel)
                .await?;
            rooms.publish(&project.name, id)?;
        }
        let bound = store
            .call(|s| {
                Ok(s.projects()?
                    .into_iter()
                    .filter(|(_, cwd)| cwd.is_dir())
                    .collect::<Vec<_>>())
            })
            .await?;
        for (name, cwd) in bound {
            if config.projects.len() >= MAX_PROJECTS {
                break;
            }
            if config.projects.iter().any(|p| p.name == name) {
                continue;
            }
            let Some(Some(id)) = store.container(&format!("project:{name}")).await? else {
                continue;
            };
            let project = Project {
                name,
                cwd,
                channel_id: Some(id),
            };
            // A stale leftover must never block activation of the configured rooms.
            match rooms
                .ensure_project(&project, store, remote, guild, mirror_db, ownership, cancel)
                .await
            {
                Ok(id) => {
                    rooms.publish(&project.name, id)?;
                    config.projects.push(project);
                }
                Err(AgyError::Stopped) => return Err(AgyError::Stopped),
                Err(error) => eprintln!(
                    "agy_project_recovery_skipped project={} error={error}",
                    project.name
                ),
            }
        }
        for session in store.sessions().await? {
            unowned_async(store, mirror_db, session.channel).await?;
            // Removed configuration retains ownership but is not executable.
            let room = if rooms.project(&session.project)?.is_some() {
                Room::Session(session.channel)
            } else {
                Room::Unsupported
            };
            rooms
                .known
                .write()
                .map_err(|_| poisoned())?
                .insert(session.channel, room);
        }
        Ok(rooms)
    }

    /// Binds the workspace and creates or adopts `#agy-<name>` under the AGY
    /// category. The room stays unresolvable until [`Self::publish`].
    #[allow(
        clippy::too_many_arguments,
        reason = "room identity is checked before persisting a creation receipt"
    )]
    pub async fn ensure_project(
        &self,
        project: &Project,
        store: &Database,
        remote: &Arc<dyn MirrorTransport>,
        guild: u64,
        mirror_db: &Path,
        ownership: &Arc<AgyOwnership>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<u64> {
        cancelled(cancel)?;
        store.bind_project(&project.name, &project.cwd).await?;
        ensure_container(
            store,
            remote,
            guild,
            &format!("project:{}", project.name),
            Some(self.category),
            ChannelType::GuildText,
            &format!("agy-{}", project.name),
            Some(&project_topic(project)),
            mirror_db,
            project.channel_id,
            ownership,
            cancel,
        )
        .await
    }

    /// Makes a project room resolvable by incoming messages.
    pub fn publish(&self, name: &str, channel: u64) -> Result<()> {
        self.projects
            .write()
            .map_err(|_| poisoned())?
            .insert(name.to_owned(), channel);
        self.known
            .write()
            .map_err(|_| poisoned())?
            .insert(channel, Room::Project(name.to_owned()));
        Ok(())
    }

    pub fn project(&self, name: &str) -> Result<Option<u64>> {
        Ok(self
            .projects
            .read()
            .map_err(|_| poisoned())?
            .get(name)
            .copied())
    }

    pub fn known(&self, id: u64) -> Result<Option<Room>> {
        Ok(self.known.read().map_err(|_| poisoned())?.get(&id).cloned())
    }

    pub fn remember_session(&self, id: u64) -> Result<()> {
        self.known
            .write()
            .map_err(|_| poisoned())?
            .insert(id, Room::Session(id));
        Ok(())
    }

    /// Classification precedes legacy room lookup, including stale Codex mappings.
    pub async fn resolve(
        &self,
        id: u64,
        _guild: u64,
        remote: &Arc<dyn MirrorTransport>,
        mirror_db: &Path,
        ownership: &Arc<AgyOwnership>,
        store: &Database,
    ) -> Result<Option<Room>> {
        let owner = ownership.verify(id, remote).await?;
        if owner.permits_codex() {
            return Ok(None);
        }
        if owner != Owner::Agy {
            return Err(AgyError::Invalid(
                "AGY room ownership is uncertain or conflicting".into(),
            ));
        }
        unowned_async(store, mirror_db, id).await?;
        Ok(Some(self.known(id)?.unwrap_or(Room::Unsupported)))
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "room identity is checked before persisting a creation receipt"
)]
async fn ensure_container(
    store: &Database,
    remote: &Arc<dyn MirrorTransport>,
    guild: u64,
    key: &str,
    parent: Option<u64>,
    kind: ChannelType,
    name: &str,
    topic: Option<&str>,
    mirror_db: &Path,
    configured_id: Option<u64>,
    ownership: &Arc<AgyOwnership>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<u64> {
    cancelled(cancel)?;
    let _custody = Arc::clone(&ownership.coordination).lock_owned().await;
    if let Some(saved) = store.container(key).await? {
        let id=saved.ok_or_else(||AgyError::Invalid(format!("AGY room creation outcome is unknown for {key}; inspect Discord before reconciling the saved receipt")))?;
        if configured_id.is_some_and(|requested| requested != id) {
            return Err(AgyError::Invalid(
                "Configured AGY channel differs from the saved channel; no mapping was changed"
                    .into(),
            ));
        }
        let channel = remote.channel(id).await?.ok_or_else(|| {
            AgyError::Invalid(format!(
                "Saved AGY room {id} is missing; no replacement was created"
            ))
        })?;
        validate(&channel, guild, parent, kind)?;
        unowned_async(store, mirror_db, id).await?;
        ownership.remember(id, parent)?;
        ownership.observe_remote(&channel)?;
        ownership.creations_settled(key)?;
        return Ok(id);
    }
    if let Some(id) = configured_id {
        let channel = remote
            .channel(id)
            .await?
            .ok_or_else(|| AgyError::Invalid("Configured AGY room is missing".into()))?;
        validate(&channel, guild, parent, kind)?;
        unowned_async(store, mirror_db, id).await?;
        ownership.creation_pending(key)?;
        store
            .begin_container(key, parent, &format!("{kind:?}"))
            .await?;
        ownership.remember(id, parent)?;
        store.confirm_container(key, id).await?;
        ownership.observe_remote(&channel)?;
        ownership.creations_settled(key)?;
        return Ok(id);
    }
    // Do not silently adopt or create a duplicate beside another bot's AGY room.
    if remote
        .channels(guild)
        .await?
        .iter()
        .any(|c| c.parent_id == parent && c.kind == kind && c.name == name)
    {
        return Err(AgyError::Invalid(format!(
            "An unregistered AGY room named {name} already exists; explicit migration is required"
        )));
    }
    cancelled(cancel)?;
    ownership.creation_pending(key)?;
    store
        .begin_container(key, parent, &format!("{kind:?}"))
        .await?;
    let channel = remote.create(guild, parent, kind, name, topic).await?;
    ownership.remember(channel.id, channel.parent_id)?;
    store.confirm_container(key, channel.id).await?;
    validate(&channel, guild, parent, kind)?;
    unowned_async(store, mirror_db, channel.id).await?;
    ownership.observe_remote(&channel)?;
    ownership.creations_settled(key)?;
    Ok(channel.id)
}

pub(super) async fn unowned_async(store: &Database, mirror_db: &Path, id: u64) -> Result<()> {
    let path = mirror_db.to_owned();
    store.worker.call(move || unowned(&path, id)).await
}

pub(super) fn validate(
    channel: &MirrorChannel,
    guild: u64,
    parent: Option<u64>,
    kind: ChannelType,
) -> Result<()> {
    if channel.id == 0
        || channel.guild_id != Some(guild)
        || channel.parent_id != parent
        || channel.kind != kind
    {
        return Err(AgyError::Invalid(
            "AGY channel identity/type/parent differs from its saved owner".into(),
        ));
    }
    Ok(())
}

pub(super) fn unowned(mirror_db: &Path, id: u64) -> Result<()> {
    if cdr_store::room_cleanup::phase(mirror_db, db_id(id)?)?.is_some() {
        return Err(AgyError::Invalid(
            "Discord room has a Codex cleanup fence; AGY adoption is blocked".into(),
        ));
    }
    if cdr_store::mapping::is_mirrored_channel(mirror_db, Some(db_id(id)?))? {
        return Err(AgyError::Invalid(format!(
            "Discord room {id} already belongs to the Codex mirror"
        )));
    }
    Ok(())
}

fn db_id(id: u64) -> Result<i64> {
    i64::try_from(id).map_err(|_| AgyError::Invalid("Discord id exceeds database range".into()))
}

/// Discord caps topics at 1024 characters; a path that would not fit is
/// omitted rather than truncated, so a topic never names a wrong folder.
fn project_topic(project: &Project) -> String {
    let topic = format!(
        "AGY CLI project: {} | cwd={}",
        project.name,
        project.cwd.display()
    );
    if topic.chars().count() <= 1024 {
        topic
    } else {
        format!("AGY CLI project: {}", project.name)
    }
}

/// The `cwd=` value of a channel topic: stops at `|` or a line break, trims,
/// and unwraps matching quotes (`cwd="C:\My Work\app"`).
pub(super) fn parse_topic_cwd(topic: &str) -> Option<String> {
    let rest = topic.split_once("cwd=")?.1.trim_start();
    let quoted = rest
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\''))
        .and_then(|quote| rest[1..].split_once(quote))
        .map(|(inner, _)| inner);
    let value = quoted
        .unwrap_or_else(|| rest.split(['|', '\r', '\n']).next().unwrap_or_default())
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn cancelled(cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        Err(AgyError::Stopped)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_cwd_stops_at_separators_and_unwraps_quotes() {
        for (topic, expected) in [
            (r#"cwd="C:\My Work\app""#, Some(r"C:\My Work\app")),
            (
                r"cwd='D:\code\api server' | notes",
                Some(r"D:\code\api server"),
            ),
            (r"cwd=C:\work\app | notes", Some(r"C:\work\app")),
            (
                "AGY CLI project: x\r\ncwd=C:\\multi\\line \r\nsecond line",
                Some(r"C:\multi\line"),
            ),
            ("intro\ncwd=  /srv/app\nmore", Some("/srv/app")),
            (r#"cwd="unclosed | rest"#, Some(r#""unclosed"#)),
            ("cwd=   | notes", None),
            ("cwd=\"\"", None),
            ("no folder here", None),
        ] {
            assert_eq!(parse_topic_cwd(topic).as_deref(), expected, "{topic:?}");
        }
    }

    #[test]
    fn project_topic_never_exceeds_discord_limit_and_round_trips() {
        let short = Project {
            name: "web".into(),
            cwd: r"C:\My Work\web".into(),
            channel_id: None,
        };
        let topic = project_topic(&short);
        assert_eq!(parse_topic_cwd(&topic).as_deref(), Some(r"C:\My Work\web"));
        let long = Project {
            name: "deep".into(),
            cwd: format!(r"C:\{}", "가".repeat(1100)).into(),
            channel_id: None,
        };
        let topic = project_topic(&long);
        assert!(topic.chars().count() <= 1024, "{}", topic.len());
        assert_eq!(topic, "AGY CLI project: deep");
        assert_eq!(parse_topic_cwd(&topic), None, "never a truncated folder");
    }
}
