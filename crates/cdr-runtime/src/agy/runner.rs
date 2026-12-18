//! The official CLI owns authentication and tools. This adapter speaks ACP
//! JSON-RPC to one persistent `agy acp --stdio` server shared by every turn;
//! it never reads Google tokens.
use super::{
    AgyError, Result,
    config::{self, AgyConfig},
    models::{ModelCatalog, ModelSnapshot},
    processes::{ACP_KEY, Processes},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
};

pub(super) mod process;

const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

type Settings = (Option<String>, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum AppliedField {
    Unknown,
    Default,
    Explicit(String),
}

impl AppliedField {
    fn from_desired(value: Option<&str>) -> Self {
        match value {
            Some(v) => Self::Explicit(v.to_owned()),
            None => Self::Default,
        }
    }

    fn needs_default_reset(&self, desired: &Self) -> bool {
        matches!(desired, Self::Default) && !matches!(self, Self::Default)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AppliedSettings {
    model: AppliedField,
    level: AppliedField,
}

pub(super) fn acp_arguments(config: &AgyConfig) -> Vec<String> {
    let mut args = vec!["acp".into(), "--stdio".into()];
    for project in &config.projects {
        args.extend([
            "--add-dir".into(),
            project.cwd.to_string_lossy().into_owned(),
        ]);
    }
    if config.auto_approve {
        args.push("--dangerously-skip-permissions".into());
    }
    args
}

/// Exact wire-delivery state of a turn's `session/prompt` request (R4-M5).
/// Separates channel queueing from actual `stdin.write_all` + `stdin.flush` completion.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PromptDelivery {
    /// Confirmed never written to ACP stdin (cancelled before `write_all` started).
    NotSent = 0,
    /// `stdin.write_all`/`flush` began but did not confirm completion before cancellation/error.
    Unknown = 1,
    /// Confirmed written AND flushed to ACP stdin.
    Written = 2,
}

pub(super) struct PromptDeliveryState(AtomicU8);

impl PromptDeliveryState {
    pub(super) const fn new() -> Self {
        Self(AtomicU8::new(PromptDelivery::NotSent as u8))
    }

    // Internal only. Once cancellation wins the writer can never claim this prompt.
    const CANCELLED: u8 = 3;

    fn try_begin_write(&self) -> bool {
        self.0
            .compare_exchange(
                PromptDelivery::NotSent as u8,
                PromptDelivery::Unknown as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn try_cancel_before_write(&self) -> bool {
        self.0
            .compare_exchange(
                PromptDelivery::NotSent as u8,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn mark_written(&self) {
        self.0
            .store(PromptDelivery::Written as u8, Ordering::Release);
    }

    pub(super) fn load(&self) -> PromptDelivery {
        match self.0.load(Ordering::Acquire) {
            0 | Self::CANCELLED => PromptDelivery::NotSent,
            2 => PromptDelivery::Written,
            _ => PromptDelivery::Unknown,
        }
    }
}

struct WriterItem {
    line: Vec<u8>,
    delivery: Option<Arc<PromptDeliveryState>>,
    ack: Option<oneshot::Sender<Result<()>>>,
}

/// One live ACP server connection: responses are routed by request id and
/// `session/update` notifications by session id, so concurrent turns share it.
pub(super) struct Acp {
    /// Whole JSON-RPC lines for the single stdin writer task: each line is
    /// written atomically and callers needing wire-flush confirmation await `ack`.
    writer: mpsc::Sender<WriterItem>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    sessions: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    loaded: Mutex<HashSet<String>>,
    /// Confirmed `(model, thought_level)` per session, distinguishing `Default` from `Unknown` (M15).
    applied: Mutex<HashMap<String, AppliedSettings>>,
    /// Live CLI default `(model, thought_level)` observed from ACP `session/new`.
    default_settings: Mutex<Settings>,
    /// Workspaces granted by `--add-dir` when this server was launched.
    dirs: HashSet<PathBuf>,
    closed: AtomicBool,
    /// Turns holding a [`TurnGuard`]: counted from `connect`, so a turn still
    /// opening its session keeps the server from being relaunched or retired.
    active_turns: AtomicUsize,
}

/// One turn's claim on the shared server; taken under the `processes.acp`
/// lock in `connect` and released on every exit path, including unwinding.
struct TurnGuard(Arc<Acp>);
impl TurnGuard {
    fn claim(acp: &Arc<Acp>) -> Self {
        acp.active_turns.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(acp))
    }
}
impl std::ops::Deref for TurnGuard {
    type Target = Acp;
    fn deref(&self) -> &Acp {
        &self.0
    }
}
impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.0.active_turns.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| AgyError::Invalid("AGY ACP state unavailable".into()))
}

fn encode(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

impl Acp {
    async fn write(&self, message: &Value) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .writer
            .send(WriterItem {
                line: encode(message),
                delivery: None,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            // Wake every waiter now instead of when the reader notices EOF.
            self.close();
            return Err(AgyError::Protocol(
                "AGY ACP server stopped accepting input".into(),
            ));
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.close();
                Err(error)
            }
            Err(_) => {
                self.close();
                Err(AgyError::Protocol(
                    "AGY ACP server stopped accepting input".into(),
                ))
            }
        }
    }

    async fn send_tracked(
        &self,
        method: &str,
        params: Value,
        delivery: Option<Arc<PromptDeliveryState>>,
    ) -> Result<Request<'_>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, response) = oneshot::channel();
        {
            // Checked under the lock `close` clears, so no waiter is stranded.
            let mut pending = lock(&self.pending)?;
            if self.closed.load(Ordering::Acquire) {
                return Err(AgyError::Protocol("AGY ACP server has exited".into()));
            }
            pending.insert(id, sender);
        }
        // Built before writing so a cancelled caller never leaks its pending entry.
        let request = Request {
            acp: self,
            id,
            response,
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        let line = encode(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        if self
            .writer
            .send(WriterItem {
                line,
                delivery,
                ack: Some(ack_tx),
            })
            .await
            .is_err()
        {
            self.close();
            return Err(AgyError::Protocol(
                "AGY ACP server stopped accepting input".into(),
            ));
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(request),
            Ok(Err(error)) => {
                self.close();
                Err(error)
            }
            Err(_) => {
                self.close();
                Err(AgyError::Protocol(
                    "AGY ACP server stopped accepting input".into(),
                ))
            }
        }
    }

    async fn send(&self, method: &str, params: Value) -> Result<Request<'_>> {
        self.send_tracked(method, params, None).await
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut request = self.send(method, params).await?;
        result(method, (&mut request.response).await)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
    }
}

/// An in-flight request; dropping it forgets the pending entry, so callers
/// that time out or are cancelled leave nothing behind in `Acp::pending`.
struct Request<'a> {
    acp: &'a Acp,
    id: u64,
    response: oneshot::Receiver<Value>,
}
impl Drop for Request<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.acp.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

fn result(
    method: &str,
    response: std::result::Result<Value, oneshot::error::RecvError>,
) -> Result<Value> {
    let mut response = response
        .map_err(|_| AgyError::Protocol(format!("AGY ACP server exited during {method}")))?;
    if let Some(error) = response.get("error") {
        let detail: String = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .chars()
            .take(300)
            .collect();
        return Err(AgyError::Protocol(format!("{method} failed: {detail}")));
    }
    Ok(response
        .get_mut("result")
        .map(Value::take)
        .unwrap_or_default())
}

fn error_reply(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn permission_reply(auto_approve: bool, id: &Value, params: &Value) -> Value {
    let option = params["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("allow")))
        .min_by_key(|o| o["kind"] != "allow_once")
        .and_then(|o| o["optionId"].as_str());
    match option {
        Some(option) if auto_approve => json!({"jsonrpc":"2.0","id":id,
            "result":{"outcome":{"outcome":"selected","optionId":option}}}),
        // Application-level denial, not an unknown method.
        _ => error_reply(id, -32000, "AGY permission requests require auto_approve"),
    }
}

async fn read(acp: Arc<Acp>, stdout: process::Reader, auto_approve: bool) {
    let mut stdout = BufReader::new(stdout);
    let mut buffer = Vec::new();
    while let Ok(Some(line)) = bounded_line(&mut stdout, &mut buffer).await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match (message["method"].as_str(), message.get("id")) {
            // Server requests are always answered so the server never deadlocks.
            // `try_send` keeps stdout draining; a full queue means stdin is wedged.
            (Some(method), Some(id)) => {
                let reply = if method == "session/request_permission" {
                    permission_reply(auto_approve, id, &message["params"])
                } else {
                    error_reply(id, -32601, "method not supported by this client")
                };
                if acp
                    .writer
                    .try_send(WriterItem {
                        line: encode(&reply),
                        delivery: None,
                        ack: None,
                    })
                    .is_err()
                {
                    break;
                }
            }
            (Some("session/update"), None) => {
                let session = message["params"]["sessionId"].as_str().unwrap_or_default();
                let sender = acp
                    .sessions
                    .lock()
                    .ok()
                    .and_then(|sessions| sessions.get(session).cloned());
                if let Some(sender) = sender {
                    // Waits only while the turn's queue is full; a finished turn drops its receiver.
                    let _ = sender.send(message["params"]["update"].clone()).await;
                }
            }
            (None, Some(id)) => {
                let waiter = id
                    .as_u64()
                    .and_then(|id| acp.pending.lock().ok()?.remove(&id));
                if let Some(waiter) = waiter {
                    let _ = waiter.send(message);
                }
            }
            _ => {}
        }
    }
    acp.close();
}

async fn connect(
    config: &AgyConfig,
    cwd: &Path,
    processes: &Processes,
    stop: &mut watch::Receiver<bool>,
) -> Result<TurnGuard> {
    let mut slot = processes.acp.lock().await;
    if let Some(acp) = slot.as_ref()
        && !acp.closed.load(Ordering::Acquire)
        && matches!(processes.try_wait(ACP_KEY), Ok(None))
        && (acp.dirs.contains(cwd) || acp.active_turns.load(Ordering::Acquire) > 0)
    {
        // ponytail: a busy server keeps serving a newly added workspace without
        // its --add-dir; it is relaunched with it at the next idle connect.
        return Ok(TurnGuard::claim(acp));
    }
    if let Some(old) = slot.take() {
        old.close();
    }
    // A crashed, disconnected, or idle server missing a new workspace is reaped
    // before its replacement starts with the expanded --add-dir list.
    processes.cleanup(ACP_KEY).await?;
    let (stdin, stdout, mut stderr) =
        processes.launch_piped(ACP_KEY, &config.executable, &acp_arguments(config), cwd)?;
    // Diagnostics may contain credentials: drain them unread to avoid pipe deadlock.
    tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
    let (writer, lines) = mpsc::channel::<WriterItem>(64);
    let acp = Arc::new(Acp {
        writer,
        next: AtomicU64::new(1),
        pending: Mutex::default(),
        sessions: Mutex::default(),
        loaded: Mutex::default(),
        applied: Mutex::default(),
        default_settings: Mutex::default(),
        dirs: config.projects.iter().map(|p| p.cwd.clone()).collect(),
        closed: AtomicBool::new(false),
        active_turns: AtomicUsize::new(0),
    });
    spawn_stdin_writer(Arc::downgrade(&acp), stdin, lines);
    tokio::spawn(read(Arc::clone(&acp), stdout, config.auto_approve));
    let initialized = tokio::select! {
        biased;
        _ = stop.changed() => None,
        initialized = tokio::time::timeout(
            Duration::from_secs(30),
            acp.call(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            ),
        ) => Some(initialized),
    };
    match initialized {
        Some(Ok(Ok(result))) if result.get("protocolVersion") == Some(&json!(1)) => {}
        failure => {
            acp.close();
            processes.cleanup(ACP_KEY).await?;
            return Err(match failure {
                None => AgyError::Stopped,
                Some(Ok(Err(error))) => error,
                _ => AgyError::Protocol("AGY ACP initialize did not complete".into()),
            });
        }
    }
    *slot = Some(Arc::clone(&acp));
    Ok(TurnGuard::claim(&acp))
}

#[allow(
    clippy::too_many_lines,
    reason = "per-field model and thought_level resolution, pre-RPC invalidation, and immediate confirmation stay atomic"
)]
async fn apply_session_settings(
    acp: &Acp,
    config: &AgyConfig,
    session: &str,
    catalog: Option<&ModelCatalog>,
) -> Result<()> {
    let desired_model =
        AppliedField::from_desired(config.model.as_deref().filter(|m| !m.is_empty()));
    let desired_level = AppliedField::from_desired(config.thought_level.as_deref());
    let desired = AppliedSettings {
        model: desired_model.clone(),
        level: desired_level.clone(),
    };
    let previous = lock(&acp.applied)?.get(session).cloned();
    if previous.as_ref() == Some(&desired) {
        return Ok(());
    }
    // A new session starts at server defaults; a resumed one is recorded as `Unknown`.
    let prev = previous.unwrap_or(AppliedSettings {
        model: AppliedField::Default,
        level: AppliedField::Default,
    });
    let reset_model = prev.model.needs_default_reset(&desired.model);
    let reset_level = prev.level.needs_default_reset(&desired.level);
    // `set_model("…-xhigh")` already applies its own effort; resetting `thought_level` to
    // the CLI default afterwards would silently downgrade it (e.g. to `…-high`).
    let tier_default = match &desired.model {
        AppliedField::Explicit(m) if desired.level == AppliedField::Default => {
            config::embedded_tier(m)
        }
        _ => None,
    };
    let (mut default_model, mut default_level) = lock(&acp.default_settings)?.clone();
    let need_model = reset_model && default_model.is_none();
    let need_level = reset_level && default_level.is_none() && tier_default.is_none();
    if (need_model || need_level)
        && let Some(catalog) = catalog
    {
        let (cli_model, cli_level) = catalog
            .resolve_cli_default(&config.executable, need_model, need_level)
            .await;
        if default_model.is_none() {
            default_model = cli_model;
        }
        if default_level.is_none() {
            default_level = cli_level;
        }
        if let Ok(mut defaults) = acp.default_settings.lock() {
            if defaults.0.is_none() {
                defaults.0.clone_from(&default_model);
            }
            if defaults.1.is_none() {
                defaults.1.clone_from(&default_level);
            }
        }
    }
    let mut current = prev.clone();
    let mut model_changed = false;
    if desired.model != current.model {
        let model_to_send = match &desired.model {
            AppliedField::Explicit(m) => Some(m.as_str()),
            AppliedField::Default if reset_model => default_model.as_deref(),
            AppliedField::Default | AppliedField::Unknown => None,
        };
        match model_to_send {
            Some(model) => {
                // M15: mark session unconfirmed BEFORE RPC so mid-flight cancellation never
                // leaves stale `(old_model, old_level)` cached.
                lock(&acp.applied)?.insert(
                    session.to_owned(),
                    AppliedSettings {
                        model: AppliedField::Unknown,
                        level: AppliedField::Unknown,
                    },
                );
                match acp
                    .call(
                        "session/set_model",
                        json!({"sessionId":session,"modelId":model}),
                    )
                    .await
                {
                    Ok(_) => {
                        current.model = desired.model.clone();
                        model_changed = true;
                        // Persist confirmed new model with unconfirmed effort immediately so
                        // cancellation during set_config_option still remembers the new model.
                        let post_model_level = if matches!(desired.level, AppliedField::Default)
                            && (!reset_level || tier_default.is_some())
                        {
                            AppliedField::Default
                        } else {
                            AppliedField::Unknown
                        };
                        current.level = post_model_level.clone();
                        lock(&acp.applied)?.insert(
                            session.to_owned(),
                            AppliedSettings {
                                model: current.model.clone(),
                                level: post_model_level,
                            },
                        );
                    }
                    Err(error) => {
                        current.model = prev.model.clone();
                        lock(&acp.applied)?.insert(session.to_owned(), current.clone());
                        eprintln!("agy_set_model_failed model={model} error={error}");
                    }
                }
            }
            None if reset_model => {
                eprintln!("agy_reset_model_default_unknown session={session}");
            }
            None => {
                current.model = AppliedField::Default;
            }
        }
    }
    let level_dirty = desired.level != current.level
        || (model_changed && matches!(desired.level, AppliedField::Explicit(_)));
    if level_dirty {
        let level_to_send = match &desired.level {
            AppliedField::Explicit(level) => Some(level.as_str()),
            // Same tiered model with an explicit effort reset: restore its own tier.
            AppliedField::Default if tier_default.is_some() => tier_default,
            AppliedField::Default
                if reset_level || matches!(current.level, AppliedField::Unknown) =>
            {
                default_level.as_deref()
            }
            AppliedField::Default | AppliedField::Unknown => None,
        };
        match level_to_send {
            Some(level) => {
                // Mark effort unknown before RPC so cancellation mid-RPC forces a retry.
                lock(&acp.applied)?.insert(
                    session.to_owned(),
                    AppliedSettings {
                        model: current.model.clone(),
                        level: AppliedField::Unknown,
                    },
                );
                match acp
                    .call(
                        "session/set_config_option",
                        json!({"sessionId":session,"configId":"thought_level","value":level}),
                    )
                    .await
                {
                    Ok(_) => {
                        current.level = desired.level.clone();
                    }
                    Err(error) => {
                        current.level = if model_changed {
                            AppliedField::Unknown
                        } else {
                            prev.level.clone()
                        };
                        eprintln!("agy_set_thought_level_failed level={level} error={error}");
                    }
                }
            }
            None if reset_level => {
                eprintln!("agy_reset_thought_level_default_unknown session={session}");
            }
            None => {
                current.level = AppliedField::Default;
            }
        }
    }
    lock(&acp.applied)?.insert(session.to_owned(), current);
    Ok(())
}

async fn open_session(
    acp: &Acp,
    config: &AgyConfig,
    conversation: Option<&str>,
    cwd: &str,
    catalog: Option<&ModelCatalog>,
) -> Result<String> {
    let (session, session_result, is_new) = match conversation {
        Some(id) if lock(&acp.loaded)?.contains(id) => (id.to_owned(), None, false),
        Some(id) => {
            let result = acp
                .call(
                    "session/resume",
                    json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                )
                .await?;
            // M15: a resumed session's server-side settings are UNKNOWN (never assume Default).
            lock(&acp.applied)?.insert(
                id.to_owned(),
                AppliedSettings {
                    model: AppliedField::Unknown,
                    level: AppliedField::Unknown,
                },
            );
            (id.to_owned(), Some(result), false)
        }
        None => {
            let result = acp
                .call("session/new", json!({"cwd":cwd,"mcpServers":[]}))
                .await?;
            let id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| AgyError::Protocol("AGY session/new returned no sessionId".into()))?
                .to_owned();
            (id, Some(result), true)
        }
    };
    if let Some(result) = &session_result {
        if is_new
            && let Some(parsed) = ModelSnapshot::parse_acp_session(result, true)
            && let Ok(mut defaults) = acp.default_settings.lock()
        {
            if parsed.default_model.is_some() {
                defaults.0 = parsed.default_model;
            }
            if parsed.default_thought_level.is_some() {
                defaults.1 = parsed.default_thought_level;
            }
        }
        if let Some(catalog) = catalog {
            catalog.merge_acp(result, is_new);
        }
    }
    apply_session_settings(acp, config, &session, catalog).await?;
    lock(&acp.loaded)?.insert(session.clone());
    Ok(session)
}

