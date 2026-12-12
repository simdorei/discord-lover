use crate::agy::Result;
use std::{path::Path, pin::Pin};
use tokio::io::{AsyncRead, AsyncWrite};

pub(in crate::agy) type Reader = Pin<Box<dyn AsyncRead + Send>>;
pub(in crate::agy) type Writer = Pin<Box<dyn AsyncWrite + Send>>;

#[cfg(windows)]
pub(in crate::agy) struct Child(cdr_windows_native::CapturedWindowProcess);

#[cfg(windows)]
pub(in crate::agy) fn launch_piped(
    exe: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<(Child, Writer, Reader, Reader)> {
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
        Box::pin(tokio::fs::File::from_std(stderr)),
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
pub(in crate::agy) struct Child(tokio::process::Child);

#[cfg(not(windows))]
pub(in crate::agy) fn launch_piped(
    exe: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<(Child, Writer, Reader, Reader)> {
    use std::process::Stdio;
    let mut child = tokio::process::Command::new(exe)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    Ok((
        Child(child),
        Box::pin(stdin),
        Box::pin(stdout),
        Box::pin(stderr),
    ))
}

#[cfg(not(windows))]
impl Child {
    pub(in crate::agy) fn try_wait(&mut self) -> Result<Option<i32>> {
        Ok(self.0.try_wait()?.map(|s| s.code().unwrap_or(-1)))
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
        self.0.start_kill()?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.try_wait()?.is_some() {
                return Ok(true);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
