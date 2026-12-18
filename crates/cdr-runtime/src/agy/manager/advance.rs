//! Periodic 50ms lifecycle state-machine advancement (login, activation, drain, cleanup, quiescence).
use super::{Activation, Manager, Worker};
use crate::agy::lifecycle::Phase;
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};

impl Manager {
    #[allow(
        clippy::too_many_lines,
        reason = "one cohesive lifecycle or contract scenario preserves ordering visibly"
    )]
    pub(super) async fn advance(&mut self) {
        if self.sync_revision() {
            self.publish();
        }
        if self.view.phase == Phase::Checking
            && self.provisioning.load(std::sync::atomic::Ordering::Acquire)
        {
            self.view
                .transition(Phase::Provisioning, "AGY 방 연결을 확인 중입니다.");
            self.publish();
        }
        if self.login.active() {
            let stopping = self.cancel.load(std::sync::atomic::Ordering::Acquire);
            match self.login.poll(stopping) {
                Ok(true) if !stopping => {
                    self.view.transition(Phase::VerificationRequired,"로그인 창이 종료되었습니다. 안전한 인증 조회가 확인되기 전에는 활성화하지 않습니다.");
                    self.publish();
                }
                Err(error) => {
                    self.cleanup_timed_out_from = None;
                    self.view
                        .transition(Phase::FaultedBlocked, error.to_string());
                    self.publish();
                }
                _ => {}
            }
        }
        if self
            .activation
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            let task = self.activation.take().expect("finished activation");
            match task.await {
                Ok((generation, Ok(Activation::Blocked(phase, detail))))
                    if generation == self.view.generation =>
                {
                    self.view.transition(phase, detail);
                }
                Ok((generation, Ok(Activation::Prepared(prepared, cutoff)))) => {
                    let current = generation == self.view.generation && self.view.enabled;
                    let service = Arc::clone(&prepared.service);
                    let (stop, shutdown) = watch::channel(!current);
                    if current {
                        if let Err(error) = service
                            .open_admission(generation, self.resources.runtime_uuid.clone(), cutoff)
                            .await
                        {
                            self.view
                                .transition(Phase::FaultedCleaning, error.to_string());
                            let _ = stop.send(true);
                        } else {
                            self.view.transition(Phase::Ready, "AGY 준비 완료");
                        }
                    }
                    if let Ok(mut slot) = self.handle.service.write() {
                        *slot = Some(service);
                    }
                    self.worker = Some(Worker {
                        stop,
                        task: tokio::spawn(prepared.run(shutdown)),
                    });
                }
                Ok((generation, Err(error))) if generation == self.view.generation => self
                    .view
                    .transition(Phase::FaultedCleaning, error.to_string()),
                Err(_) => self.view.transition(
                    Phase::FaultedCleaning,
                    "AGY 초기화 작업이 비정상 종료되었습니다.",
                ),
                _ => {}
            }
            self.publish();
        }
        if matches!(self.view.phase, Phase::Draining | Phase::FaultedCleaning)
            && let Some(service) = self.handle.service()
        {
            service.close_admission().await;
            // The persistent ACP server only exits via the worker's cleanup_all.
            if service.work_drained()
                && let Some(worker) = &self.worker
            {
                let _ = worker.stop.send(true);
            }
        }
        if self.worker.as_ref().is_some_and(|w| w.task.is_finished()) {
            let worker = self.worker.take().expect("finished worker");
            match worker.task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self
                    .view
                    .transition(Phase::FaultedCleaning, error.to_string()),
                Err(_) => self.view.transition(
                    Phase::FaultedCleaning,
                    "AGY 실행 관리자가 비정상 종료되었습니다.",
                ),
            }
            if let Some(service) = self.handle.service() {
                service.close_admission().await;
                self.cleaning = Some(tokio::spawn(async move {
                    service.processes.cleanup_all().await
                }));
            }
            self.publish();
        }
        if self.cleaning.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self.cleaning.take().expect("finished cleanup").await;
            let unconfirmed_catalog = self
                .handle
                .service()
                .is_some_and(|s| s.models.has_unconfirmed_cleanup());
            if !matches!(result, Ok(Ok(()))) || unconfirmed_catalog {
                self.cleanup_timed_out_from = None;
                self.view.transition(
                    Phase::FaultedBlocked,
                    "AGY 소유 프로세스 종료 미확인. 다시 켜기를 보류합니다.",
                );
            }
            self.publish();
        }
        if self.worker.is_none()
            && self.cleaning.is_none()
            && matches!(self.view.phase, Phase::Draining | Phase::FaultedCleaning)
            && self
                .handle
                .service()
                .is_some_and(|s| s.models.has_unconfirmed_cleanup())
        {
            self.cleanup_timed_out_from = None;
            self.view.transition(
                Phase::FaultedBlocked,
                "AGY 소유 프로세스 종료 미확인. 다시 켜기를 보류합니다.",
            );
            self.publish();
        }
        if self.worker.is_none()
            && self.cleaning.is_none()
            && let Ok(mut slot) = self.handle.service.write()
            && slot.as_ref().is_some_and(|s| s.quiescent())
        {
            *slot = None;
        }
        if self
            .cleanup_started
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
            && !self.quiescent()
            && matches!(self.view.phase, Phase::Draining | Phase::FaultedCleaning)
        {
            self.cleanup_timed_out_from = Some(self.view.phase);
            self.view.transition(Phase::FaultedBlocked,"AGY 정리가 5초 안에 확인되지 않았습니다. 소유 작업 정리 완료 전 다시 켜기를 보류합니다.");
            self.publish();
        }
        if self.quiescent() {
            match self.view.phase {
                Phase::Draining => {
                    self.cleanup_started = None;
                    self.cleanup_timed_out_from = None;
                    self.view.transition(Phase::Off, self.view.detail.clone());
                    self.publish();
                }
                Phase::FaultedCleaning => {
                    self.cleanup_started = None;
                    self.cleanup_timed_out_from = None;
                    self.view
                        .transition(Phase::Faulted, self.view.detail.clone());
                    self.publish();
                }
                Phase::FaultedBlocked => {
                    if let Some(origin) = self.cleanup_timed_out_from.take() {
                        self.cleanup_started = None;
                        let (phase, detail) = if origin == Phase::Draining {
                            (Phase::Off, "AGY 정리가 완료되었습니다.")
                        } else {
                            (Phase::Faulted, "AGY 장애 정리가 완료되었습니다.")
                        };
                        self.view.transition(phase, detail);
                        self.publish();
                    }
                }
                _ => {}
            }
        }
    }
}
