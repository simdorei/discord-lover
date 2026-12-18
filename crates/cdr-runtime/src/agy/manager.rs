use super::{
    AgyError, AgyRuntime, PreparedAgy, Result,
    config::{AgyConfig, Settings},
    configuration::Configuration,
    lifecycle::{Phase, Status},
    ownership::AgyOwnership,
};
use crate::{config::RuntimeConfig, restart_readiness::drain::AdmissionGate};
use cdr_discord::gateway::topology::GatewayTopology;
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use twilight_http::Client;

mod activation;
mod advance;
mod commands;
mod login;
mod startup;
use activation::{Activation, Probe};

#[derive(Clone)]
pub(crate) struct Resources {
    pub root: PathBuf,
    pub mirror_db: PathBuf,
    pub settings_path: PathBuf,
    pub policy: Arc<RuntimeConfig>,
    pub http: Arc<Client>,
    pub admission: AdmissionGate,
    pub runtime_uuid: String,
    pub topology: GatewayTopology,
    #[cfg(test)]
    pub remote: Option<Arc<dyn crate::mirror_transport::MirrorTransport>>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    On {
        expected_revision: u64,
    },
    Recheck {
        expected_revision: u64,
    },
    Off {
        expected_revision: u64,
        immediate: bool,
    },
    Configure {
        expected_revision: u64,
        config: AgyConfig,
    },
    Login {
        expected_revision: u64,
    },
}
struct Request {
    command: Command,
    reply: oneshot::Sender<std::result::Result<Status, String>>,
}

