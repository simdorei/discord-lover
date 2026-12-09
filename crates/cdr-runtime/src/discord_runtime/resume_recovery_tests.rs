#[allow(dead_code)]
#[path = "../../tests/support/mutation_isolation.rs"]
mod support;

use super::*;
use crate::dead_generation_recovery::RuntimeDeadGenerationFence;
use crate::queue_runner::TurnBackend;
use std::sync::Arc;

async fn start(db: &Path, log: &Path, runtime: &str, mode: &str) -> Arc<ResidentAppServer> {
    let mut config = support::config(log, mode);
    config.arguments[1] =
        "discord_runtime::resume_recovery::tests::support::p03b_fixture_child".into();
    let fence = Arc::new(RuntimeDeadGenerationFence::new(db.into(), runtime.into(), None).unwrap());
    Arc::new(
        ResidentAppServer::start_with_dead_generation_fence(config, fence)
            .await
            .unwrap(),
    )
}

async fn hold_resume_request(first: &ResidentAppServer, db: &Path, log: &Path) {
    // The caller starts the resident before this helper runs.
    tokio::time::pause();
    // Clone the borrowed log into a distinct path for the blocking reader.
    let log_path = log.to_path_buf();
    let reader = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if support::count(&log_path, "thread/resume", "A") == 1 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });
    // The request expiry is controlled AFTER the actual wire record is written.
    let (result, marker_seen) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(2),
            first.request(
                "thread/resume",
                json!({"threadId":"A","fixture":"hold"}),
                support::EXPIRY,
                Some(1),
            ),
        ),
        async {
            let marker_result = reader.await;
            // Advance explicitly: Windows child pipe reads can block Tokio clock auto-advance.
            tokio::time::advance(support::EXPIRY + Duration::from_millis(1)).await;
            tokio::time::resume();
            marker_result.unwrap_or(false)
        },
    );
    // Compute non-panicking validation facts after the clock is resumed.
    let rpc_count = support::count(log, "thread/resume", "A");
    let is_mutation_unknown = matches!(
        &result,
        Ok(Err(cdr_app_server::AppServerError::MutationOutcomeUnknown { method, .. }))
            if method == "thread/resume"
    );
    let fence_err = cdr_store::mutation_attempt::check(db, "old", Some("A")).is_err();
    // If any validation fact fails, close only the first owned resident before asserting.
    if !marker_seen || rpc_count != 1 || !is_mutation_unknown || !fence_err {
        first.close().await.unwrap();
    }
    assert!(
        marker_seen,
        "the app-server fixture never reached its deadline milestone within 15s"
    );
    assert_eq!(
        rpc_count, 1,
        "expected exactly one thread/resume wire record"
    );
    assert!(
        is_mutation_unknown,
        "expected MutationOutcomeUnknown for thread/resume, got {result:?}"
    );
    assert!(fence_err, "expected mutation_attempt fence error for old/A");
}

#[tokio::test]
async fn cold_restart_recovers_idle_resume_without_replaying_a_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("mirror.sqlite");
    let log = temp.path().join("rpc.jsonl");
    let first = start(&db, &log, "old", "normal").await;
    hold_resume_request(&first, &db, &log).await;
    recover(&first, &db, "old").await;
    assert!(cdr_store::mutation_attempt::check(&db, "old", Some("A")).is_err());
    first.close().await.unwrap();
    let next = start(&db, &log, "new", "normal").await;
    recover(&next, &db, "new").await;
    cdr_store::mutation_attempt::check(&db, "new", Some("A")).unwrap();
    crate::app_backend::AppServerTurnBackend::new(next.clone())
        .resume_thread("A")
        .await
        .unwrap();
    next.close().await.unwrap();
    assert_eq!(support::count(&log, "thread/resume", "A"), 2);
    assert_eq!(support::count(&log, "turn/start", "A"), 0);
    let calls = support::calls(&log);
    let resumed = calls
        .iter()
        .rfind(|c| c["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resumed["params"]["excludeTurns"], true);
}

#[tokio::test]
async fn cold_restart_holds_active_unreadable_or_malformed_threads() {
    for mode in [
        "active-resume-recovery",
        "error-resume-recovery",
        "malformed-resume-recovery",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        let log = temp.path().join("rpc.jsonl");
        let first = start(&db, &log, "old", "normal").await;
        hold_resume_request(&first, &db, &log).await;
        first.close().await.unwrap();
        let next = start(&db, &log, "new", mode).await;
        recover(&next, &db, "new").await;
        assert!(cdr_store::mutation_attempt::check(&db, "new", Some("A")).is_err());
        next.close().await.unwrap();
        assert_eq!(support::count(&log, "thread/resume", "A"), 1);
        assert_eq!(support::count(&log, "turn/start", "A"), 0);
    }
}
