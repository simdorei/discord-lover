//! Bounded one-shot AGY CLI subprocess execution with tree reaping and cancellable stderr drain.
use crate::agy::process;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncReadExt;

const MAX_CLI_OUTPUT_BYTES: u64 = 256 * 1024;

struct ActiveCliGuard(Arc<AtomicUsize>);
impl ActiveCliGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}
impl Drop for ActiveCliGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct AbortOnDrop {
    flag: Arc<AtomicBool>,
    armed: bool,
}
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

fn reap_child_tree_confirmed(
    mut child: process::Child,
    active_cli_ops: &Arc<AtomicUsize>,
    unconfirmed_cleanup: &Arc<AtomicBool>,
) {
    let _ = child.kill();
    if matches!(
        child.terminate_tree_bounded(Duration::from_millis(500)),
        Ok(true)
    ) {
        return;
    }
    // M14: child tree did not confirm termination within 500ms — retain ActiveCliGuard
    // in a dedicated blocking reaper until confirmed, or flag CleanupUnconfirmed on failure.
    let reaper_guard = ActiveCliGuard::enter(active_cli_ops);
    let unconfirmed = Arc::clone(unconfirmed_cleanup);
    let reap = move || {
        let _reaper_guard = reaper_guard;
        if !matches!(
            child.terminate_tree_bounded(Duration::from_secs(2)),
            Ok(true)
        ) {
            unconfirmed.store(true, Ordering::Release);
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(reap);
    } else {
        let _ = std::thread::Builder::new()
            .name("agy-cli-reaper".into())
            .spawn(reap);
    }
}

struct KillOnDrop {
    child: Option<process::Child>,
    active_cli_ops: Arc<AtomicUsize>,
    unconfirmed_cleanup: Arc<AtomicBool>,
}
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            reap_child_tree_confirmed(child, &self.active_cli_ops, &self.unconfirmed_cleanup);
        }
    }
}

#[cfg(windows)]
pub(super) struct StderrStopOnDrop(Arc<AtomicBool>);

#[cfg(windows)]
impl Drop for StderrStopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(windows)]
pub(super) fn spawn_cancellable_stderr_drain(
    stderr: std::fs::File,
    active_cli_ops: &Arc<AtomicUsize>,
) -> (
    StderrStopOnDrop,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let guard = StderrStopOnDrop(Arc::clone(&stop));
    let op = ActiveCliGuard::enter(active_cli_ops);
    let task = tokio::task::spawn_blocking(move || {
        let _op = op;
        cdr_windows_native::drain_stderr_pipe(stderr, &stop)
    });
    (guard, task)
}

#[cfg(not(windows))]
pub(super) struct StderrStopOnDrop(tokio::sync::watch::Sender<bool>);
#[cfg(not(windows))]
impl Drop for StderrStopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

#[cfg(not(windows))]
pub(super) fn spawn_cancellable_stderr_drain<R>(
    mut stderr: R,
    active_cli_ops: &Arc<AtomicUsize>,
) -> StderrStopOnDrop
where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    let (stderr_stop_tx, mut stderr_stop_rx) = tokio::sync::watch::channel(false);
    let stderr_op = ActiveCliGuard::enter(active_cli_ops);
    tokio::spawn(async move {
        let _stderr_op = stderr_op;
        let mut sink = tokio::io::sink();
        tokio::select! {
            biased;
            _ = stderr_stop_rx.changed() => {}
            _ = tokio::io::copy(&mut stderr, &mut sink) => {}
        }
    });
    StderrStopOnDrop(stderr_stop_tx)
}

