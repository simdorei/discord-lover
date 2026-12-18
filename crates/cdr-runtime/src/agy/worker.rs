use super::{
    Active, AgyError, AgyRuntime, Job, Result, Room,
    progress::{self, Card, LiveStream, StreamOp},
    rooms, runner,
    transport::Messenger,
};
use futures_util::FutureExt;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinSet,
    time::Instant,
};
use twilight_model::channel::ChannelType;

#[cfg(test)]
pub(super) struct SubmitBarrier {
    pub point: u8,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}
#[cfg(test)]
impl AgyRuntime {
    async fn submit_boundary(&self, point: u8) {
        if let Some(barrier) = &self.submit_barrier
            && barrier.point == point
        {
            barrier.entered.notify_one();
            barrier.release.notified().await;
        }
    }
}

pub(super) async fn run(
    service: Arc<AgyRuntime>,
    mut receiver: mpsc::Receiver<Job>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut failure = None;
    let mut prewarm = (!cfg!(test)).then(|| {
        let prewarm_service = Arc::clone(&service);
        let mut prewarm_shutdown = shutdown.clone();
        tokio::spawn(async move {
            if *prewarm_shutdown.borrow() {
                return;
            }
            let Ok(cfg) = prewarm_service.config() else {
                return;
            };
            tokio::select! {
                biased;
                _ = prewarm_shutdown.changed() => {}
                _ = prewarm_service.models.refresh_from_cli(&cfg.executable) => {}
            }
        })
    });
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _=shutdown.changed()=>break,
            Some(result)=tasks.join_next(),if !tasks.is_empty()=>{
                match result {Ok(Ok(()))=>{},Ok(Err(error))=>{failure=Some(error);break;},Err(_)=>{failure=Some(AgyError::Invalid("AGY execution task panicked".into()));break;}}
            }
            job=receiver.recv()=>{
                let Some(job)=job else {break;};
                let owner=Arc::clone(&service);
                tasks.spawn(async move {
                    std::panic::AssertUnwindSafe(perform(owner,job)).catch_unwind().await
                        .unwrap_or_else(|_|Err(AgyError::Invalid("AGY execution task panicked".into())))
                });
            }
        }
    }
    service.close_admission().await;
    receiver.close();
    if let Err(error) = service.stop_all() {
        failure = Some(error);
    }
    while let Ok(job) = receiver.try_recv() {
        if let Err(error) = service
            .store
            .finish(
                &job.id,
                "interrupted",
                "실행 전에 AGY가 중단되었습니다. 자동 재실행하지 않습니다.",
            )
            .await
        {
            failure = Some(error);
        }
        // Job::drop releases registration and admission even on DB failure.
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failure = Some(error),
            Err(_) => failure = Some(AgyError::CleanupUnconfirmed),
        }
    }
    if let Some(handle) = prewarm.take() {
        let _ = handle.await;
    }
    if let Err(error) = service.processes.cleanup_all().await {
        failure = Some(error);
    }
    if service.models.has_unconfirmed_cleanup() {
        failure = Some(AgyError::CleanupUnconfirmed);
    }
    failure.map_or(Ok(()), Err)
}

