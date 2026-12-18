//! Startup storage/ownership settling, configuration acquisition, and bounded shutdown cleanup.
use super::{Activation, Manager, shutdown_requested, wait_for_shutdown};
use crate::agy::{
    AgyError, Result, blocking, configuration::Configuration, ownership::is_transient_sqlite_busy,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

enum StartupOwnership {
    Shutdown,
    Available,
    Deferred(AgyError),
}

impl Manager {
    async fn wait_for_startup_storage(
        &self,
        worker: &blocking::BlockingWorker,
        deadline: tokio::time::Instant,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<bool> {
        if !worker.uncertain() && worker.idle() {
            return Ok(true);
        }
        while !worker.idle() {
            if shutdown_requested(shutdown) {
                return Ok(false);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let delay = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10));
            tokio::select! {
                biased;
                () = wait_for_shutdown(shutdown) => return Ok(false),
                () = tokio::time::sleep(delay) => {}
            }
        }
        if shutdown_requested(shutdown) {
            return Ok(false);
        }
        if !self.quiescent() {
            return Err(AgyError::Invalid(
                "AGY storage is still settling; recovery is blocked".into(),
            ));
        }
        worker.allow_recovery_after_quiescence()?;
        Ok(true)
    }

    async fn refresh_startup_ownership(
        &mut self,
        worker: &blocking::BlockingWorker,
        deadline: tokio::time::Instant,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<StartupOwnership> {
        if self.handle.ownership.available() {
            return Ok(StartupOwnership::Available);
        }
        loop {
            if shutdown_requested(shutdown) {
                return Ok(StartupOwnership::Shutdown);
            }
            let refresh_result = tokio::select! {
                biased;
                () = wait_for_shutdown(shutdown) => return Ok(StartupOwnership::Shutdown),
                result = self.handle.ownership.refresh_until(&self.resources.mirror_db, deadline) => result,
            };
            match refresh_result {
                Ok(()) => {
                    if self.view.detail.starts_with("AGY 소유권 확인 보류:") {
                        self.view.detail.clear();
                    }
                    return Ok(StartupOwnership::Available);
                }
                Err(error) if is_transient_sqlite_busy(&error) && !worker.uncertain() => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining <= Duration::from_millis(25) {
                        self.view.detail = format!("AGY 소유권 확인 보류: {error}");
                        return Ok(StartupOwnership::Deferred(error));
                    }
                    tokio::select! {
                        biased;
                        () = wait_for_shutdown(shutdown) => return Ok(StartupOwnership::Shutdown),
                        () = tokio::time::sleep(Duration::from_millis(25)) => {}
                    }
                }
                Err(error) => {
                    if worker.uncertain() {
                        return Err(error);
                    }
                    self.view.detail = format!("AGY 소유권 확인 보류: {error}");
                    return Ok(StartupOwnership::Deferred(error));
                }
            }
        }
    }

    pub(super) async fn initialize(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<bool> {
        let worker = self.handle.ownership.worker()?;
        let settle_deadline = tokio::time::Instant::now() + blocking::DB_BUDGET;
        if !self
            .wait_for_startup_storage(&worker, settle_deadline, shutdown)
            .await?
        {
            return Ok(false);
        }
        let ownership_deadline = tokio::time::Instant::now() + blocking::DB_BUDGET;
        let mut ownership_error = match self
            .refresh_startup_ownership(&worker, ownership_deadline, shutdown)
            .await?
        {
            StartupOwnership::Shutdown => return Ok(false),
            StartupOwnership::Available => None,
            StartupOwnership::Deferred(error) => Some(error),
        };
        if shutdown_requested(shutdown) {
            return Ok(false);
        }
        let path = self.resources.settings_path.clone();
        let config_deadline = tokio::time::Instant::now() + blocking::DB_BUDGET;
        let writer = tokio::select! {
            biased;
            () = wait_for_shutdown(shutdown) => return Ok(false),
            result = worker.call_until(config_deadline, move || Configuration::acquire(&path)) => result?,
        };
        self.writer = Some(Arc::clone(&writer));
        let settings = writer.snapshot()?;
        if let Some(settings) = settings {
            let enabled = settings.enabled;
            self.cache(settings);
            if enabled {
                if let Some(error) = ownership_error.take() {
                    return Err(error);
                }
                if shutdown_requested(shutdown) {
                    return Ok(false);
                }
                self.begin_activation()?;
            }
        }
        Ok(true)
    }

    pub(super) async fn shutdown_cleanup(&mut self) -> Result<()> {
        let mut confirmed = true;
        self.view.enabled = false;
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.view.generation = self.view.generation.saturating_add(1);
        if let Some(service) = self.handle.service() {
            service.close_admission().await;
            confirmed &= service.stop_all().is_ok();
        }
        if let Some(worker) = &self.worker {
            let _ = worker.stop.send(true);
        }
        if let Some(task) = self.activation.take() {
            match task.await {
                Ok((_, Ok(Activation::Prepared(prepared, _)))) => {
                    let (_stop, shutdown) = watch::channel(true);
                    confirmed &= prepared.run(shutdown).await.is_ok();
                }
                Ok((_, Ok(Activation::Blocked(_, _)) | Err(AgyError::Stopped))) => {}
                _ => confirmed = false,
            }
        }
        if let Some(worker) = self.worker.take() {
            confirmed &= matches!(worker.task.await, Ok(Ok(())));
        }
        if let Some(cleaning) = self.cleaning.take() {
            confirmed &= matches!(cleaning.await, Ok(Ok(())));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !matches!(self.login.poll(true), Ok(true)) {
            if tokio::time::Instant::now() >= deadline {
                confirmed = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if let Some(service) = self.handle.service() {
            confirmed &= service.processes.cleanup_all().await.is_ok();
            let model_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !service.models.background_idle() && tokio::time::Instant::now() < model_deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            confirmed &= service.models.background_idle();
        }
        let worker = self.handle.ownership.worker()?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !worker.idle() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !confirmed || !worker.idle() {
            return Err(AgyError::CleanupUnconfirmed);
        }
        Ok(())
    }
}
