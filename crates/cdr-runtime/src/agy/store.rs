//! AGY custody is deliberately independent of Codex `mirror_projects`/`mirror_threads`.
use super::{AgyError, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub struct Store(Mutex<Connection>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub channel: u64,
    pub project: String,
    pub cwd: PathBuf,
    pub conversation: Option<String>,
    pub blocked: bool,
    /// `!model` override for this conversation; `None` follows the global model.
    pub model: Option<String>,
    /// `!thinking` override for this conversation; `None` follows the model tier or global level.
    pub thought_level: Option<String>,
    pub archived: bool,
}

/// `(model, thought_level)` a thread actually runs with. A tiered thread model
/// (`…-xhigh`) carries its own effort, so a different global level never overrides it.
pub(in crate::agy) fn resolve_effective_settings(
    session: &Session,
    config: &super::config::AgyConfig,
) -> (Option<String>, Option<String>) {
    let model = session.model.clone().or_else(|| config.model.clone());
    let level = session
        .thought_level
        .clone()
        .or_else(|| {
            session
                .model
                .as_deref()
                .and_then(super::config::embedded_tier)
                .map(str::to_owned)
        })
        .or_else(|| config.thought_level.clone());
    (model, level)
}

impl Store {
    pub fn open(path: &Path, guild: u64) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_millis(100))?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS identity (singleton INTEGER PRIMARY KEY CHECK(singleton=1), guild TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS containers (key TEXT PRIMARY KEY, channel TEXT UNIQUE, parent TEXT, kind TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS projects (name TEXT PRIMARY KEY, cwd TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS sessions (channel TEXT PRIMARY KEY, project TEXT NOT NULL, cwd TEXT NOT NULL, conversation TEXT, blocked INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS requests (id TEXT PRIMARY KEY, origin TEXT NOT NULL, target TEXT, state TEXT NOT NULL, result TEXT, generation TEXT NOT NULL DEFAULT '0');
            CREATE TABLE IF NOT EXISTS input_boundaries (channel TEXT PRIMARY KEY, generation TEXT NOT NULL, epoch TEXT NOT NULL, cutoff TEXT NOT NULL);
            INSERT OR IGNORE INTO identity(singleton,guild) VALUES(1,'');")?;
        for (table, column, migration) in [
            (
                "requests",
                "generation",
                "ALTER TABLE requests ADD COLUMN generation TEXT NOT NULL DEFAULT '0'",
            ),
            (
                "sessions",
                "model",
                "ALTER TABLE sessions ADD COLUMN model TEXT",
            ),
            (
                "sessions",
                "archived",
                "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "sessions",
                "thought_level",
                "ALTER TABLE sessions ADD COLUMN thought_level TEXT",
            ),
        ] {
            let present: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                [table, column],
                |r| r.get(0),
            )?;
            if !present {
                connection.execute_batch(migration)?;
            }
        }
        let previous: String =
            connection.query_row("SELECT guild FROM identity WHERE singleton=1", [], |row| {
                row.get(0)
            })?;
        if !previous.is_empty() && previous != guild.to_string() {
            return Err(AgyError::Invalid(
                "AGY database belongs to another Discord guild".into(),
            ));
        }
        connection.execute(
            "UPDATE identity SET guild=? WHERE singleton=1",
            [guild.to_string()],
        )?;
        connection.execute_batch("COMMIT;")?;
        let store = Self(Mutex::new(connection));
        store.recover()?;
        Ok(store)
    }

    /// Only the lifecycle owner calls this after all previous work has quiesced.
    pub fn recover(&self) -> Result<()> {
        // Never replay an uncertain CLI invocation after a crash. In particular, an
        // interrupted first turn without an init event must not silently start anew.
        self.db()?.execute_batch("BEGIN IMMEDIATE;
            UPDATE sessions SET blocked=1 WHERE conversation IS NULL AND channel IN
                (SELECT target FROM requests WHERE state='running');
            UPDATE requests SET state='delivery_uncertain' WHERE state='delivery_pending';
            UPDATE requests SET state='interrupted', result='브릿지가 중단되어 실행 완료 여부를 확인할 수 없습니다. 자동 재실행하지 않았습니다.'
                WHERE state IN ('accepted','running');
            COMMIT;")?;
        Ok(())
    }

    fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.0
            .lock()
            .map_err(|_| AgyError::Invalid("AGY store lock poisoned".into()))
    }

    pub fn container(&self, key: &str) -> Result<Option<Option<u64>>> {
        let raw: Option<Option<String>> = self
            .db()?
            .query_row("SELECT channel FROM containers WHERE key=?", [key], |row| {
                row.get(0)
            })
            .optional()?;
        raw.map(|id| id.map(|id| parse_id(&id)).transpose())
            .transpose()
    }

    pub fn begin_container(&self, key: &str, parent: Option<u64>, kind: &str) -> Result<()> {
        self.db()?.execute(
            "INSERT INTO containers(key,parent,kind) VALUES(?,?,?)",
            params![key, parent.map(|p| p.to_string()), kind],
        )?;
        Ok(())
    }

    pub fn confirm_container(&self, key: &str, channel: u64) -> Result<()> {
        if self.db()?.execute(
            "UPDATE containers SET channel=? WHERE key=? AND channel IS NULL",
            params![channel.to_string(), key],
        )? != 1
        {
            return Err(AgyError::Invalid(
                "AGY room receipt changed before confirmation".into(),
            ));
        }
        Ok(())
    }

    pub fn bind_project(&self, name: &str, cwd: &Path) -> Result<()> {
        let db = self.db()?;
        let cwd = cwd.to_string_lossy();
        let old: Option<String> = db
            .query_row("SELECT cwd FROM projects WHERE name=?", [name], |row| {
                row.get(0)
            })
            .optional()?;
        if old.as_deref().is_some_and(|old| old != cwd) {
            return Err(AgyError::Invalid(format!(
                "AGY project {name} has a different saved workspace; use a new project name"
            )));
        }
        db.execute(
            "INSERT OR IGNORE INTO projects(name,cwd) VALUES(?,?)",
            params![name, cwd.as_ref()],
        )?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<(String, PathBuf)>> {
        let db = self.db()?;
        let mut statement = db.prepare("SELECT name,cwd FROM projects ORDER BY rowid")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?.into()))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn session(&self, channel: u64) -> Result<Option<Session>> {
        Ok(self
            .db()?
            .query_row(
                "SELECT project,cwd,conversation,blocked,model,archived,thought_level FROM sessions WHERE channel=?",
                [channel.to_string()],
                |row| {
                    Ok(Session {
                        channel,
                        project: row.get(0)?,
                        cwd: PathBuf::from(row.get::<_, String>(1)?),
                        conversation: row.get(2)?,
                        blocked: row.get(3)?,
                        model: row.get(4)?,
                        thought_level: row.get(6)?,
                        archived: row.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT channel,project,cwd,conversation,blocked,model,archived,thought_level FROM sessions",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, bool>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        rows.map(|row| {
            let (id, project, cwd, conversation, blocked, model, archived, thought_level) = row?;
            Ok(Session {
                channel: parse_id(&id)?,
                project,
                cwd: cwd.into(),
                conversation,
                blocked,
                model,
                thought_level,
                archived,
            })
        })
        .collect()
    }

    /// One `UPDATE` so a thread's model and effort never diverge.
    pub fn set_session_settings(
        &self,
        channel: u64,
        model: Option<&str>,
        thought_level: Option<&str>,
    ) -> Result<()> {
        if let Some(level) = thought_level
            && !super::config::is_valid_thought_level(level)
        {
            return Err(AgyError::Invalid(
                "AGY thought_level must be none, low, medium, high, xhigh or max".into(),
            ));
        }
        self.db()?.execute(
            "UPDATE sessions SET model=?, thought_level=? WHERE channel=?",
            params![model, thought_level, channel.to_string()],
        )?;
        Ok(())
    }

    pub fn set_session_archived(&self, channel: u64, archived: bool) -> Result<()> {
        self.db()?.execute(
            "UPDATE sessions SET archived=? WHERE channel=?",
            params![archived, channel.to_string()],
        )?;
        Ok(())
    }

    pub fn create_session(&self, channel: u64, project: &str, cwd: &Path) -> Result<()> {
        self.db()?.execute(
            "INSERT INTO sessions(channel,project,cwd) VALUES(?,?,?)",
            params![channel.to_string(), project, cwd.to_string_lossy().as_ref()],
        )?;
        Ok(())
    }

    pub fn save_conversation(&self, channel: u64, conversation: &str) -> Result<()> {
        if conversation.is_empty()
            || conversation.len() > 512
            || conversation.chars().any(char::is_control)
        {
            return Err(AgyError::Protocol("invalid AGY conversation id".into()));
        }
        let changed=self.db()?.execute("UPDATE sessions SET conversation=? WHERE channel=? AND (conversation IS NULL OR conversation=?)", params![conversation,channel.to_string(),conversation])?;
        if changed != 1 {
            return Err(AgyError::Protocol(
                "AGY changed the conversation id; continuation stopped".into(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn claim(&self, id: &str, origin: u64) -> Result<bool> {
        self.claim_generation(id, origin, 0)
    }
    /// Registers a control command (`!status`, `!stop`, etc.) directly as `'control'`
    /// so it never collides with `last_result()` or unsettled-job checks (R4-M1).
    pub fn claim_control(&self, id: &str, origin: u64) -> Result<bool> {
        self.claim_control_generation(id, origin, 0)
    }
    /// Registers a generation-scoped control command (such as in-turn steering) directly
    /// as `'control'` from birth so it never shadows `last_result()` or becomes `interrupted`
    /// on crash recovery (R4-M1).
    pub fn claim_control_generation(&self, id: &str, origin: u64, generation: u64) -> Result<bool> {
        Ok(self.db()?.execute(
            "INSERT OR IGNORE INTO requests(id,origin,state,generation) VALUES(?,?,'control',?)",
            params![id, origin.to_string(), generation.to_string()],
        )? == 1)
    }
    pub fn claim_generation(&self, id: &str, origin: u64, generation: u64) -> Result<bool> {
        Ok(self.db()?.execute(
            "INSERT OR IGNORE INTO requests(id,origin,state,generation) VALUES(?,?,'accepted',?)",
            params![id, origin.to_string(), generation.to_string()],
        )? == 1)
    }

    pub fn activate(
        &self,
        generation: u64,
        epoch: &str,
        cutoff: u64,
        channels: &[u64],
    ) -> Result<()> {
        let mut db = self.db()?;
        let transaction = db.transaction()?;
        let pending: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM requests WHERE state IN ('accepted','running'))",
            [],
            |r| r.get(0),
        )?;
        if pending {
            return Err(AgyError::Invalid(
                "AGY has unsettled accepted requests".into(),
            ));
        }
        for channel in channels {
            transaction.execute("INSERT OR REPLACE INTO input_boundaries(channel,generation,epoch,cutoff) VALUES(?,?,?,?)",params![channel.to_string(),generation.to_string(),epoch,cutoff.to_string()])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn running(&self, id: &str, target: u64) -> Result<()> {
        if self.db()?.execute(
            "UPDATE requests SET target=?,state='running' WHERE id=? AND state='accepted'",
            params![target.to_string(), id],
        )? != 1
        {
            return Err(AgyError::Invalid(
                "AGY request is no longer accepted".into(),
            ));
        }
        Ok(())
    }

    pub fn finish(&self, id: &str, state: &str, result: &str) -> Result<()> {
        self.db()?.execute(
            "UPDATE requests SET state=?,result=? WHERE id=?",
            params![state, result, id],
        )?;
        Ok(())
    }

    pub fn block_unbound_session(&self, channel: u64) -> Result<()> {
        self.db()?.execute(
            "UPDATE sessions SET blocked=1 WHERE channel=? AND conversation IS NULL",
            [channel.to_string()],
        )?;
        Ok(())
    }

    pub fn last_result(&self, channel: u64) -> Result<Option<(String, String)>> {
        Ok(self.db()?.query_row("SELECT state,COALESCE(result,'') FROM requests WHERE state!='control' AND (target=?1 OR (target IS NULL AND origin=?1)) ORDER BY rowid DESC LIMIT 1",[channel.to_string()],|row| Ok((row.get(0)?,row.get(1)?))).optional()?)
    }

    pub fn request_counts(&self) -> Result<Vec<(String, i64)>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT state, COUNT(*) FROM requests WHERE state != 'control' GROUP BY state ORDER BY state",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn parse_id(value: &str) -> Result<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| AgyError::Invalid("invalid AGY Discord id in store".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::config::AgyConfig;

    #[test]
    fn legacy_tiered_thread_keeps_its_tier_over_a_different_global_level() {
        let session = Session {
            channel: 1,
            project: "test".into(),
            cwd: "C:/w".into(),
            conversation: None,
            blocked: false,
            model: Some("gemini-4-neon-xhigh".into()),
            thought_level: None,
            archived: false,
        };
        let mut config = AgyConfig {
            executable: "agy.exe".into(),
            projects: Vec::new(),
            category_id: None,
            model: Some("claude-opus-5-5-high".into()),
            thought_level: Some("low".into()),
            auto_approve: false,
        };
        let some = |m: &str, l: &str| (Some(m.to_owned()), Some(l.to_owned()));
        assert_eq!(
            resolve_effective_settings(&session, &config),
            some("gemini-4-neon-xhigh", "xhigh")
        );
        let explicit = Session {
            thought_level: Some("medium".into()),
            ..session.clone()
        };
        assert_eq!(
            resolve_effective_settings(&explicit, &config),
            some("gemini-4-neon-xhigh", "medium")
        );
        let inheriting = Session {
            model: None,
            ..session
        };
        assert_eq!(
            resolve_effective_settings(&inheriting, &config),
            some("claude-opus-5-5-high", "low")
        );
        config.thought_level = None;
        assert_eq!(
            resolve_effective_settings(&inheriting, &config),
            (Some("claude-opus-5-5-high".to_owned()), None)
        );
    }
}