impl AgyRuntime {
    pub(super) async fn submit(
        &self,
        id: &str,
        origin: u64,
        room: Room,
        prompt: String,
        new: bool,
    ) -> Result<&'static str> {
        // Off takes this same lock. Timeout is uncertain, never rollback.
        let gate = self.acceptance.lock().await;
        let input_id = id
            .rsplit(':')
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(|| AgyError::Invalid("Invalid AGY input identity".into()))?;
        if !gate.open || input_id <= gate.cutoff {
            return Ok(
                "AGY 접수가 꺼져 있거나 활성화 이전 입력입니다. 준비 완료 후 새 요청을 보내 주세요.",
            );
        }
        let queue_slot = self
            .sender
            .try_reserve()
            .map_err(|_| AgyError::Invalid("AGY 실행 대기열이 가득 찼거나 닫혔습니다.".into()))?;
        let permit = self.admission.try_enter()?;
        let generation = gate.generation;
        let steerable = {
            let active = self.active()?;
            // Only a job running in this very conversation and still inside `turns()` can be steered.
            let steerable = !new
                && matches!(room, Room::Session(_))
                && active
                    .values()
                    .any(|a| a.target == Some(origin) && a.steerable);
            if !steerable
                && (active.len() >= 4
                    || active
                        .values()
                        .any(|a| a.origin == origin || a.target == Some(origin)))
            {
                return Ok(
                    "AGY 작업이 진행 중입니다. 완료 후 다시 보내거나 !stop 으로 중단해 주세요.",
                );
            }
            steerable
        };
        if steerable {
            return self.steer(id, origin, generation, prompt).await;
        }
        let owned = id.to_owned();
        #[cfg(test)]
        self.submit_boundary(0).await;
        if !self
            .store
            .call(move |store| store.claim_generation(&owned, origin, generation))
            .await?
        {
            return Ok("");
        }
        #[cfg(test)]
        self.submit_boundary(1).await;
        let (stop, stop_rx) = watch::channel(false);
        self.active()?.insert(
            id.into(),
            Active {
                origin,
                // A continuation runs in its own room from the start, so it is
                // steerable while still queued.
                target: (!new && matches!(room, Room::Session(_))).then_some(origin),
                stop,
                steerable: true,
                steer: None,
            },
        );
        #[cfg(test)]
        self.submit_boundary(2).await;
        queue_slot.send(Job {
            id: id.into(),
            origin,
            room,
            prompt,
            new,
            stop: stop_rx,
            _permit: permit,
            active: Arc::clone(&self.active),
        });
        Ok("AGY 요청을 접수했습니다.")
    }

    /// In-turn steering: a prompt sent to a busy conversation cancels the
    /// running ACP turn (`session/cancel`) and becomes its next turn.
    async fn steer(
        &self,
        id: &str,
        channel: u64,
        generation: u64,
        prompt: String,
    ) -> Result<&'static str> {
        let owned = id.to_owned();
        // R4-M1: register steer directly as `'control'` with its generation so it never
        // shadows `last_result()` or becomes `'interrupted'` on crash recovery.
        if !self
            .store
            .call(move |store| store.claim_control_generation(&owned, channel, generation))
            .await?
        {
            return Ok("");
        }
        let reply = {
            let mut active = self.active()?;
            match active
                .values_mut()
                .find(|a| a.target == Some(channel) && a.steerable)
            {
                Some(job) => {
                    job.steer = Some(match job.steer.take() {
                        Some(earlier) => format!("{earlier}\n\n{prompt}"),
                        None => prompt,
                    });
                    let _ = job.stop.send(true);
                    STEERED
                }
                None => "AGY 작업이 방금 끝났습니다. 지시사항을 다시 보내 주세요.",
            }
        };
        self.store.finish(id, "control", reply).await?;
        Ok(reply)
    }
}

pub(super) const STEERED: &str =
    "🔄 AGY 방향 전환(Steering) 접수: 현재 단계를 중단하고 새 지시사항을 반영해 이어서 실행합니다.";

/// Takes a pending steer and re-arms the job's stop signal for the next turn,
/// or closes steering when no steer is waiting. Under the `active` lock, so a
/// steer racing turn completion is never accepted and silently dropped.
fn take_steer_or_close(
    service: &AgyRuntime,
    job: &Job,
    can_continue: bool,
) -> Result<Option<String>> {
    let mut active = service.active()?;
    let Some(entry) = active.get_mut(&job.id) else {
        return Ok(None);
    };
    if can_continue && let Some(steer) = entry.steer.take() {
        entry.stop.send_replace(false);
        return Ok(Some(steer));
    }
    entry.steerable = false;
    Ok(None)
}

/// Stopped for good: a stop raised by a pending steer still runs the job.
fn stopped(service: &AgyRuntime, job: &Job) -> bool {
    *job.stop.borrow()
        && !service
            .active()
            .is_ok_and(|a| a.get(&job.id).is_some_and(|e| e.steer.is_some()))
}

const EDIT_INTERVAL: Duration = Duration::from_millis(1500);
const TYPING_INTERVAL: Duration = Duration::from_secs(7);
const PROGRESS_FINISH_BUDGET: Duration = Duration::from_millis(1500);

struct CardDeliveryTexts {
    message_id: u64,
    completed: String,
    failed: String,
    uncertain: String,
}

struct TurnOutput {
    full_text: String,
    unsent: Option<String>,
    delivery_uncertain: bool,
    card_delivery: Option<CardDeliveryTexts>,
}

async fn apply_stream_op(
    messenger: &dyn Messenger,
    target: u64,
    stream_key: &str,
    stream: &std::sync::Mutex<LiveStream>,
    op: &StreamOp,
) {
    match op {
        StreamOp::Create {
            segment_index,
            text,
            ..
        } => {
            if let Ok(mut guard) = stream.lock() {
                guard.mark_create_inflight(op, std::time::Instant::now());
            }
            match messenger
                .send_progress_idempotent(target, stream_key, *segment_index, text)
                .await
            {
                Ok(Some(id)) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_success(op, Some(id), std::time::Instant::now());
                    }
                }
                Ok(None) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.clear_uncertain_create();
                        guard.record_failure();
                    }
                }
                Err(_) => {
                    // Leave `uncertain_create` armed so reconciliation can retry with the
                    // exact same deterministic nonce before fallback (NEW-M5, R4-M2).
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_failure();
                    }
                }
            }
        }
        StreamOp::Edit { message, text, .. } => {
            if let Ok(mut guard) = stream.lock() {
                guard.mark_edit_inflight(op, std::time::Instant::now());
            }
            match messenger.edit_progress(target, *message, text).await {
                Ok(()) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_success(op, None, std::time::Instant::now());
                    }
                }
                Err(AgyError::MessageMissing(_)) => {
                    // Active live message was deleted (404): roll confirmed byte offset
                    // back to committed_end so the lost prefix is resent (M9).
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_active_deleted();
                    }
                }
                Err(_) => {
                    // Leave `uncertain_edit` armed so reconciliation re-PATCHes the exact same
                    // message ID instead of duplicating with a fallback POST (R3-M4, R4-M2).
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_failure();
                    }
                }
            }
        }
    }
}

