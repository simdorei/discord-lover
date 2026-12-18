//! Worker contracts for the live status card (Mode A) and in-turn steering,
//! driven end to end through the fake ACP stub.
use super::*;
use crate::agy::runner::tests::persistent::{log, stub, wait_for_log};
use std::time::Duration;

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn answered(messages: &support::Messages, channel: u64, prefix: &str) -> bool {
    messages
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(c, text)| *c == channel && text.starts_with(prefix))
}

/// Progress card texts in order: the initial card, then every edit.
fn card_texts(messages: &support::Messages, channel: u64) -> Vec<String> {
    let progress = messages.1.lock().unwrap();
    assert_eq!(
        (progress[0].0, progress[0].1.as_str()),
        (channel, "progress:start")
    );
    for (c, kind, _) in &progress[1..] {
        assert_eq!(*c, channel);
        assert_eq!(kind, "progress:edit:9001", "edits target the started card");
    }
    progress.iter().map(|(_, _, text)| text.clone()).collect()
}

#[tokio::test]
async fn live_card_shows_thoughts_and_tools_then_finalizes_before_the_answer() {
    let support::Fixture {
        temp,
        service,
        receiver,
        messages,
        thread,
        ..
    } = fixture().await;
    service.config.write().unwrap().executable = stub(temp.path(), false);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
    service
        .handle_message(&message(1, thread, "think"), Some(50))
        .await
        .unwrap();
    until("the final answer and completed card", || {
        answered(&messages, thread, "done")
            && messages
                .1
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(_, _, t)| t.starts_with("✅ AGY 작업 완료"))
    })
    .await;

    let cards = card_texts(&messages, thread);
    assert!(
        cards[0].starts_with("🧠 AGY 추론 및 작업 중… (기본 모델 · ")
            && cards[0].contains("\n💭 생각 중…\n"),
        "{cards:#?}"
    );
    assert!(
        cards
            .iter()
            .any(|c| c.contains("💭 생각 중: checking the workspace")
                && c.contains("🔧 도구 실행:\n- ⏳ read_file · README.md")),
        "a live edit shows the thought and the running tool: {cards:#?}"
    );
    // R3-M3: card transitions through explicit sending state BEFORE Discord confirms answer delivery,
    // and promotes to `✅ AGY 작업 완료` only AFTER delivery succeeds.
    assert!(
        cards.iter().any(|c| c.starts_with("📤 AGY 답변 전송 중…")),
        "expected sending state before final confirmation: {cards:#?}"
    );
    let last = cards.last().unwrap();
    assert!(
        last.starts_with("✅ AGY 작업 완료 (기본 모델 · ")
            && last.contains("도구 1회 · 생각 42 토큰)")
            && last.contains("\n- ✅ read_file · README.md"),
        "{last}"
    );
    assert!(messages.2.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    let answer_index = messages
        .0
        .lock()
        .unwrap()
        .iter()
        .position(|(_, t)| t == "done")
        .unwrap();
    assert_eq!(answer_index, messages.0.lock().unwrap().len() - 1);
    assert_eq!(
        service.store.last_result(thread).await.unwrap().unwrap().0,
        "completed"
    );
    shutdown.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_message_to_a_busy_conversation_cancels_the_turn_and_runs_it_next() {
    let support::Fixture {
        temp,
        service,
        receiver,
        messages,
        thread,
        ..
    } = fixture().await;
    service.config.write().unwrap().executable = stub(temp.path(), false);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
    service
        .handle_message(&message(1, thread, "hang"), Some(50))
        .await
        .unwrap();
    wait_for_log(temp.path(), r#""text":"hang""#).await;
    service
        .handle_message(&message(2, thread, "steered"), Some(50))
        .await
        .unwrap();
    assert!(answered(&messages, thread, worker::STEERED));
    until("the steered answer and finalized completion card", || {
        answered(&messages, thread, "첫 답변 pid=")
            && card_texts(&messages, thread)
                .last()
                .is_some_and(|c| c.starts_with("✅ AGY 작업 완료"))
    })
    .await;

    let text = log(temp.path());
    let cancel = text.find(r#""method":"session/cancel""#).expect(&text);
    let steered = text.find(r#""text":"steered""#).expect(&text);
    assert!(
        cancel < steered,
        "the first turn is cancelled first: {text}"
    );
    assert_eq!(
        text.matches(r#""method":"session/prompt""#).count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches(r#""method":"session/resume""#).count(),
        1,
        "the follow-up reuses the loaded conversation: {text}"
    );
    let cards = card_texts(&messages, thread);
    assert!(
        cards
            .iter()
            .any(|c| c.contains("🔄 방향 전환 반영 중: \"steered\"")),
        "{cards:#?}"
    );
    assert!(cards.last().unwrap().starts_with("✅ AGY 작업 완료"));
    assert_eq!(
        service.store.last_result(thread).await.unwrap().unwrap().0,
        "completed",
        "one job served both turns"
    );
    shutdown.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_steer_while_queued_keeps_the_unsent_prompt() {
    let support::Fixture {
        temp,
        service,
        receiver,
        messages,
        thread,
        ..
    } = fixture().await;
    service.config.write().unwrap().executable = stub(temp.path(), false);
    // Steer before the worker runs: the first prompt never reached the model.
    service
        .handle_message(&message(1, thread, "first"), Some(50))
        .await
        .unwrap();
    service
        .handle_message(&message(2, thread, "second"), Some(50))
        .await
        .unwrap();
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
    until("the answer", || answered(&messages, thread, "첫 답변 pid=")).await;
    let text = log(temp.path());
    assert_eq!(
        text.matches(r#""method":"session/prompt""#).count(),
        1,
        "{text}"
    );
    assert!(text.contains(r#""text":"first\n\nsecond""#), "{text}");
    shutdown.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn interim_message_streams_live_before_tools_finish_without_duplicate_final_send() {
    let support::Fixture {
        temp,
        service,
        receiver,
        messages,
        thread,
        ..
    } = fixture().await;
    service.config.write().unwrap().executable = stub(temp.path(), false);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
    service
        .handle_message(&message(1, thread, "stream"), Some(50))
        .await
        .unwrap();
    until("the final remainder after live interim stream", || {
        answered(&messages, thread, "최종 완료 보고입니다.")
    })
    .await;

    let progress = messages.1.lock().unwrap().clone();
    // Card opened first (9001) and interim speech streamed into its own message (second start).
    assert_eq!(progress[0].1, "progress:start");
    let interim_starts: Vec<&String> = progress[1..]
        .iter()
        .filter(|(_, kind, _)| kind == "progress:start")
        .map(|(_, _, text)| text)
        .collect();
    assert_eq!(
        interim_starts,
        vec!["중간 보고입니다."],
        "interim reply should stream live in its own message: {progress:#?}"
    );
    // Final idempotent send delivers ONLY the unsent final segment, never duplicating interim.
    let final_sends: Vec<String> = messages
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(c, text)| *c == thread && text != "AGY 요청을 접수했습니다.")
        .map(|(_, text)| text.clone())
        .collect();
    assert_eq!(final_sends, vec!["최종 완료 보고입니다."]);
    // Full combined text is still persisted in SQLite.
    let saved = service.store.last_result(thread).await.unwrap().unwrap();
    assert_eq!(saved.0, "completed");
    assert_eq!(saved.1, "중간 보고입니다.최종 완료 보고입니다.");
    shutdown.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn normal_off_draining_lets_already_accepted_job_complete() {
    let support::Fixture {
        temp,
        service,
        receiver,
        messages,
        thread,
        ..
    } = fixture().await;
    service.config.write().unwrap().executable = stub(temp.path(), false);
    // Accept one job, then trigger normal Off (`close_admission()` without `stop_all()`).
    service
        .handle_message(&message(1, thread, "first"), Some(50))
        .await
        .unwrap();
    service.close_admission().await;
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
    // R3-M2: the already-accepted job MUST finish cleanly instead of being cancelled.
    until("the answer after normal off", || {
        answered(&messages, thread, "첫 답변 pid=")
    })
    .await;
    let saved = service.store.last_result(thread).await.unwrap().unwrap();
    assert_eq!(saved.0, "completed");
    shutdown.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn status_command_recovers_delivery_uncertain_failed_and_pending_without_self_querying() {
    let support::Fixture {
        service,
        messages,
        thread,
        ..
    } = fixture().await;
    for (req_id, state, body, expected_visible, msg_id) in [
        (
            "job-u",
            "delivery_uncertain",
            "미확인 답변 본문 export PASSWORD=FAKEVALUE; echo ok",
            &["미확인 답변 본문 export PASSWORD=[REDACTED]; echo ok"][..],
            701_u64,
        ),
        (
            "job-f",
            "delivery_failed",
            "전송 실패 본문 $env:PASSWORD = \"FAKEVALUE\"; PASSWORD = 'FAKEVALUE' API_TOKENS=FAKEVALUE curl -ualice:FAKEVALUE --max-tokens=100",
            &["전송 실패 본문", "--max-tokens=100"][..],
            702_u64,
        ),
        (
            "job-p",
            "delivery_pending",
            "전송 대기 본문",
            &["전송 대기 본문"][..],
            703_u64,
        ),
    ] {
        service.store.claim(req_id, thread).await.unwrap();
        service.store.running(req_id, thread).await.unwrap();
        service.store.finish(req_id, state, body).await.unwrap();
        service
            .handle_message(&message(msg_id, thread, "!status"), Some(50))
            .await
            .unwrap();
        let sent = messages.0.lock().unwrap();
        let reply = sent
            .iter()
            .rev()
            .find(|(ch, _)| *ch == thread)
            .map_or("", |(_, text)| text.as_str());
        assert!(
            reply.contains(&format!("마지막 상태: {state}")),
            "expected state {state}, got: {reply}"
        );
        for visible in expected_visible {
            assert!(
                reply.contains(visible),
                "expected recovered body `{visible}`, got: {reply}"
            );
        }
        assert!(
            !reply.contains("FAKEVALUE"),
            "!status must redact secrets from recovered body: {reply}"
        );
        assert!(
            !reply.contains("마지막 상태: accepted"),
            "!status must never self-query its own row: {reply}"
        );
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "mocks server-applied stalling Create and Edit with cancellation and fallback count assertions"
)]
async fn cancelled_reconcile_retry_preserves_uncertain_record_and_prevents_duplicate_fallback() {
    use super::super::progress::{
        LiveStream, STREAM_START_DELAY, StreamOp, UNCERTAIN_RETRY_WINDOW,
    };
    use super::super::transport::{Messenger, ProgressFuture, SendFuture};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Mock a Discord server where Create/Edit ACTUALLY APPLIED on the server side BEFORE the
    // response stalled, and track fallback `send()` count explicitly (R4-M2 / Section 6).
    struct AppliedThenStallingMessenger {
        applied_creates: std::sync::Mutex<Vec<(String, usize, String)>>,
        applied_edits: std::sync::Mutex<Vec<(u64, String)>>,
        fallback_sends: AtomicUsize,
    }
    impl Messenger for AppliedThenStallingMessenger {
        fn send<'a>(&'a self, _c: u64, _k: &'a str, _t: &'a str) -> SendFuture<'a> {
            self.fallback_sends.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn send_progress_idempotent<'a>(
            &'a self,
            _c: u64,
            key: &'a str,
            idx: usize,
            text: &'a str,
        ) -> ProgressFuture<'a> {
            self.applied_creates
                .lock()
                .unwrap()
                .push((key.to_owned(), idx, text.to_owned()));
            Box::pin(std::future::pending())
        }
        fn edit_progress<'a>(&'a self, _c: u64, m: u64, text: &'a str) -> SendFuture<'a> {
            self.applied_edits
                .lock()
                .unwrap()
                .push((m, text.to_owned()));
            Box::pin(std::future::pending())
        }
    }

    let messenger = AppliedThenStallingMessenger {
        applied_creates: std::sync::Mutex::new(Vec::new()),
        applied_edits: std::sync::Mutex::new(Vec::new()),
        fallback_sends: AtomicUsize::new(0),
    };
    let t0 = std::time::Instant::now();
    let stream = std::sync::Mutex::new(LiveStream::new());
    {
        let mut guard = stream.lock().unwrap();
        guard.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"중간 답변"}}),
            t0,
        );
        let create = guard.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        guard.mark_create_inflight(&create, t0);
        guard.record_failure();
    }
    // 1. Create reconcile applied on server then stalled -> cancelled mid-flight: record MUST survive.
    let timed_out_create = tokio::time::timeout(
        Duration::from_millis(50),
        worker::reconcile_uncertain_for_test(
            &messenger,
            42,
            "req:t0",
            &stream,
            tokio::time::Instant::now() + Duration::from_secs(5),
        ),
    )
    .await;
    assert!(timed_out_create.is_err());
    assert_eq!(messenger.applied_creates.lock().unwrap().len(), 1);
    {
        let guard = stream.lock().unwrap();
        assert!(guard.has_uncertain_delivery());
        assert!(matches!(
            guard.peek_uncertain_create(std::time::Instant::now()),
            Some(StreamOp::Create { .. })
        ));
        // Even past retry window, uncertain delivery remains armed so fallback send() is NEVER called!
        assert!(
            guard
                .peek_uncertain_create(t0 + UNCERTAIN_RETRY_WINDOW + Duration::from_secs(1))
                .is_none()
        );
        assert!(guard.has_uncertain_delivery());
    }

    // 2. Edit reconcile applied on server then stalled -> cancelled mid-flight: record MUST survive.
    let stream_edit = std::sync::Mutex::new(LiveStream::new());
    {
        let mut guard = stream_edit.lock().unwrap();
        guard.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"초안"}}),
            t0,
        );
        let c = guard.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        guard.record_success(&c, Some(9100), t0 + STREAM_START_DELAY);
        guard.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":" 수정본"}}),
            t0 + Duration::from_secs(2),
        );
        let e = guard.next_op(t0 + Duration::from_secs(4), false).unwrap();
        guard.mark_edit_inflight(&e, t0 + Duration::from_secs(4));
        guard.record_failure();
    }
    let timed_out_edit = tokio::time::timeout(
        Duration::from_millis(50),
        worker::reconcile_uncertain_for_test(
            &messenger,
            42,
            "req:t1",
            &stream_edit,
            tokio::time::Instant::now() + Duration::from_secs(5),
        ),
    )
    .await;
    assert!(timed_out_edit.is_err());
    assert_eq!(messenger.applied_edits.lock().unwrap().len(), 1);
    {
        let guard = stream_edit.lock().unwrap();
        assert!(guard.has_uncertain_delivery());
        assert!(matches!(
            guard.peek_uncertain_edit(std::time::Instant::now()),
            Some(StreamOp::Edit { message: 9100, .. })
        ));
    }
    assert_eq!(
        messenger.fallback_sends.load(Ordering::SeqCst),
        0,
        "fallback send() must NEVER be invoked when Create/Edit delivery is uncertain"
    );
}

