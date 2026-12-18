//! Control command application (`On`, `Recheck`, `Configure`, `Off`, `Login`).
use super::{Command, Manager};
use crate::agy::{
    AgyError, Result, config::AgyConfig, configuration::Configuration, lifecycle::Phase,
};
use std::sync::Arc;

impl Manager {
    #[allow(
        clippy::too_many_lines,
        reason = "one cohesive lifecycle or contract scenario preserves ordering visibly"
    )]
    pub(super) async fn apply(&mut self, command: Command) -> Result<()> {
        // A `!project add` may have saved since the last 50ms tick.
        self.sync_revision();
        if let Command::Off {
            expected_revision, ..
        }
        | Command::Login { expected_revision } = &command
            && *expected_revision != self.view.config_revision
        {
            return Err(AgyError::Invalid(
                "AGY 설정이 변경되었습니다. 현재 상태를 읽은 뒤 다시 요청해 주세요.".into(),
            ));
        }
        if !matches!(command, Command::Off { .. }) && self.quiescent() {
            self.handle
                .ownership
                .worker()?
                .allow_recovery_after_quiescence()?;
            if self.writer.is_none() {
                let path = self.resources.settings_path.clone();
                self.writer = Some(
                    self.handle
                        .ownership
                        .worker()?
                        .call(move || Configuration::acquire(&path))
                        .await?,
                );
            }
        }
        if matches!(command, Command::Recheck { .. })
            && self.view.can_configure(self.quiescent())
            && let Some(writer) = self.writer.clone()
            && let Some(settings) = self
                .handle
                .ownership
                .worker()?
                .call(move || writer.reload())
                .await?
        {
            self.cache(settings);
        }
        match command {
            Command::On { expected_revision } | Command::Recheck { expected_revision } => {
                if matches!(self.view.phase, Phase::Checking | Phase::Provisioning) {
                    return Ok(());
                }
                if !self.view.can_configure(self.quiescent()) {
                    return Err(AgyError::Invalid("AGY 정리 완료 후 다시 켜 주세요.".into()));
                }
                self.handle
                    .ownership
                    .refresh(&self.resources.mirror_db)
                    .await?;
                self.cleanup_started = None;
                self.cleanup_timed_out_from = None;
                let writer = self.writer.as_ref().ok_or_else(|| {
                    AgyError::Invalid("AGY 설정 작성 권한을 확인할 수 없습니다.".into())
                })?;
                let default_config = if self.handle.settings()?.is_none() {
                    let root = self.resources.root.clone();
                    Some(
                        self.handle
                            .ownership
                            .worker()?
                            .call(move || AgyConfig::discover_default(&root))
                            .await?,
                    )
                } else {
                    None
                };
                let saved = writer
                    .save_async(
                        &self.handle.ownership.worker()?,
                        expected_revision,
                        default_config,
                        Some(true),
                    )
                    .await?;
                self.cache(saved);
                self.begin_activation()
            }
            Command::Configure {
                expected_revision,
                config,
            } => {
                if !self.view.can_configure(self.quiescent()) {
                    return Err(AgyError::Invalid(
                        "AGY를 끄고 정리가 끝난 뒤 설정을 바꿔 주세요.".into(),
                    ));
                }
                let writer = self.writer.as_ref().ok_or_else(|| {
                    AgyError::Invalid("AGY 설정 작성 권한을 확인할 수 없습니다.".into())
                })?;
                let saved = writer
                    .save_async(
                        &self.handle.ownership.worker()?,
                        expected_revision,
                        Some(config),
                        Some(false),
                    )
                    .await?;
                self.cache(saved);
                self.view.transition(
                    Phase::Off,
                    "설정 저장 완료. 켜기를 선택하면 인증을 확인합니다.",
                );
                Ok(())
            }
            Command::Off {
                expected_revision,
                immediate,
            } => {
                self.cancel
                    .store(true, std::sync::atomic::Ordering::Release);
                self.cleanup_timed_out_from = None;
                if immediate {
                    self.cleanup_started = Some(tokio::time::Instant::now());
                }
                if let Some(service) = self.handle.service() {
                    service.close_admission().await;
                    if immediate {
                        service.stop_all()?;
                    }
                }
                self.view.generation = self.view.generation.saturating_add(1);
                self.view.enabled = false;
                self.view
                    .transition(Phase::Draining, "새 접수를 닫고 기존 작업을 정리 중입니다.");
                if immediate && let Some(worker) = &self.worker {
                    let _ = worker.stop.send(true);
                }
                if immediate
                    && self.worker.is_none()
                    && self.cleaning.is_none()
                    && let Some(service) = self.handle.service()
                {
                    self.cleaning = Some(tokio::spawn(async move {
                        service.processes.cleanup_all().await
                    }));
                }
                let result = if let Some(writer) = &self.writer {
                    writer
                        .save_async(
                            &self.handle.ownership.worker()?,
                            expected_revision,
                            None,
                            Some(false),
                        )
                        .await
                        .map(|s| self.cache(s))
                } else {
                    Err(AgyError::Invalid(
                        "끄기 의도를 저장하지 못했습니다. 재시작 시 다시 활성화될 수 있습니다."
                            .into(),
                    ))
                };
                if let Err(error) = &result {
                    self.view.detail = format!(
                        "접수는 닫혔지만 끄기 저장 실패: {error}. 재시작 시 다시 켜질 수 있습니다."
                    );
                }
                result
            }
            Command::Login { .. } => self.login().await,
        }
    }

    async fn login(&mut self) -> Result<()> {
        if !self.view.can_configure(self.quiescent()) {
            return Err(AgyError::Invalid(
                "AGY를 끄고 모든 작업 정리가 끝난 뒤 로그인해 주세요.".into(),
            ));
        }
        let settings = if let Some(s) = self.handle.settings()? {
            s.config
        } else {
            let root = self.resources.root.clone();
            self.handle
                .ownership
                .worker()?
                .call(move || AgyConfig::discover_default(&root))
                .await?
        };
        self.cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.login
            .launch(settings, &self.handle.ownership.worker()?)
            .await?;
        self.view.transition(
            Phase::Checking,
            "공식 AGY 로그인 창에서 로그인한 후 창을 닫아 주세요.",
        );
        Ok(())
    }
}