/// Attempts once to reconcile any unconfirmed in-flight live Create (same deterministic nonce)
/// or live Edit (same message ID) before `deadline`.
/// R4-M2: NEVER removes the uncertain record before the network request completes, so outer
/// `select!` cancellation mid-retry preserves the record and blocks duplicate fallback POSTs.
#[cfg(all(test, windows))]
pub(super) async fn reconcile_uncertain_for_test(
    messenger: &dyn Messenger,
    target: u64,
    stream_key: &str,
    stream: &std::sync::Mutex<LiveStream>,
    deadline: Instant,
) -> Result<()> {
    reconcile_uncertain_once(messenger, target, stream_key, stream, deadline).await
}

async fn reconcile_uncertain_once(
    messenger: &dyn Messenger,
    target: u64,
    stream_key: &str,
    stream: &std::sync::Mutex<LiveStream>,
    deadline: Instant,
) -> Result<()> {
    let now = std::time::Instant::now();
    let peek_create = stream
        .lock()
        .ok()
        .and_then(|guard| guard.peek_uncertain_create(now));
    if let Some(uncertain) = peek_create {
        if Instant::now() >= deadline {
            return Err(AgyError::Discord(
                "AGY live stream create outcome unconfirmed; result remains in the AGY store"
                    .into(),
            ));
        }
        if let StreamOp::Create {
            segment_index,
            ref text,
            ..
        } = uncertain
        {
            match tokio::time::timeout_at(
                deadline,
                messenger.send_progress_idempotent(target, stream_key, segment_index, text),
            )
            .await
            {
                Ok(Ok(Some(id))) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_success(&uncertain, Some(id), std::time::Instant::now());
                    }
                }
                Ok(Ok(None)) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.clear_uncertain_create();
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    return Err(AgyError::Discord(
                        "AGY live stream create outcome unconfirmed; result remains in the AGY store"
                            .into(),
                    ));
                }
            }
        }
    }
    let now_edit = std::time::Instant::now();
    let peek_edit = stream
        .lock()
        .ok()
        .and_then(|guard| guard.peek_uncertain_edit(now_edit));
    if let Some(uncertain) = peek_edit {
        if Instant::now() >= deadline {
            return Err(AgyError::Discord(
                "AGY live stream edit outcome unconfirmed; result remains in the AGY store".into(),
            ));
        }
        if let StreamOp::Edit {
            message, ref text, ..
        } = uncertain
        {
            match tokio::time::timeout_at(deadline, messenger.edit_progress(target, message, text))
                .await
            {
                Ok(Ok(())) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_success(&uncertain, None, std::time::Instant::now());
                    }
                }
                Ok(Err(AgyError::MessageMissing(_))) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_active_deleted();
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    return Err(AgyError::Discord(
                        "AGY live stream edit outcome unconfirmed; result remains in the AGY store"
                            .into(),
                    ));
                }
            }
        }
    }
    if stream
        .lock()
        .is_ok_and(|guard| guard.has_uncertain_delivery())
    {
        return Err(AgyError::Discord(
            "AGY live stream uncertain delivery retry window expired; result remains in the AGY store"
                .into(),
        ));
    }
    Ok(())
}

async fn flush_stream_final(
    messenger: &dyn Messenger,
    target: u64,
    stream_key: &str,
    stream: &std::sync::Mutex<LiveStream>,
    deadline: Instant,
) -> Result<()> {
    reconcile_uncertain_once(messenger, target, stream_key, stream, deadline).await?;
    while Instant::now() < deadline {
        let Some(op) = stream
            .lock()
            .ok()
            .and_then(|mut guard| guard.next_op(std::time::Instant::now(), true))
        else {
            break;
        };
        if tokio::time::timeout_at(
            deadline,
            apply_stream_op(messenger, target, stream_key, stream, &op),
        )
        .await
        .is_err()
        {
            break;
        }
    }
    if stream
        .lock()
        .is_ok_and(|guard| guard.has_uncertain_delivery())
    {
        return Err(AgyError::Discord(
            "AGY live stream delivery remained unconfirmed at teardown".into(),
        ));
    }
    Ok(())
}

