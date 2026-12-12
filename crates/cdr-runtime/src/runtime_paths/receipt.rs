use super::RuntimePaths;
use cdr_app_server::{AppServerError, ResidentAppServer};
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Finish the initialized startup transaction, retaining time to reap the server on failure.
pub async fn write(
    paths: &RuntimePaths,
    server: &Arc<ResidentAppServer>,
    deadline: Instant,
) -> Result<(), AppServerError> {
    match std::env::current_exe() {
        Ok(runtime) => write_using(&runtime, paths, server, deadline).await,
        Err(error) => Err(close_on_error(server, error.into(), deadline).await),
    }
}

pub async fn write_using(
    runtime: &Path,
    paths: &RuntimePaths,
    server: &Arc<ResidentAppServer>,
    deadline: Instant,
) -> Result<(), AppServerError> {
    match write_inner(runtime, paths, server, deadline).await {
        Ok(()) => Ok(()),
        Err(error) => Err(close_on_error(server, error, deadline).await),
    }
}

/// Best-effort receipt refresh after a hot Codex restart; never closes the resident server.
pub async fn write_best_effort(
    paths: &RuntimePaths,
    server: &ResidentAppServer,
    deadline: Instant,
) -> Result<(), AppServerError> {
    let runtime = std::env::current_exe()?;
    write_inner(&runtime, paths, server, deadline).await
}

async fn close_on_error(
    server: &Arc<ResidentAppServer>,
    primary: AppServerError,
    deadline: Instant,
) -> AppServerError {
    let owned = Arc::clone(server);
    // A timed-out waiter must not cancel the process owner's cleanup.
    let cleanup = tokio::spawn(async move { owned.close().await });
    let result =
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), cleanup).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(AppServerError::StartupHeld(format!(
                "cleanup_unconfirmed: {error}"
            ))),
            Err(_) => Err(AppServerError::StartupHeld(
                "cleanup_unconfirmed: receipt startup deadline".into(),
            )),
        };
    match result {
        Ok(()) => primary,
        Err(cleanup) => AppServerError::StartupCleanup {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        },
    }
}