fn append(text: &mut String, update: &Value) -> Result<()> {
    if update["sessionUpdate"] != "agent_message_chunk" {
        return Ok(());
    }
    let Some(chunk) = update["content"]["text"].as_str() else {
        return Ok(());
    };
    if text.len().saturating_add(chunk.len()) > MAX_OUTPUT_BYTES {
        return Err(AgyError::Protocol(
            "AGY response exceeds output limit".into(),
        ));
    }
    text.push_str(chunk);
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "prompt execution coordinates wire send confirmation, updates channel, and cancel teardown"
)]
fn spawn_stdin_writer<W>(
    owner: std::sync::Weak<Acp>,
    mut stdin: W,
    mut lines: mpsc::Receiver<WriterItem>,
) where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(item) = lines.recv().await {
            // R4-M5: if the caller was already cancelled while this item sat queued behind
            // a stalled earlier write, skip writing it completely so delivery stays `NotSent`.
            if item.ack.as_ref().is_some_and(oneshot::Sender::is_closed) {
                continue;
            }
            if let Some(delivery) = &item.delivery
                && !delivery.try_begin_write()
            {
                continue;
            }
            let write_res = match stdin.write_all(&item.line).await {
                Ok(()) => stdin.flush().await.map_err(AgyError::Io),
                Err(err) => Err(AgyError::Io(err)),
            };
            let failed = write_res.is_err();
            if !failed && let Some(delivery) = &item.delivery {
                delivery.mark_written();
            }
            if let Some(ack) = item.ack {
                let _ = ack.send(write_res);
            }
            if failed {
                if let Some(acp) = owner.upgrade() {
                    acp.close();
                }
                break;
            }
        }
    });
}

