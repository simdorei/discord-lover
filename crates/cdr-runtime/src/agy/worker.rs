use super::{
    Active, AgyError, AgyRuntime, Job, Result, Room,
    progress::{self, Card, LiveStream, StreamOp},
    rooms, runner,
    transport::Messenger,
};
use futures_util::FutureExt;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
        if !self
            .store
            .call(move |store| store.claim_generation(&owned, channel, generation))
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

struct TurnOutput {
    full_text: String,
    unsent: Option<String>,
}

async fn apply_stream_op(
    messenger: &dyn Messenger,
    target: u64,
    stream: &std::sync::Mutex<LiveStream>,
    op: &StreamOp,
) {
    let succeeded = match op {
        StreamOp::Create { text, .. } => match messenger.send_progress(target, text).await {
            Ok(Some(id)) => {
                if let Ok(mut guard) = stream.lock() {
                    guard.record_success(op, Some(id), std::time::Instant::now());
                }
                true
            }
            _ => false,
        },
        StreamOp::Edit { message, text, .. } => {
            match messenger.edit_progress(target, *message, text).await {
                Ok(()) => {
                    if let Ok(mut guard) = stream.lock() {
                        guard.record_success(op, None, std::time::Instant::now());
                    }
                    true
                }
                Err(_) => false,
            }
        }
    };
    if !succeeded && let Ok(mut guard) = stream.lock() {
        guard.record_failure();
    }
}

async fn flush_stream_final(
    messenger: &dyn Messenger,
    target: u64,
    stream: &std::sync::Mutex<LiveStream>,
) {
    while let Some(op) = stream
        .lock()
        .ok()
        .and_then(|mut guard| guard.next_op(std::time::Instant::now(), true))
    {
        apply_stream_op(messenger, target, stream, &op).await;
    }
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
                let op = stream.lock().ok().and_then(|mut s| s.next_op(std::time::Instant::now(), false));
                if let Some(op) = op {
                    apply_stream_op(messenger, target, stream, &op).await;
                    last_stream_edit = Some(std::time::Instant::now());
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

async fn perform(service: Arc<AgyRuntime>, job: Job) -> Result<()> {
    let mut target = job.origin;
    let outcome = execute(&service, &job, &mut target).await;
    let (state, text, to_send, execution_error) = match outcome {
        Ok(TurnOutput { full_text, unsent }) => ("completed", full_text, unsent, None),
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
            (state, formatted.clone(), Some(formatted), Some(error))
        }
    };
    let saved = service.store.finish(&job.id, state, &text).await;
    let cleaned = service.processes.cleanup(&job.id).await;
    cleaned?;
    saved?;
    if let Some(outbound) = to_send
        && let Err(error) = service
            .messenger
            .send(target, &format!("{}:result", job.id), &outbound)
            .await
    {
        let saved = service
            .store
            .finish(&job.id, "delivery_failed", &text)
            .await;
        eprintln!(
            "agy_response_delivery_failed request={} channel={target} error={error}",
            job.id
        );
        saved?;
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
    let label = progress::label(
        session.model.as_deref().or(config.model.as_deref()),
        config.thought_level.as_deref(),
    );
    with_card(service, job, *target, label).await
}

/// Opens the live status card, runs the turns, then leaves the card final.
async fn with_card(
    service: &AgyRuntime,
    job: &Job,
    target: u64,
    label: String,
) -> Result<TurnOutput> {
    let card = std::sync::Mutex::new(Card::new(label));
    let initial = card.lock().map(|c| c.running()).unwrap_or_default();
    let message = if let Ok(Some(message)) = service.messenger.send_progress(target, &initial).await
    {
        Some(message)
    } else {
        service
            .messenger
            .send(target, &format!("{}:start", job.id), &initial)
            .await?;
        None
    };
    let outcome = turns(service, job, target, &card, message).await;
    if let Some(message) = message {
        let headline = match &outcome {
            Ok(_) => "✅ AGY 작업 완료",
            Err(AgyError::Stopped) => "⏹️ AGY 작업 중단됨",
            Err(_) => "⚠️ AGY 작업 실패",
        };
        let text = card
            .lock()
            .map(|c| c.finished(headline))
            .unwrap_or_default();
        let final_edit = service.messenger.edit_progress(target, message, &text);
        let edit_result = if service.draining.load(Ordering::Acquire) || stopped(service, job) {
            tokio::time::timeout(PROGRESS_FINISH_BUDGET, final_edit)
                .await
                .unwrap_or_else(|_| Err(AgyError::Discord("progress final edit timed out during drain".into())))
        } else {
            final_edit.await
        };
        if let Err(error) = edit_result {
            eprintln!(
                "agy_progress_final_edit_failed request={} error={error}",
                job.id
            );
        }
    }
    match outcome {
        Ok((full_text, stream)) => {
            flush_stream_final(service.messenger.as_ref(), target, &stream).await;
            let unsent = stream.lock().ok().map_or_else(
                || Some(full_text.clone()),
                |s| s.remaining_unsent(&full_text).map(str::to_owned),
            );
            Ok(TurnOutput { full_text, unsent })
        }
        Err(error) => Err(error),
    }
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
) -> Result<(String, std::sync::Mutex<LiveStream>)> {
    let mut prompt = job.prompt.clone();
    loop {
        let card_changed = Notify::new();
        let stream_changed = Notify::new();
        let stream = std::sync::Mutex::new(LiveStream::new());
        // Re-read per turn: a steer may follow a `!model` or the first turn's
        // newly persisted conversation id.
        let session = service
            .store
            .session(target)
            .await?
            .ok_or_else(|| AgyError::Invalid("AGY session missing".into()))?;
        let mut config = service.config()?;
        if session.model.is_some() {
            config.model = session.model;
        }
        if let Ok(mut card) = card.lock() {
            card.label = progress::label(config.model.as_deref(), config.thought_level.as_deref());
        }
        let persisted = AtomicBool::new(false);
        let flag = &persisted;
        let database = service.store.clone();
        let run = runner::execute_with_catalog(
            &config,
            &prompt,
            session.conversation.as_deref(),
            &session.cwd,
            job.stop.clone(),
            &service.processes,
            Some(&service.models),
            move |id| {
                flag.store(true, Ordering::Release);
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
            return outcome.map(|text| (text, stream));
        };
        let text = card.lock().map_or_else(
            |_| String::new(),
            |mut c| {
                c.steer(&steer);
                c.running()
            },
        );
        // ponytail: "persisted" is set just before the prompt is sent, so a stop
        // landing in that instant can still drop the earlier prompt.
        prompt = if persisted.load(Ordering::Acquire) {
            steer
        } else {
            // The cancelled turn never reached the model: keep its prompt.
            format!("{prompt}\n\n{steer}")
        };
        if let Some(message) = message {
            let _ = service
                .messenger
                .edit_progress(target, message, &text)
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