async fn write_inner(
    runtime: &Path,
    paths: &RuntimePaths,
    server: &ResidentAppServer,
    deadline: Instant,
) -> Result<(), AppServerError> {
    let snapshot = server.lifecycle_snapshot().await;
    let pid = snapshot
        .process_id
        .ok_or_else(|| AppServerError::StartupHeld("initialized process PID unavailable".into()))?;
    let process = cdr_windows_native::query_live_process_metadata(pid)?.ok_or_else(|| {
        AppServerError::StartupHeld("initialized process identity unavailable".into())
    })?;
    if !snapshot.healthy
        || !cdr_windows_native::same_resolved_path(&process.executable_path, &paths.codex_exe)
    {
        return Err(AppServerError::StartupHeld(
            "initialized process does not match selection".into(),
        ));
    }
    let record = json!({
        "schema_version":1,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "runtime_process_identity":cdr_windows_native::current_process_identity()?,
        "app_server_process_identity":process.process_identity,
        "app_server_pid":pid,
        "generation":snapshot.generation,
        "codex_home":paths.codex_home,
        "selection":paths.codex_selection,
        "initialize_completed":true,
        "tools":{"contract_id":"local-tools-v1","state":"NOT_CHECKED"}
    });
    let record = serde_json::to_string(&record)?;
    let worker_deadline = deadline
        .checked_sub(Duration::from_secs(8))
        .ok_or_else(|| AppServerError::StartupHeld("receipt deadline exhausted".into()))?;
    // No parent-side temporary/request file: all receipt filesystem I/O is owned by this Job.
    let runtime_owned = runtime.to_owned();
    let root_owned = paths.root.clone();
    let record_owned = record.clone();
    let output = tokio::task::spawn_blocking(move || {
        cdr_windows_native::capture_bounded(
            &runtime_owned,
            &[
                "--admin".into(),
                "codex-selection-worker".into(),
                "--record-json".into(),
                record_owned,
                "--repo-root".into(),
                root_owned.display().to_string(),
            ],
            &root_owned,
            &std::env::vars().collect(),
            worker_deadline,
            Duration::from_secs(1),
            65_536,
        )
    })
    .await
    .map_err(|error| {
        AppServerError::StartupHeld(format!("receipt worker join failed: {error}"))
    })??;
    if output.code != 0
        || output.stdout != b"receipt_written\n" && output.stdout != b"receipt_written\r\n"
    {
        return Err(AppServerError::StartupHeld(format!(
            "receipt write unconfirmed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    eprintln!("codex_selection_initialized: {record}");
    Ok(())
}

/// Called only by the owned receipt worker; every filesystem operation stays in that process.
/// Serializes persistence per root and rejects stale lower-generation writes for the same
/// runtime process identity (R3-M1).
pub fn persist(root: &Path, record: &str) -> Result<String, AppServerError> {
    let record: serde_json::Value = serde_json::from_str(record)?;
    // R3-M1: validate incoming receipt schema, identity, and generation BEFORE touching disk
    // so malformed/incomplete incoming payloads can never overwrite a valid newer receipt.
    if record
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err(AppServerError::StartupHeld(
            "receipt_incoming_invalid_schema".into(),
        ));
    }
    let incoming_runtime = record
        .get("runtime_process_identity")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppServerError::StartupHeld("receipt_incoming_missing_identity".into()))?;
    // Windows-only receipt. Match format_process_identity exactly: decimal PID and FILETIME ticks.
    if incoming_runtime != incoming_runtime.trim()
        || !incoming_runtime
            .split_once('|')
            .is_some_and(|(pid, ticks)| {
                pid.parse::<std::num::NonZeroU32>()
                    .is_ok_and(|v| v.to_string() == pid)
                    && ticks
                        .parse::<std::num::NonZeroU64>()
                        .is_ok_and(|v| v.to_string() == ticks)
            })
    {
        return Err(AppServerError::StartupHeld(
            "receipt_incoming_invalid_identity".into(),
        ));
    }
    let incoming_gen = record
        .get("generation")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| AppServerError::StartupHeld("receipt_incoming_missing_generation".into()))?;
    let lock_path = root.join(".codex_discord_rust.codex-selection.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    let lock_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= lock_deadline {
                    return Err(AppServerError::StartupHeld(
                        "receipt lock acquisition timed out".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let target = root.join(".codex_discord_rust.codex-selection.json");
    match std::fs::read(&target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(AppServerError::StartupHeld(format!(
                "receipt_existing_observation_failed: {error}"
            )));
        }
        Ok(existing_bytes) => {
            let existing: serde_json::Value =
                serde_json::from_slice(&existing_bytes).map_err(|error| {
                    AppServerError::StartupHeld(format!("receipt_existing_corrupt: {error}"))
                })?;
            let existing_runtime = existing
                .get("runtime_process_identity")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    AppServerError::StartupHeld("receipt_existing_missing_identity".into())
                })?;
            if existing_runtime == incoming_runtime {
                let existing_gen = existing
                    .get("generation")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        AppServerError::StartupHeld("receipt_existing_missing_generation".into())
                    })?;
                if existing_gen > incoming_gen {
                    return Err(AppServerError::StartupHeld(
                        "stale_receipt_generation_rejected".into(),
                    ));
                }
            }
        }
    }
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut temporary, &record)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    cdr_windows_native::atomic_replace(temporary.path(), &target)?;
    Ok("receipt_written".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_identity_fails_before_lock_creation() {
        let root = tempfile::tempdir().unwrap();
        for identity in [
            " 42|1000 ",
            "bad-identity",
            "0|1",
            "1|0",
            "01|1",
            "+1|2",
            "4294967296|1",
            "1|18446744073709551616",
        ] {
            let record = serde_json::json!({"schema_version":1,"runtime_process_identity":identity,"generation":1});
            let error = persist(root.path(), &record.to_string()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("receipt_incoming_invalid_identity")
            );
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn stale_lower_generation_receipt_cannot_overwrite_newer_generation() {
        let root = tempfile::tempdir().unwrap();
        let gen11 = json!({
            "schema_version": 1,
            "runtime_process_identity": "42|100",
            "generation": 11
        })
        .to_string();
        let gen10 = json!({
            "schema_version": 1,
            "runtime_process_identity": "42|100",
            "generation": 10
        })
        .to_string();
        assert_eq!(persist(root.path(), &gen11).unwrap(), "receipt_written");
        let err = persist(root.path(), &gen10)
            .expect_err("older generation for same runtime identity must be rejected");
        assert!(
            err.to_string()
                .contains("stale_receipt_generation_rejected")
        );
        let stored: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.path().join(".codex_discord_rust.codex-selection.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["generation"], 11);
    }

    #[test]
    fn delayed_older_writer_blocked_on_lock_cannot_regress_and_corrupt_existing_fails_closed() {
        use std::sync::{Arc, Barrier};

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join(".codex_discord_rust.codex-selection.json");
        let lock_path = root.path().join(".codex_discord_rust.codex-selection.lock");
        let gen10 = json!({
            "schema_version": 1,
            "runtime_process_identity": "77|500",
            "generation": 10
        })
        .to_string();
        let gen11 = json!({
            "schema_version": 1,
            "runtime_process_identity": "77|500",
            "generation": 11
        })
        .to_string();

        // Hold receipt lock so delayed gen10 thread queues behind it while gen11 is staged in place.
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock_file.lock().unwrap();
        let started = Arc::new(Barrier::new(2));
        let worker_root = root.path().to_owned();
        let worker_started = Arc::clone(&started);
        let delayed = std::thread::spawn(move || {
            worker_started.wait();
            persist(&worker_root, &gen10)
        });
        started.wait();
        std::thread::sleep(Duration::from_millis(60));
        std::fs::write(&target, &gen11).unwrap();
        drop(lock_file);

        let err = delayed
            .join()
            .unwrap()
            .expect_err("delayed gen10 must be rejected once gen11 is persisted");
        assert!(
            err.to_string()
                .contains("stale_receipt_generation_rejected")
        );

        // Corrupt existing receipt MUST fail closed without overwriting.
        std::fs::write(&target, b"{not valid json").unwrap();
        let corrupt_err =
            persist(root.path(), &gen11).expect_err("corrupt existing receipt must fail closed");
        assert!(corrupt_err.to_string().contains("receipt_existing_corrupt"));
        assert_eq!(std::fs::read(&target).unwrap(), b"{not valid json");

        // Existing receipt missing required identity/generation MUST fail closed.
        std::fs::write(&target, br#"{"schema_version":1}"#).unwrap();
        let missing_err = persist(root.path(), &gen11)
            .expect_err("existing receipt without identity must fail closed");
        assert!(
            missing_err
                .to_string()
                .contains("receipt_existing_missing_identity")
        );

        // R3-M1: malformed/incomplete incoming receipt payloads MUST fail closed without
        // overwriting an existing valid generation-11 receipt.
        std::fs::write(&target, &gen11).unwrap();
        for (bad_payload, expected_err) in [
            ("{}", "receipt_incoming_invalid_schema"),
            (
                r#"{"schema_version":2,"runtime_process_identity":"77|500","generation":12}"#,
                "receipt_incoming_invalid_schema",
            ),
            (
                r#"{"schema_version":1,"generation":12}"#,
                "receipt_incoming_missing_identity",
            ),
            (
                r#"{"schema_version":1,"runtime_process_identity":"   ","generation":12}"#,
                "receipt_incoming_missing_identity",
            ),
            (
                r#"{"schema_version":1,"runtime_process_identity":"77|500"}"#,
                "receipt_incoming_missing_generation",
            ),
        ] {
            let err = persist(root.path(), bad_payload)
                .expect_err("incomplete incoming receipt must be rejected");
            assert!(
                err.to_string().contains(expected_err),
                "payload `{bad_payload}` expected `{expected_err}`, got: {err}"
            );
        }
        let still_gen11: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(still_gen11["generation"], 11);
    }
}
