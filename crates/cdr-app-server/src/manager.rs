use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};

use crate::{AppServerClient, AppServerConfig, AppServerError, ServerRequest};

mod admission;
mod close;
#[cfg(test)]
#[path = "manager/close_retry_tests.rs"]
mod close_retry_tests;
mod current_response;
mod dead_generation;
#[cfg(test)]
mod dead_generation_fence_tests;
mod death;
#[cfg(test)]
#[path = "manager/death_tests.rs"]
mod death_tests;
mod dispatch;
mod events;
mod idle_maintenance;
mod observation;
mod recovery_observation;
pub use recovery_observation::NativeRecoveryObservation;
mod lifecycle_changes;
#[cfg(test)]
#[path = "manager/replacement_failure_tests.rs"]
mod replacement_failure_tests;
mod restart;
#[cfg(test)]
#[path = "manager/restart_close_error_tests.rs"]
mod restart_close_error_tests;
#[cfg(test)]
#[path = "manager/restart_config_tests.rs"]
mod restart_config_tests;
mod settings_update;
#[cfg(test)]
#[path = "manager/startup_cancel_tests.rs"]
mod startup_cancel_tests;
mod supervisor;
#[cfg(test)]
#[path = "manager/supervisor_backoff_tests.rs"]
mod supervisor_backoff_tests;
#[cfg(test)]
#[path = "manager/supervisor_lifecycle_tests.rs"]
mod supervisor_lifecycle_tests;
#[cfg(test)]
#[path = "manager/supervisor_safety_tests.rs"]
mod supervisor_safety_tests;
#[cfg(test)]
#[path = "manager/supervisor_state_race_tests.rs"]
mod supervisor_state_race_tests;
#[cfg(test)]
#[path = "manager/supervisor_tests.rs"]
mod supervisor_tests;
mod target_mutation;
#[cfg(test)]
#[path = "manager/write_cancel_tests.rs"]
mod write_cancel_tests;

