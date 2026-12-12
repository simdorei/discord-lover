//! The official CLI owns authentication and tools. This adapter speaks ACP
//! JSON-RPC to one persistent `agy acp --stdio` server shared by every turn;
//! it never reads Google tokens.
use super::{
    AgyError, Result,
    config::AgyConfig,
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
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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

/// One live ACP server connection: responses are routed by request id and
/// `session/update` notifications by session id, so concurrent turns share it.
pub(super) struct Acp {
    /// Whole JSON-RPC lines for the single stdin writer task: each line is
    /// written atomically and no caller ever awaits pipe I/O directly.
    writer: mpsc::Sender<Vec<u8>>,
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
        if self.writer.send(encode(message)).await.is_err() {
            // Wake every waiter now instead of when the reader notices EOF.
            self.close();
            return Err(AgyError::Protocol(
                "AGY ACP server stopped accepting input".into(),
            ));
        }
        Ok(())
    }

    async fn send(&self, method: &str, params: Value) -> Result<Request<'_>> {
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
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(request)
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
                if acp.writer.try_send(encode(&reply)).is_err() {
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
    let (writer, mut lines) = mpsc::channel::<Vec<u8>>(64);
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
    // Weak: the task ends once the connection is dropped, never keeping it alive.
    let owner = Arc::downgrade(&acp);
    tokio::spawn(async move {
        let mut stdin = stdin;
        while let Some(line) = lines.recv().await {
            if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                if let Some(acp) = owner.upgrade() {
                    acp.close();
                }
                break;
            }
        }
    });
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
    // New session starts at server defaults; resumed session removed its entry so previous is None.
    let prev = previous.unwrap_or(AppliedSettings {
        model: AppliedField::Default,
        level: AppliedField::Default,
    });
    let reset_model = prev.model.needs_default_reset(&desired.model);
    let reset_level = prev.level.needs_default_reset(&desired.level);
    let (mut default_model, mut default_level) = lock(&acp.default_settings)?.clone();
    let need_model = reset_model && default_model.is_none();
    let need_level = reset_level && default_level.is_none();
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
                        let post_model_level =
                            if matches!(desired.level, AppliedField::Default) && !reset_level {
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
async fn prompt_turn(
    acp: &Acp,
    processes: &Processes,
    session: &str,
    prompt: &str,
    prompt_sent: Option<&AtomicBool>,
    stop: &mut watch::Receiver<bool>,
    updates: &mut mpsc::Receiver<Value>,
    progress: &mut (dyn FnMut(&Value) + Send),
) -> Result<String> {
    let mut request = acp
        .send(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]}),
        )
        .await?;
    // R4-M5: mark prompt sent ONLY after `session/prompt` was actually written to ACP stdin.
    if let Some(flag) = prompt_sent {
        flag.store(true, Ordering::Release);
    }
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
            response = &mut request.response => break Ok(response),
        }
    };
    let response = match outcome {
        Ok(response) => response,
        Err(error) => {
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
                        _ = &mut request.response => break,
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
    prompt_sent: Option<&AtomicBool>,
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
        prompt_sent,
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