/// Rate-limited live card edits, live speech streaming, and typing indicator
/// for one running turn; exits cleanly once `done` is signalled so in-flight
/// Discord message creates/edits are never cancelled mid-flight.
#[allow(
    clippy::too_many_arguments,
    reason = "explicit turn display state keeps progress and streaming testable without Arc boilerplate"
)]
async fn show_progress(
    messenger: &dyn Messenger,
    target: u64,
    stream_key: &str,
    message: Option<u64>,
    card: &std::sync::Mutex<Card>,
    stream: &std::sync::Mutex<LiveStream>,
    card_changed: &Notify,
    stream_changed: &Notify,
    mut done: watch::Receiver<bool>,
) {
    if *done.borrow() {
        return;
    }
    tokio::select! {
        biased;
        _ = done.changed() => return,
        _ = messenger.trigger_typing(target) => {}
    }
    let mut typing = tokio::time::interval_at(Instant::now() + TYPING_INTERVAL, TYPING_INTERVAL);
    let mut last_card_edit: Option<Instant> = None;
    let mut last_stream_edit: Option<std::time::Instant> = None;
    let mut card_dirty = false;
    loop {
        if *done.borrow() {
            break;
        }
        // The first card change is shown at once, later ones at most every 1.5s.
        let card_due = last_card_edit.map_or_else(Instant::now, |at| at + EDIT_INTERVAL);
        let stream_due = stream
            .lock()
            .ok()
            .and_then(|s| s.next_wake(last_stream_edit, EDIT_INTERVAL))
            .map(Instant::from_std);
        tokio::select! {
            biased;
            _ = done.changed() => break,
            () = card_changed.notified(), if !card_dirty => card_dirty = true,
            () = stream_changed.notified() => {}
            () = tokio::time::sleep_until(stream_due.unwrap_or_else(Instant::now)), if stream_due.is_some() => {
                // Reconcile uncertain Create/Edit mid-turn while Discord's nonce window is still active (NEW-M5, R3-M3, R4-M2).
                if stream
                    .lock()
                    .is_ok_and(|s| s.has_retryable_uncertain_delivery(std::time::Instant::now()))
                {
                    let _ = reconcile_uncertain_once(
                        messenger,
                        target,
                        stream_key,
                        stream,
                        Instant::now() + Duration::from_secs(3),
                    )
                    .await;
                    last_stream_edit = Some(std::time::Instant::now());
                } else {
                    let op = stream.lock().ok().and_then(|mut s| s.next_op(std::time::Instant::now(), false));
                    if let Some(op) = op {
                        apply_stream_op(messenger, target, stream_key, stream, &op).await;
                        last_stream_edit = Some(std::time::Instant::now());
                    }
                }
            }
            () = tokio::time::sleep_until(card_due), if card_dirty && message.is_some() => {
                let text = card.lock().map(|c| c.running()).unwrap_or_default();
                if let Some(message) = message {
                    let _ = messenger.edit_progress(target, message, &text).await;
                }
                last_card_edit = Some(Instant::now());
                card_dirty = false;
            }
            _ = typing.tick() => {
                tokio::select! {
                    biased;
                    _ = done.changed() => break,
                    _ = messenger.trigger_typing(target) => {}
                }
                // Also refreshes the elapsed & tool timers on a quiet turn.
                card_dirty = true;
            }
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "coordinates store persistence, process cleanup, idempotent delivery, and post-delivery card confirmation"
)]
async fn perform(service: Arc<AgyRuntime>, job: Job) -> Result<()> {
    let mut target = job.origin;
    let outcome = execute(&service, &job, &mut target).await;
    let (pre_send_state, post_send_state, text, to_send, card_delivery, execution_error) =
        match outcome {
            Ok(TurnOutput {
                full_text,
                unsent,
                delivery_uncertain,
                card_delivery,
            }) => {
                if delivery_uncertain {
                    (
                        "delivery_uncertain",
                        "delivery_uncertain",
                        full_text,
                        None,
                        None,
                        None,
                    )
                } else if unsent.is_some() {
                    // R3-M3: persist `delivery_pending` BEFORE Discord delivery and promote to
                    // `completed` ONLY after Discord confirms delivery!
                    (
                        "delivery_pending",
                        "completed",
                        full_text,
                        unsent,
                        card_delivery,
                        None,
                    )
                } else {
                    ("completed", "completed", full_text, None, None, None)
                }
            }
            Err(error) => {
                if (target != job.origin || matches!(job.room, Room::Session(_)))
                    && let Err(save) = service.store.block_unbound_session(target).await
                {
                    eprintln!(
                        "agy_unbound_session_save_failed request={} error={save}",
                        job.id
                    );
                }
                let state = if matches!(error, AgyError::Stopped) {
                    "stopped"
                } else {
                    "failed"
                };
                let formatted = format!("AGY: {error}");
                (
                    state,
                    state,
                    formatted.clone(),
                    Some(formatted),
                    None,
                    Some(error),
                )
            }
        };
    let saved = service.store.finish(&job.id, pre_send_state, &text).await;
    let cleaned = service.processes.cleanup(&job.id).await;
    cleaned?;
    saved?;
    if let Some(outbound) = to_send {
        let safe_outbound = progress::redact_sensitive_text(&outbound);
        match service
            .messenger
            .send(target, &format!("{}:result", job.id), &safe_outbound)
            .await
        {
            Ok(()) => {
                if post_send_state != pre_send_state {
                    service
                        .store
                        .finish(&job.id, post_send_state, &text)
                        .await?;
                }
                if let Some(card) = card_delivery {
                    let _ = tokio::time::timeout(
                        PROGRESS_FINISH_BUDGET,
                        service
                            .messenger
                            .edit_progress(target, card.message_id, &card.completed),
                    )
                    .await;
                }
            }
            Err(error) => {
                let is_uncertain = matches!(error, AgyError::DiscordUncertain(_));
                let fail_state = if is_uncertain {
                    "delivery_uncertain"
                } else {
                    "delivery_failed"
                };
                let saved = service.store.finish(&job.id, fail_state, &text).await;
                eprintln!(
                    "agy_response_delivery_failed request={} channel={target} state={fail_state} error={error}",
                    job.id
                );
                if let Some(card) = card_delivery {
                    let headline_text = if is_uncertain {
                        &card.uncertain
                    } else {
                        &card.failed
                    };
                    let _ = tokio::time::timeout(
                        PROGRESS_FINISH_BUDGET,
                        service
                            .messenger
                            .edit_progress(target, card.message_id, headline_text),
                    )
                    .await;
                }
                saved?;
            }
        }
    }
    if matches!(execution_error, Some(AgyError::CleanupUnconfirmed)) {
        return Err(AgyError::CleanupUnconfirmed);
    }
    Ok(())
}

async fn execute(service: &AgyRuntime, job: &Job, target: &mut u64) -> Result<TurnOutput> {
    if stopped(service, job) {
        return Err(AgyError::Stopped);
    }
    let project_name = match &job.room {
        Room::Project(name) => name.clone(),
        Room::Session(channel) => {
            service
                .store
                .session(*channel)
                .await?
                .ok_or_else(|| AgyError::Invalid("AGY session missing".into()))?
                .project
        }
        Room::Unsupported => return Err(AgyError::Invalid("unconfigured AGY room".into())),
    };
    let config = service.config()?;
    let project = config
        .projects
        .iter()
        .find(|p| p.name == project_name)
        .ok_or_else(|| AgyError::Invalid("AGY project is no longer configured".into()))?;
    let parent = service
        .rooms
        .project(&project_name)?
        .ok_or_else(|| AgyError::Invalid("AGY project room is not registered".into()))?;
    if job.new || matches!(job.room, Room::Project(_)) {
        *target = create_thread(service, job, project, parent).await?;
    }
    let session = service
        .store
        .session(*target)
        .await?
        .ok_or_else(|| AgyError::Invalid("AGY session missing".into()))?;
    if session.blocked {
        return Err(AgyError::Invalid(
            "이전 실행의 대화 번호를 확인할 수 없습니다. 기존 대화는 자동 재생하지 않습니다."
                .into(),
        ));
    }
    rooms::unowned_async(&service.store, &service.mirror_db, *target).await?;
    let channel = service
        .remote
        .channel(*target)
        .await?
        .ok_or_else(|| AgyError::Invalid("AGY conversation channel is missing".into()))?;
    rooms::validate(
        &channel,
        service.guild,
        Some(parent),
        ChannelType::PublicThread,
    )?;
    if let Some(active) = service.active()?.get_mut(&job.id) {
        active.target = Some(*target);
    }
    service.store.running(&job.id, *target).await?;
    if stopped(service, job) {
        return Err(AgyError::Stopped);
    }
    if *target != job.origin {
        service
            .messenger
            .send(
                job.origin,
                &format!("{}:room", job.id),
                &format!("AGY 대화: <#{}>", *target),
            )
            .await?;
    }
    let (model, thought_level) =
        super::ingress::settings::resolve_effective_settings(&session, &config);
    let label = progress::label(model.as_deref(), thought_level.as_deref());
    with_card(service, job, *target, label).await
}

/// Resolves only when the job is genuinely stopped (`!stop` or immediate `stop_all`),
/// NOT when `job.stop` was raised for a queued in-turn steer or when normal Off merely
/// closed new admissions (`draining = true`, R3-M2).
async fn wait_true_stop(service: &AgyRuntime, job: &Job, stop_rx: &mut watch::Receiver<bool>) {
    loop {
        if stopped(service, job) {
            return;
        }
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

/// Opens the live status card, runs the turns, then leaves the card final.
#[allow(
    clippy::too_many_lines,
    reason = "initial card deadline, turn execution, stream-first teardown, and final card edit share one bounded sequence"
)]
async fn with_card(
    service: &AgyRuntime,
    job: &Job,
    target: u64,
    label: String,
) -> Result<TurnOutput> {
    let card = std::sync::Mutex::new(Card::new(label));
    let initial = card.lock().map(|c| c.running()).unwrap_or_default();
    let mut stop_rx = job.stop.clone();
    if stopped(service, job) {
        return Err(AgyError::Stopped);
    }
    // R3-M2: normal Off closes admission (`draining=true`) but lets already-accepted jobs
    // finish cleanly; skip initial UI card POST when draining instead of cancelling the job.
    // M10: bound initial idempotent card POST + fallback under ONE 3s deadline with stop watch
    // and track uncertain initial card creation so teardown can recover its ID instead of orphaning it.
    let card_key = format!("{}:card", job.id);
    let mut card_uncertain = false;
    let mut card_started: Option<std::time::Instant> = None;
    let mut stopped_during_card_init = false;
    let mut message = if service.draining.load(Ordering::Acquire) {
        None
    } else {
        card_started = Some(std::time::Instant::now());
        let initial_deadline = Instant::now() + Duration::from_secs(3);
        let initial_post = tokio::select! {
            biased;
            () = wait_true_stop(service, job, &mut stop_rx) => None,
            res = tokio::time::timeout_at(
                initial_deadline,
                service
                    .messenger
                    .send_progress_idempotent(target, &card_key, 0, &initial),
            ) => Some(res),
        };
        match initial_post {
            None => {
                // M10: initial POST may already have been applied on Discord right when stop
                // arrived; preserve `card_uncertain` so bounded teardown can recover and finalize it.
                card_uncertain = true;
                stopped_during_card_init = true;
                None
            }
            Some(Ok(Ok(Some(message)))) => Some(message),
            Some(Ok(Ok(None))) => {
                // Messenger explicitly doesn't support live cards: send idempotent start notice
                // within the SAME 3s deadline and stop watch (M10).
                if !service.draining.load(Ordering::Acquire) && Instant::now() < initial_deadline {
                    let start_key = format!("{}:start", job.id);
                    let fallback = tokio::select! {
                        biased;
                        () = wait_true_stop(service, job, &mut stop_rx) => None,
                        res = tokio::time::timeout_at(
                            initial_deadline,
                            service.messenger.send(target, &start_key, &initial),
                        ) => Some(res),
                    };
                    if fallback.is_none() {
                        return Err(AgyError::Stopped);
                    }
                }
                None
            }
            Some(_) => {
                // Timed out or errored mid-flight: try once more with the same deterministic nonce
                // within the remaining initial_deadline, otherwise mark `card_uncertain` for teardown.
                if Instant::now() < initial_deadline {
                    let retry = tokio::select! {
                        biased;
                        () = wait_true_stop(service, job, &mut stop_rx) => None,
                        res = tokio::time::timeout_at(
                            initial_deadline,
                            service
                                .messenger
                                .send_progress_idempotent(target, &card_key, 0, &initial),
                        ) => Some(res),
                    };
                    match retry {
                        None => {
                            card_uncertain = true;
                            stopped_during_card_init = true;
                            None
                        }
                        Some(Ok(Ok(Some(recovered)))) => Some(recovered),
                        Some(Ok(Ok(None))) => None,
                        Some(_) => {
                            card_uncertain = true;
                            None
                        }
                    }
                } else {
                    card_uncertain = true;
                    None
                }
            }
        }
    };
    let outcome = if stopped_during_card_init {
        Err(AgyError::Stopped)
    } else {
        turns(service, job, target, &card, message).await
    };
    // Share ONE short teardown deadline across stream confirmation (FIRST, R3-M3) and
    // final card PATCH so slow Discord UI requests never push shutdown past 5s (M10).
    let ui_deadline = Instant::now() + PROGRESS_FINISH_BUDGET;
    let mut final_outcome = match outcome {
        Ok((full_text, stream, stream_key)) => {
            if let Ok(mut live) = stream.lock() {
                live.apply_final_text(&full_text);
            }
            if let Err(error) = flush_stream_final(
                service.messenger.as_ref(),
                target,
                &stream_key,
                &stream,
                ui_deadline,
            )
            .await
            {
                eprintln!(
                    "agy_live_stream_final_flush_unconfirmed request={} error={error}",
                    job.id
                );
                // R3-M3 / NEW-M5 / R3-M4: do NOT resend under a second nonce when Create/Edit
                // outcome is unconfirmed; mark `delivery_uncertain` so `!status` can recover it.
                Ok(TurnOutput {
                    full_text,
                    unsent: None,
                    delivery_uncertain: true,
                    card_delivery: None,
                })
            } else {
                let (unsent, delivery_uncertain) = stream.lock().ok().map_or_else(
                    || (Some(progress::redact_sensitive_text(&full_text)), false),
                    |s| {
                        if s.has_uncertain_delivery() {
                            (None, true)
                        } else {
                            (s.remaining_unsent(&full_text), false)
                        }
                    },
                );
                Ok(TurnOutput {
                    full_text,
                    unsent,
                    delivery_uncertain,
                    card_delivery: None,
                })
            }
        }
        Err(error) => Err(error),
    };
    let can_retry_card_nonce =
        card_started.is_some_and(|started| started.elapsed() < progress::UNCERTAIN_RETRY_WINDOW);
    if (message.is_some() || (card_uncertain && can_retry_card_nonce))
        && Instant::now() < ui_deadline
    {
        let headline = match &final_outcome {
            Ok(TurnOutput {
                delivery_uncertain: true,
                ..
            }) => "⚠️ AGY 답변 전달 미확인 (!status 확인)",
            // R3-M3: when fallback delivery is still pending, show sending state BEFORE `send()`
            // and promote to `✅ AGY 작업 완료` ONLY after Discord confirms delivery in `perform()`.
            Ok(TurnOutput {
                unsent: Some(_), ..
            }) => "📤 AGY 답변 전송 중…",
            Ok(_) => "✅ AGY 작업 완료",
            Err(AgyError::Stopped) => "⏹️ AGY 작업 중단됨",
            Err(_) => "⚠️ AGY 작업 실패",
        };
        let text = card
            .lock()
            .map(|c| c.finished(headline))
            .unwrap_or_default();
        // M10: if the initial progress POST timed out or raced stop, resolve the exact same
        // deterministic nonce ONCE strictly inside Discord's 2-minute `enforce_nonce` window.
        if message.is_none()
            && card_uncertain
            && can_retry_card_nonce
            && let Ok(Ok(Some(recovered))) = tokio::time::timeout_at(
                ui_deadline,
                service
                    .messenger
                    .send_progress_idempotent(target, &card_key, 0, &text),
            )
            .await
        {
            message = Some(recovered);
        }
        if let Some(msg_id) = message
            && Instant::now() < ui_deadline
        {
            let edit_result = tokio::time::timeout_at(
                ui_deadline,
                service.messenger.edit_progress(target, msg_id, &text),
            )
            .await
            .unwrap_or_else(|_| {
                Err(AgyError::Discord(
                    "progress final edit exceeded teardown deadline".into(),
                ))
            });
            if let Err(error) = edit_result {
                eprintln!(
                    "agy_progress_final_edit_failed request={} error={error}",
                    job.id
                );
            }
        }
    }
    if let Ok(ref mut out) = final_outcome
        && out.unsent.is_some()
        && let Some(msg_id) = message
        && let Ok(c) = card.lock()
    {
        out.card_delivery = Some(CardDeliveryTexts {
            message_id: msg_id,
            completed: c.finished("✅ AGY 작업 완료"),
            failed: c.finished("⚠️ AGY 답변 전송 실패 (!status 확인)"),
            uncertain: c.finished("⚠️ AGY 답변 전달 미확인 (!status 확인)"),
        });
    }
    final_outcome
}

/// Runs the job's turn, then each steered follow-up on the same conversation.
#[allow(
    clippy::too_many_lines,
    reason = "turn loop coordinates ACP execution, bounded progress UI teardown, and steer continuity"
)]
async fn turns(
    service: &AgyRuntime,
    job: &Job,
    target: u64,
    card: &std::sync::Mutex<Card>,
    message: Option<u64>,
) -> Result<(String, std::sync::Mutex<LiveStream>, String)> {
    let mut prompt = job.prompt.clone();
    let mut turn_index: usize = 0;
    loop {
        let card_changed = Notify::new();
        let stream_changed = Notify::new();
        let stream = std::sync::Mutex::new(LiveStream::new());
        let stream_key = format!("{}:t{turn_index}", job.id);
        turn_index = turn_index.saturating_add(1);
        // Re-read per turn: a steer may follow a `!model` or the first turn's
        // newly persisted conversation id.
        let session = service
            .store
            .session(target)
            .await?
            .ok_or_else(|| AgyError::Invalid("AGY session missing".into()))?;
        let mut config = service.config()?;
        (config.model, config.thought_level) =
            super::ingress::settings::resolve_effective_settings(&session, &config);
        if let Ok(mut card) = card.lock() {
            card.label = progress::label(config.model.as_deref(), config.thought_level.as_deref());
        }
        // R4-M5: track exact ACP stdin wire-delivery state (`NotSent` / `Unknown` / `Written`)
        // via writer `oneshot` flush confirmation so queued vs partial vs written prompts are
        // distinguished cleanly on steer/cancel.
        let prompt_delivery = Arc::new(runner::PromptDeliveryState::new());
        let database = service.store.clone();
        let run = runner::execute_with_catalog_tracked(
            &config,
            &prompt,
            session.conversation.as_deref(),
            &session.cwd,
            job.stop.clone(),
            &service.processes,
            Some(&service.models),
            Some(Arc::clone(&prompt_delivery)),
            move |id| {
                let database = database.clone();
                async move { database.save_conversation(target, &id).await }
            },
            |update| {
                if card.lock().is_ok_and(|mut c| c.apply(update)) {
                    card_changed.notify_one();
                }
                if stream
                    .lock()
                    .is_ok_and(|mut s| s.apply(update, std::time::Instant::now()))
                {
                    stream_changed.notify_one();
                }
            },
        );
        let (done_tx, done_rx) = watch::channel(false);
        let mut progress_done = done_rx.clone();
        let (outcome, ()) = tokio::join!(
            async {
                let outcome = run.await;
                done_tx.send_replace(true);
                outcome
            },
            async {
                let progress = show_progress(
                    service.messenger.as_ref(),
                    target,
                    &stream_key,
                    message,
                    card,
                    &stream,
                    &card_changed,
                    &stream_changed,
                    done_rx,
                );
                // Bound progress UI teardown independently after ACP finishes so slow
                // Discord HTTP never blocks AGY shutdown into FaultedBlocked (M10).
                tokio::pin!(progress);
                tokio::select! {
                    () = &mut progress => {}
                    () = async {
                        while !*progress_done.borrow() {
                            if progress_done.changed().await.is_err() {
                                break;
                            }
                        }
                        tokio::time::sleep(PROGRESS_FINISH_BUDGET).await;
                    } => {}
                }
            },
        );
        let can_continue = matches!(outcome, Ok(_) | Err(AgyError::Stopped));
        let Some(steer) = take_steer_or_close(service, job, can_continue)? else {
            return outcome.map(|text| (text, stream, stream_key));
        };
        let text = card.lock().map_or_else(
            |_| String::new(),
            |mut c| {
                c.steer(&steer);
                c.running()
            },
        );
        prompt = match prompt_delivery.load() {
            runner::PromptDelivery::Written => steer,
            runner::PromptDelivery::NotSent => {
                // Confirmed never written to ACP stdin: safely combine with steer.
                format!("{prompt}\n\n{steer}")
            }
            runner::PromptDelivery::Unknown => {
                // Partial/unconfirmed stdin write: refuse silent drop AND silent duplication (R4-M5).
                return Err(AgyError::Protocol(
                    "이전 AGY 프롬프트의 송신 완료 여부를 확인할 수 없어 자동 방향 전환을 중단했습니다. 상태를 확인한 뒤 다시 지시해 주세요."
                        .into(),
                ));
            }
        };
        if let Some(message) = message {
            let _ = tokio::time::timeout(
                PROGRESS_FINISH_BUDGET,
                service.messenger.edit_progress(target, message, &text),
            )
            .await;
        }
    }
}

