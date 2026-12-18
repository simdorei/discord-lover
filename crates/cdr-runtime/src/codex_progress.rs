//! Independent best-effort live progress card worker for Discord-originated Codex turns.
//! Subscribes to `ResidentAppServer` notifications without touching `completion_worker`,
//! `delivery_outbox`, `commentary_outbox`, or `session_mirror`.
use crate::{progress_card::Card, redaction::redact_sensitive_text};
use cdr_app_server::{
    Notification, ResidentAppServer, ResidentNotificationEvent, extract_thread_id, extract_turn_id,
    outcomes::{TurnStatus, parse_turn_completion},
};
use cdr_store::{
    dead_generation,
    queue::{QueueJobState, StoredQueueJob, list},
};
use futures_util::FutureExt;
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{broadcast, watch},
    time::{Instant, MissedTickBehavior},
};
use twilight_http::{Client, error::ErrorType};
use twilight_model::{channel::message::AllowedMentions, id::Id};

const CODEX_FOOTER: &str = "\n(중단: !stop)";
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const SHUTDOWN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const OPEN_DELAY: Duration = Duration::from_millis(1500);
const EDIT_INTERVAL: Duration = Duration::from_millis(1500);
const TICK_INTERVAL: Duration = Duration::from_secs(7);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const PENDING_RETRY_TTL: Duration = Duration::from_millis(250);
const STARTING_CONFIRM_RETRY: Duration = Duration::from_millis(250);
const STALE_RECONCILE_AGE: Duration = Duration::from_mins(1);
const MAX_TRACKED_TURNS: usize = 64;
const MAX_IGNORED_TURNS: usize = 128;
const MAX_CLEANUP_QUEUE: usize = 256;
const MAX_CLEANUP_ATTEMPTS: u8 = 3;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_secs(2);
const CLEANUP_CONCURRENCY: usize = 4;
const CLEANUP_BATCH_BUDGET: Duration = Duration::from_millis(2500);
const MAX_CREATE_FAILURES: u8 = 3;
const MAX_CREATE_RETRY_WINDOW: Duration = Duration::from_mins(2);
const MAX_EDIT_FAILURES: u8 = 5;
const MAX_BURST_DRAIN: usize = 64;
const MAX_CLEANUP_PER_BATCH: usize = 8;

type CreateFuture<'a> = Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>>;
type EditFuture<'a> = Pin<Box<dyn Future<Output = EditOutcome> + Send + 'a>>;
type LifecycleFuture<'a> = Pin<Box<dyn Future<Output = LifecycleState> + Send + 'a>>;
type ActiveTurnFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<String>, ()>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditOutcome {
    Ok,
    Transient,
    Permanent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LifecycleState {
    generation: u64,
    healthy: bool,
    quarantined: bool,
    restart_pending: bool,
}

trait ProgressTransport: Send + Sync {
    fn create<'a>(&'a self, channel: u64, key: &'a str, text: &'a str) -> CreateFuture<'a>;
    fn edit<'a>(&'a self, channel: u64, message: u64, text: &'a str) -> EditFuture<'a>;
}

trait ServerProbe: Send + Sync {
    fn subscribe_lifecycle(&self) -> watch::Receiver<Option<u64>>;
    fn lifecycle_snapshot(&self) -> LifecycleFuture<'_>;
    fn active_turn_id<'a>(&'a self, thread_id: &'a str) -> ActiveTurnFuture<'a>;
}

impl ServerProbe for ResidentAppServer {
    fn subscribe_lifecycle(&self) -> watch::Receiver<Option<u64>> {
        self.subscribe_lifecycle_changes()
    }

    fn lifecycle_snapshot(&self) -> LifecycleFuture<'_> {
        Box::pin(async move {
            let snapshot = ResidentAppServer::lifecycle_snapshot(self).await;
            LifecycleState {
                generation: snapshot.generation,
                healthy: snapshot.healthy,
                quarantined: snapshot.quarantined,
                restart_pending: snapshot.restart_pending,
            }
        })
    }

    fn active_turn_id<'a>(&'a self, thread_id: &'a str) -> ActiveTurnFuture<'a> {
        Box::pin(async move {
            ResidentAppServer::active_turn_id(self, thread_id)
                .await
                .map_err(|_| ())
        })
    }
}

struct DiscordProgressTransport(Arc<Client>);

fn is_permanent_discord_error(error: &twilight_http::Error) -> bool {
    matches!(
        error.kind(),
        ErrorType::Response { status, .. }
            if matches!(status.get(), 400 | 401 | 403 | 404 | 405 | 413 | 415 | 422)
    )
}