pub(super) async fn fetch_cli_output(
    executable: &Path,
    args: &[String],
    deadline: tokio::time::Instant,
    launch_permits: &Arc<tokio::sync::Semaphore>,
    active_cli_ops: &Arc<AtomicUsize>,
    unconfirmed_cleanup: &Arc<AtomicBool>,
) -> std::result::Result<String, String> {
    #[cfg(test)]
    if std::env::current_exe().ok().as_deref() == Some(executable) {
        return Err("test binary is not an AGY CLI executable".into());
    }
    if !executable.is_absolute() {
        return Err("AGY executable path is unavailable".into());
    }
    if tokio::time::Instant::now() >= deadline {
        return Err("AGY CLI 조회 시간이 초과되었습니다.".into());
    }
    // M13: cap concurrent blocking launch workers via permit held by the blocking task itself.
    let permit = tokio::time::timeout_at(deadline, Arc::clone(launch_permits).acquire_owned())
        .await
        .map_err(|_| "AGY CLI 조회 시간이 초과되었습니다.".to_owned())?
        .map_err(|_| "AGY CLI 실행 세마포어가 닫혔습니다.".to_owned())?;
    // `_call_op` is declared before `guard` so `KillOnDrop` finishes terminating the
    // child before `active_cli_ops` reaches zero.
    let _call_op = ActiveCliGuard::enter(active_cli_ops);
    let aborted = Arc::new(AtomicBool::new(false));
    let mut abort_guard = AbortOnDrop {
        flag: Arc::clone(&aborted),
        armed: true,
    };
    let exe = executable.to_path_buf();
    let args_owned = args.to_vec();
    let launch_op = ActiveCliGuard::enter(active_cli_ops);
    let guard_ops = Arc::clone(active_cli_ops);
    let guard_unconfirmed = Arc::clone(unconfirmed_cleanup);
    let launch_task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _launch_op = launch_op;
        if aborted.load(Ordering::Acquire) {
            return Err("AGY CLI 조회가 취소되었습니다.".to_owned());
        }
        if !exe.is_file() {
            return Err("AGY executable path is unavailable".to_owned());
        }
        if aborted.load(Ordering::Acquire) {
            return Err("AGY CLI 조회가 취소되었습니다.".to_owned());
        }
        let cwd = exe.parent().unwrap_or_else(|| Path::new("."));
        let (child, stdin, stdout, stderr) = process::launch_cli_piped(&exe, &args_owned, cwd)
            .map_err(|e| format!("failed to launch AGY CLI: {e}"))?;
        let guard = KillOnDrop {
            child: Some(child),
            active_cli_ops: guard_ops,
            unconfirmed_cleanup: guard_unconfirmed,
        };
        if aborted.load(Ordering::Acquire) {
            drop((stdin, stdout, stderr, guard));
            return Err("AGY CLI 조회가 취소되었습니다.".to_owned());
        }
        Ok((guard, stdin, stdout, stderr))
    });
    let (mut guard, stdin, stdout, stderr) = tokio::time::timeout_at(deadline, launch_task)
        .await
        .map_err(|_| "AGY CLI 조회 시간이 초과되었습니다.".to_owned())?
        .map_err(|_| "AGY CLI 실행 작업이 비정상 종료되었습니다.".to_owned())??;
    abort_guard.armed = false;
    drop(stdin);
    // Diagnostics may contain credentials: drain stderr unread, and cancel draining on
    // timeout/drop so an orphaned child holding stderr open can never stall normal Off (M14 / R4-M4).
    let _stderr_stop = spawn_cancellable_stderr_drain(stderr, active_cli_ops);
    let mut bytes = Vec::new();
    tokio::time::timeout_at(deadline, async {
        stdout
            .take(MAX_CLI_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
    })
    .await
    .map_err(|_| "AGY CLI 조회 시간이 초과되었습니다.".to_owned())?
    .map_err(|e| format!("AGY CLI 출력 읽기 실패: {e}"))?;
    if bytes.len() as u64 > MAX_CLI_OUTPUT_BYTES {
        return Err("AGY CLI output exceeded size limit".into());
    }
    let exit_code =
        wait_for_cli_exit(&mut guard, deadline, active_cli_ops, unconfirmed_cleanup).await?;
    if exit_code != 0 {
        return Err(format!(
            "AGY CLI가 오류 코드({exit_code})로 종료되었습니다."
        ));
    }
    String::from_utf8(bytes).map_err(|_| "AGY CLI output is not valid UTF-8".into())
}

async fn wait_for_cli_exit(
    guard: &mut KillOnDrop,
    deadline: tokio::time::Instant,
    active_cli_ops: &Arc<AtomicUsize>,
    unconfirmed_cleanup: &Arc<AtomicBool>,
) -> std::result::Result<i32, String> {
    loop {
        let status = guard
            .child
            .as_mut()
            .expect("child present")
            .try_wait()
            .map_err(|e| format!("AGY CLI 상태 확인 실패: {e}"))?;
        if let Some(code) = status {
            // M14: even after main process exits, reap and confirm full process tree termination.
            if let Some(child) = guard.child.take() {
                reap_child_tree_confirmed(child, active_cli_ops, unconfirmed_cleanup);
            }
            return Ok(code);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("AGY CLI 종료 대기 시간이 초과되었습니다.".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