#[allow(
    clippy::too_many_arguments,
    reason = "prompt execution coordinates wire-delivery tracking, updates channel, and cancel teardown"
)]
async fn prompt_turn(
    acp: &Acp,
    processes: &Processes,
    session: &str,
    prompt: &str,
    prompt_delivery: Option<Arc<PromptDeliveryState>>,
    stop: &mut watch::Receiver<bool>,
    updates: &mut mpsc::Receiver<Value>,
    progress: &mut (dyn FnMut(&Value) + Send),
) -> Result<String> {
    let delivery = prompt_delivery.unwrap_or_else(|| Arc::new(PromptDeliveryState::new()));
    // Keep the same request (including its response route) alive through a stop
    // during the flush acknowledgement, so the cancellation drain can settle it.
    let response = async {
        let mut request = acp
            .send_tracked(
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]}),
                Some(Arc::clone(&delivery)),
            )
            .await?;
        Ok::<_, AgyError>((&mut request.response).await)
    };
    tokio::pin!(response);
    let mut text = String::new();
    let outcome = loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break Err(AgyError::Stopped),
            Some(update) = updates.recv() => {
                progress(&update);
                if let Err(error) = append(&mut text, &update) {
                    break Err(error);
                }
            },
            received = &mut response => break Ok(received?),
        }
    };
    let response = match outcome {
        Ok(response) => response,
        Err(error) => {
            if delivery.try_cancel_before_write() {
                return Err(error);
            }
            // ACP cancel is a notification; the server stays up for later turns.
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                acp.write(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}})),
            )
            .await;
            // Consume the cancelled turn's trailing chunks so a later turn on
            // this session never sees them.
            let settled = tokio::time::timeout(Duration::from_millis(500), async {
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut response => break,
                        Some(_) = updates.recv() => {},
                    }
                }
            })
            .await;
            if settled.is_err() {
                // Unknown session state: a later turn must resume it afresh.
                if let Ok(mut loaded) = acp.loaded.lock() {
                    loaded.remove(session);
                }
                // Retire a wedged server only when no sibling turn holds it,
                // including one still opening its session.
                if acp.active_turns.load(Ordering::Acquire) <= 1 {
                    acp.close();
                    let _ = processes.kill(ACP_KEY);
                }
            }
            return Err(error);
        }
    };
    // The reader routes updates before the response, so all chunks are queued.
    while let Ok(update) = updates.try_recv() {
        progress(&update);
        append(&mut text, &update)?;
    }
    let result = result("session/prompt", response)?;
    if let Some(usage) = result.get("usage") {
        progress(&json!({"sessionUpdate":"usage_update","usage":usage}));
    }
    let text = result
        .get("response")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map_or(text, str::to_owned);
    if text.trim().is_empty() {
        return Err(AgyError::Protocol(
            "AGY completed without response text".into(),
        ));
    }
    Ok(text)
}

