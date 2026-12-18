//! Live progress-card lifecycle: bounded initial POST, stream-first teardown, and final card edit.
use super::{
    stopped,
    stream::{PROGRESS_FINISH_BUDGET, flush_stream_final},
    turns,
};
use crate::agy::{
    AgyError, AgyRuntime, Job, Result,
    progress::{self, Card},
};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::{sync::watch, time::Instant};

pub(super) struct CardDeliveryTexts {
    pub(super) message_id: u64,
    pub(super) completed: String,
    pub(super) failed: String,
    pub(super) uncertain: String,
}

pub(super) struct TurnOutput {
    pub(super) full_text: String,
    pub(super) unsent: Option<String>,
    pub(super) delivery_uncertain: bool,
    pub(super) card_delivery: Option<CardDeliveryTexts>,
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
pub(super) async fn with_card(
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
