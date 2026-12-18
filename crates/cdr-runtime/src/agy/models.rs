//! Dynamic AGY model catalog populated from `agy models` and ACP session responses.
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

mod cli;
mod snapshot;

pub(crate) use snapshot::{ModelSnapshot, valid_model_id};

pub(crate) const CACHE_TTL: Duration = Duration::from_mins(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Default)]
struct CatalogState {
    snapshot: ModelSnapshot,
    fetched_at: Option<Instant>,
    last_error: Option<String>,
    refresh_epoch: u64,
    last_refresh_result: Option<(PathBuf, std::result::Result<ModelSnapshot, String>)>,
}

pub(crate) struct ModelCatalog {
    state: RwLock<CatalogState>,
    refresh_lock: tokio::sync::Mutex<()>,
    launch_permits: Arc<tokio::sync::Semaphore>,
    bg_inflight: AtomicBool,
    active_cli_ops: Arc<AtomicUsize>,
    unconfirmed_cleanup: Arc<AtomicBool>,
    #[cfg(test)]
    refresh_scheduled: AtomicUsize,
    #[cfg(test)]
    refresh_attempts: AtomicUsize,
    cancel: watch::Sender<bool>,
}

impl Default for ModelCatalog {
    fn default() -> Self {
        Self::new()
    }
}

struct ClearBgInflight(Arc<ModelCatalog>);
impl Drop for ClearBgInflight {
    fn drop(&mut self) {
        self.0.bg_inflight.store(false, Ordering::Release);
    }
}

