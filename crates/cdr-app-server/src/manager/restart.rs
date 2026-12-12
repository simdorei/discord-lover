use std::future::Future;

use crate::{AppServerClient, AppServerConfig, AppServerError};

use super::admission::{ReplacementCleanup, RestartCandidate};
use super::events::{ResidentForwarders, prepare_forwarders};
use super::{ConfigFactory, PendingConfigSource, ResidentAppServer};

struct PendingConfigGuard<'a> {
    server: &'a ResidentAppServer,
    id: u64,
    armed: bool,
}

impl<'a> PendingConfigGuard<'a> {
    const fn new(server: &'a ResidentAppServer, id: u64) -> Self {
        Self {
            server,
            id,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingConfigGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.server.clear_pending_config_id(self.id);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestartOutcome {
    Restarted,
    Deferred,
    Settled,
}

impl ResidentAppServer {
    pub async fn restart_if_quiescent(&self) -> Result<bool, AppServerError> {
        self.restart_if_quiescent_observed(|_| ()).await
    }

    pub(in crate::manager) async fn restart_if_quiescent_observed(
        &self,
        observe: impl FnOnce(&AppServerClient),
    ) -> Result<bool, AppServerError> {
        let outcome = self
            .restart_if_quiescent_using(
                None,
                None,
                None,
                observe,
                |client| async move { client.close().await },
                |_, _| {},
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "quiescent restart coordinates pending-config guards, pre-seal launch config resolution, cleanup, and atomic installation in one sequence"
    )]
    async fn restart_if_quiescent_using<F, Fut, BeforeInstall>(
        &self,
        expected_generation: Option<u64>,
        forced_generation: Option<u64>,
        override_config: Option<PendingConfigSource>,
        observe: impl FnOnce(&AppServerClient),
        mut cleanup: F,
        before_install: BeforeInstall,
    ) -> Result<RestartOutcome, AppServerError>
    where
        F: FnMut(AppServerClient) -> Fut,
        Fut: Future<Output = Result<(), AppServerError>>,
        BeforeInstall: FnOnce(&AppServerClient, &ResidentForwarders),
    {
        let _guard = self.restart_lock.lock().await;
        let force_override = override_config.is_some();
        let mut staged_override = override_config.map(|source| match source {
            PendingConfigSource::Direct(mut config) => {
                config.startup_deadline = None;
                PendingConfigSource::Direct(config)
            }
            PendingConfigSource::Factory(factory) => PendingConfigSource::Factory(factory),
        });
        if !force_override
            && let Some(outcome) = self.unneeded_restart(expected_generation, forced_generation)
        {
            return Ok(outcome);
        }
        if !self.prepare_replacement_using(&mut cleanup).await? {
            if let Some(source) = staged_override.take() {
                let id = self
                    .config
                    .lock()
                    .expect("resident config lock")
                    .stage(source);
                self.state.request_config_restart(id);
            } else if force_override {
                self.state.request_restart();
            }
            return Ok(RestartOutcome::Deferred);
        }
        match self
            .state
            .can_restart_now(expected_generation, force_override)?
        {
            None => return Ok(RestartOutcome::Settled),
            Some(false) => {
                if let Some(source) = staged_override.take() {
                    let id = self
                        .config
                        .lock()
                        .expect("resident config lock")
                        .stage(source);
                    self.state.request_config_restart(id);
                } else if force_override {
                    self.state.request_restart();
                }
                return Ok(RestartOutcome::Deferred);
            }
            Some(true) => {}
        }
        // NEW-M4 / R4-M3: resolve an immediate override factory BEFORE replacing any prior
        // deferred pending config or restart_reason, so a failing factory never clobbers
        // an earlier deferred restart request.
        let (launch_config, pending_id, mut active_pending_guard) =
            if let Some(source) = staged_override.take() {
                match source {
                    PendingConfigSource::Direct(config) => {
                        let id = self
                            .config
                            .lock()
                            .expect("resident config lock")
                            .stage(PendingConfigSource::Direct(config.clone()));
                        (config, Some(id), Some(PendingConfigGuard::new(self, id)))
                    }
                    PendingConfigSource::Factory(factory) => {
                        let id = self
                            .config
                            .lock()
                            .expect("resident config lock")
                            .allocate_pending_id();
                        let factory_for_run = std::sync::Arc::clone(&factory);
                        let mut config = tokio::task::spawn_blocking(move || factory_for_run(id))
                            .await
                            .map_err(|error| {
                                AppServerError::StartupHeld(format!(
                                    "config reload join failed: {error}"
                                ))
                            })??;
                        config.startup_deadline = None;
                        // Only now that factory succeeded, atomically stage it under `id`
                        // (retaining `Factory` in `cfg.pending` in case `restart_candidate` is Busy).
                        self.config
                            .lock()
                            .expect("resident config lock")
                            .stage_with_id(id, PendingConfigSource::Factory(factory));
                        (config, Some(id), Some(PendingConfigGuard::new(self, id)))
                    }
                }
            } else {
                let (config, pending_id) = self.resolve_launch_config().await?;
                let guard = pending_id.map(|id| PendingConfigGuard::new(self, id));
                (config, pending_id, guard)
            };
        if force_override {
            if let Some(guard) = active_pending_guard.as_ref() {
                self.state.request_config_restart(guard.id);
            } else {
                self.state.request_restart();
            }
        }
        let old = match self.state.restart_candidate(expected_generation)? {
            RestartCandidate::NotPending => return Ok(RestartOutcome::Settled),
            RestartCandidate::Busy => {
                drop(launch_config);
                if let Some(guard) = active_pending_guard.as_mut() {
                    guard.disarm();
                }
                return Ok(RestartOutcome::Deferred);
            }
            RestartCandidate::Sealed(client) => client,
        };
        let new_generation = self.state.replacement_generation();
        self.stop_forwarders().await;
        let old_generation = self.state.generation();
        cleanup(old.clone()).await?;
        self.settle_exited_idle_owner(&old, old_generation)?;
        let generation_rx = self.forwarder_generation.subscribe();
        let mut recorded_cleanup = None;
        let replacement_start =
            AppServerClient::start_observed_fallible(launch_config.clone(), |client| {
                self.state.record_replacement(client, new_generation)?;
                recorded_cleanup = Some(ReplacementCleanup {
                    client: client.clone(),
                    generation: new_generation,
                });
                observe(client);
                Ok(prepare_forwarders(
                    client,
                    new_generation,
                    self.notifications.clone(),
                    self.server_requests.clone(),
                    generation_rx,
                )
                .with_death_monitor(client, self.state.clone(), new_generation))
            })
            .await;
        let (replacement, forwarders) = match replacement_start {
            Ok(replacement) => replacement,
            Err(error @ AppServerError::StartupCleanup { .. }) => return Err(error),
            Err(primary) => {
                let Some(cleanup_debt) = recorded_cleanup else {
                    return Err(primary);
                };
                if let Err(cleanup) = self.state.finish_replacement_cleanup(&cleanup_debt) {
                    return Err(AppServerError::StartupCleanup {
                        primary: Box::new(primary),
                        cleanup: Box::new(cleanup),
                    });
                }
                return Err(primary);
            }
        };
        before_install(&replacement, &forwarders);
        let cleanup_debt = recorded_cleanup.expect("successful replacement was recorded");
        let outcome = self
            .install_replacement_client(
                replacement,
                forwarders,
                cleanup_debt,
                new_generation,
                pending_id.map(|id| (id, launch_config)),
                &mut cleanup,
            )
            .await?;
        if let Some(guard) = active_pending_guard.as_mut() {
            guard.disarm();
        }
        Ok(outcome)
    }

    async fn install_replacement_client<F, Fut>(
        &self,
        replacement: AppServerClient,
        forwarders: ResidentForwarders,
        cleanup_debt: ReplacementCleanup,
        new_generation: u64,
        committed_pending: Option<(u64, AppServerConfig)>,
        cleanup: &mut F,
    ) -> Result<RestartOutcome, AppServerError>
    where
        F: FnMut(AppServerClient) -> Fut,
        Fut: Future<Output = Result<(), AppServerError>>,
    {
        let mut staged_forwarders = Some(forwarders);
        let mut committed_slot = committed_pending;
        let mut replaced_config = None;
        let install = self
            .state
            .install_replacement_with(&replacement, new_generation, || {
                let mut forwarder_slot = self.forwarders.lock().expect("resident forwarders lock");
                if forwarder_slot.is_some() {
                    return Err(AppServerError::ReplacementState {
                        message: "resident forwarder slot was not empty before replacement"
                            .to_owned(),
                    });
                }
                *forwarder_slot = staged_forwarders.take();
                if let Some((id, mut committed)) = committed_slot.take() {
                    committed.startup_deadline = None;
                    replaced_config = Some(self.commit_pending_config(id, committed));
                }
                self.forwarder_generation.send_replace(new_generation);
                forwarder_slot
                    .as_ref()
                    .expect("stored replacement forwarders")
                    .activate();
                Ok(())
            });
        drop(replaced_config);
        match install {
            Ok(()) => Ok(RestartOutcome::Restarted),
            Err(primary) => {
                if let Some(forwarders) = staged_forwarders.take() {
                    forwarders.join().await;
                }
                match cleanup(replacement).await {
                    Ok(()) => match self.state.finish_replacement_cleanup(&cleanup_debt) {
                        Ok(()) => Err(primary),
                        Err(cleanup) => Err(AppServerError::StartupCleanup {
                            primary: Box::new(primary),
                            cleanup: Box::new(cleanup),
                        }),
                    },
                    Err(cleanup) => Err(AppServerError::StartupCleanup {
                        primary: Box::new(primary),
                        cleanup: Box::new(cleanup),
                    }),
                }
            }
        }
    }

    async fn resolve_launch_config(
        &self,
    ) -> Result<(AppServerConfig, Option<u64>), AppServerError> {
        enum Selected {
            Active(AppServerConfig),
            Direct(u64, AppServerConfig),
            Factory(u64, ConfigFactory),
        }
        let selected = {
            let cfg = self.config.lock().expect("resident config lock");
            match &cfg.pending {
                Some(pending) => match &pending.source {
                    PendingConfigSource::Direct(config) => {
                        Selected::Direct(pending.id, config.clone())
                    }
                    PendingConfigSource::Factory(factory) => {
                        Selected::Factory(pending.id, std::sync::Arc::clone(factory))
                    }
                },
                None => Selected::Active(cfg.active.clone()),
            }
        };
        match selected {
            Selected::Active(config) => Ok((config, None)),
            Selected::Direct(id, config) => Ok((config, Some(id))),
            Selected::Factory(id, factory) => {
                let mut config = tokio::task::spawn_blocking(move || factory(id))
                    .await
                    .map_err(|error| {
                        self.discard_or_restore_pending_config(id);
                        AppServerError::StartupHeld(format!("config reload join failed: {error}"))
                    })?
                    .inspect_err(|_| {
                        self.discard_or_restore_pending_config(id);
                    })?;
                config.startup_deadline = None;
                Ok((config, Some(id)))
            }
        }
    }

    fn discard_or_restore_pending_config(&self, failed_id: u64) {
        let restored_id = {
            let mut cfg = self.config.lock().expect("resident config lock");
            if cfg.pending.as_ref().is_some_and(|p| p.id == failed_id) {
                let dropped = cfg.pending.take();
                drop(dropped);
                if let Some(prev) = cfg.fallback_pending.pop() {
                    let prev_id = prev.id;
                    cfg.pending = Some(prev);
                    Some(prev_id)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(restored_id) = restored_id {
            self.state.restore_config_restart(failed_id, restored_id);
        } else {
            self.state.cancel_config_restart(failed_id);
        }
    }

    fn commit_pending_config(
        &self,
        expected_id: u64,
        committed: AppServerConfig,
    ) -> AppServerConfig {
        let mut cfg = self.config.lock().expect("resident config lock");
        if cfg.pending.as_ref().is_some_and(|p| p.id == expected_id) {
            let dropped = cfg.pending.take();
            drop(dropped);
        }
        cfg.fallback_pending.clear();
        cfg.committed_id = expected_id;
        std::mem::replace(&mut cfg.active, committed)
    }

    fn clear_pending_config_id(&self, expected_id: u64) {
        let mut cfg = self.config.lock().expect("resident config lock");
        if cfg.pending.as_ref().is_some_and(|p| p.id == expected_id) {
            let dropped = cfg.pending.take();
            drop(dropped);
            // The replacement passed factory validation. Earlier overrides are obsolete
            // even when teardown, launch, or installation subsequently fails.
            cfg.fallback_pending.clear();
        } else {
            cfg.fallback_pending.retain(|entry| entry.id != expected_id);
        }
    }

    fn unneeded_restart(
        &self,
        expected_generation: Option<u64>,
        forced_generation: Option<u64>,
    ) -> Option<RestartOutcome> {
        if forced_generation.is_some_and(|generation| self.state.generation() != generation) {
            return Some(RestartOutcome::Restarted);
        }
        if forced_generation.is_some() {
            self.state.request_restart();
        }
        expected_generation
            .is_some_and(|generation| !self.state.restart_pending_for(generation))
            .then_some(RestartOutcome::Settled)
    }

    async fn prepare_replacement_using<F, Fut>(
        &self,
        cleanup_client: &mut F,
    ) -> Result<bool, AppServerError>
    where
        F: FnMut(AppServerClient) -> Fut,
        Fut: Future<Output = Result<(), AppServerError>>,
    {
        if let Some(cleanup) = self.state.replacement_cleanup() {
            cleanup_client(cleanup.client.clone()).await?;
            self.state.finish_replacement_cleanup(&cleanup)?;
        }
        self.fence_dead_generation_before_restart().await
    }

    #[cfg(test)]
    pub(in crate::manager) async fn restart_if_quiescent_observed_with_cleanup<F, Fut>(
        &self,
        observe: impl FnOnce(&AppServerClient),
        cleanup: F,
    ) -> Result<bool, AppServerError>
    where
        F: FnMut(AppServerClient) -> Fut,
        Fut: Future<Output = Result<(), AppServerError>>,
    {
        let outcome = self
            .restart_if_quiescent_using(None, None, None, observe, cleanup, |_, _| {})
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    #[cfg(test)]
    pub(in crate::manager) async fn restart_if_quiescent_with_before_install(
        &self,
        before_install: impl FnOnce(&AppServerClient, &ResidentForwarders),
    ) -> Result<bool, AppServerError> {
        let outcome = self
            .restart_if_quiescent_using(
                None,
                None,
                None,
                |_| {},
                |client| async move { client.close().await },
                before_install,
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    pub async fn force_restart_if_quiescent(&self) -> Result<bool, AppServerError> {
        let observed_generation = self.state.generation();
        let outcome = self
            .restart_if_quiescent_using(
                Some(observed_generation),
                Some(observed_generation),
                None,
                |_| {},
                |client| async move { client.close().await },
                |_, _| {},
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    pub async fn force_restart_with_config_if_quiescent(
        &self,
        config: AppServerConfig,
    ) -> Result<bool, AppServerError> {
        let outcome = self
            .restart_if_quiescent_using(
                None,
                None,
                Some(PendingConfigSource::Direct(config)),
                |_| {},
                |client| async move { client.close().await },
                |_, _| {},
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    pub async fn force_restart_with_factory_if_quiescent(
        &self,
        factory: std::sync::Arc<
            dyn Fn(u64) -> Result<AppServerConfig, AppServerError> + Send + Sync,
        >,
    ) -> Result<bool, AppServerError> {
        let outcome = self
            .restart_if_quiescent_using(
                None,
                None,
                Some(PendingConfigSource::Factory(factory)),
                |_| {},
                |client| async move { client.close().await },
                |_, _| {},
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    #[cfg(test)]
    pub(in crate::manager) async fn force_restart_with_config_cleanup<F, Fut>(
        &self,
        config: AppServerConfig,
        cleanup: F,
    ) -> Result<bool, AppServerError>
    where
        F: FnMut(AppServerClient) -> Fut,
        Fut: Future<Output = Result<(), AppServerError>>,
    {
        let outcome = self
            .restart_if_quiescent_using(
                None,
                None,
                Some(PendingConfigSource::Direct(config)),
                |_| {},
                cleanup,
                |_, _| {},
            )
            .await?;
        Ok(outcome == RestartOutcome::Restarted)
    }

    pub(super) async fn restart_generation_if_quiescent(
        &self,
        expected_generation: u64,
    ) -> Result<bool, AppServerError> {
        let outcome = self
            .restart_if_quiescent_using(
                Some(expected_generation),
                None,
                None,
                |_| {},
                |client| async move { client.close().await },
                |_, _| {},
            )
            .await?;
        // R4-M3: only mark `expected_generation` permanently settled for the supervisor when
        // the generation actually advanced or the resident became terminal. A cancelled config
        // restart leaves `expected_generation` alive and MUST remain recoverable on later faults.
        Ok(match outcome {
            RestartOutcome::Restarted => true,
            RestartOutcome::Deferred => false,
            RestartOutcome::Settled => {
                self.state.generation() > expected_generation || self.state.is_terminal()
            }
        })
    }
}
