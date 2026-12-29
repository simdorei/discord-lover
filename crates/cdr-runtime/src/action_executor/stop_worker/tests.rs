use super::{Instant, RETRY, Schedule, generation_changed, watch};
use crate::{command_plan::CommandAction, test_support::message_fixture::MessageFixture};
use cdr_store::ingress::stop::control;
use futures_util::FutureExt;
use std::sync::Arc;

#[tokio::test]
async fn stop_wakeups_share_the_committing_queue_and_are_independent_of_delivery() {
    let root = tempfile::tempdir().unwrap();
    let f = MessageFixture::new(
        &root,
        Arc::new(twilight_http::Client::new("fixture".into())),
    )
    .await;
    let ready = || f.queue.wait_for_stop_ready().now_or_never().is_some();
    assert!(!ready());
    let result = f
        .queue
        .submit("thread-b", 42, 3, Some(99), "fixture")
        .await
        .unwrap();
    assert!(result.turn_id.is_some());
    assert!(ready(), "resident start commit must wake the late-ACK path");
    assert!(!ready());
    let db = f.executor.mirror_db();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER abort_control BEFORE INSERT ON cdr_stop_controls
        BEGIN SELECT RAISE(ABORT, 'stop fixture rollback'); END;",
    )
    .unwrap();
    let stop = || {
        f.executor.execute(
            CommandAction::Stop {
                reference: Some("thread-b".into()),
            },
            42,
            3,
        )
    };
    assert!(stop().await.is_err());
    assert!(!ready());
    assert!(control::pending_after(db, 0).unwrap().is_empty());
    conn.execute_batch("DROP TRIGGER abort_control").unwrap();
    f.queue.notify_delivery_ready();
    assert!(!ready());
    let result = stop().await.unwrap();
    assert!(result.text.contains("Stop accepted"));
    assert_eq!(control::pending_after(db, 0).unwrap().len(), 1);
    assert!(
        ready(),
        "committed stop must wake the same coordinator without a timer"
    );
    assert!(!ready());
    assert!(f.queue.wait_for_delivery_ready().now_or_never().is_some());
    f.server.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn generation_wakes_idle_stop_and_resets_only_the_new_resident() {
    let (tx, rx) = watch::channel(1);
    let mut updates = Some(rx);
    let mut schedule = Schedule::new();
    schedule.refresh(Some(("a", 1)));
    let origin = Instant::now();
    for ms in [500, 1000, 2000, 2000] {
        schedule.finish(origin, true);
        assert_eq!(schedule.due - origin, std::time::Duration::from_millis(ms));
    }
    tokio::time::advance(RETRY).await;
    tx.send(2).unwrap();
    assert!(generation_changed(&mut updates).now_or_never().is_some());
    schedule.refresh(Some(("a", 2)));
    assert_eq!(schedule.due, Instant::now());
    schedule.finish(Instant::now(), false);
    schedule.refresh(Some(("a", 2)));
    assert_eq!(schedule.due, Instant::now() + RETRY);
    schedule.refresh(Some(("b", 2)));
    assert_eq!(schedule.due, Instant::now());
    assert!(generation_changed(&mut updates).now_or_never().is_none());
}

#[tokio::test]
async fn broken_first_receipt_does_not_defer_the_next_stop() {
    let root = tempfile::tempdir().unwrap();
    let f = MessageFixture::new(
        &root,
        Arc::new(twilight_http::Client::new("fixture".into())),
    )
    .await;
    let db = f.executor.mirror_db();
    let owner = f.server.instance_id();
    let generation = f.server.generation();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute("INSERT INTO cdr_stop_controls(operation_id,target_thread_id,resident_owner,generation,turn_id,record_json,phase)
        VALUES('invalid','bad',?1,?2,'bad','{}','accepted')",rusqlite::params![owner,i64::try_from(generation).unwrap()]).unwrap();
    f.queue
        .submit("thread-b", 42, 3, Some(100), "fixture")
        .await
        .unwrap();
    f.executor
        .execute(
            CommandAction::Stop {
                reference: Some("thread-b".into()),
            },
            42,
            3,
        )
        .await
        .unwrap();
    let mut schedule = Schedule::new();
    schedule.refresh(Some((owner, generation)));
    assert_eq!(f.executor.visit_pending(&mut schedule).await.unwrap(), 2);
    assert_eq!(
        control::phase(db, "invalid").unwrap().as_deref(),
        Some("accepted")
    );
    f.server.close().await.unwrap();
}