pub(super) async fn create_thread(
    service: &AgyRuntime,
    job: &Job,
    project: &super::config::Project,
    parent: u64,
) -> Result<u64> {
    let _custody = Arc::clone(&service.ownership.coordination)
        .lock_owned()
        .await;
    let receipt = format!("thread:{}", job.id);
    service.ownership.creation_pending(&receipt)?;
    service
        .store
        .begin_container(&receipt, Some(parent), "PublicThread")
        .await?;
    let title: String = job
        .prompt
        .lines()
        .next()
        .unwrap_or("AGY")
        .chars()
        .filter(|c| !c.is_control())
        .take(90)
        .collect();
    let channel = service
        .remote
        .create(
            service.guild,
            Some(parent),
            ChannelType::PublicThread,
            &title,
            None,
        )
        .await?;
    service.ownership.remember(channel.id, channel.parent_id)?;
    service
        .store
        .confirm_container(&receipt, channel.id)
        .await?;
    rooms::validate(
        &channel,
        service.guild,
        Some(parent),
        ChannelType::PublicThread,
    )?;
    rooms::unowned_async(&service.store, &service.mirror_db, channel.id).await?;
    service
        .store
        .create_session(channel.id, &project.name, &project.cwd)
        .await?;
    if let Some(active) = service.active()?.get_mut(&job.id) {
        active.target = Some(channel.id);
    }
    service.rooms.remember_session(channel.id)?;
    service.ownership.observe_remote(&channel)?;
    service.ownership.creations_settled(&receipt)?;
    Ok(channel.id)
}
