use std::fs;
#[cfg(windows)]
use std::path::Path;

use cdr_runtime::runtime_instance::{RuntimeInstanceError, RuntimeInstanceGuard};
#[cfg(windows)]
use cdr_windows_native::{NativeError, SingleInstance};
#[cfg(windows)]
use sha2::{Digest, Sha256};

#[test]
fn duplicate_runtime_is_rejected_and_stale_marker_is_recoverable() {
    let temp = tempfile::tempdir().unwrap();
    let lock_path = temp.path().join(".codex_discord_rust.runtime.lock");
    fs::write(&lock_path, b"pid=999999\n").unwrap();

    let first = RuntimeInstanceGuard::acquire(temp.path()).unwrap();
    let marker = fs::read_to_string(&lock_path).unwrap();
    assert!(marker.contains(&format!("pid={}", std::process::id())));
    let startup: serde_json::Value = serde_json::from_str(
        marker
            .lines()
            .find_map(|line| line.strip_prefix("startup="))
            .unwrap(),
    )
    .unwrap();
    let executable = std::env::current_exe().unwrap();
    assert_eq!(
        startup["artifact_sha256"],
        cdr_runtime::build_info::artifact_sha256(&executable).unwrap()
    );
    assert_eq!(
        startup["executable_path"],
        executable.to_string_lossy().as_ref()
    );
    assert_eq!(
        startup["build_info"],
        serde_json::from_str::<serde_json::Value>(cdr_runtime::build_info::JSON).unwrap()
    );
    #[cfg(windows)]
    assert_eq!(
        startup["process_identity"],
        cdr_windows_native::current_process_identity().unwrap()
    );
    assert!(matches!(
        RuntimeInstanceGuard::acquire(temp.path()),
        Err(RuntimeInstanceError::AlreadyRunning)
    ));

    drop(first);
    assert!(!lock_path.exists());
    RuntimeInstanceGuard::acquire(temp.path()).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn socket_only_releases_and_file_locked_runtimes_exclude_each_other_at_short_paths() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let socket = temp.path().join(".codex_discord_rust.runtime.socket");
    let legacy = UnixListener::bind(&socket).unwrap();
    assert!(matches!(
        RuntimeInstanceGuard::acquire(temp.path()),
        Err(RuntimeInstanceError::AlreadyRunning)
    ));
    drop(legacy);
    let current = RuntimeInstanceGuard::acquire(temp.path()).unwrap();
    assert!(UnixStream::connect(&socket).is_ok());
    drop(current);
    assert!(!socket.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn long_unicode_install_path_and_symlink_share_one_instance() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Mac 설치 경로 ".repeat(12));
    fs::create_dir(&root).unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let first = RuntimeInstanceGuard::acquire(&root).unwrap();
    for _ in 0..32 {
        assert!(matches!(
            RuntimeInstanceGuard::acquire(&alias),
            Err(RuntimeInstanceError::AlreadyRunning)
        ));
    }
    drop(first);
    RuntimeInstanceGuard::acquire(&alias).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn existing_remote_or_lover_file_lock_blocks_a_shared_state_directory() {
    let root = tempfile::tempdir().unwrap();
    for name in [
        ".codex_discord_rust.instance.lock",
        ".codex_discord_rust.exclusive.lock",
    ] {
        let guard = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join(name))
            .unwrap();
        guard.try_lock().unwrap();
        assert!(matches!(
            RuntimeInstanceGuard::acquire(root.path()),
            Err(RuntimeInstanceError::AlreadyRunning)
        ));
        drop(guard);
        drop(RuntimeInstanceGuard::acquire(root.path()).unwrap());
    }
}

#[cfg(windows)]
#[test]
fn python_compatible_mutex_excludes_rust_runtime_and_recovers_after_release() {
    let temp = tempfile::tempdir().unwrap();
    let mutex_name = python_runtime_mutex_name(temp.path());

    let python_equivalent = SingleInstance::acquire(&mutex_name).unwrap();
    assert!(matches!(
        RuntimeInstanceGuard::acquire(temp.path()),
        Err(RuntimeInstanceError::AlreadyRunning)
    ));

    drop(python_equivalent);
    let rust = RuntimeInstanceGuard::acquire(temp.path()).unwrap();
    assert!(matches!(
        SingleInstance::acquire(&mutex_name),
        Err(NativeError::AlreadyRunning)
    ));

    drop(rust);
    SingleInstance::acquire(&mutex_name).unwrap();
}

#[cfg(windows)]
fn python_runtime_mutex_name(root: &Path) -> String {
    let normalized_root = root.to_string_lossy().to_lowercase();
    let digest = Sha256::digest(normalized_root.as_bytes());
    format!("Local\\CodexDiscordBot_{}", &hex::encode(digest)[..16])
}