/// `progress` sees every `session/update` of the turn (thoughts, tool calls,
/// usage) for live status display; it must not block.
#[cfg(all(test, windows))]
#[allow(
    clippy::too_many_arguments,
    reason = "explicit turn dependencies keep cancellation and progress testable"
)]
pub(super) async fn execute<Fut: Future<Output = Result<()>> + Send>(
    config: &AgyConfig,
    prompt: &str,
    conversation: Option<&str>,
    cwd: &Path,
    stop: watch::Receiver<bool>,
    processes: &Processes,
    persist: impl FnMut(String) -> Fut + Send,
    progress: impl FnMut(&Value) + Send,
) -> Result<String> {
    execute_with_catalog_tracked(
        config,
        prompt,
        conversation,
        cwd,
        stop,
        processes,
        None,
        None,
        persist,
        progress,
    )
    .await
}

#[cfg(all(test, windows))]
#[allow(
    clippy::too_many_arguments,
    reason = "explicit turn dependencies keep cancellation and progress testable"
)]
pub(super) async fn execute_with_catalog<Fut: Future<Output = Result<()>> + Send>(
    config: &AgyConfig,
    prompt: &str,
    conversation: Option<&str>,
    cwd: &Path,
    stop: watch::Receiver<bool>,
    processes: &Processes,
    catalog: Option<&ModelCatalog>,
    persist: impl FnMut(String) -> Fut + Send,
    progress: impl FnMut(&Value) + Send,
) -> Result<String> {
    execute_with_catalog_tracked(
        config,
        prompt,
        conversation,
        cwd,
        stop,
        processes,
        catalog,
        None,
        persist,
        progress,
    )
    .await
}