#[tokio::test]
async fn steer_during_conversation_persist_leaves_prompt_delivery_not_sent() {
    use super::super::runner::{self, PromptDelivery, PromptDeliveryState};

    let support::Fixture { temp, service, .. } = fixture().await;
    let mut cfg = service.config.read().unwrap().clone();
    cfg.executable = stub(temp.path(), false);
    let (stop_tx, stop_rx) = watch::channel(false);
    let prompt_delivery = Arc::new(PromptDeliveryState::new());
    let err = runner::execute_with_catalog_tracked(
        &cfg,
        "unsent first prompt",
        None,
        temp.path(),
        stop_rx,
        &service.processes,
        None,
        Some(Arc::clone(&prompt_delivery)),
        move |_id| {
            let stop_tx = stop_tx.clone();
            async move {
                // Steer / stop arrives right while conversation id is being persisted (R4-M5).
                let _ = stop_tx.send(true);
                Ok(())
            }
        },
        |_update| {},
    )
    .await
    .expect_err("stop during persist must return Stopped");
    assert!(matches!(err, super::super::AgyError::Stopped));
    assert_eq!(
        prompt_delivery.load(),
        PromptDelivery::NotSent,
        "prompt_delivery MUST remain NotSent when stopped before session/prompt wire send"
    );
    service.processes.cleanup_all().await.unwrap();
}