impl ProgressTransport for DiscordProgressTransport {
    fn create<'a>(&'a self, channel: u64, key: &'a str, text: &'a str) -> CreateFuture<'a> {
        Box::pin(async move {
            let channel = Id::new_checked(channel)?;
            // M10: apply Discord deterministic `enforce_nonce` to Codex progress card creation so
            // retries after response timeouts never spawn duplicate orphan cards.
            match tokio::time::timeout(
                HTTP_TIMEOUT,
                cdr_discord::idempotent_message::send_idempotent_message_receipt(
                    &self.0,
                    channel,
                    text,
                    "codex-card",
                    key,
                    0,
                ),
            )
            .await
            {
                Ok(Ok(message_id)) => match message_id.parse::<u64>() {
                    Ok(id) => Some(id),
                    Err(error) => {
                        eprintln!(
                            "codex_progress_create_invalid_id channel_id={channel} id={message_id} error={error}"
                        );
                        None
                    }
                },
                Ok(Err(error)) => {
                    eprintln!("codex_progress_create_error channel_id={channel} error={error}");
                    None
                }
                Err(_) => {
                    eprintln!("codex_progress_create_timeout channel_id={channel}");
                    None
                }
            }
        })
    }

    fn edit<'a>(&'a self, channel: u64, message: u64, text: &'a str) -> EditFuture<'a> {
        Box::pin(async move {
            let (Some(channel), Some(message)) =
                (Id::new_checked(channel), Id::new_checked(message))
            else {
                return EditOutcome::Permanent;
            };
            let no_mentions = AllowedMentions::default();
            let request = self
                .0
                .update_message(channel, message)
                .content(Some(text))
                .allowed_mentions(Some(&no_mentions));
            match tokio::time::timeout(HTTP_TIMEOUT, request).await {
                Ok(Ok(_)) => EditOutcome::Ok,
                Ok(Err(error)) => {
                    eprintln!(
                        "codex_progress_edit_error channel_id={channel} message_id={message} error={error}"
                    );
                    if is_permanent_discord_error(&error) {
                        EditOutcome::Permanent
                    } else {
                        EditOutcome::Transient
                    }
                }
                Err(_) => {
                    eprintln!(
                        "codex_progress_edit_timeout channel_id={channel} message_id={message}"
                    );
                    EditOutcome::Transient
                }
            }
        })
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TurnKey {
    thread_id: String,
    turn_id: String,
}

impl TurnKey {
    fn create_key(&self) -> String {
        format!("codex-card:{}:{}", self.thread_id, self.turn_id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnLookup {
    ConfirmedDiscord(u64),
    TentativeStarting(u64),
    PendingThreadActivity,
    Unmapped,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveEditState {
    Active,
    Paused,
    DisabledPermanent,
}

struct TrackedTurn {
    channel: u64,
    generation: u64,
    confirmed: bool,
    card: Card,
    message_id: Option<u64>,
    last_rendered: String,
    dirty: bool,
    open_at: Instant,
    last_flush: Option<Instant>,
    last_event: Instant,
    create_started: Option<Instant>,
    create_uncertain: bool,
    create_failures: u8,
    edit_failures: u8,
    edit_state: LiveEditState,
}

struct CleanupItem {
    channel: u64,
    message_id: u64,
    text: String,
    attempts: u8,
    next_attempt: Instant,
}

impl TrackedTurn {
    fn new(
        channel: u64,
        generation: u64,
        confirmed: bool,
        now: Instant,
        open_delay: Duration,
    ) -> Self {
        Self {
            channel,
            generation,
            confirmed,
            card: new_codex_card(),
            message_id: None,
            last_rendered: String::new(),
            dirty: false,
            open_at: now + open_delay,
            last_flush: None,
            last_event: now,
            create_started: None,
            create_uncertain: false,
            create_failures: 0,
            edit_failures: 0,
            edit_state: LiveEditState::Active,
        }
    }

    fn next_flush(&self, edit_interval: Duration, tick_interval: Duration) -> Option<Instant> {
        if self.edit_state != LiveEditState::Active {
            return None;
        }
        if self.message_id.is_none() {
            if self.create_failures >= MAX_CREATE_FAILURES
                || self
                    .create_started
                    .is_some_and(|started| started.elapsed() >= MAX_CREATE_RETRY_WINDOW)
            {
                return None;
            }
            let retry_interval = if self.confirmed {
                tick_interval
            } else {
                STARTING_CONFIRM_RETRY
            };
            return Some(
                self.last_flush
                    .map_or(self.open_at, |last| last + retry_interval),
            );
        }
        if !self.dirty {
            return None;
        }
        Some(
            self.last_flush
                .map_or(self.last_event, |last| last + edit_interval),
        )
    }

    fn can_live_edit_open_card(&self) -> Option<u64> {
        (self.edit_state == LiveEditState::Active)
            .then_some(self.message_id)
            .flatten()
    }

    async fn terminal_message(
        &self,
        key: &TurnKey,
        text: &str,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Option<u64> {
        if self.message_id.is_some() || !self.create_uncertain {
            return self.can_finalize_open_card();
        }
        // The original POST may have been applied. Recover its ID once, with the
        // original nonce, then PATCH even if Discord returned the old running card.
        let remaining = MAX_CREATE_RETRY_WINDOW.checked_sub(self.create_started?.elapsed())?;
        if remaining.is_zero() {
            return None;
        }
        let nonce = key.create_key();
        cancellable(
            shutdown,
            tokio::time::timeout(
                remaining.min(HTTP_TIMEOUT),
                transport.create(self.channel, &nonce, text),
            ),
        )
        .await?
        .ok()?
    }

    /// Even when repeated transient errors pause live progress updates, terminal
    /// cleanup (completion/restart/eviction/shutdown) still attempts finalization (M17).
    fn can_finalize_open_card(&self) -> Option<u64> {
        (self.edit_state != LiveEditState::DisabledPermanent)
            .then_some(self.message_id)
            .flatten()
    }
}

fn new_codex_card() -> Card {
    Card::with_chrome(String::new(), "Codex", CODEX_FOOTER)
}

fn opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn path_basename(raw: &str) -> Option<String> {
    raw.trim()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
}

fn opt_redacted_str(value: &Value, key: &str) -> Option<String> {
    opt_str(value, key).map(|raw| redact_sensitive_text(&raw))
}

fn file_change_summary(item: &Value) -> Option<String> {
    let changes = item.get("changes").and_then(Value::as_array)?;
    let first = changes
        .iter()
        .find_map(|entry| opt_str(entry, "path").and_then(|path| path_basename(&path)))?;
    if changes.len() > 1 {
        Some(format!("{first} (+{})", changes.len() - 1))
    } else {
        Some(first)
    }
}

fn tool_status(item: &Value, completed: bool, extra_failed: bool) -> &'static str {
    if !completed {
        return "in_progress";
    }
    if extra_failed
        || matches!(
            item.get("status").and_then(Value::as_str),
            Some("failed" | "declined" | "interrupted")
        )
    {
        "failed"
    } else {
        "completed"
    }
}

fn codex_tool_descriptor(item: &Value, item_type: &str) -> Option<(String, Option<String>, bool)> {
    Some(match item_type {
        "commandExecution" => (
            "shell".to_owned(),
            opt_redacted_str(item, "command"),
            item.get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0),
        ),
        "fileChange" => ("file_change".to_owned(), file_change_summary(item), false),
        "mcpToolCall" => (
            opt_str(item, "server").map_or_else(|| "mcp".into(), |s| format!("mcp:{s}")),
            opt_str(item, "tool"),
            item.get("error").is_some_and(|err| !err.is_null()),
        ),
        "dynamicToolCall" => (
            opt_str(item, "tool").unwrap_or_else(|| "tool".into()),
            opt_str(item, "namespace"),
            item.get("success").and_then(Value::as_bool) == Some(false),
        ),
        "collabAgentToolCall" => (
            opt_str(item, "tool").unwrap_or_else(|| "collab".into()),
            opt_str(item, "model"),
            false,
        ),
        "webSearch" => (
            "web_search".to_owned(),
            opt_redacted_str(item, "query"),
            false,
        ),
        "imageView" => (
            "image_view".to_owned(),
            opt_str(item, "path").and_then(|path| path_basename(&path)),
            false,
        ),
        "imageGeneration" => (
            "image_gen".to_owned(),
            opt_str(item, "savedPath")
                .and_then(|path| path_basename(&path))
                .or_else(|| opt_redacted_str(item, "revisedPrompt")),
            item.get("failure").is_some_and(|err| !err.is_null()),
        ),
        "sleep" => ("sleep".to_owned(), None, false),
        "contextCompaction" => ("compact".to_owned(), None, false),
        _ => return None,
    })
}

fn apply_codex_notification(card: &mut Card, method: &str, params: &Value) -> bool {
    match method {
        "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = card.append_thought(delta);
                !delta.trim().is_empty()
            } else {
                card.touch_activity();
                false
            }
        }
        "item/reasoning/summaryPartAdded" => {
            let _ = card.append_thought(" ");
            false
        }
        "item/agentMessage/delta"
        | "item/commandExecution/outputDelta"
        | "item/mcpToolCall/progress"
        | "item/reasoning/textDelta"
        | "item/plan/delta" => {
            card.touch_activity();
            false
        }
        "item/started" | "item/completed" => {
            let Some(item) = params.get("item") else {
                return false;
            };
            let Some(item_type) = item.get("type").and_then(Value::as_str) else {
                return false;
            };
            if matches!(
                item_type,
                "agentMessage" | "userMessage" | "reasoning" | "plan" | "subAgentActivity"
            ) {
                card.touch_activity();
                return false;
            }
            let Some(id) = opt_str(item, "id") else {
                return false;
            };
            let completed = method == "item/completed";
            let duration_override = (completed && item_type != "sleep")
                .then(|| {
                    item.get("durationMs")
                        .and_then(Value::as_u64)
                        .map(Duration::from_millis)
                })
                .flatten();
            let Some((name, title, extra_failed)) = codex_tool_descriptor(item, item_type) else {
                return false;
            };
            let status = tool_status(item, completed, extra_failed);
            card.upsert_tool(
                &id,
                Some(name),
                title,
                Some(status.to_owned()),
                duration_override,
            );
            true
        }
        _ => false,
    }
}

fn generation_matches(job: &StoredQueueJob, generation: u64) -> bool {
    let Ok(expected) = i64::try_from(generation) else {
        return false;
    };
    job.turn_observation_generation
        .or(job.execution_generation)
        .unwrap_or(job.app_server_generation)
        == expected
}

fn resolve_channel_match(
    jobs: &[StoredQueueJob],
    thread_id: &str,
    turn_id: &str,
    generation: u64,
) -> Option<(u64, bool)> {
    let channel_for =
        |job: &StoredQueueJob| u64::try_from(job.channel_id).ok().filter(|&id| id != 0);
    if let Some(channel) = jobs
        .iter()
        .find(|job| {
            job.target_thread_id == thread_id
                && job.state == QueueJobState::Running
                && !job.goal_waiting
                && job.turn_id.as_deref() == Some(turn_id)
                && generation_matches(job, generation)
        })
        .and_then(channel_for)
    {
        return Some((channel, true));
    }
    jobs.iter()
        .find(|job| {
            job.target_thread_id == thread_id
                && job.state == QueueJobState::Starting
                && !job.goal_waiting
                && job.turn_id.is_none()
                && job.last_error.is_empty()
                && !job.baseline_turn_ids.iter().any(|id| id == turn_id)
                && generation_matches(job, generation)
        })
        .and_then(channel_for)
        .map(|channel| (channel, false))
}

#[cfg(test)]
fn resolve_channel(
    jobs: &[StoredQueueJob],
    thread_id: &str,
    turn_id: &str,
    generation: u64,
) -> Option<u64> {
    resolve_channel_match(jobs, thread_id, turn_id, generation).map(|(channel, _)| channel)
}

fn classify_lookup(
    jobs: &[StoredQueueJob],
    target_held: bool,
    thread_id: &str,
    turn_id: &str,
    generation: u64,
) -> TurnLookup {
    if target_held {
        return TurnLookup::Unmapped;
    }
    match resolve_channel_match(jobs, thread_id, turn_id, generation) {
        Some((channel, true)) => return TurnLookup::ConfirmedDiscord(channel),
        Some((channel, false)) => return TurnLookup::TentativeStarting(channel),
        None => {}
    }
    if jobs.iter().any(|job| {
        job.target_thread_id == thread_id
            && job.state == QueueJobState::Running
            && job.goal_waiting
            && job.turn_id.as_deref() != Some(turn_id)
            && generation_matches(job, generation)
    }) {
        TurnLookup::PendingThreadActivity
    } else {
        TurnLookup::Unmapped
    }
}

fn completion_headline(params: &Value) -> Option<(TurnKey, &'static str)> {
    if let Ok(completion) = parse_turn_completion(params, false) {
        let headline = match completion.status {
            TurnStatus::Completed => "✅ Codex 작업 완료",
            TurnStatus::Interrupted => "⏹️ Codex 작업 중단됨",
            TurnStatus::Failed => "⚠️ Codex 작업 실패",
            TurnStatus::InProgress => return None,
        };
        return Some((
            TurnKey {
                thread_id: completion.thread_id,
                turn_id: completion.turn_id,
            },
            headline,
        ));
    }
    let key = TurnKey {
        thread_id: extract_thread_id(params)?,
        turn_id: extract_turn_id(params)?,
    };
    let headline = match params
        .get("turn")
        .and_then(|turn| turn.get("status"))
        .and_then(Value::as_str)
    {
        Some("completed") => "✅ Codex 작업 완료",
        Some("interrupted") => "⏹️ Codex 작업 중단됨",
        Some("failed") => "⚠️ Codex 작업 실패",
        Some("inProgress") => return None,
        _ => "ℹ️ Codex 작업 종료",
    };
    Some((key, headline))
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

async fn cancellable<T, F: Future<Output = T>>(
    shutdown: &mut watch::Receiver<bool>,
    fut: F,
) -> Option<T> {
    if *shutdown.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown) => None,
        value = fut => Some(value),
    }
}

async fn lookup_turn_channel(
    db_path: &Path,
    thread_id: &str,
    turn_id: &str,
    generation: u64,
    shutdown: &mut watch::Receiver<bool>,
) -> TurnLookup {
    if *shutdown.borrow() {
        return TurnLookup::Error;
    }
    let db = db_path.to_path_buf();
    let thread = thread_id.to_owned();
    let turn = turn_id.to_owned();
    let Some(result) = cancellable(
        shutdown,
        tokio::task::spawn_blocking(move || {
            let held = dead_generation::target_is_held(&db, &thread)?;
            let jobs = list(&db)?;
            Ok::<_, cdr_store::StoreError>(classify_lookup(&jobs, held, &thread, &turn, generation))
        }),
    )
    .await
    else {
        return TurnLookup::Error;
    };
    match result {
        Ok(Ok(lookup)) => lookup,
        Ok(Err(error)) => {
            eprintln!("codex_progress_queue_read_error error={error}");
            TurnLookup::Error
        }
        Err(error) => {
            eprintln!("codex_progress_queue_join_error error={error}");
            TurnLookup::Error
        }
    }
}

struct CleanupBatchResults {
    started: std::collections::HashSet<usize>,
    completed: HashMap<usize, EditOutcome>,
}

async fn run_cleanup_chunks(
    batch: &[CleanupItem],
    transport: &dyn ProgressTransport,
    deadline: Instant,
    mut shutdown: Option<&mut watch::Receiver<bool>>,
) -> CleanupBatchResults {
    let started = Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::with_capacity(batch.len()),
    ));
    let completed = Arc::new(std::sync::Mutex::new(Vec::with_capacity(batch.len())));
    let mut offset = 0usize;
    for chunk in batch.chunks(CLEANUP_CONCURRENCY) {
        let Some(remaining_budget) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining_budget.is_zero() || shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        let futs: Vec<_> = chunk
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let channel = item.channel;
                let message_id = item.message_id;
                let text = item.text.as_str();
                let started_inner = Arc::clone(&started);
                let completed_inner = Arc::clone(&completed);
                let item_index = offset + idx;
                async move {
                    if let Ok(mut guard) = started_inner.lock() {
                        guard.insert(item_index);
                    }
                    let outcome = transport.edit(channel, message_id, text).await;
                    if let Ok(mut guard) = completed_inner.lock() {
                        guard.push((item_index, outcome));
                    }
                }
            })
            .collect();
        let stop_loop = if let Some(rx) = shutdown.as_deref_mut() {
            tokio::select! {
                biased;
                () = wait_shutdown(rx) => true,
                result = tokio::time::timeout(remaining_budget, futures_util::future::join_all(futs)) => result.is_err(),
            }
        } else {
            tokio::time::timeout(remaining_budget, futures_util::future::join_all(futs))
                .await
                .is_err()
        };
        offset += chunk.len();
        if stop_loop {
            break;
        }
    }
    CleanupBatchResults {
        started: started
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default(),
        completed: completed
            .lock()
            .map(|guard| guard.iter().copied().collect())
            .unwrap_or_default(),
    }
}