pub struct AgyManager {
    pub ownership: Arc<AgyOwnership>,
    status: watch::Receiver<Status>,
    service: Arc<RwLock<Option<Arc<AgyRuntime>>>>,
    commands: mpsc::Sender<Request>,
    failures: mpsc::Sender<String>,
    settings: Arc<RwLock<Option<Settings>>>,
}
pub(crate) struct ManagedAgy {
    pub handle: Arc<AgyManager>,
    task: JoinHandle<Result<()>>,
}
pub(super) struct ServiceLease(Arc<AgyRuntime>);
impl std::ops::Deref for ServiceLease {
    type Target = Arc<AgyRuntime>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for ServiceLease {
    fn drop(&mut self) {
        self.0
            .handlers
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl AgyManager {
    pub(crate) async fn start(resources: Resources, shutdown: watch::Receiver<bool>) -> ManagedAgy {
        Self::start_with_probe(resources, shutdown, Arc::new(activation::AcpProbe)).await
    }
    async fn start_with_probe(
        resources: Resources,
        shutdown: watch::Receiver<bool>,
        probe: Arc<dyn Probe>,
    ) -> ManagedAgy {
        let ownership =
            AgyOwnership::for_root(&resources.root, resources.policy.guild_id.unwrap_or(0));
        let mut initial = Status::new(resources.runtime_uuid.clone());
        if let Err(error) = ownership.ensure_loaded(&resources.mirror_db).await {
            initial.detail = format!("AGY 소유권 확인 보류: {error}");
        }
        if let Err(error) = ownership.attach_topology(resources.topology.clone()) {
            initial.detail = error.to_string();
        }
        let (status, status_rx) = watch::channel(initial.clone());
        let (commands, receiver) = mpsc::channel(32);
        let (failures, failure_rx) = mpsc::channel(8);
        let handle = Arc::new(Self {
            ownership,
            status: status_rx,
            service: Arc::new(RwLock::new(None)),
            commands,
            failures,
            settings: Arc::new(RwLock::new(None)),
        });
        let mut manager = Manager {
            resources,
            handle: Arc::clone(&handle),
            status,
            view: initial,
            commands: receiver,
            failures: failure_rx,
            writer: None,
            activation: None,
            worker: None,
            probe,
            login: login::Login::default(),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            provisioning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cleaning: None,
            cleanup_started: None,
            cleanup_timed_out_from: None,
        };
        let task = tokio::spawn(async move {
            use futures_util::FutureExt;
            let mut lifecycle_shutdown = shutdown.clone();
            if let Ok(result) = std::panic::AssertUnwindSafe(manager.run(shutdown))
                .catch_unwind()
                .await
            {
                result
            } else {
                manager.view.transition(
                    Phase::FaultedCleaning,
                    "AGY manager panicked; owned work is being cleaned up.",
                );
                manager.publish();
                let cleanup = manager.shutdown_cleanup().await;
                manager.view.transition(
                    Phase::FaultedBlocked,
                    if cleanup.is_ok() {
                        "AGY manager stopped after cleanup. Restart is required."
                    } else {
                        "AGY manager cleanup unconfirmed. Reactivation is blocked."
                    },
                );
                manager.publish();
                // Keep the configuration writer and all process receipts owned while live.
                while !*lifecycle_shutdown.borrow() {
                    if lifecycle_shutdown.changed().await.is_err() {
                        break;
                    }
                }
                cleanup.and(Err(AgyError::Invalid("AGY manager panicked".into())))
            }
        });
        ManagedAgy { handle, task }
    }
    #[must_use]
    pub fn status(&self) -> Status {
        let mut status = self.status.borrow().clone();
        if self.status.has_changed().is_err() {
            status.phase = Phase::FaultedBlocked;
            status.detail = "AGY 관리 작업 종료. 정리 상태를 확인할 수 없습니다.".into();
        }
        status
    }
    pub fn settings(&self) -> Result<Option<Settings>> {
        self.settings
            .read()
            .map(|s| s.clone())
            .map_err(|_| AgyError::Invalid("AGY settings cache unavailable".into()))
    }
    pub(super) fn service(&self) -> Option<Arc<AgyRuntime>> {
        self.service.read().ok().and_then(|s| s.clone())
    }
    pub(super) fn lease(&self) -> Option<ServiceLease> {
        let slot = self.service.read().ok()?;
        if !matches!(self.status().phase, Phase::Ready | Phase::Draining) {
            return None;
        }
        let service = Arc::clone(slot.as_ref()?);
        service
            .handlers
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Some(ServiceLease(service))
    }
    pub(super) fn fault(&self, reason: String) {
        let _ = self.failures.try_send(reason);
    }
    pub async fn command(&self, command: Command) -> std::result::Result<Status, String> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .try_send(Request { command, reply })
            .map_err(|_| "AGY 제어 대기열이 가득 찼거나 종료 중입니다.".to_owned())?;
        receiver.await.map_err(|_| {
            "AGY 제어 결과를 확인할 수 없습니다. 상태를 다시 확인해 주세요.".to_owned()
        })?
    }
}
impl ManagedAgy {
    pub async fn join(mut self, deadline: tokio::time::Instant) -> Result<()> {
        match tokio::time::timeout_at(deadline, &mut self.task).await {
            Ok(result) => result.map_err(|_| AgyError::CleanupUnconfirmed)?,
            // Do not abort or claim success: the task retains process/receipt custody.
            Err(_) => Err(AgyError::CleanupUnconfirmed),
        }
    }
}
struct Worker {
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}
struct Manager {
    resources: Resources,
    handle: Arc<AgyManager>,
    status: watch::Sender<Status>,
    view: Status,
    commands: mpsc::Receiver<Request>,
    failures: mpsc::Receiver<String>,
    writer: Option<Arc<Configuration>>,
    activation: Option<JoinHandle<(u64, Result<Activation>)>>,
    worker: Option<Worker>,
    probe: Arc<dyn Probe>,
    login: login::Login,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    provisioning: Arc<std::sync::atomic::AtomicBool>,
    cleaning: Option<JoinHandle<Result<()>>>,
    cleanup_started: Option<tokio::time::Instant>,
    cleanup_timed_out_from: Option<Phase>,
}
fn shutdown_requested(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !shutdown_requested(shutdown) {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

impl Manager {
    fn publish(&mut self) {
        self.view.active = self
            .handle
            .service()
            .and_then(|s| s.active().ok().map(|a| a.len()))
            .unwrap_or(0);
        self.view.sequence = self.view.sequence.saturating_add(1);
        self.status.send_replace(self.view.clone());
    }
    fn quiescent(&self) -> bool {
        self.activation.is_none()
            && self.worker.is_none()
            && self.cleaning.is_none()
            && !self.login.active()
            && self.handle.service().is_none_or(|s| s.quiescent())
            && self.handle.ownership.worker().is_ok_and(|w| w.idle())
    }
    fn cache(&mut self, settings: Settings) {
        self.view.config_revision = settings.revision;
        self.view.enabled = settings.enabled;
        if let Ok(mut slot) = self.handle.settings.write() {
            *slot = Some(settings);
        }
    }
    /// Adopts the revision a live `!project add` saved. Only while Ready, and
    /// never `enabled`, so Off/drain/fault intent is not overwritten by a save.
    fn sync_revision(&mut self) -> bool {
        if self.view.phase != Phase::Ready {
            return false;
        }
        let Some(settings) = self
            .writer
            .as_ref()
            .and_then(|w| w.snapshot().ok().flatten())
            .filter(|s| s.revision != self.view.config_revision)
        else {
            return false;
        };
        self.view.config_revision = settings.revision;
        if let Ok(mut slot) = self.handle.settings.write() {
            *slot = Some(settings);
        }
        true
    }
    async fn run(&mut self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        if shutdown_requested(&shutdown) {
            return self.shutdown_cleanup().await;
        }
        match self.initialize(&mut shutdown).await {
            Ok(true) => {}
            Ok(false) => return self.shutdown_cleanup().await,
            Err(error) => {
                if shutdown_requested(&shutdown) {
                    return self.shutdown_cleanup().await;
                }
                self.view
                    .transition(Phase::SetupRequired, error.to_string());
            }
        }
        self.publish();
        if shutdown_requested(&shutdown) {
            return self.shutdown_cleanup().await;
        }
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                request=self.commands.recv()=>{
                    let Some(request)=request else {break;};
                    let result=self.apply(request.command).await;
                    self.publish();
                    let _=request.reply.send(result.map(|()|self.view.clone()).map_err(|e|e.to_string()));
                }
                Some(failure)=self.failures.recv()=>{
                    if let Some(service)=self.handle.service() {service.close_admission().await;let _=service.stop_all();}
                    self.view.transition(Phase::FaultedCleaning,failure);
                    self.cancel.store(true,std::sync::atomic::Ordering::Release);self.cleanup_started=Some(tokio::time::Instant::now());self.cleanup_timed_out_from=None;
                    if let Some(worker)=&self.worker {let _=worker.stop.send(true);}
                    self.publish();
                }
                _=tick.tick()=>self.advance().await,
            }
            if *shutdown.borrow() {
                break;
            }
        }
        self.shutdown_cleanup().await
    }
    fn begin_activation(&mut self) -> Result<()> {
        if !self.view.start(self.quiescent())? {
            return Ok(());
        }
        let worker = self.handle.ownership.worker()?;
        worker.allow_recovery_after_quiescence()?;
        let settings = self
            .handle
            .settings()?
            .ok_or_else(|| AgyError::Invalid("AGY 설정이 없습니다.".into()))?;
        let resources = self.resources.clone();
        let probe = Arc::clone(&self.probe);
        let generation = self.view.generation;
        self.cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.provisioning = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = Arc::clone(&self.cancel);
        let provisioning = Arc::clone(&self.provisioning);
        let writer = self.writer.clone();
        self.activation = Some(tokio::spawn(async move {
            (
                generation,
                activation::prepare(
                    resources,
                    settings,
                    worker,
                    probe,
                    cancel,
                    provisioning,
                    writer,
                )
                .await,
            )
        }));
        Ok(())
    }
}

pub(super) type ProbeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<activation::Evidence>> + Send + 'a>>;

#[cfg(test)]
pub(crate) mod tests;