#[tokio::test]
async fn steer_registration_never_shadows_last_result_or_turns_into_interrupted() {
    let support::Fixture {
        service, thread, ..
    } = fixture().await;
    service.store.claim("real-job", thread).await.unwrap();
    service.store.running("real-job", thread).await.unwrap();
    service
        .store
        .finish("real-job", "delivery_uncertain", "preserved answer")
        .await
        .unwrap();
    // Steer registers directly as `'control'` with its generation (R4-M1).
    let inserted = service
        .store
        .call(move |s| s.claim_control_generation("steer-1", thread, 7))
        .await
        .unwrap();
    assert!(inserted);
    let last = service.store.last_result(thread).await.unwrap().unwrap();
    assert_eq!(last.0, "delivery_uncertain");
    assert_eq!(last.1, "preserved answer");
}

#[tokio::test]
async fn delivery_failure_and_timeout_update_card_and_store_without_claiming_success() {
    for (fault_mode, expected_state, expected_headline) in [
        (
            1_usize,
            "delivery_failed",
            "⚠️ AGY 답변 전송 실패 (!status 확인)",
        ),
        (
            2_usize,
            "delivery_uncertain",
            "⚠️ AGY 답변 전달 미확인 (!status 확인)",
        ),
    ] {
        let support::Fixture {
            temp,
            service,
            receiver,
            messages,
            thread,
            ..
        } = fixture().await;
        service.config.write().unwrap().executable = stub(temp.path(), false);
        messages
            .3
            .store(fault_mode, std::sync::atomic::Ordering::SeqCst);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let worker = tokio::spawn(worker::run(Arc::clone(&service), receiver, shutdown_rx));
        service
            .handle_message(&message(10, thread, "think"), Some(50))
            .await
            .unwrap();
        until("delivery failure/uncertain card update", || {
            messages
                .1
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(_, _, t)| t.starts_with(expected_headline))
        })
        .await;
        let cards = card_texts(&messages, thread);
        assert!(
            cards.iter().all(|c| !c.starts_with("✅ AGY 작업 완료")),
            "failed/uncertain delivery must NEVER show success card: {cards:#?}"
        );
        assert!(
            cards.iter().any(|c| c.starts_with("📤 AGY 답변 전송 중…")),
            "expected pending sending headline before delivery attempt: {cards:#?}"
        );
        let saved = service.store.last_result(thread).await.unwrap().unwrap();
        assert_eq!(saved.0, expected_state);
        assert_eq!(saved.1, "done");
        shutdown.send(true).unwrap();
        worker.await.unwrap().unwrap();
    }
}