use admission::ResidentState;
use events::{
    RESIDENT_NOTIFICATION_CAPACITY, RESIDENT_REQUEST_CAPACITY, ResidentForwarders,
    prepare_forwarders,
};
pub use events::{ResidentNotificationEvent, ResidentServerRequestEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentLifecycleSnapshot {
    pub generation: u64,
    pub healthy: bool,
    pub quarantined: bool,
    pub restart_pending: bool,
    pub process_id: Option<u32>,
}

pub(super) type ConfigFactory =
    Arc<dyn Fn(u64) -> Result<AppServerConfig, AppServerError> + Send + Sync>;

pub(super) enum PendingConfigSource {
    Direct(AppServerConfig),
    Factory(ConfigFactory),
}

pub(super) struct PendingConfig {
    pub(super) id: u64,
    pub(super) source: PendingConfigSource,
}

pub(super) struct ResidentConfig {
    pub(super) active: AppServerConfig,
    pub(super) pending: Option<PendingConfig>,
    pub(super) fallback_pending: Vec<PendingConfig>,
    pub(super) next_pending_id: u64,
    pub(super) committed_id: u64,
}

impl ResidentConfig {
    pub(super) const fn new(active: AppServerConfig) -> Self {
        Self {
            active,
            pending: None,
            fallback_pending: Vec::new(),
            next_pending_id: 1,
            committed_id: 0,
        }
    }

    pub(super) fn allocate_pending_id(&mut self) -> u64 {
        let id = self.next_pending_id;
        self.next_pending_id = self.next_pending_id.wrapping_add(1).max(1);
        id
    }

    pub(super) fn stage_with_id(&mut self, id: u64, source: PendingConfigSource) {
        if let Some(prev) = self.pending.replace(PendingConfig { id, source }) {
            self.fallback_pending.push(prev);
            while self.fallback_pending.len() > 16 {
                let _ = self.fallback_pending.remove(0);
            }
        }
    }

    pub(super) fn stage(&mut self, source: PendingConfigSource) -> u64 {
        let id = self.allocate_pending_id();
        self.stage_with_id(id, source);
        id
    }
}

pub struct ResidentAppServer {
    instance_id: String,
    state: ResidentState,
    config: StdMutex<ResidentConfig>,
    restart_lock: AsyncMutex<()>,
    notifications: broadcast::Sender<ResidentNotificationEvent>,
    server_requests: broadcast::Sender<ResidentServerRequestEvent>,
    forwarder_generation: watch::Sender<u64>,
    forwarders: StdMutex<Option<ResidentForwarders>>,
    dead_generation_fence: Option<Arc<dyn crate::DeadGenerationFence>>,
    target_gate: Arc<crate::idle_release::gate::TargetGate>,
}

impl ResidentAppServer {
    pub async fn start(config: AppServerConfig) -> Result<Self, AppServerError> {
        Self::start_using(config, None).await
    }

    pub async fn start_with_dead_generation_fence(
        config: AppServerConfig,
        fence: Arc<dyn crate::DeadGenerationFence>,
    ) -> Result<Self, AppServerError> {
        Self::start_using(config, Some(fence)).await
    }

    async fn start_using(
        mut config: AppServerConfig,
        dead_generation_fence: Option<Arc<dyn crate::DeadGenerationFence>>,
    ) -> Result<Self, AppServerError> {
        let (notifications, _) = broadcast::channel(RESIDENT_NOTIFICATION_CAPACITY);
        let (server_requests, _) = broadcast::channel(RESIDENT_REQUEST_CAPACITY);
        let (forwarder_generation, generation_rx) = watch::channel(1);
        let (client, forwarders) = AppServerClient::start_observed(config.clone(), |client| {
            prepare_forwarders(
                client,
                1,
                notifications.clone(),
                server_requests.clone(),
                generation_rx,
            )
        })
        .await?;
        config.startup_deadline = None;
        let state = ResidentState::new(client.clone());
        let forwarders = forwarders.with_death_monitor(&client, state.clone(), 1);
        forwarders.activate();
        Ok(Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            state,
            config: StdMutex::new(ResidentConfig::new(config)),
            restart_lock: AsyncMutex::new(()),
            notifications,
            server_requests,
            forwarder_generation,
            forwarders: StdMutex::new(Some(forwarders)),
            dead_generation_fence,
            target_gate: Arc::default(),
        })
    }

    pub async fn close(&self) -> Result<(), AppServerError> {
        close::close(self).await
    }

    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<ResidentNotificationEvent> {
        self.notifications.subscribe()
    }

    #[must_use]
    pub fn subscribe_server_requests(&self) -> broadcast::Receiver<ResidentServerRequestEvent> {
        self.server_requests.subscribe()
    }

    #[must_use]
    pub fn subscribe_generation(&self) -> watch::Receiver<u64> {
        self.forwarder_generation.subscribe()
    }

    #[must_use]
    pub fn current_executable(&self) -> std::path::PathBuf {
        self.config
            .lock()
            .expect("resident config lock")
            .active
            .executable
            .clone()
    }

    #[must_use]
    pub fn committed_config_id(&self) -> u64 {
        self.config
            .lock()
            .expect("resident config lock")
            .committed_id
    }

    /// Returns all currently active pending/fallback config commit IDs (used to prune failed or
    /// superseded selection records deterministically, L2).
    #[must_use]
    pub fn active_pending_config_ids(&self) -> Vec<u64> {
        self.config_commit_snapshot().1
    }

    /// Coherent `(committed_id, pending + fallback IDs)` taken under one config lock, so a
    /// commit can never land between reading the committed ID and the still-pending IDs.
    #[must_use]
    pub fn config_commit_snapshot(&self) -> (u64, Vec<u64>) {
        let cfg = self.config.lock().expect("resident config lock");
        let mut ids = Vec::with_capacity(cfg.fallback_pending.len() + 1);
        if let Some(pending) = &cfg.pending {
            ids.push(pending.id);
        }
        ids.extend(cfg.fallback_pending.iter().map(|entry| entry.id));
        (cfg.committed_id, ids)
    }

    #[must_use]
    pub fn executable_snapshot(&self) -> (u64, std::path::PathBuf) {
        let (generation, exe, _) = self.executable_lease_snapshot();
        (generation, exe)
    }

    #[must_use]
    pub fn executable_lease_snapshot(&self) -> (u64, std::path::PathBuf, Vec<Arc<std::fs::File>>) {
        loop {
            let before = self.state.generation();
            let (exe, leases) = {
                let cfg = self.config.lock().expect("resident config lock");
                (
                    cfg.active.executable.clone(),
                    cfg.active.retained_executable_files.clone(),
                )
            };
            let after = self.state.generation();
            if before == after {
                return (before, exe, leases);
            }
        }
    }

    #[allow(clippy::unused_async)] // Preserve the existing async resident API.
    pub async fn lifecycle_snapshot(&self) -> ResidentLifecycleSnapshot {
        let state = self.state.snapshot();
        let child = state
            .client
            .as_ref()
            .map(AppServerClient::lifecycle_snapshot);
        ResidentLifecycleSnapshot {
            generation: state.generation,
            healthy: state.accepting
                && child.as_ref().is_some_and(|snapshot| snapshot.healthy)
                && !state.quarantined,
            quarantined: state.quarantined,
            restart_pending: state.restart_pending,
            process_id: child.and_then(|snapshot| snapshot.process_id),
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.state.generation()
    }

    /// Generation numbers restart at one in a new resident. Never confuse two owners.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn observed_thread_settings(
        &self,
        thread_id: &str,
        expected_generation: u64,
    ) -> Result<Option<(u64, Value)>, AppServerError> {
        let actual = self.generation();
        if actual != expected_generation {
            return Err(AppServerError::GenerationMismatch {
                expected: expected_generation,
                actual,
            });
        }
        let result = self
            .state
            .current_client()?
            .observed_thread_settings(thread_id);
        let actual = self.generation();
        if actual != expected_generation {
            return Err(AppServerError::GenerationMismatch {
                expected: expected_generation,
                actual,
            });
        }
        Ok(result)
    }

    #[allow(clippy::unused_async)] // Preserve the existing async resident API.
    pub async fn active_turn_id(&self, thread_id: &str) -> Result<Option<String>, AppServerError> {
        Ok(self.state.current_client()?.active_turn_id(thread_id))
    }

    #[allow(clippy::unused_async)] // Preserve the existing async resident API.
    pub async fn pending_server_requests(
        &self,
        thread_id: Option<&str>,
    ) -> Result<Vec<ServerRequest>, AppServerError> {
        Ok(self
            .state
            .current_client()?
            .pending_server_requests(thread_id))
    }

    #[allow(clippy::unused_async)] // Preserve the existing async resident API.
    pub async fn has_unsettled_server_requests(&self) -> Result<bool, AppServerError> {
        Ok(self.state.current_client()?.has_unsettled_server_requests())
    }

    async fn stop_forwarders(&self) {
        let _ = self.forwarder_generation.send(0);
        let forwarders = self
            .forwarders
            .lock()
            .expect("resident forwarders lock")
            .take();
        if let Some(forwarders) = forwarders {
            forwarders.join().await;
        }
    }
}
