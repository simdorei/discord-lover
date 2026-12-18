//! Optional AGY CLI adapter for the existing Discord gateway. AGY rooms and
//! conversation IDs never enter the Codex mirror or app-server stores.
use crate::{
    config::RuntimeConfig,
    mirror_transport::MirrorTransport,
    restart_readiness::drain::{AdmissionGate, AdmissionPermit},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use twilight_http::Client;

mod acp;
mod blocking;
pub mod config;
mod configuration;
#[cfg(windows)]
pub mod control;
mod database;
mod history;
mod ingress;
pub mod lifecycle;
pub mod manager;
pub(crate) mod models;
pub mod ownership;
mod process;
mod processes;
pub(crate) mod progress;
mod rooms;
pub(crate) mod routing;
mod runner;
pub mod store;
mod telemetry;
mod transport;
mod worker;

use config::AgyConfig;
use database::Database;
use ownership::AgyOwnership;
use rooms::{Room, Rooms};
#[cfg(test)]
use store::Store;
use transport::{DiscordMessenger, Messenger};

pub type Result<T> = std::result::Result<T, AgyError>;

#[derive(Debug, Error)]
pub enum AgyError {
    #[error("AGY configuration/state: {0}")]
    Invalid(String),
    #[error("AGY CLI: {0}")]
    Protocol(String),
    #[error("AGY Discord: {0}")]
    Discord(String),
    #[error("AGY Discord delivery uncertain: {0}")]
    DiscordUncertain(String),
    #[error("AGY Discord message missing: {0}")]
    MessageMissing(String),
    #[error("AGY 작업을 중단했습니다.")]
    Stopped,
    #[error("AGY 소유 프로세스 종료가 확인되지 않았습니다. 재활성화를 보류합니다.")]
    CleanupUnconfirmed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Mirror(#[from] crate::mirror_transport::MirrorSyncError),
    #[error(transparent)]
    Store(#[from] cdr_store::StoreError),
    #[error(transparent)]
    Drain(#[from] crate::restart_readiness::drain::DrainGateError),
    #[cfg(windows)]
    #[error(transparent)]
    Native(#[from] cdr_windows_native::NativeError),
}

pub struct AgyRuntime {
    /// Live project list; `!project add` and manual channel adoption extend it.
    config: std::sync::RwLock<AgyConfig>,
    /// Persists live project additions so the tray and restarts see them.
    writer: Option<Arc<configuration::Configuration>>,
    registration: tokio::sync::Mutex<()>,
    policy: Arc<RuntimeConfig>,
    guild: u64,
    mirror_db: PathBuf,
    store: Database,
    ownership: Arc<AgyOwnership>,
    processes: processes::Processes,
    pub(super) models: Arc<models::ModelCatalog>,
    handlers: std::sync::atomic::AtomicUsize,
    acceptance: tokio::sync::Mutex<Acceptance>,
    /// Set by `close_admission`; cancels in-flight `!project add` room work.
    draining: std::sync::atomic::AtomicBool,
    rooms: Rooms,
    remote: Arc<dyn MirrorTransport>,
    messenger: Arc<dyn Messenger>,
    history: Arc<dyn history::History>,
    admission: AdmissionGate,
    sender: mpsc::Sender<Job>,
    active: Arc<Mutex<HashMap<String, Active>>>,
    #[cfg(test)]
    submit_barrier: Option<Arc<worker::SubmitBarrier>>,
}

pub(crate) struct PreparedAgy {
    pub service: Arc<AgyRuntime>,
    receiver: mpsc::Receiver<Job>,
}

struct Active {
    origin: u64,
    target: Option<u64>,
    stop: watch::Sender<bool>,
    /// True while `turns()` is still executing turns and can accept a steer.
    steerable: bool,
    /// Steering prompt waiting for the cancelled turn to end; the worker then
    /// runs it as the next turn of the same conversation.
    steer: Option<String>,
}
struct Job {
    id: String,
    origin: u64,
    room: Room,
    prompt: String,
    new: bool,
    stop: watch::Receiver<bool>,
    _permit: AdmissionPermit,
    active: Arc<Mutex<HashMap<String, Active>>>,
}

struct Acceptance {
    open: bool,
    generation: u64,
    cutoff: u64,
}
impl Drop for Job {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.id);
        }
    }
}

impl AgyRuntime {
    #[allow(
        clippy::too_many_arguments,
        reason = "explicit activation dependencies keep transport and cancellation testable"
    )]
    pub(in crate::agy) async fn prepare(
        mut config: AgyConfig,
        policy: Arc<RuntimeConfig>,
        root: &Path,
        mirror_db: PathBuf,
        http: Arc<Client>,
        admission: AdmissionGate,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        remote: Arc<dyn MirrorTransport>,
        writer: Option<Arc<configuration::Configuration>>,
    ) -> Result<PreparedAgy> {
        let guild = policy
            .guild_id
            .ok_or_else(|| AgyError::Invalid("DISCORD_GUILD_ID is required for AGY".into()))?;
        let ownership = AgyOwnership::for_root(root, guild);
        ownership.ensure_loaded(&mirror_db).await?;
        let worker = ownership.worker()?;
        ownership.configured()?;
        let root_owned = root.to_owned();
        worker
            .call(move || ownership::mark_configured(&root_owned, guild))
            .await?;
        let store = Database::open(worker, root.join(".codex_discord_agy.sqlite"), guild).await?;
        let rooms = Rooms::prepare_cancellable(
            &mut config,
            &store,
            &remote,
            guild,
            &mirror_db,
            &ownership,
            &cancel,
        )
        .await?;
        let messenger = Arc::new(DiscordMessenger(Arc::clone(&http)));
        let (sender, receiver) = mpsc::channel(8);
        let service = Arc::new(Self {
            config: std::sync::RwLock::new(config),
            writer,
            registration: tokio::sync::Mutex::new(()),
            policy,
            guild,
            mirror_db,
            store,
            ownership,
            processes: processes::Processes::default(),
            models: Arc::new(models::ModelCatalog::new()),
            handlers: std::sync::atomic::AtomicUsize::new(0),
            acceptance: tokio::sync::Mutex::new(Acceptance {
                open: false,
                generation: 0,
                cutoff: u64::MAX,
            }),
            draining: std::sync::atomic::AtomicBool::new(false),
            rooms,
            remote,
            messenger,
            history: Arc::new(history::DiscordHistory(Arc::clone(&http))),
            admission,
            sender,
            active: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            submit_barrier: None,
        });
        Ok(PreparedAgy { service, receiver })
    }

    fn active(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, Active>>> {
        self.active
            .lock()
            .map_err(|_| AgyError::Invalid("AGY execution lock poisoned".into()))
    }

    fn config(&self) -> Result<AgyConfig> {
        self.config
            .read()
            .map(|c| c.clone())
            .map_err(|_| AgyError::Invalid("AGY configuration lock poisoned".into()))
    }

    /// Classifies a room; an unknown text channel created by hand under the
    /// AGY category is adopted as a new project on first use. A refused
    /// adoption (bad name, unsafe path, cap, shutdown) is the inner `Err`
    /// reason for the user, never a runtime fault.
    async fn resolve_room(&self, id: u64) -> Result<std::result::Result<Option<Room>, String>> {
        let room = self
            .rooms
            .resolve(
                id,
                self.guild,
                &self.remote,
                &self.mirror_db,
                &self.ownership,
                &self.store,
            )
            .await?;
        if room != Some(Room::Unsupported) || self.rooms.known(id)?.is_some() {
            return Ok(Ok(room));
        }
        let Some(channel) = self.remote.channel(id).await? else {
            return Ok(Ok(room));
        };
        if channel.parent_id != Some(self.rooms.category)
            || channel.kind != twilight_model::channel::ChannelType::GuildText
        {
            return Ok(Ok(room));
        }
        let raw = channel.name.strip_prefix("agy-").unwrap_or(&channel.name);
        let path = channel.topic.as_deref().and_then(rooms::parse_topic_cwd);
        match self.add_project(raw, path.as_deref(), Some(id)).await {
            Ok((project, _, _)) => Ok(Ok(Some(Room::Project(project.name)))),
            Err(AgyError::Invalid(reason)) => Ok(Err(reason)),
            // A hand-typed folder the OS refuses is the user's to fix too.
            Err(error @ AgyError::Io(_)) => Ok(Err(error.to_string())),
            Err(error) => Err(error),
        }
    }

    /// Validates, creates the folder, binds the room, then updates the live
    /// index and `codex-agy.json`. Returns the project, its room and a
    /// persistence warning (empty when saved).
    async fn add_project(
        &self,
        raw: &str,
        path: Option<&str>,
        channel: Option<u64>,
    ) -> Result<(config::Project, u64, String)> {
        if !raw.chars().any(|c| c.is_ascii_alphanumeric()) {
            return Err(AgyError::Invalid(
                "AGY 프로젝트 이름은 영문 소문자·숫자·하이픈(1–60자)으로 지정해 주세요.".into(),
            ));
        }
        let name = config::sanitize_project_name(raw);
        let _registration = self.registration.lock().await;
        if self.draining.load(std::sync::atomic::Ordering::Acquire)
            || !self.acceptance.lock().await.open
        {
            return Err(AgyError::Invalid(
                "AGY가 종료 중이라 프로젝트를 추가할 수 없습니다.".into(),
            ));
        }
        if let Some(id) = channel
            && let Some(Room::Project(existing)) = self.rooms.known(id)?
        {
            // A concurrent message already adopted this channel.
            let project = self
                .config()?
                .projects
                .into_iter()
                .find(|p| p.name == existing)
                .ok_or_else(|| AgyError::Invalid("AGY project is no longer configured".into()))?;
            return Ok((project, id, String::new()));
        }
        let mut next = self.config()?;
        // Every refusal precedes the folder, binding and room side effects.
        if next.projects.iter().any(|p| p.name == name) {
            return Err(AgyError::Invalid(format!(
                "이미 등록된 AGY 프로젝트입니다: {name}"
            )));
        }
        if next.projects.len() >= config::MAX_PROJECTS {
            return Err(AgyError::Invalid(format!(
                "AGY 프로젝트는 최대 {}개까지 등록할 수 있습니다.",
                config::MAX_PROJECTS
            )));
        }
        let base = config::projects_base(&self.ownership.root);
        let (folder, path) = (name.clone(), path.map(str::to_owned));
        let cwd = self
            .store
            .worker
            .call(move || config::ensure_project_dir(&base, &folder, path.as_deref()))
            .await?;
        let mut project = config::Project {
            name,
            cwd,
            channel_id: channel,
        };
        next.projects.push(project.clone());
        let candidate = next.clone();
        self.store.worker.call(move || candidate.validate()).await?;
        let id = self
            .rooms
            .ensure_project(
                &project,
                &self.store,
                &self.remote,
                self.guild,
                &self.mirror_db,
                &self.ownership,
                &self.draining,
            )
            .await?;
        project.channel_id = Some(id);
        if let Some(last) = next.projects.last_mut() {
            last.channel_id = Some(id);
        }
        *self
            .config
            .write()
            .map_err(|_| AgyError::Invalid("AGY configuration lock poisoned".into()))? =
            next.clone();
        // Published only once the live config holds the project, so no message
        // can resolve this room to a project `worker::execute` cannot find.
        self.rooms.publish(&project.name, id)?;
        let warning = self
            .save_config(next)
            .await
            .err()
            .map_or_else(String::new, |e| {
                format!("\n설정 파일 저장 실패(재시작 시 채널에서 다시 연결됩니다): {e}")
            });
        Ok((project, id, warning))
    }

    /// Persists the live config to `codex-agy.json` when a writer exists.
    async fn save_config(&self, next: AgyConfig) -> Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let writer = Arc::clone(writer);
        self.store
            .worker
            .call(move || {
                let revision = writer.snapshot()?.map_or(0, |s| s.revision);
                writer.save(revision, Some(next), None)
            })
            .await
            .map(drop)
    }

    /// Applies `edit` to the live config, then persists it; the second value
    /// is a user-facing save warning (empty when saved).
    async fn update_config(
        &self,
        edit: impl FnOnce(&mut AgyConfig),
    ) -> Result<(AgyConfig, String)> {
        let _registration = self.registration.lock().await;
        if self.draining.load(std::sync::atomic::Ordering::Acquire)
            || !self.acceptance.lock().await.open
        {
            return Err(AgyError::Invalid(
                "AGY가 종료 중이라 설정을 변경할 수 없습니다.".into(),
            ));
        }
        let mut next = self.config()?;
        edit(&mut next);
        let candidate = next.clone();
        self.store.worker.call(move || candidate.validate()).await?;
        *self
            .config
            .write()
            .map_err(|_| AgyError::Invalid("AGY configuration lock poisoned".into()))? =
            next.clone();
        let warning = self
            .save_config(next.clone())
            .await
            .err()
            .map_or_else(String::new, |e| {
                format!("\n설정 파일 저장 실패(재시작하면 이전 설정으로 돌아갑니다): {e}")
            });
        Ok((next, warning))
    }

    pub(super) async fn close_admission(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::Release);
        self.models.cancel_background();
        self.acceptance.lock().await.open = false;
    }
    /// No active job or catalog work remains; the shared ACP server may still be alive.
    /// Does not hang forever on latched `has_unconfirmed_cleanup()` so normal Off can stop
    /// the worker and surface `FaultedBlocked` (R4-M4).
    pub(super) fn work_drained(&self) -> bool {
        self.active().is_ok_and(|a| a.is_empty())
            && self.processes.job_count() == 0
            && self.store.worker.idle()
            && self.handlers.load(std::sync::atomic::Ordering::Acquire) == 0
            && self.models.background_work_idle()
    }
    pub(super) fn quiescent(&self) -> bool {
        self.work_drained() && self.processes.count() == 0 && !self.models.has_unconfirmed_cleanup()
    }
    pub(super) fn stop_all(&self) -> Result<()> {
        for active in self.active()?.values_mut() {
            // Shutdown must not be mistaken for a steer and start another turn.
            active.steerable = false;
            active.steer = None;
            let _ = active.stop.send(true);
        }
        Ok(())
    }
    pub(super) async fn open_admission(
        &self,
        generation: u64,
        epoch: String,
        cutoff: u64,
    ) -> Result<()> {
        let mut gate = self.acceptance.lock().await;
        let channels = self.ownership.known_ids();
        self.store
            .call(move |store| store.activate(generation, &epoch, cutoff, &channels))
            .await?;
        *gate = Acceptance {
            open: true,
            generation,
            cutoff,
        };
        self.draining
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn user_allowed(&self, user: Option<u64>) -> bool {
        user.is_some_and(|id| {
            self.policy.allowed_user_ids.is_empty() || self.policy.allowed_user_ids.contains(&id)
        })
    }
}

impl PreparedAgy {
    pub(crate) async fn run(self, shutdown: watch::Receiver<bool>) -> Result<()> {
        worker::run(self.service, self.receiver, shutdown).await
    }
}

#[cfg(test)]
mod tests;
