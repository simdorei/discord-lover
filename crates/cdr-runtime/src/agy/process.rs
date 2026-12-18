use crate::agy::{AgyError, Result};
use std::{path::Path, pin::Pin};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite};

pub(in crate::agy) const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

pub(in crate::agy) type Reader = Pin<Box<dyn AsyncRead + Send>>;
pub(in crate::agy) type Writer = Pin<Box<dyn AsyncWrite + Send>>;

pub(in crate::agy) async fn bounded_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    bytes: &mut Vec<u8>,
) -> Result<Option<String>> {
    let remaining = MAX_OUTPUT_BYTES
        .saturating_add(1)
        .saturating_sub(bytes.len());
    let read = reader
        .take(remaining as u64)
        .read_until(b'\n', bytes)
        .await?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(AgyError::Protocol("AGY event exceeds output limit".into()));
    }
    if read == 0 && bytes.is_empty() {
        return Ok(None);
    }
    let line = String::from_utf8(std::mem::take(bytes))
        .map_err(|_| AgyError::Protocol("AGY output is not UTF-8".into()))?;
    Ok(Some(line))
}

#[cfg(windows)]
pub(in crate::agy) struct Child(cdr_windows_native::CapturedWindowProcess);

#[cfg(windows)]
pub(in crate::agy) fn launch_piped(
    exe: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<(Child, Writer, Reader, Reader)> {
    let (child, stdin, stdout, stderr) = launch_cli_piped(exe, args, cwd)?;
    Ok((
        child,
        stdin,
        stdout,
        Box::pin(tokio::fs::File::from_std(stderr)),
    ))
}

#[cfg(not(windows))]
pub(in crate::agy) use launch_piped as launch_cli_piped;

#[cfg(windows)]
pub(in crate::agy) fn launch_cli_piped(
    exe: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<(Child, Writer, Reader, std::fs::File)> {
    // Test stubs are PowerShell scripts; production launches native executables only.
    let (exe, args) = if cfg!(test)
        && exe
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ps1"))
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let shell = Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut wrapped: Vec<String> = ["-NoProfile", "-NonInteractive", "-File"]
            .map(String::from)
            .into();
        wrapped.push(exe.to_string_lossy().into_owned());
        wrapped.extend_from_slice(args);
        (shell, wrapped)
    } else {
        (exe.to_path_buf(), args.to_vec())
    };
    let mut child = cdr_windows_native::CapturedWindowProcess::launch_piped(
        &exe,
        &args,
        cwd,
        &std::env::vars().collect(),
    )?;
    let stdin = child.take_stdin().expect("captured process has stdin");
    let stdout = child.take_stdout().expect("captured process has stdout");
    let stderr = child.take_stderr().expect("captured process has stderr");
    Ok((
        Child(child),
        Box::pin(tokio::fs::File::from_std(stdin)),
        Box::pin(tokio::fs::File::from_std(stdout)),
        stderr,
    ))
}

#[cfg(windows)]
impl Child {
    pub(in crate::agy) fn try_wait(&mut self) -> Result<Option<i32>> {
        Ok(self.0.try_wait()?)
    }
    pub(in crate::agy) fn kill(&mut self) -> Result<()> {
        Ok(self.0.start_kill()?)
    }
    pub(in crate::agy) fn terminate_tree_now(&mut self) -> Result<bool> {
        self.terminate_tree_bounded(std::time::Duration::ZERO)
    }
    pub(in crate::agy) fn terminate_tree_bounded(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        match self.0.terminate_tree(timeout) {
            Ok(()) => Ok(true),
            Err(cdr_windows_native::NativeError::StopTimeout) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(not(windows))]
pub(in crate::agy) struct Child {
    child: tokio::process::Child,
    pgid: Option<u32>,
}

#[cfg(not(windows))]
pub(in crate::agy) fn launch_piped(
    exe: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<(Child, Writer, Reader, Reader)> {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pgid = child.id();
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    Ok((
        Child { child, pgid },
        Box::pin(stdin),
        Box::pin(stdout),
        Box::pin(stderr),
    ))
}

#[cfg(not(windows))]
impl Child {
    pub(in crate::agy) fn try_wait(&mut self) -> Result<Option<i32>> {
        Ok(self.child.try_wait()?.map(|s| s.code().unwrap_or(-1)))
    }
    pub(in crate::agy) fn kill(&mut self) -> Result<()> {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            cdr_windows_native::kill_process_group(pgid);
        }
        Ok(self.child.start_kill()?)
    }
    pub(in crate::agy) fn terminate_tree_now(&mut self) -> Result<bool> {
        self.terminate_tree_bounded(std::time::Duration::ZERO)
    }
    pub(in crate::agy) fn terminate_tree_bounded(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        let _ = self.kill();
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let main_exited = self.try_wait()?.is_some();
            // M14: direct POSIX `kill(-pgid, 0)` distinguishes `ESRCH` (Empty) from `EPERM`
            // (Unconfirmed) without spawning unbounded `/bin/kill` subprocesses.
            #[cfg(unix)]
            let group_empty = self.pgid.is_none_or(|pgid| {
                cdr_windows_native::probe_process_group(pgid)
                    == cdr_windows_native::ProcessGroupProbe::Empty
            });
            #[cfg(not(unix))]
            let group_empty = true;
            if main_exited && group_empty {
                return Ok(true);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            #[cfg(unix)]
            if let Some(pgid) = self.pgid {
                cdr_windows_native::kill_process_group(pgid);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