/// `progress` sees every `session/update` of the turn (thoughts, tool calls,
/// usage) for live status display; it must not block.
#[allow(
    clippy::too_many_arguments,
    reason = "explicit turn dependencies keep cancellation and progress testable"
)]
pub(super) async fn execute_with_catalog_tracked<Fut: Future<Output = Result<()>> + Send>(
    config: &AgyConfig,
    prompt: &str,
    conversation: Option<&str>,
    cwd: &Path,
    mut stop: watch::Receiver<bool>,
    processes: &Processes,
    catalog: Option<&ModelCatalog>,
    prompt_delivery: Option<Arc<PromptDeliveryState>>,
    mut persist: impl FnMut(String) -> Fut + Send,
    mut progress: impl FnMut(&Value) + Send,
) -> Result<String> {
    // Marks the current value seen: a steered job resets `stop` to false and
    // its next turn must not wake on the earlier stop.
    if *stop.borrow_and_update() {
        return Err(AgyError::Stopped);
    }
    let acp = connect(config, cwd, processes, &mut stop).await?;
    let cwd = cwd.to_string_lossy();
    let session = tokio::select! {
        biased;
        _ = stop.changed() => return Err(AgyError::Stopped),
        session = open_session(&acp, config, conversation, &cwd, catalog) => session?,
    };
    // The identity is durable before any prompt can create unrecoverable work.
    persist(session.clone()).await?;
    if *stop.borrow() {
        return Err(AgyError::Stopped);
    }
    let (sender, mut updates) = mpsc::channel(256);
    lock(&acp.sessions)?.insert(session.clone(), sender);
    let _registered = SessionGuard {
        acp: &acp,
        session: &session,
    };
    prompt_turn(
        &acp,
        processes,
        &session,
        prompt,
        prompt_delivery,
        &mut stop,
        &mut updates,
        &mut progress,
    )
    .await
}