impl ModelCatalog {
    #[must_use]
    pub(crate) fn new() -> Self {
        let (cancel, _) = watch::channel(false);
        Self {
            state: RwLock::new(CatalogState::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
            launch_permits: Arc::new(tokio::sync::Semaphore::new(2)),
            bg_inflight: AtomicBool::new(false),
            active_cli_ops: Arc::new(AtomicUsize::new(0)),
            unconfirmed_cleanup: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            refresh_scheduled: AtomicUsize::new(0),
            #[cfg(test)]
            refresh_attempts: AtomicUsize::new(0),
            cancel,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn refresh_scheduled(&self) -> usize {
        self.refresh_scheduled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn refresh_attempts(&self) -> usize {
        self.refresh_attempts.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn has_unconfirmed_cleanup(&self) -> bool {
        self.unconfirmed_cleanup.load(Ordering::Acquire)
    }

    pub(crate) fn cancel_background(&self) {
        let _ = self.cancel.send_replace(true);
    }

    /// Active background work only (excludes latched `unconfirmed_cleanup` so normal Off
    /// can finish draining active turns and surface `FaultedBlocked`, R4-M4).
    #[must_use]
    pub(crate) fn background_work_idle(&self) -> bool {
        !self.bg_inflight.load(Ordering::Acquire)
            && self.active_cli_ops.load(Ordering::Acquire) == 0
    }

    #[must_use]
    pub(crate) fn background_idle(&self) -> bool {
        self.background_work_idle() && !self.unconfirmed_cleanup.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> ModelSnapshot {
        self.state
            .read()
            .map(|s| s.snapshot.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub(crate) fn is_stale(&self) -> bool {
        self.state
            .read()
            .is_ok_and(|s| s.fetched_at.is_none_or(|t| t.elapsed() >= CACHE_TTL))
    }

    #[cfg(all(test, windows))]
    #[must_use]
    pub(crate) fn last_error(&self) -> Option<String> {
        self.state.read().ok().and_then(|s| s.last_error.clone())
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, snapshot: ModelSnapshot) {
        if let Ok(mut state) = self.state.write() {
            state.snapshot = snapshot;
            state.fetched_at = Some(Instant::now());
            state.last_error = None;
        }
    }

    pub(crate) fn merge_acp(&self, result: &Value, is_new_session: bool) {
        let Some(mut parsed) = ModelSnapshot::parse_acp_session(result, is_new_session) else {
            return;
        };
        if let Ok(mut state) = self.state.write() {
            if parsed.default_model.is_none() {
                parsed
                    .default_model
                    .clone_from(&state.snapshot.default_model);
            }
            if parsed.default_thought_level.is_none() {
                parsed
                    .default_thought_level
                    .clone_from(&state.snapshot.default_thought_level);
            }
            state.snapshot = parsed;
            state.fetched_at = Some(Instant::now());
            state.last_error = None;
        }
    }

    async fn refresh_from_cli_inner(
        &self,
        executable: &Path,
        force: bool,
    ) -> std::result::Result<ModelSnapshot, String> {
        let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
        let observed_epoch = self.state.read().map_or(0, |s| s.refresh_epoch);
        let mut cancel = self.cancel.subscribe();
        if *cancel.borrow() {
            return Err("AGY가 종료 중입니다.".into());
        }
        let _guard = tokio::select! {
            biased;
            _ = cancel.changed() => return Err("AGY가 종료 중입니다.".into()),
            acquired = tokio::time::timeout_at(deadline, self.refresh_lock.lock()) => {
                acquired.map_err(|_| "AGY CLI 조회 시간이 초과되었습니다.".to_owned())?
            }
        };
        if let Ok(state) = self.state.read() {
            if state.refresh_epoch != observed_epoch
                && let Some((last_exe, last_res)) = &state.last_refresh_result
                && last_exe == executable
            {
                return last_res.clone();
            }
            if !force
                && state.fetched_at.is_some_and(|t| t.elapsed() < CACHE_TTL)
                && !state.snapshot.is_empty()
            {
                return Ok(state.snapshot.clone());
            }
        }
        let args = ["models".into()];
        #[cfg(test)]
        self.refresh_attempts.fetch_add(1, Ordering::AcqRel);
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => return Err("AGY가 종료 중입니다.".into()),
            out = cli::fetch_cli_output(executable, &args, deadline, &self.launch_permits, &self.active_cli_ops, &self.unconfirmed_cleanup) => {
                out.and_then(|stdout| {
                    let parsed = ModelSnapshot::parse_cli_tsv(&stdout);
                    if parsed.is_empty() {
                        Err("AGY CLI에서 사용 가능한 모델 목록을 찾지 못했습니다.".into())
                    } else {
                        Ok(parsed)
                    }
                })
            }
        };
        match result {
            Ok(mut parsed) => {
                if let Ok(mut state) = self.state.write() {
                    parsed
                        .default_model
                        .clone_from(&state.snapshot.default_model);
                    parsed
                        .default_thought_level
                        .clone_from(&state.snapshot.default_thought_level);
                    state.snapshot = parsed.clone();
                    state.fetched_at = Some(Instant::now());
                    state.last_error = None;
                    state.refresh_epoch = state.refresh_epoch.saturating_add(1);
                    state.last_refresh_result =
                        Some((executable.to_path_buf(), Ok(parsed.clone())));
                }
                Ok(parsed)
            }
            Err(error) => {
                if let Ok(mut state) = self.state.write() {
                    state.last_error = Some(error.clone());
                    state.refresh_epoch = state.refresh_epoch.saturating_add(1);
                    state.last_refresh_result =
                        Some((executable.to_path_buf(), Err(error.clone())));
                }
                Err(error)
            }
        }
    }

    pub(crate) async fn refresh_from_cli(
        &self,
        executable: &Path,
    ) -> std::result::Result<ModelSnapshot, String> {
        self.refresh_from_cli_inner(executable, true).await
    }

    pub(crate) async fn ensure_fresh(
        &self,
        executable: &Path,
        force: bool,
    ) -> (ModelSnapshot, Option<String>) {
        if !force && !self.is_stale() && !self.snapshot().is_empty() {
            return (self.snapshot(), None);
        }
        match self.refresh_from_cli_inner(executable, force).await {
            Ok(snap) => (snap, None),
            Err(err) => (self.snapshot(), Some(err)),
        }
    }

    pub(crate) fn spawn_background_refresh(self: &Arc<Self>, executable: PathBuf) {
        let mut cancel = self.cancel.subscribe();
        if *cancel.borrow() || (!self.is_stale() && !self.snapshot().is_empty()) {
            return;
        }
        if self
            .bg_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let clear = ClearBgInflight(Arc::clone(self));
        if *cancel.borrow() {
            drop(clear);
            return;
        }
        #[cfg(test)]
        self.refresh_scheduled.fetch_add(1, Ordering::AcqRel);
        let catalog = Arc::clone(self);
        tokio::spawn(async move {
            let _clear = clear;
            if *cancel.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = cancel.changed() => {}
                _ = catalog.refresh_from_cli_inner(&executable, false) => {}
            }
        });
    }

    /// Resolves the live AGY CLI default `(model, effort)` without hardcoding model IDs.
    pub(crate) async fn resolve_cli_default(
        &self,
        executable: &Path,
        need_model: bool,
        need_effort: bool,
    ) -> (Option<String>, Option<String>) {
        let current = self.snapshot();
        if (!need_model || current.default_model.is_some())
            && (!need_effort || current.default_thought_level.is_some())
        {
            return (current.default_model, current.default_thought_level);
        }
        let mut cancel = self.cancel.subscribe();
        if *cancel.borrow() {
            return (current.default_model, current.default_thought_level);
        }
        let args = [
            "-p".into(),
            "/model".into(),
            "--output-format".into(),
            "json".into(),
        ];
        let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
        let fetched = tokio::select! {
            biased;
            _ = cancel.changed() => return (current.default_model, current.default_thought_level),
            out = cli::fetch_cli_output(executable, &args, deadline, &self.launch_permits, &self.active_cli_ops, &self.unconfirmed_cleanup) => out,
        };
        let Ok(stdout) = fetched else {
            return (current.default_model, current.default_thought_level);
        };
        let Some((model, effort)) = ModelSnapshot::parse_cli_default_model(&stdout) else {
            return (current.default_model, current.default_thought_level);
        };
        if let Ok(mut state) = self.state.write() {
            if model.is_some() {
                state.snapshot.default_model.clone_from(&model);
            }
            if effort.is_some() {
                state.snapshot.default_thought_level.clone_from(&effort);
            }
        }
        (
            model.or(current.default_model),
            effort.or(current.default_thought_level),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_refuses_recursive_current_exe_invocation() {
        let catalog = ModelCatalog::new();
        let exe = std::env::current_exe().unwrap();
        let err = catalog.refresh_from_cli(&exe).await.unwrap_err();
        assert!(err.contains("test binary"), "{err}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn catalog_refresh_from_cli_updates_cache_and_preserves_cache_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake-agy.ps1");
        let mode_file = temp.path().join("mode.txt");
        std::fs::write(&mode_file, "ok").unwrap();
        std::fs::write(
            &script,
            r#"
$mode = Get-Content (Join-Path $PSScriptRoot 'mode.txt') -Raw
if ($mode.Trim() -eq 'fail') {
  [Console]::Error.WriteLine('network down')
  exit 1
}
if ($args[0] -eq 'models') {
  [Console]::Error.WriteLine('Fetching available models...')
  [Console]::Out.WriteLine("future-9-nova-high`tFuture 9 Nova (High)")
  [Console]::Out.WriteLine("future-9-nova-xhigh`tFuture 9 Nova (XHigh)")
  exit 0
}
if ($args[0] -eq '-p' -and $args[1] -eq '/model') {
  [Console]::Out.WriteLine('{"status":"SUCCESS","command":{"name":"model","data":{"id":"future-9-nova-high","effort":"high"}}}')
  exit 0
}
exit 2
"#,
        )
        .unwrap();

        let catalog = ModelCatalog::new();
        let snap = catalog.refresh_from_cli(&script).await.unwrap();
        assert_eq!(snap.models.len(), 2);
        assert_eq!(snap.models[0].id, "future-9-nova-high");
        assert!(!catalog.is_stale());

        let defaults = catalog.resolve_cli_default(&script, true, true).await;
        assert_eq!(
            defaults,
            (Some("future-9-nova-high".into()), Some("high".into()))
        );

        std::fs::write(&mode_file, "fail").unwrap();
        let err = catalog.refresh_from_cli(&script).await.unwrap_err();
        assert!(!err.is_empty());
        // Previous cached snapshot stays intact on transient CLI failure.
        assert_eq!(catalog.snapshot().models.len(), 2);
        assert!(catalog.last_error().is_some());

        // Background refresh populates a fresh catalog and respects cancellation.
        std::fs::write(&mode_file, "ok").unwrap();
        let bg = Arc::new(ModelCatalog::new());
        bg.spawn_background_refresh(script.clone());
        tokio::time::timeout(Duration::from_secs(10), async {
            while bg.snapshot().is_empty() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("background refresh should populate catalog");
        assert_eq!(bg.snapshot().models.len(), 2);

        let cancelled = Arc::new(ModelCatalog::new());
        cancelled.cancel_background();
        cancelled.spawn_background_refresh(script.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(cancelled.snapshot().is_empty());
        assert!(cancelled.background_idle());

        // Concurrent forced refreshes coalesce into a single CLI invocation (M12).
        let counter_script = temp.path().join("counted-agy.ps1");
        let counter_file = temp.path().join("invocations.log");
        std::fs::write(
            &counter_script,
            r#"
Add-Content -Path (Join-Path $PSScriptRoot 'invocations.log') -Value '1'
Start-Sleep -Milliseconds 300
[Console]::Out.WriteLine("future-9-nova-high`tFuture 9 Nova (High)")
exit 0
"#,
        )
        .unwrap();
        let coalesced = Arc::new(ModelCatalog::new());
        let (r1, r2, r3) = tokio::join!(
            coalesced.refresh_from_cli(&counter_script),
            coalesced.refresh_from_cli(&counter_script),
            coalesced.refresh_from_cli(&counter_script),
        );
        assert_eq!(r1.unwrap().models.len(), 1);
        assert_eq!(r2.unwrap().models.len(), 1);
        assert_eq!(r3.unwrap().models.len(), 1);
        let calls = std::fs::read_to_string(&counter_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            calls, 1,
            "concurrent refreshes must coalesce into one CLI execution"
        );
        assert!(coalesced.background_idle());
    }

    #[tokio::test]
    async fn unconfirmed_cleanup_and_open_stderr_pipe_still_drain_active_work_while_blocking_quiescence()
     {
        let catalog = ModelCatalog::new();
        assert!(catalog.background_work_idle());
        assert!(catalog.background_idle());
        // Simulate an orphan child holding the stderr pipe open indefinitely (M14 / R4-M4).
        #[cfg(not(windows))]
        let (_orphan_writer, reader) = tokio::io::duplex(64);
        #[cfg(not(windows))]
        let stop_guard = cli::spawn_cancellable_stderr_drain(reader, &catalog.active_cli_ops);
        #[cfg(windows)]
        let (reader, orphan_writer) = std::io::pipe().unwrap();
        #[cfg(windows)]
        let (stop_guard, drain) = cli::spawn_cancellable_stderr_drain(
            std::os::windows::io::OwnedHandle::from(reader).into(),
            &catalog.active_cli_ops,
        );
        #[cfg(windows)]
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert!(
            !catalog.background_work_idle(),
            "active stderr drainer must be tracked while CLI call is running"
        );
        // Simulate timeout / drop + reaper setting `unconfirmed_cleanup = true` while `_orphan_writer`
        // stays open!
        drop(stop_guard);
        #[cfg(windows)]
        {
            tokio::time::timeout(Duration::from_millis(300), drain)
                .await
                .expect("OS pipe drain failed to exit")
                .unwrap()
                .unwrap();
            assert!(catalog.background_work_idle());
            drop(orphan_writer);
        }
        catalog.unconfirmed_cleanup.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !catalog.background_work_idle() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled stderr drainer must release ActiveCliGuard even while orphan pipe stays open");
        assert!(catalog.has_unconfirmed_cleanup());
        assert!(
            catalog.background_work_idle(),
            "active background work must report drained so normal Off reaches FaultedBlocked"
        );
        assert!(
            !catalog.background_idle(),
            "quiescence must stay blocked when cleanup is unconfirmed"
        );
    }
}