struct WorkerState {
    db_path: PathBuf,
    open_delay: Duration,
    edit_interval: Duration,
    tick_interval: Duration,
    active_generation: Option<u64>,
    suppressed_generation: Option<u64>,
    reconcile_needed: bool,
    turns: HashMap<TurnKey, TrackedTurn>,
    ignored: HashMap<TurnKey, Instant>,
    cleanup_queue: VecDeque<CleanupItem>,
}

impl WorkerState {
    fn new(
        db_path: PathBuf,
        open_delay: Duration,
        edit_interval: Duration,
        tick_interval: Duration,
    ) -> Self {
        Self {
            db_path,
            open_delay,
            edit_interval,
            tick_interval,
            active_generation: None,
            suppressed_generation: None,
            reconcile_needed: false,
            turns: HashMap::new(),
            ignored: HashMap::new(),
            cleanup_queue: VecDeque::new(),
        }
    }

    fn next_flush_deadline(&self) -> Option<Instant> {
        let turn_due = self
            .turns
            .values()
            .filter_map(|turn| turn.next_flush(self.edit_interval, self.tick_interval))
            .min();
        let cleanup_due = self
            .cleanup_queue
            .iter()
            .map(|item| item.next_attempt)
            .min();
        match (turn_due, cleanup_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn enqueue_cleanup(&mut self, channel: u64, message_id: u64, text: String) {
        if let Some(existing) = self
            .cleanup_queue
            .iter_mut()
            .find(|item| item.channel == channel && item.message_id == message_id)
        {
            existing.text = text;
            existing.next_attempt = Instant::now();
            return;
        }
        if self.cleanup_queue.len() >= MAX_CLEANUP_QUEUE {
            // Prefer evicting an already-retried item over a fresh unattempted card (M17).
            if let Some(pos) = self.cleanup_queue.iter().position(|item| item.attempts > 0) {
                if let Some(dropped) = self.cleanup_queue.remove(pos) {
                    eprintln!(
                        "codex_progress_cleanup_evicted channel={} message_id={} attempts={}",
                        dropped.channel, dropped.message_id, dropped.attempts
                    );
                }
            } else if let Some(dropped) = self.cleanup_queue.pop_front() {
                eprintln!(
                    "codex_progress_cleanup_evicted channel={} message_id={} attempts={}",
                    dropped.channel, dropped.message_id, dropped.attempts
                );
            }
        }
        self.cleanup_queue.push_back(CleanupItem {
            channel,
            message_id,
            text,
            attempts: 0,
            next_attempt: Instant::now(),
        });
    }

    async fn drain_cleanup_batch(
        &mut self,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
        limit: usize,
    ) {
        if *shutdown.borrow() || self.cleanup_queue.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut batch = Vec::new();
        let mut deferred = VecDeque::new();
        while let Some(item) = self.cleanup_queue.pop_front() {
            if batch.len() < limit && item.next_attempt <= now {
                batch.push(item);
            } else {
                deferred.push_back(item);
            }
        }
        self.cleanup_queue = deferred;
        if batch.is_empty() {
            return;
        }
        // Run cleanup edits in bounded concurrent chunks under one total batch budget (M18).
        let results = run_cleanup_chunks(
            &batch,
            transport,
            Instant::now() + CLEANUP_BATCH_BUDGET,
            Some(shutdown),
        )
        .await;
        let shutting_down = *shutdown.borrow();
        let mut unattempted = Vec::new();
        for (idx, mut item) in batch.into_iter().enumerate() {
            match results.completed.get(&idx).copied() {
                Some(EditOutcome::Ok | EditOutcome::Permanent) => {}
                Some(EditOutcome::Transient) => {
                    if item.attempts + 1 < MAX_CLEANUP_ATTEMPTS {
                        item.attempts += 1;
                        item.next_attempt = Instant::now() + CLEANUP_RETRY_DELAY;
                        self.cleanup_queue.push_back(item);
                    } else {
                        eprintln!(
                            "codex_progress_cleanup_exhausted channel={} message_id={} attempts={}",
                            item.channel,
                            item.message_id,
                            item.attempts + 1
                        );
                    }
                }
                None if !shutting_down && results.started.contains(&idx) => {
                    // R3-M5 / M17: a started request that timed out counts as a transient attempt
                    // and backs off to the tail so slow head cards never starve later cards.
                    if item.attempts + 1 < MAX_CLEANUP_ATTEMPTS {
                        item.attempts += 1;
                        item.next_attempt = Instant::now() + CLEANUP_RETRY_DELAY;
                        self.cleanup_queue.push_back(item);
                    } else {
                        eprintln!(
                            "codex_progress_cleanup_timeout_exhausted channel={} message_id={} attempts={}",
                            item.channel,
                            item.message_id,
                            item.attempts + 1
                        );
                    }
                }
                None => {
                    // Truly unattempted (or interrupted by shutdown): preserve FIFO at head (M17).
                    unattempted.push(item);
                }
            }
        }
        for item in unattempted.into_iter().rev() {
            self.cleanup_queue.push_front(item);
        }
    }

    async fn drain_cleanup_on_shutdown(&mut self, transport: &dyn ProgressTransport) {
        let remaining = std::mem::take(&mut self.turns);
        for (_, turn) in remaining {
            if let Some(message_id) = turn.can_finalize_open_card() {
                let text = turn.card.finished("⚠️ 봇 종료로 진행 표시 종료");
                self.enqueue_cleanup(turn.channel, message_id, text);
            }
        }
        let deadline = Instant::now() + SHUTDOWN_CLEANUP_TIMEOUT;
        while !self.cleanup_queue.is_empty() && Instant::now() < deadline {
            let batch: Vec<CleanupItem> = self
                .cleanup_queue
                .drain(..self.cleanup_queue.len().min(MAX_CLEANUP_PER_BATCH))
                .collect();
            let results = run_cleanup_chunks(&batch, transport, deadline, None).await;
            let mut requeued = false;
            let mut unattempted = Vec::new();
            for (idx, mut item) in batch.into_iter().enumerate() {
                match results.completed.get(&idx).copied() {
                    Some(EditOutcome::Ok | EditOutcome::Permanent) => {}
                    Some(EditOutcome::Transient) if item.attempts + 1 < MAX_CLEANUP_ATTEMPTS => {
                        item.attempts += 1;
                        self.cleanup_queue.push_back(item);
                        requeued = true;
                    }
                    Some(EditOutcome::Transient) => {
                        eprintln!(
                            "codex_progress_shutdown_cleanup_failed channel={} message_id={}",
                            item.channel, item.message_id
                        );
                    }
                    None if results.started.contains(&idx) => {
                        if item.attempts + 1 < MAX_CLEANUP_ATTEMPTS {
                            item.attempts += 1;
                            self.cleanup_queue.push_back(item);
                            requeued = true;
                        } else {
                            eprintln!(
                                "codex_progress_shutdown_cleanup_failed channel={} message_id={}",
                                item.channel, item.message_id
                            );
                        }
                    }
                    None => unattempted.push(item),
                }
            }
            for item in unattempted.into_iter().rev() {
                self.cleanup_queue.push_front(item);
            }
            if Instant::now() >= deadline {
                break;
            }
            if requeued {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        if !self.cleanup_queue.is_empty() {
            let pending_ids: Vec<u64> = self
                .cleanup_queue
                .iter()
                .map(|item| item.message_id)
                .collect();
            eprintln!(
                "codex_progress_shutdown_cleanup_incomplete remaining={} message_ids={pending_ids:?}",
                pending_ids.len()
            );
        }
    }

    fn clear_for_restart(&mut self, next_generation: u64) {
        let previous = std::mem::take(&mut self.turns);
        self.ignored.clear();
        self.reconcile_needed = false;
        self.active_generation = Some(next_generation);
        // Filter open cards first and preserve every open card in the bounded cleanup queue (M17).
        // R3-L1: only enqueue here; the outer event loop drains cleanup at most once per iteration.
        for (_, turn) in previous {
            if let Some(message_id) = turn.can_finalize_open_card() {
                let text = turn
                    .card
                    .finished("⚠️ Codex 연결 재시작으로 진행 표시 종료");
                self.enqueue_cleanup(turn.channel, message_id, text);
            }
        }
    }

    async fn reconcile_lifecycle(
        &mut self,
        server: &dyn ServerProbe,
        shutdown: &mut watch::Receiver<bool>,
    ) -> bool {
        let Some(snapshot) = cancellable(shutdown, server.lifecycle_snapshot()).await else {
            return false;
        };
        let generation_changed = self
            .active_generation
            .is_some_and(|prev| prev != snapshot.generation);
        let unavailable = !snapshot.healthy || snapshot.quarantined || snapshot.restart_pending;
        if generation_changed {
            self.suppressed_generation = unavailable.then_some(snapshot.generation);
            self.clear_for_restart(snapshot.generation);
            return false;
        }
        if unavailable {
            self.suppressed_generation = Some(snapshot.generation);
            if !self.turns.is_empty() {
                self.clear_for_restart(snapshot.generation);
            }
            return false;
        }
        if self.suppressed_generation == Some(snapshot.generation) {
            self.suppressed_generation = None;
        }
        if self.active_generation.is_none() && snapshot.generation > 0 {
            self.active_generation = Some(snapshot.generation);
        }
        true
    }

    async fn handle_event(
        &mut self,
        event: ResidentNotificationEvent,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        match event {
            ResidentNotificationEvent::Gap { generation, .. } => {
                self.check_generation(generation);
                self.reconcile_needed = true;
            }
            ResidentNotificationEvent::Notification {
                generation,
                notification,
            } => {
                self.check_generation(generation);
                if *shutdown.borrow() {
                    return;
                }
                self.handle_notification(generation, notification, transport, shutdown)
                    .await;
            }
        }
    }

    fn check_generation(&mut self, generation: u64) {
        if self
            .active_generation
            .is_some_and(|prev| prev != generation)
        {
            self.suppressed_generation = None;
            self.clear_for_restart(generation);
        } else {
            self.active_generation = Some(generation);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "notification dispatch keeps turn verification, buffering, and completion cleanup in one flow"
    )]
    async fn handle_notification(
        &mut self,
        generation: u64,
        notification: Notification,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        if notification.method == "turn/completed" {
            let Some((key, headline)) = completion_headline(&notification.params) else {
                return;
            };
            self.ignored.remove(&key);
            if let Some(turn) = self.turns.remove(&key) {
                let text = turn.card.finished(headline);
                let Some(message_id) = turn
                    .terminal_message(&key, &text, transport, shutdown)
                    .await
                else {
                    return;
                };
                match cancellable(shutdown, transport.edit(turn.channel, message_id, &text)).await {
                    Some(EditOutcome::Ok | EditOutcome::Permanent) => {}
                    Some(EditOutcome::Transient) | None => {
                        self.enqueue_cleanup(turn.channel, message_id, text);
                    }
                }
            }
            return;
        }
        if self.suppressed_generation == Some(generation) {
            return;
        }
        if !matches!(
            notification.method.as_str(),
            "turn/started"
                | "item/reasoning/summaryTextDelta"
                | "item/reasoning/summaryPartAdded"
                | "item/reasoning/textDelta"
                | "item/agentMessage/delta"
                | "item/commandExecution/outputDelta"
                | "item/mcpToolCall/progress"
                | "item/plan/delta"
                | "item/started"
                | "item/completed"
        ) {
            return;
        }
        let (Some(thread_id), Some(turn_id)) = (
            extract_thread_id(&notification.params),
            extract_turn_id(&notification.params),
        ) else {
            return;
        };
        let key = TurnKey { thread_id, turn_id };
        let before_lookup = Instant::now();
        if !self.turns.contains_key(&key) {
            if self
                .ignored
                .get(&key)
                .is_some_and(|expires_at| before_lookup < *expires_at)
            {
                return;
            }
            let lookup = lookup_turn_channel(
                &self.db_path,
                &key.thread_id,
                &key.turn_id,
                generation,
                shutdown,
            )
            .await;
            let after_lookup = Instant::now();
            match lookup {
                TurnLookup::ConfirmedDiscord(channel) => {
                    self.ignored.remove(&key);
                    self.insert_turn(
                        key.clone(),
                        TrackedTurn::new(channel, generation, true, after_lookup, self.open_delay),
                    );
                }
                TurnLookup::TentativeStarting(channel) => {
                    self.ignored.remove(&key);
                    self.insert_turn(
                        key.clone(),
                        TrackedTurn::new(channel, generation, false, after_lookup, self.open_delay),
                    );
                }
                TurnLookup::Unmapped => {
                    self.record_ignored(key, after_lookup, after_lookup + NEGATIVE_CACHE_TTL);
                    return;
                }
                TurnLookup::PendingThreadActivity => {
                    self.record_ignored(key, after_lookup, after_lookup + PENDING_RETRY_TTL);
                    return;
                }
                TurnLookup::Error => return,
            }
        }
        let now = Instant::now();
        if let Some(turn) = self.turns.get_mut(&key) {
            turn.last_event = now;
            if notification.method != "turn/started"
                && apply_codex_notification(
                    &mut turn.card,
                    &notification.method,
                    &notification.params,
                )
            {
                turn.dirty = true;
            }
        }
    }

    fn insert_turn(&mut self, key: TurnKey, turn: TrackedTurn) {
        if self.turns.len() >= MAX_TRACKED_TURNS
            && let Some(oldest) = self
                .turns
                .iter()
                .min_by_key(|(_, entry)| entry.last_event)
                .map(|(k, _)| k.clone())
            && let Some(evicted) = self.turns.remove(&oldest)
            && let Some(message_id) = evicted.can_finalize_open_card()
        {
            let text = evicted.card.finished("ℹ️ Codex 진행 카드 정리");
            self.enqueue_cleanup(evicted.channel, message_id, text);
        }
        self.turns.insert(key, turn);
    }

    fn record_ignored(&mut self, key: TurnKey, now: Instant, expires_at: Instant) {
        self.ignored.retain(|_, exp| now < *exp);
        if self.ignored.len() >= MAX_IGNORED_TURNS
            && let Some(oldest) = self
                .ignored
                .iter()
                .min_by_key(|(_, exp)| **exp)
                .map(|(k, _)| k.clone())
        {
            self.ignored.remove(&oldest);
        }
        self.ignored.insert(key, expires_at);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "flush_due coordinates turn verification, card creation/update, and bounded cleanup retries"
    )]
    async fn flush_due(
        &mut self,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        let now = Instant::now();
        let due_keys: Vec<TurnKey> = self
            .turns
            .iter()
            .filter_map(|(key, turn)| {
                turn.next_flush(self.edit_interval, self.tick_interval)
                    .filter(|due| *due <= now)
                    .map(|_| key.clone())
            })
            .collect();
        for key in due_keys {
            if *shutdown.borrow() {
                return;
            }
            let Some(turn) = self.turns.get(&key) else {
                continue;
            };
            if turn.edit_state != LiveEditState::Active {
                continue;
            }
            let message_id = turn.message_id;
            if message_id.is_none() && !turn.confirmed {
                let generation = turn.generation;
                match lookup_turn_channel(
                    &self.db_path,
                    &key.thread_id,
                    &key.turn_id,
                    generation,
                    shutdown,
                )
                .await
                {
                    TurnLookup::ConfirmedDiscord(confirmed_channel) => {
                        if let Some(entry) = self.turns.get_mut(&key) {
                            entry.confirmed = true;
                            entry.channel = confirmed_channel;
                        }
                    }
                    TurnLookup::TentativeStarting(_)
                    | TurnLookup::PendingThreadActivity
                    | TurnLookup::Error => {
                        if let Some(entry) = self.turns.get_mut(&key) {
                            entry.last_flush = Some(Instant::now());
                        }
                        continue;
                    }
                    TurnLookup::Unmapped => {
                        self.turns.remove(&key);
                        let now = Instant::now();
                        self.record_ignored(key, now, now + NEGATIVE_CACHE_TTL);
                        continue;
                    }
                }
            }
            let Some(turn) = self.turns.get(&key) else {
                continue;
            };
            let text = turn.card.running();
            let channel = turn.channel;
            if message_id.is_some() && text == turn.last_rendered {
                if let Some(entry) = self.turns.get_mut(&key) {
                    entry.dirty = false;
                }
                continue;
            }
            match message_id {
                None => {
                    let now = Instant::now();
                    if let Some(entry) = self.turns.get_mut(&key) {
                        if let Some(started) = entry.create_started {
                            if now.saturating_duration_since(started) >= MAX_CREATE_RETRY_WINDOW {
                                entry.create_failures = MAX_CREATE_FAILURES;
                                continue;
                            }
                        } else {
                            entry.create_started = Some(now);
                        }
                    }
                    let create_key = key.create_key();
                    let Some(created) =
                        cancellable(shutdown, transport.create(channel, &create_key, &text)).await
                    else {
                        return;
                    };
                    if let Some(entry) = self.turns.get_mut(&key) {
                        entry.last_flush = Some(Instant::now());
                        entry.create_uncertain = created.is_none();
                        if let Some(id) = created {
                            entry.message_id = Some(id);
                            entry.last_rendered = text;
                            entry.dirty = false;
                            entry.create_failures = 0;
                        } else {
                            entry.create_failures = entry.create_failures.saturating_add(1);
                        }
                    }
                }
                Some(id) => {
                    let Some(outcome) =
                        cancellable(shutdown, transport.edit(channel, id, &text)).await
                    else {
                        return;
                    };
                    if let Some(entry) = self.turns.get_mut(&key) {
                        entry.last_flush = Some(Instant::now());
                        entry.dirty = false;
                        match outcome {
                            EditOutcome::Ok => {
                                entry.last_rendered = text;
                                entry.edit_failures = 0;
                            }
                            EditOutcome::Transient => {
                                entry.edit_failures = entry.edit_failures.saturating_add(1);
                                if entry.edit_failures >= MAX_EDIT_FAILURES {
                                    entry.edit_state = LiveEditState::Paused;
                                }
                            }
                            EditOutcome::Permanent => {
                                entry.edit_state = LiveEditState::DisabledPermanent;
                            }
                        }
                    }
                }
            }
        }
        self.drain_cleanup_batch(transport, shutdown, MAX_CLEANUP_PER_BATCH)
            .await;
    }

    async fn reconcile_turns_if_needed(
        &mut self,
        server: &dyn ServerProbe,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        if self.turns.is_empty() {
            self.reconcile_needed = false;
            return;
        }
        let now = Instant::now();
        let has_stale = self
            .turns
            .values()
            .any(|turn| now.saturating_duration_since(turn.last_event) >= STALE_RECONCILE_AGE);
        if !self.reconcile_needed && !has_stale {
            return;
        }
        let keys: Vec<TurnKey> = self.turns.keys().cloned().collect();
        let mut finished_keys: Vec<(TurnKey, &'static str)> = Vec::new();
        for key in keys {
            let Some(probe) = cancellable(shutdown, server.active_turn_id(&key.thread_id)).await
            else {
                return;
            };
            match probe {
                Ok(active) if active.as_deref() == Some(key.turn_id.as_str()) => {}
                Ok(_) => finished_keys.push((key, "ℹ️ Codex 작업 종료 (상태 동기화)")),
                Err(()) => finished_keys.push((key, "⚠️ Codex 연결 재시작으로 진행 표시 종료")),
            }
        }
        // M18 / R3-L1: reconcile only enqueues finalized turns; outer loop drains cleanup ONCE.
        for (key, headline) in finished_keys {
            if let Some(turn) = self.turns.remove(&key) {
                let text = turn.card.finished(headline);
                if let Some(message_id) = turn
                    .terminal_message(&key, &text, transport, shutdown)
                    .await
                {
                    self.enqueue_cleanup(turn.channel, message_id, text);
                }
            }
        }
        self.reconcile_needed = false;
    }

    async fn handle_tick(
        &mut self,
        server: &dyn ServerProbe,
        transport: &dyn ProgressTransport,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        if self.turns.is_empty() {
            self.drain_cleanup_batch(transport, shutdown, MAX_CLEANUP_PER_BATCH)
                .await;
            return;
        }
        if !self.reconcile_lifecycle(server, shutdown).await {
            self.drain_cleanup_batch(transport, shutdown, MAX_CLEANUP_PER_BATCH)
                .await;
            return;
        }
        self.reconcile_turns_if_needed(server, transport, shutdown)
            .await;
        for turn in self.turns.values_mut() {
            if turn.can_live_edit_open_card().is_some() {
                turn.dirty = true;
            }
        }
        self.flush_due(transport, shutdown).await;
    }
}

pub(crate) async fn run(
    receiver: broadcast::Receiver<ResidentNotificationEvent>,
    server: Arc<ResidentAppServer>,
    db_path: PathBuf,
    http: Arc<Client>,
    mut shutdown: watch::Receiver<bool>,
) {
    let transport = DiscordProgressTransport(http);
    let result = std::panic::AssertUnwindSafe(run_with_transport(
        receiver,
        server.as_ref(),
        db_path,
        &transport,
        shutdown.clone(),
        OPEN_DELAY,
        EDIT_INTERVAL,
        TICK_INTERVAL,
    ))
    .catch_unwind()
    .await;
    if result.is_err() {
        eprintln!("codex_progress_worker_panic; waiting for runtime shutdown");
    }
    // Best-effort UI worker must never exit before runtime shutdown and trigger
    // ShutdownCause::Worker for core Codex/AGY delivery.
    wait_shutdown(&mut shutdown).await;
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit timing and transport injection keeps worker tests deterministic without extra wrapper types"
)]
async fn run_with_transport(
    mut receiver: broadcast::Receiver<ResidentNotificationEvent>,
    server: &dyn ServerProbe,
    db_path: PathBuf,
    transport: &dyn ProgressTransport,
    mut shutdown: watch::Receiver<bool>,
    open_delay: Duration,
    edit_interval: Duration,
    tick_interval: Duration,
) {
    if *shutdown.borrow() {
        return;
    }
    let mut state = WorkerState::new(db_path, open_delay, edit_interval, tick_interval);
    let mut lifecycle = server.subscribe_lifecycle();
    let mut lifecycle_open = true;
    let mut tick = tokio::time::interval_at(Instant::now() + tick_interval, tick_interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if *shutdown.borrow() {
            state.drain_cleanup_on_shutdown(transport).await;
            return;
        }
        let next_flush = state.next_flush_deadline();
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => {
                state.drain_cleanup_on_shutdown(transport).await;
                return;
            }
            changed = lifecycle.changed(), if lifecycle_open => {
                match changed {
                    Ok(()) => {
                        let _ = state.reconcile_lifecycle(server, &mut shutdown).await;
                        state
                            .drain_cleanup_batch(transport, &mut shutdown, MAX_CLEANUP_PER_BATCH)
                            .await;
                    }
                    Err(_) => lifecycle_open = false,
                }
            }
            incoming = receiver.recv() => {
                match incoming {
                    Ok(event) => {
                        state.handle_event(event, transport, &mut shutdown).await;
                        for _ in 0..MAX_BURST_DRAIN {
                            if *shutdown.borrow() {
                                state.drain_cleanup_on_shutdown(transport).await;
                                return;
                            }
                            match receiver.try_recv() {
                                Ok(next) => state.handle_event(next, transport, &mut shutdown).await,
                                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                    state.reconcile_needed = true;
                                }
                                Err(broadcast::error::TryRecvError::Empty) => break,
                                Err(broadcast::error::TryRecvError::Closed) => {
                                    state.drain_cleanup_on_shutdown(transport).await;
                                    return;
                                }
                            }
                        }
                        if state.reconcile_needed {
                            state.reconcile_turns_if_needed(server, transport, &mut shutdown).await;
                        }
                        state.flush_due(transport, &mut shutdown).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        state.reconcile_needed = true;
                        state.reconcile_turns_if_needed(server, transport, &mut shutdown).await;
                        state
                            .drain_cleanup_batch(transport, &mut shutdown, MAX_CLEANUP_PER_BATCH)
                            .await;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        state.drain_cleanup_on_shutdown(transport).await;
                        return;
                    }
                }
            }
            () = tokio::time::sleep_until(next_flush.unwrap_or_else(Instant::now)), if next_flush.is_some() => {
                state.flush_due(transport, &mut shutdown).await;
            }
            _ = tick.tick() => {
                state.handle_tick(server, transport, &mut shutdown).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdr_app_server::Notification;
    use cdr_store::queue::{
        NewQueueJob, QueueJobState, attach_goal_turn, begin_attempt, enqueue, mark_goal_waiting,
        mark_running,
    };
    use serde_json::json;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Op {
        Create {
            channel: u64,
            message: u64,
            text: String,
        },
        Edit {
            channel: u64,
            message: u64,
            text: String,
        },
    }

    struct FakeTransport {
        next_id: AtomicU64,
        fail_create: AtomicBool,
        edit_outcome: Mutex<EditOutcome>,
        failed_creates: AtomicU64,
        create_keys: Mutex<Vec<(u64, String)>>,
        ops: Mutex<Vec<Op>>,
        changed: tokio::sync::Notify,
    }

    impl FakeTransport {
        fn new() -> Self {
            Self {
                next_id: AtomicU64::new(100),
                fail_create: AtomicBool::new(false),
                edit_outcome: Mutex::new(EditOutcome::Ok),
                failed_creates: AtomicU64::new(0),
                create_keys: Mutex::new(Vec::new()),
                ops: Mutex::new(Vec::new()),
                changed: tokio::sync::Notify::new(),
            }
        }

        fn ops(&self) -> Vec<Op> {
            self.ops.lock().unwrap().clone()
        }

        fn set_edit_outcome(&self, outcome: EditOutcome) {
            *self.edit_outcome.lock().unwrap() = outcome;
        }

        async fn wait_for<F>(&self, mut predicate: F) -> Vec<Op>
        where
            F: FnMut(&[Op]) -> bool,
        {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let notified = self.changed.notified();
                    let snapshot = self.ops();
                    if predicate(&snapshot) {
                        return snapshot;
                    }
                    notified.await;
                }
            })
            .await
            .expect("timed out waiting for FakeTransport condition")
        }

        async fn wait_failed_create(&self) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let notified = self.changed.notified();
                    if self.failed_creates.load(Ordering::SeqCst) > 0 {
                        return;
                    }
                    notified.await;
                }
            })
            .await
            .expect("timed out waiting for failed create");
        }
    }

    #[tokio::test]
    async fn immediate_completion_recovers_uncertain_create_with_same_nonce() {
        let transport = FakeTransport::new();
        let (_tx, mut shutdown) = watch::channel(false);
        let key = TurnKey {
            thread_id: "thread".into(),
            turn_id: "turn".into(),
        };
        let mut state = WorkerState::new(
            PathBuf::new(),
            Duration::ZERO,
            Duration::ZERO,
            Duration::from_mins(1),
        );
        state.insert_turn(
            key,
            TrackedTurn::new(42, 1, true, Instant::now(), Duration::ZERO),
        );
        transport.fail_create.store(true, Ordering::SeqCst);
        state.flush_due(&transport, &mut shutdown).await;
        assert_eq!(transport.failed_creates.load(Ordering::SeqCst), 1);
        transport.fail_create.store(false, Ordering::SeqCst);
        state
            .handle_notification(
                1,
                Notification {
                    method: "turn/completed".into(),
                    params: json!({"threadId":"thread","turn":{"id":"turn","status":"completed"}}),
                },
                &transport,
                &mut shutdown,
            )
            .await;
        assert!(state.turns.is_empty());
        assert_eq!(
            *transport.create_keys.lock().unwrap(),
            vec![(42, "codex-card:thread:turn".to_owned()); 2]
        );
        assert!(matches!(transport.ops().as_slice(), [
            Op::Create { message, .. }, Op::Edit {message: id, text, ..}
        ] if message == id && text.contains("✅ Codex 작업 완료")));
    }

    impl ProgressTransport for FakeTransport {
        fn create<'a>(&'a self, channel: u64, key: &'a str, text: &'a str) -> CreateFuture<'a> {
            Box::pin(async move {
                self.create_keys
                    .lock()
                    .unwrap()
                    .push((channel, key.to_owned()));
                if self.fail_create.load(Ordering::SeqCst) {
                    self.failed_creates.fetch_add(1, Ordering::SeqCst);
                    self.changed.notify_waiters();
                    return None;
                }
                let message = self.next_id.fetch_add(1, Ordering::SeqCst);
                self.ops.lock().unwrap().push(Op::Create {
                    channel,
                    message,
                    text: text.to_owned(),
                });
                self.changed.notify_waiters();
                Some(message)
            })
        }

        fn edit<'a>(&'a self, channel: u64, message: u64, text: &'a str) -> EditFuture<'a> {
            Box::pin(async move {
                self.ops.lock().unwrap().push(Op::Edit {
                    channel,
                    message,
                    text: text.to_owned(),
                });
                let outcome = *self.edit_outcome.lock().unwrap();
                self.changed.notify_waiters();
                outcome
            })
        }
    }

    struct FakeServer {
        lifecycle_tx: watch::Sender<Option<u64>>,
        state: Mutex<LifecycleState>,
        active_turns: Mutex<HashMap<String, Option<String>>>,
    }

    impl FakeServer {
        fn new(generation: u64) -> Self {
            let (lifecycle_tx, _) = watch::channel(None);
            Self {
                lifecycle_tx,
                state: Mutex::new(LifecycleState {
                    generation,
                    healthy: true,
                    quarantined: false,
                    restart_pending: false,
                }),
                active_turns: Mutex::new(HashMap::new()),
            }
        }

        fn set_active(&self, thread: &str, turn: Option<&str>) {
            self.active_turns
                .lock()
                .unwrap()
                .insert(thread.to_owned(), turn.map(str::to_owned));
        }

        fn trigger_restart(&self, next_generation: u64) {
            {
                let mut state = self.state.lock().unwrap();
                state.generation = next_generation;
                state.restart_pending = true;
            }
            let _ = self.lifecycle_tx.send(Some(next_generation));
        }

        fn trigger_quarantine_same_generation(&self, generation: u64) {
            {
                let mut state = self.state.lock().unwrap();
                state.generation = generation;
                state.quarantined = true;
                state.restart_pending = true;
            }
            let _ = self.lifecycle_tx.send(Some(generation));
        }

        fn mark_healthy(&self, generation: u64) {
            {
                let mut state = self.state.lock().unwrap();
                state.generation = generation;
                state.healthy = true;
                state.quarantined = false;
                state.restart_pending = false;
            }
            let _ = self.lifecycle_tx.send(None);
        }
    }

    impl ServerProbe for FakeServer {
        fn subscribe_lifecycle(&self) -> watch::Receiver<Option<u64>> {
            self.lifecycle_tx.subscribe()
        }

        fn lifecycle_snapshot(&self) -> LifecycleFuture<'_> {
            let snapshot = *self.state.lock().unwrap();
            Box::pin(async move { snapshot })
        }

        fn active_turn_id<'a>(&'a self, thread_id: &'a str) -> ActiveTurnFuture<'a> {
            let active = self
                .active_turns
                .lock()
                .unwrap()
                .get(thread_id)
                .cloned()
                .flatten();
            Box::pin(async move { Ok(active) })
        }
    }

    fn notif(generation: u64, method: &str, params: Value) -> ResidentNotificationEvent {
        ResidentNotificationEvent::Notification {
            generation,
            notification: Notification {
                method: method.to_owned(),
                params,
            },
        }
    }

    fn job(
        thread: &str,
        channel: i64,
        state: QueueJobState,
        turn_id: Option<&str>,
        goal_waiting: bool,
    ) -> StoredQueueJob {
        StoredQueueJob {
            job_id: "job-1".into(),
            target_thread_id: thread.into(),
            channel_id: channel,
            owner_user_id: Some(1),
            discord_message_id: None,
            app_server_generation: 1,
            execution_generation: Some(1),
            turn_observation_generation: None,
            goal_waiting,
            prompt: "hi".into(),
            queued: false,
            ack_sent: true,
            state,
            attempt_count: 1,
            turn_id: turn_id.map(str::to_owned),
            baseline_turn_ids: Vec::new(),
            last_error: String::new(),
            created_at: 1.0,
            updated_at: 1.0,
        }
    }

    fn seed_job(
        db: &Path,
        job_id: &str,
        thread: &str,
        channel: i64,
        turn: Option<&str>,
        generation: i64,
    ) {
        enqueue(
            db,
            NewQueueJob {
                job_id,
                target_thread_id: thread,
                channel_id: channel,
                owner_user_id: Some(1),
                discord_message_id: None,
                app_server_generation: generation,
                prompt: "test",
                queued: false,
                ack_sent: true,
                created_at: 1.0,
            },
        )
        .unwrap();
        begin_attempt(db, job_id, &[], generation).unwrap();
        if let Some(turn) = turn {
            mark_running(db, job_id, turn, generation).unwrap();
        }
    }

    #[test]
    fn codex_card_renders_reasoning_tools_durations_paths_and_failures() {
        let mut card = new_codex_card();
        assert!(!apply_codex_notification(
            &mut card,
            "item/reasoning/summaryTextDelta",
            &json!({"delta": "  \n"})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/reasoning/summaryTextDelta",
            &json!({"delta": "원인 분석 중"})
        ));
        assert!(!apply_codex_notification(
            &mut card,
            "item/reasoning/summaryPartAdded",
            &json!({"summaryIndex": 1})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/reasoning/summaryTextDelta",
            &json!({"delta": "수정안 작성"})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/started",
            &json!({"item": {"type": "commandExecution", "id": "cmd-1", "command": "cargo test"}})
        ));
        assert!(!apply_codex_notification(
            &mut card,
            "item/commandExecution/outputDelta",
            &json!({"delta": "running 10 tests"})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/completed",
            &json!({"item": {"type": "commandExecution", "id": "cmd-1", "command": "cargo test", "status": "completed", "exitCode": 0, "durationMs": 4200}})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/completed",
            &json!({"item": {"type": "commandExecution", "id": "cmd-2", "command": "bad cmd", "status": "completed", "exitCode": 1, "durationMs": 1200}})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/completed",
            &json!({"item": {"type": "collabAgentToolCall", "id": "col-1", "tool": "spawn_agent", "model": "gpt-5", "status": "interrupted"}})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/completed",
            &json!({"item": {"type": "imageGeneration", "id": "img-1", "savedPath": "C:\\Users\\secret\\out.png", "failure": {"code": "usageLimitExceeded"}}})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/completed",
            &json!({"item": {"type": "fileChange", "id": "fc-1", "status": "completed", "changes": [{"path": "src/dir/"}, {"path": "src/lib.rs"}]}})
        ));
        assert!(apply_codex_notification(
            &mut card,
            "item/started",
            &json!({"item": {"type": "imageView", "id": "iv-1", "path": "C:\\Users\\secret\\frame.jpg"}})
        ));

        let running = card.running();
        assert!(running.contains("🧠 Codex 추론 및 작업 중… ("), "{running}");
        assert!(running.contains("원인 분석 중 수정안 작성"), "{running}");
        assert!(running.contains("✅ shell · cargo test (4s)"), "{running}");
        assert!(running.contains("❌ shell · bad cmd (1s)"), "{running}");
        assert!(running.contains("❌ spawn_agent · gpt-5"), "{running}");
        assert!(running.contains("❌ image_gen · out.png"), "{running}");
        assert!(!running.contains("C:\\Users\\secret"), "{running}");
        assert!(running.contains("✅ file_change · dir (+1)"), "{running}");
        assert!(running.contains("⏳ image_view · frame.jpg"), "{running}");
        assert!(running.contains("(중단: !stop)"), "{running}");

        let finished = card.finished("✅ Codex 작업 완료");
        assert!(finished.starts_with("✅ Codex 작업 완료 ("), "{finished}");
        assert!(finished.contains("도구 6회)"), "{finished}");
    }

    #[test]
    fn resolve_channel_rejects_held_baseline_and_stale_generation_jobs() {
        let mut held_start = job("t-held", 1005, QueueJobState::Starting, None, false);
        held_start.last_error = "ambiguous start".into();
        let mut with_baseline = job("t-base", 1006, QueueJobState::Starting, None, false);
        with_baseline.baseline_turn_ids = vec!["turn-old".into()];
        let mut old_gen = job(
            "t-oldgen",
            1007,
            QueueJobState::Running,
            Some("turn-g"),
            false,
        );
        old_gen.execution_generation = Some(1);

        let jobs = vec![
            job("t-run", 1001, QueueJobState::Running, Some("turn-1"), false),
            job("t-start", 1002, QueueJobState::Starting, None, false),
            job("t-pending", 1003, QueueJobState::Pending, None, false),
            job("t-goal", 1004, QueueJobState::Running, Some("turn-g"), true),
            held_start,
            with_baseline,
            old_gen,
            job("t-zero", 0, QueueJobState::Running, Some("turn-z"), false),
            job("t-neg", -5, QueueJobState::Running, Some("turn-n"), false),
        ];

        assert_eq!(resolve_channel(&jobs, "t-run", "turn-1", 1), Some(1001));
        assert_eq!(resolve_channel(&jobs, "t-run", "turn-other", 1), None);
        assert_eq!(
            resolve_channel(&jobs, "t-start", "turn-early", 1),
            Some(1002)
        );
        assert_eq!(resolve_channel(&jobs, "t-pending", "turn-p", 1), None);
        assert_eq!(resolve_channel(&jobs, "t-goal", "turn-g", 1), None);
        assert_eq!(resolve_channel(&jobs, "t-held", "turn-desktop", 1), None);
        assert_eq!(resolve_channel(&jobs, "t-base", "turn-old", 1), None);
        assert_eq!(resolve_channel(&jobs, "t-base", "turn-new", 1), Some(1006));
        assert_eq!(resolve_channel(&jobs, "t-oldgen", "turn-g", 2), None);
        assert_eq!(resolve_channel(&jobs, "t-zero", "turn-z", 1), None);
        assert_eq!(resolve_channel(&jobs, "t-neg", "turn-n", 1), None);
        assert_eq!(resolve_channel(&jobs, "desktop-only", "turn-d", 1), None);
        assert_eq!(
            classify_lookup(&jobs, true, "t-run", "turn-1", 1),
            TurnLookup::Unmapped
        );
        assert_eq!(
            classify_lookup(&jobs, false, "t-goal", "turn-2", 1),
            TurnLookup::PendingThreadActivity
        );
        assert_eq!(
            classify_lookup(&jobs, false, "t-held", "turn-desktop", 1),
            TurnLookup::Unmapped
        );
        assert_eq!(
            classify_lookup(&jobs, false, "t-base", "turn-old", 1),
            TurnLookup::Unmapped
        );
    }

    fn spawn_worker(
        db: PathBuf,
        server: &Arc<FakeServer>,
        transport: &Arc<FakeTransport>,
        open_delay: Duration,
        tick_interval: Duration,
    ) -> (
        broadcast::Sender<ResidentNotificationEvent>,
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::clone(server);
        let transport = Arc::clone(transport);
        let handle = tokio::spawn(async move {
            run_with_transport(
                rx,
                server.as_ref(),
                db,
                transport.as_ref(),
                shutdown_rx,
                open_delay,
                Duration::from_millis(10),
                tick_interval,
            )
            .await;
        });
        (tx, shutdown_tx, handle)
    }

    #[tokio::test]
    async fn worker_opens_edits_and_finalizes_discord_turn_and_ignores_desktop_turn() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(
            &db,
            "job-discord",
            "thread-discord",
            4242,
            Some("turn-1"),
            1,
        );
        let server = Arc::new(FakeServer::new(1));
        server.set_active("thread-discord", Some("turn-1"));
        let transport = Arc::new(FakeTransport::new());
        let (tx, shutdown_tx, handle) = spawn_worker(
            db,
            &server,
            &transport,
            Duration::from_millis(20),
            Duration::from_millis(50),
        );

        for (method, params) in [
            (
                "turn/started",
                json!({"threadId": "thread-desktop", "turn": {"id": "turn-d"}}),
            ),
            (
                "item/reasoning/summaryTextDelta",
                json!({"threadId": "thread-desktop", "turnId": "turn-d", "delta": "desktop secret"}),
            ),
            (
                "turn/completed",
                json!({"threadId": "thread-desktop", "turn": {"id": "turn-d", "status": "completed"}}),
            ),
            (
                "turn/started",
                json!({"threadId": "thread-discord", "turn": {"id": "turn-1"}}),
            ),
            (
                "item/reasoning/summaryTextDelta",
                json!({"threadId": "thread-discord", "turnId": "turn-1", "delta": "코드 분석 중"}),
            ),
        ] {
            tx.send(notif(1, method, params)).unwrap();
        }
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 4242, .. }))
            })
            .await;
        for (method, params) in [
            (
                "item/started",
                json!({"threadId": "thread-discord", "turnId": "turn-1", "item": {"type": "commandExecution", "id": "c1", "command": "cargo test"}}),
            ),
            (
                "item/completed",
                json!({"threadId": "thread-discord", "turnId": "turn-1", "item": {"type": "commandExecution", "id": "c1", "command": "cargo test", "status": "completed", "durationMs": 2500}}),
            ),
            (
                "turn/completed",
                json!({"threadId": "thread-discord", "turn": {"id": "turn-1", "status": "completed"}}),
            ),
        ] {
            tx.send(notif(1, method, params)).unwrap();
        }
        let ops = transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 4242, text, .. } if text.contains("✅ Codex 작업 완료"))
                })
            })
            .await;

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        assert!(
            ops.iter().all(|op| match op {
                Op::Create { channel, .. } | Op::Edit { channel, .. } => *channel == 4242,
            }),
            "unexpected channel in {ops:?}"
        );
        assert!(
            matches!(ops.first(), Some(Op::Create { channel: 4242, text, .. }) if text.contains("🧠 Codex 추론 및 작업 중…") && text.contains("코드 분석 중")),
            "ops={ops:?}"
        );
        assert!(
            matches!(ops.last(), Some(Op::Edit { channel: 4242, text, .. }) if text.contains("✅ Codex 작업 완료") && text.contains("cargo test") && text.contains("(2s)")),
            "ops={ops:?}"
        );
    }

    #[tokio::test]
    async fn worker_finalizes_zombie_card_on_restart_with_zero_gen2_traffic() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-z", "th-z", 5100, Some("t-z"), 1);

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-z", Some("t-z"));
        let transport = Arc::new(FakeTransport::new());
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            let db = db.clone();
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(15),
                    Duration::from_millis(10),
                    Duration::from_secs(5),
                )
                .await;
            }
        });

        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-z", "turnId": "t-z", "delta": "작업 중"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 5100, .. }))
            })
            .await;

        // App-server restarts with ZERO subsequent Gen-2 notifications.
        server.trigger_restart(2);
        let ops = transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 5100, text, .. } if text.contains("연결 재시작"))
                })
            })
            .await;
        assert!(ops.iter().any(
            |op| matches!(op, Op::Edit { channel: 5100, text, .. } if text.contains("연결 재시작"))
        ));

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn worker_stops_editing_after_permanent_discord_error() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-404", "th-404", 5200, Some("t-404"), 1);

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-404", Some("t-404"));
        let transport = Arc::new(FakeTransport::new());
        transport.set_edit_outcome(EditOutcome::Permanent);
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            let db = db.clone();
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(15),
                    Duration::from_millis(10),
                    Duration::from_millis(25),
                )
                .await;
            }
        });

        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-404", "turnId": "t-404", "delta": "1단계"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 5200, .. }))
            })
            .await;

        // First edit fails permanently (e.g., 404 deleted card).
        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-404", "turnId": "t-404", "delta": " 2단계"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Edit { channel: 5200, .. }))
            })
            .await;

        // Further updates, ticks, and completion must NOT issue more edits.
        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-404", "turnId": "t-404", "delta": " 3단계"}),
        ))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        tx.send(notif(
            1,
            "turn/completed",
            json!({"threadId": "th-404", "turn": {"id": "t-404", "status": "completed"}}),
        ))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        let edits = transport
            .ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Edit { channel: 5200, .. }))
            .count();
        assert_eq!(edits, 1, "permanent 404/403 must stop further edits");
    }

    #[tokio::test]
    async fn worker_tracks_goal_continuation_turn_without_negative_caching() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-goal", "th-goal", 5300, Some("t-1"), 1);
        mark_goal_waiting(&db, "j-goal", "t-1", 1).unwrap();

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-goal", Some("t-2"));
        let transport = Arc::new(FakeTransport::new());
        let db_clone = db.clone();
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db_clone,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(15),
                    Duration::from_millis(10),
                    Duration::from_secs(5),
                )
                .await;
            }
        });

        // Early Turn 2 notification arrives before completion_worker attaches t-2.
        tx.send(notif(
            1,
            "turn/started",
            json!({"threadId": "th-goal", "turn": {"id": "t-2"}}),
        ))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // completion_worker now attaches Turn 2; stream deltas until the 250ms
        // PendingThreadActivity throttle expires (far below the 30s Unmapped TTL).
        assert!(attach_goal_turn(&db, "th-goal", "t-2", 1).unwrap());
        let ops = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                tx.send(notif(
                    1,
                    "item/reasoning/summaryTextDelta",
                    json!({"threadId": "th-goal", "turnId": "t-2", "delta": "목표 2단계"}),
                ))
                .unwrap();
                let snapshot = transport.ops();
                if snapshot.iter().any(|op| {
                    matches!(op, Op::Create { channel: 5300, text, .. } if text.contains("목표 2단계"))
                }) {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        })
        .await
        .expect("goal turn should attach once 250ms throttle expires (not 30s negative cache)");
        assert!(ops.iter().any(|op| {
            matches!(op, Op::Create { channel: 5300, text, .. } if text.contains("목표 2단계"))
        }));

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn worker_does_not_spam_cards_when_quarantined_on_same_generation() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-q", "th-q", 5400, Some("t-q"), 1);

        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-q", Some("t-q"));
        let transport = Arc::new(FakeTransport::new());
        let (tx, shutdown_tx, handle) = spawn_worker(
            db,
            &server,
            &transport,
            Duration::from_millis(15),
            Duration::from_millis(30),
        );

        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-q", "turnId": "t-q", "delta": "1차"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 5400, .. }))
            })
            .await;

        // Quarantine/restart_pending fires on the SAME generation while deltas keep streaming.
        server.trigger_quarantine_same_generation(1);
        transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 5400, text, .. } if text.contains("연결 재시작"))
                })
            })
            .await;

        for step in [" 2차", " 3차", " 4차"] {
            tx.send(notif(
                1,
                "item/reasoning/summaryTextDelta",
                json!({"threadId": "th-q", "turnId": "t-q", "delta": step}),
            ))
            .unwrap();
            tokio::time::sleep(Duration::from_millis(35)).await;
        }

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        let creates = transport
            .ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Create { channel: 5400, .. }))
            .count();
        assert_eq!(creates, 1, "same-gen quarantine must not recreate cards");
    }

    #[tokio::test]
    async fn worker_reconciles_missed_completion_immediately_via_active_turn_id() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-gap", "th-gap", 7001, Some("t-gap"), 1);

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-gap", Some("t-gap"));
        let transport = Arc::new(FakeTransport::new());
        let db_clone = db.clone();
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db_clone,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(10),
                    Duration::from_millis(10),
                    Duration::from_millis(30),
                )
                .await;
            }
        });

        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-gap", "turnId": "t-gap", "delta": "작업 시작"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 7001, .. }))
            })
            .await;

        // Even while SQLite still shows Running, app-server no longer has t-gap active.
        server.set_active("th-gap", None);
        tx.send(ResidentNotificationEvent::Gap {
            generation: 1,
            skipped: 5,
        })
        .unwrap();
        let ops = transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 7001, text, .. } if text.contains("상태 동기화"))
                })
            })
            .await;

        // Transport failure on a new generation must never exit the worker.
        server.mark_healthy(2);
        server.set_active("th-gen2", Some("t-gen2"));
        transport.fail_create.store(true, Ordering::SeqCst);
        seed_job(&db, "j-gen2", "th-gen2", 7002, Some("t-gen2"), 2);
        tx.send(notif(
            2,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-gen2", "turnId": "t-gen2", "delta": "실패해도 생존"}),
        ))
        .unwrap();
        transport.wait_failed_create().await;
        // M10: retry after create failure MUST reuse the exact same deterministic nonce key!
        transport.fail_create.store(false, Ordering::SeqCst);
        let _ = transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 7002, .. }))
            })
            .await;
        let gen2_keys: Vec<String> = transport
            .create_keys
            .lock()
            .unwrap()
            .iter()
            .filter(|(ch, _)| *ch == 7002)
            .map(|(_, k)| k.clone())
            .collect();
        assert!(
            gen2_keys.len() >= 2 && gen2_keys.iter().all(|k| k == "codex-card:th-gen2:t-gen2"),
            "create retries must reuse deterministic nonce key: {gen2_keys:?}"
        );

        assert!(!handle.is_finished());
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(
            ops.iter().any(|op| matches!(op, Op::Edit { channel: 7001, text, .. } if text.contains("상태 동기화"))),
            "ops={ops:?}"
        );
    }

    #[tokio::test]
    async fn worker_skips_fast_turn_and_opens_quiet_starting_turn() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j-fast", "th-fast", 6001, Some("t-fast"), 1);
        seed_job(&db, "j-start", "th-start", 8001, None, 1);

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-start", Some("t-early"));
        let transport = Arc::new(FakeTransport::new());
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            let db = db.clone();
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(35),
                    Duration::from_millis(10),
                    Duration::from_secs(5),
                )
                .await;
            }
        });

        // Fast turn completes before open_delay -> zero cards on channel 6001.
        tx.send(notif(
            1,
            "turn/started",
            json!({"threadId": "th-fast", "turn": {"id": "t-fast"}}),
        ))
        .unwrap();
        tx.send(notif(
            1,
            "turn/completed",
            json!({"threadId": "th-fast", "turn": {"id": "t-fast", "status": "completed"}}),
        ))
        .unwrap();
        // Quiet Starting turn buffers events without posting until Running confirms exact turn_id (H4).
        tx.send(notif(
            1,
            "turn/started",
            json!({"threadId": "th-start", "turn": {"id": "t-foreign"}}),
        ))
        .unwrap();
        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-start", "turnId": "t-foreign", "delta": "foreign secret"}),
        ))
        .unwrap();
        tx.send(notif(
            1,
            "turn/started",
            json!({"threadId": "th-start", "turn": {"id": "t-early"}}),
        ))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            transport.ops().is_empty(),
            "unconfirmed Starting turns must not post to Discord before Running.turn_id is confirmed"
        );
        mark_running(&db, "j-start", "t-early", 1).unwrap();
        let ops = transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Create { channel: 8001, text, .. } if text.contains("💭 생각 중…"))
                })
            })
            .await;

        assert!(
            ops.iter()
                .all(|op| matches!(op, Op::Create { channel: 8001, text, .. } if !text.contains("foreign secret"))),
            "fast or foreign turn must not create a card: {ops:?}"
        );
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        // Shutdown must close any open progress card cleanly (M17).
        assert!(
            transport.ops().iter().any(
                |op| matches!(op, Op::Edit { channel: 8001, text, .. } if text.contains("종료"))
            ),
            "open card must be finalized on graceful shutdown"
        );
    }

    #[test]
    fn redact_sensitive_text_keeps_command_ux_while_masking_secrets() {
        let cmd = "curl -H Bearer eyJhbGciOiJIUzI1NiJ9 --token abc123 https://user:pass@api.example.com/v1 API_KEY=secret999 sk-1234567890abcdef";
        let redacted = redact_sensitive_text(cmd);
        assert!(redacted.contains("curl -H Bearer [REDACTED]"));
        assert!(redacted.contains("--token [REDACTED]"));
        assert!(redacted.contains("https://[REDACTED]@api.example.com/v1"));
        assert!(redacted.contains("API_KEY=[REDACTED]"));
        assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("user:pass"));
        assert!(!redacted.contains("secret999"));
        assert!(!redacted.contains("sk-1234567890abcdef"));
    }

    #[tokio::test]
    async fn worker_finalizes_interrupted_and_failed_turns_with_distinct_headlines() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("mirror.sqlite");
        seed_job(&db, "j1", "th-1", 5001, Some("t-int"), 1);
        seed_job(&db, "j2", "th-2", 5002, Some("t-fail"), 1);

        let (tx, rx) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = Arc::new(FakeServer::new(1));
        server.set_active("th-1", Some("t-int"));
        server.set_active("th-2", Some("t-fail"));
        let transport = Arc::new(FakeTransport::new());
        let handle = tokio::spawn({
            let server = Arc::clone(&server);
            let transport = Arc::clone(&transport);
            let db = db.clone();
            async move {
                run_with_transport(
                    rx,
                    server.as_ref(),
                    db,
                    transport.as_ref(),
                    shutdown_rx,
                    Duration::from_millis(15),
                    Duration::from_millis(10),
                    Duration::from_secs(5),
                )
                .await;
            }
        });

        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-1", "turnId": "t-int", "delta": "생각"}),
        ))
        .unwrap();
        tx.send(notif(
            1,
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th-2", "turnId": "t-fail", "delta": "생각"}),
        ))
        .unwrap();
        transport
            .wait_for(|ops| {
                ops.iter()
                    .any(|op| matches!(op, Op::Create { channel: 5001, .. }))
                    && ops
                        .iter()
                        .any(|op| matches!(op, Op::Create { channel: 5002, .. }))
            })
            .await;
        tx.send(notif(
            1,
            "turn/completed",
            json!({"threadId": "th-1", "turn": {"id": "t-int", "status": "interrupted"}}),
        ))
        .unwrap();
        tx.send(notif(
            1,
            "turn/completed",
            json!({"threadId": "th-2", "turn": {"id": "t-fail", "status": "failed", "error": {"message": "boom"}}}),
        ))
        .unwrap();
        let ops = transport
            .wait_for(|ops| {
                ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 5001, text, .. } if text.contains("⏹️ Codex 작업 중단됨"))
                }) && ops.iter().any(|op| {
                    matches!(op, Op::Edit { channel: 5002, text, .. } if text.contains("⚠️ Codex 작업 실패"))
                })
            })
            .await;

        assert!(ops.iter().any(|op| matches!(op, Op::Edit { channel: 5001, text, .. } if text.contains("⏹️ Codex 작업 중단됨"))));
        assert!(ops.iter().any(|op| matches!(op, Op::Edit { channel: 5002, text, .. } if text.contains("⚠️ Codex 작업 실패"))));
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn redact_sensitive_text_covers_headers_quotes_urls_json_and_split_tokens() {
        let header_cmd = r#"curl -H "Authorization: Bearer super-secret-jwt" -H "X-Api-Key: k999" "https://alice:p@ssword@api.example.com/v1""#;
        let redacted = redact_sensitive_text(header_cmd);
        assert!(redacted.contains("curl"), "{redacted}");
        assert!(redacted.contains("api.example.com/v1"), "{redacted}");
        assert!(!redacted.contains("super-secret-jwt"), "{redacted}");
        assert!(!redacted.contains("k999"), "{redacted}");
        assert!(!redacted.contains("p@ssword"), "{redacted}");

        let quoted =
            r#"tool --password "multi word secret" --api_key="a=b c" {"token": "tok-value"}"#;
        let redacted_q = redact_sensitive_text(quoted);
        assert!(redacted_q.contains("tool"), "{redacted_q}");
        assert!(!redacted_q.contains("multi word secret"), "{redacted_q}");
        assert!(!redacted_q.contains("a=b c"), "{redacted_q}");
        assert!(!redacted_q.contains("tok-value"), "{redacted_q}");
    }

    #[tokio::test]
    async fn slow_head_cleanup_items_back_off_and_do_not_starve_later_cards() {
        struct SlowHeadTransport {
            edited: std::sync::Mutex<Vec<u64>>,
        }
        impl ProgressTransport for SlowHeadTransport {
            fn create<'a>(
                &'a self,
                _channel: u64,
                _key: &'a str,
                _text: &'a str,
            ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + 'a>> {
                Box::pin(async { Some(1) })
            }
            fn edit<'a>(
                &'a self,
                _channel: u64,
                message_id: u64,
                _text: &'a str,
            ) -> Pin<Box<dyn Future<Output = EditOutcome> + Send + 'a>> {
                Box::pin(async move {
                    if message_id <= 4 {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        return EditOutcome::Transient;
                    }
                    self.edited.lock().unwrap().push(message_id);
                    EditOutcome::Ok
                })
            }
        }
        let transport = SlowHeadTransport {
            edited: std::sync::Mutex::new(Vec::new()),
        };
        let mut state = WorkerState::new(
            PathBuf::from("unused.sqlite"),
            Duration::from_millis(10),
            Duration::from_millis(10),
            Duration::from_secs(1),
        );
        for id in 1..=5 {
            state.enqueue_cleanup(100, id, format!("done {id}"));
        }
        let (_tx, mut shutdown) = watch::channel(false);
        // Batch 1 starts 1..=4 which hang past CLEANUP_BATCH_BUDGET; 5 is unattempted.
        state
            .drain_cleanup_batch(&transport, &mut shutdown, MAX_CLEANUP_PER_BATCH)
            .await;
        // 1..=4 must now be backed off at the tail with attempts==1, leaving 5 at the front.
        assert_eq!(state.cleanup_queue.front().map(|i| i.message_id), Some(5));
        assert!(
            state
                .cleanup_queue
                .iter()
                .filter(|i| i.message_id <= 4)
                .all(|i| i.attempts == 1)
        );
        // Batch 2 immediately finalizes healthy card #5 without being starved by 1..=4 (R3-M5).
        state
            .drain_cleanup_batch(&transport, &mut shutdown, MAX_CLEANUP_PER_BATCH)
            .await;
        assert_eq!(*transport.edited.lock().unwrap(), vec![5]);
    }
}
