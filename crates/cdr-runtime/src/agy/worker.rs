use super::{
    Active, AgyError, AgyRuntime, Job, Result, Room,
    progress::{self, Card, LiveStream},
    rooms, runner, store,
};
use card::{TurnOutput, with_card};
use futures_util::FutureExt;
use std::sync::Arc;
use stream::{PROGRESS_FINISH_BUDGET, show_progress};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinSet,
};
use twilight_model::channel::ChannelType;

mod card;
mod stream;

#[cfg(all(test, windows))]
pub(super) use stream::reconcile_uncertain_for_test;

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
    let (model, thought_level) = store::resolve_effective_settings(&session, &config);
    let label = progress::label(model.as_deref(), thought_level.as_deref());
    with_card(service, job, *target, label).await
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
        (config.model, config.thought_level) = store::resolve_effective_settings(&session, &config);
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