/// Unregisters a turn's update route on every exit path, including unwinding.
struct SessionGuard<'a> {
    acp: &'a Acp,
    session: &'a str,
}
impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.acp.sessions.lock() {
            sessions.remove(self.session);
        }
    }
}

pub(in crate::agy) async fn bounded_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    bytes: &mut Vec<u8>,
) -> Result<Option<String>> {
    let remaining = MAX_OUTPUT_BYTES
        .saturating_add(1)
        .saturating_sub(bytes.len());
    let read = reader
        .take(remaining as u64)
        .read_until(b'\n', bytes)
        .await?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err(AgyError::Protocol("AGY event exceeds output limit".into()));
    }
    if read == 0 && bytes.is_empty() {
        return Ok(None);
    }
    let line = String::from_utf8(std::mem::take(bytes))
        .map_err(|_| AgyError::Protocol("AGY output is not UTF-8".into()))?;
    Ok(Some(line))
}

#[cfg(test)]
pub(in crate::agy) mod tests;

#[cfg(test)]
mod writer_delivery_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    /// Custom `AsyncWrite` that lets tests stall writes/flushes deterministically to verify
    /// all three `PromptDelivery` transitions (`NotSent` / `Unknown` / `Written`, R4-M5).
    struct GatedWriter {
        written: Arc<Mutex<Vec<u8>>>,
        allow_write: Arc<AtomicBool>,
        allow_flush: Arc<AtomicBool>,
        entered_write: Arc<AtomicBool>,
        wake: Arc<tokio::sync::Notify>,
    }

    impl AsyncWrite for GatedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.entered_write.store(true, Ordering::Release);
            if !self.allow_write.load(Ordering::Acquire) {
                let waker = cx.waker().clone();
                let wake = Arc::clone(&self.wake);
                tokio::spawn(async move {
                    wake.notified().await;
                    waker.wake();
                });
                return Poll::Pending;
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if !self.allow_flush.load(Ordering::Acquire) {
                let waker = cx.waker().clone();
                let wake = Arc::clone(&self.wake);
                tokio::spawn(async move {
                    wake.notified().await;
                    waker.wake();
                });
                return Poll::Pending;
            }
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct TestAcpHarness {
        acp: Arc<Acp>,
        written: Arc<Mutex<Vec<u8>>>,
        entered_write: Arc<AtomicBool>,
        wake: Arc<tokio::sync::Notify>,
    }

    fn make_test_acp(allow_write: Arc<AtomicBool>, allow_flush: Arc<AtomicBool>) -> TestAcpHarness {
        let written = Arc::new(Mutex::new(Vec::new()));
        let entered_write = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(tokio::sync::Notify::new());
        let (writer, lines) = mpsc::channel::<WriterItem>(16);
        let acp = Arc::new(Acp {
            writer,
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            sessions: Mutex::default(),
            loaded: Mutex::default(),
            applied: Mutex::default(),
            default_settings: Mutex::default(),
            dirs: HashSet::new(),
            closed: AtomicBool::new(false),
            active_turns: AtomicUsize::new(0),
        });
        spawn_stdin_writer(
            Arc::downgrade(&acp),
            GatedWriter {
                written: Arc::clone(&written),
                allow_write,
                allow_flush,
                entered_write: Arc::clone(&entered_write),
                wake: Arc::clone(&wake),
            },
            lines,
        );
        TestAcpHarness {
            acp,
            written,
            entered_write,
            wake,
        }
    }

    #[tokio::test]
    async fn cancel_wins_before_writer_claim_even_with_open_ack() {
        let harness = make_test_acp(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
        );
        let delivery = Arc::new(PromptDeliveryState::new());
        assert!(delivery.try_cancel_before_write());
        let (tx, rx) = oneshot::channel();
        harness
            .acp
            .writer
            .send(WriterItem {
                line: b"never".to_vec(),
                delivery: Some(Arc::clone(&delivery)),
                ack: Some(tx),
            })
            .await
            .unwrap();
        assert!(rx.await.is_err());
        assert_eq!(delivery.load(), PromptDelivery::NotSent);
        assert!(harness.written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_during_flush_sends_session_cancel_and_retires_unsettled_session() {
        let flush = Arc::new(AtomicBool::new(false));
        let harness = make_test_acp(Arc::new(AtomicBool::new(true)), Arc::clone(&flush));
        let acp = Arc::clone(&harness.acp);
        acp.loaded.lock().unwrap().insert("s".into());
        let (stop, mut stopped) = watch::channel(false);
        let delivery = Arc::new(PromptDeliveryState::new());
        let tracked = Arc::clone(&delivery);
        let turn = tokio::spawn(async move {
            let (_tx, mut updates) = mpsc::channel(1);
            prompt_turn(
                &acp,
                &Processes::default(),
                "s",
                "prompt",
                Some(tracked),
                &mut stopped,
                &mut updates,
                &mut |_| {},
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while harness.written.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(delivery.load(), PromptDelivery::Unknown);
        stop.send(true).unwrap();
        tokio::task::yield_now().await;
        flush.store(true, Ordering::Release);
        harness.wake.notify_one();
        assert!(matches!(turn.await.unwrap(), Err(AgyError::Stopped)));
        let bytes = harness.written.lock().unwrap();
        let lines = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("session/prompt"));
        assert!(lines[1].contains("session/cancel"));
        assert!(!harness.acp.loaded.lock().unwrap().contains("s"));
        assert!(harness.acp.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn stalled_writer_distinguishes_not_sent_unknown_and_written_states() {
        // 1. NotSent: earlier write stalls stdin; prompt sits queued, caller cancels -> NEVER hits stdin!
        let allow_write = Arc::new(AtomicBool::new(false));
        let allow_flush = Arc::new(AtomicBool::new(true));
        let harness = make_test_acp(Arc::clone(&allow_write), Arc::clone(&allow_flush));
        let TestAcpHarness {
            acp,
            written,
            entered_write,
            wake,
        } = harness;

        let acp_blocker = Arc::clone(&acp);
        let blocker = tokio::spawn(async move {
            let _ = acp_blocker.write(&json!({"method":"blocker"})).await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !entered_write.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("blocker write should enter stdin");

        let delivery_not_sent = Arc::new(PromptDeliveryState::new());
        let cancelled = tokio::time::timeout(
            Duration::from_millis(40),
            acp.send_tracked(
                "session/prompt",
                json!({"prompt":"NEVER_WRITE_ME"}),
                Some(Arc::clone(&delivery_not_sent)),
            ),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "prompt send must wait behind stalled blocker"
        );
        assert_eq!(delivery_not_sent.load(), PromptDelivery::NotSent);

        // Release blocker; cancelled queued prompt MUST be skipped cleanly without touching stdin!
        allow_write.store(true, Ordering::Release);
        wake.notify_waiters();
        blocker.await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let bytes = String::from_utf8_lossy(&written.lock().unwrap()).into_owned();
        assert!(bytes.contains("blocker"), "{bytes}");
        assert!(
            !bytes.contains("NEVER_WRITE_ME"),
            "cancelled queued prompt must never be written to stdin: {bytes}"
        );
        assert_eq!(delivery_not_sent.load(), PromptDelivery::NotSent);

        // 2. Unknown: write_all succeeds but flush stalls when caller cancels -> `Unknown`!
        let allow_write2 = Arc::new(AtomicBool::new(true));
        let allow_flush2 = Arc::new(AtomicBool::new(false));
        let TestAcpHarness {
            acp: acp2,
            written: _written2,
            entered_write: _entered2,
            wake: wake2,
        } = make_test_acp(Arc::clone(&allow_write2), Arc::clone(&allow_flush2));
        let delivery_unknown = Arc::new(PromptDeliveryState::new());
        let cancelled2 = tokio::time::timeout(
            Duration::from_millis(40),
            acp2.send_tracked(
                "session/prompt",
                json!({"prompt":"PARTIAL_FLUSH"}),
                Some(Arc::clone(&delivery_unknown)),
            ),
        )
        .await;
        assert!(cancelled2.is_err(), "flush stall must hold ack");
        assert_eq!(delivery_unknown.load(), PromptDelivery::Unknown);
        allow_flush2.store(true, Ordering::Release);
        wake2.notify_waiters();

        // 3. Written: write_all + flush both complete -> `Written`!
        let delivery_written = Arc::new(PromptDeliveryState::new());
        let _req = acp2
            .send_tracked(
                "session/prompt",
                json!({"prompt":"DELIVERED_OK"}),
                Some(Arc::clone(&delivery_written)),
            )
            .await
            .unwrap();
        assert_eq!(delivery_written.load(), PromptDelivery::Written);
    }
}
