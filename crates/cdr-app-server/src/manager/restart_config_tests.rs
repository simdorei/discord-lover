use std::time::Duration;

use tokio::time::timeout;

use super::ResidentAppServer;
use crate::client::startup_tests::helper_config;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn force_restart_with_config_switches_executable_and_notifies_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let copied_exe = dir.path().join(
        std::env::current_exe()
            .expect("test exe")
            .file_name()
            .expect("exe filename"),
    );
    std::fs::copy(std::env::current_exe().expect("test exe"), &copied_exe).expect("copy test exe");

    let initial = helper_config();
    let initial_exe = initial.executable.clone();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");
    let mut gen_rx = server.subscribe_generation();
    assert_eq!(server.current_executable(), initial_exe);
    assert_eq!(*gen_rx.borrow_and_update(), 1);

    let mut next = helper_config();
    next.executable = copied_exe.clone();
    let restarted = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_config_if_quiescent(next),
    )
    .await
    .expect("config restart timed out")
    .expect("config restart failed");

    assert!(restarted);
    assert_eq!(server.generation(), 2);
    assert_eq!(server.current_executable(), copied_exe);
    assert_eq!(*gen_rx.borrow_and_update(), 2);
    server.close().await.expect("close resident");
}

#[tokio::test]
async fn deferred_force_restart_with_config_applies_new_config_after_turn_finishes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let copied_exe = dir.path().join(
        std::env::current_exe()
            .expect("test exe")
            .file_name()
            .expect("exe filename"),
    );
    std::fs::copy(std::env::current_exe().expect("test exe"), &copied_exe).expect("copy test exe");

    let initial = helper_config();
    let initial_exe = initial.executable.clone();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");

    // Hold an admitted operation so the immediate config restart defers cleanly.
    let admission = server.state.admit_request(Some(1)).expect("admit turn");

    let mut next = helper_config();
    next.executable = copied_exe.clone();
    let restarted = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_config_if_quiescent(next),
    )
    .await
    .expect("deferred restart timed out")
    .expect("deferred restart failed");
    assert!(!restarted, "restart must defer while operation is admitted");
    assert_eq!(
        server.current_executable(),
        initial_exe,
        "active executable must not change while deferred"
    );

    drop(admission);
    let settled = timeout(TEST_TIMEOUT, server.restart_generation_if_quiescent(1))
        .await
        .expect("supervisor restart timed out")
        .expect("supervisor restart failed");
    assert!(settled);
    assert_eq!(server.generation(), 2);
    assert_eq!(server.current_executable(), copied_exe);
    server.close().await.expect("close resident");
}

#[tokio::test]
async fn failed_force_restart_with_config_falls_back_to_last_known_good_config() {
    let initial = helper_config();
    let initial_exe = initial.executable.clone();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");

    let mut broken = helper_config();
    broken
        .environment
        .insert("CDR_STARTUP_INITIALIZE_ERROR".to_owned(), "1".to_owned());
    let err = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_config_if_quiescent(broken),
    )
    .await
    .expect("broken restart timed out")
    .expect_err("broken candidate must fail");
    assert!(
        err.to_string().contains("injected initialization failure"),
        "unexpected error: {err}"
    );
    assert_eq!(
        server.current_executable(),
        initial_exe,
        "failed candidate must not overwrite last-known-good active config"
    );

    // Subsequent supervisor recovery must succeed using the preserved last-known-good config.
    let recovered = timeout(TEST_TIMEOUT, server.restart_generation_if_quiescent(1))
        .await
        .expect("recovery restart timed out")
        .expect("recovery restart failed");
    assert!(recovered);
    assert_eq!(server.generation(), 2);
    assert_eq!(server.current_executable(), initial_exe);
    assert!(server.lifecycle_snapshot().await.healthy);
    server.close().await.expect("close resident");
}

