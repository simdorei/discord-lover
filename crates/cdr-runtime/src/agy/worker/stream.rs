//! Live Discord stream updates, uncertain-delivery reconciliation, and typing loop for one turn.
use crate::agy::{
    AgyError, Result,
    progress::{Card, LiveStream, StreamOp},
    transport::Messenger,
};
use std::time::Duration;
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

const EDIT_INTERVAL: Duration = Duration::from_millis(1500);
const TYPING_INTERVAL: Duration = Duration::from_secs(7);
pub(super) const PROGRESS_FINISH_BUDGET: Duration = Duration::from_millis(1500);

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
pub(in crate::agy) async fn reconcile_uncertain_for_test(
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

pub(super) async fn flush_stream_final(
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
pub(super) async fn show_progress(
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