#[tokio::test]
async fn old_client_cleanup_failure_drops_pending_config_so_supervisor_keeps_active() {
    let dir = tempfile::tempdir().expect("tempdir");
    let copied_exe = dir.path().join(
        std::env::current_exe()
            .expect("test exe")
            .file_name()
            .expect("exe filename"),
    );
    std::fs::copy(std::env::current_exe().expect("test exe"), &copied_exe).expect("copy test exe");

    let initial = helper_config();
    let initial_exe = initial.executable.clone();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");

    let mut candidate = helper_config();
    candidate.executable = copied_exe;
    let err = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_config_cleanup(candidate, |_old| async {
            Err(crate::AppServerError::Closed)
        }),
    )
    .await
    .expect("cleanup failure timed out")
    .expect_err("cleanup failure must return Err");
    assert!(matches!(err, crate::AppServerError::Closed));

    // Supervisor retry after the failed request must restore the original active binary,
    // NEVER silently apply the failed request's pending config (H3).
    let recovered = timeout(TEST_TIMEOUT, server.restart_generation_if_quiescent(1))
        .await
        .expect("supervisor recovery timed out")
        .expect("supervisor recovery failed");
    assert!(recovered);
    assert_eq!(server.generation(), 2);
    assert_eq!(server.current_executable(), initial_exe);
    server.close().await.expect("close resident");
}

#[tokio::test]
async fn failing_factory_leaves_healthy_live_server_untouched_and_unsealed() {
    let initial = helper_config();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");
    let before = server.lifecycle_snapshot().await;
    assert_eq!(before.generation, 1);
    assert!(before.healthy);

    let err = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_factory_if_quiescent(std::sync::Arc::new(|_id| {
            Err(crate::AppServerError::StartupHeld(
                "preview drift detected".to_owned(),
            ))
        })),
    )
    .await
    .expect("factory failure timed out")
    .expect_err("failing factory must return Err");
    assert!(matches!(err, crate::AppServerError::StartupHeld(_)));

    // Old server must remain generation 1, healthy, unsealed, and able to serve requests (NEW-M4).
    let after = server.lifecycle_snapshot().await;
    assert_eq!(after.generation, 1);
    assert_eq!(after.process_id, before.process_id);
    assert!(after.healthy);
    assert!(!after.restart_pending);
    assert_eq!(server.committed_config_id(), 0);
    server.close().await.expect("close resident");
}

#[tokio::test]
async fn deferred_failing_factory_cancels_manual_restart_and_preserves_healthy_server() {
    let initial = helper_config();
    let server = ResidentAppServer::start(initial)
        .await
        .expect("start resident");
    let before = server.lifecycle_snapshot().await;
    assert_eq!(before.generation, 1);

    // Hold an in-flight admission so the factory restart is deferred.
    let admitted = server
        .state
        .admit_request(None)
        .expect("admit live operation");
    let deferred = timeout(
        TEST_TIMEOUT,
        server.force_restart_with_factory_if_quiescent(std::sync::Arc::new(|_id| {
            Err(crate::AppServerError::StartupHeld(
                "deferred preview drift".to_owned(),
            ))
        })),
    )
    .await
    .expect("deferred factory request timed out")
    .expect("deferred request should return Ok(false)");
    assert!(!deferred);
    assert!(server.lifecycle_snapshot().await.restart_pending);
    drop(admitted);

    // Supervisor retry runs the deferred factory, which fails: manual restart reason MUST clear.
    let err = timeout(TEST_TIMEOUT, server.restart_if_quiescent())
        .await
        .expect("retry timed out")
        .expect_err("deferred failing factory must return Err");
    assert!(matches!(err, crate::AppServerError::StartupHeld(_)));

    let after = server.lifecycle_snapshot().await;
    assert_eq!(after.generation, 1);
    assert_eq!(after.process_id, before.process_id);
    assert!(after.healthy);
    assert!(
        !after.restart_pending,
        "failed deferred manual factory must clear its own restart_pending flag"
    );
    // A subsequent supervisor poll must NOT restart the healthy old server.
    assert!(
        !timeout(TEST_TIMEOUT, server.restart_if_quiescent())
            .await
            .expect("second poll timed out")
            .expect("second poll must be a no-op")
    );
    assert_eq!(
        server.lifecycle_snapshot().await.process_id,
        before.process_id
    );
    server.close().await.expect("close resident");
}
