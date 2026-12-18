//! The official CLI owns authentication and tools. This adapter speaks ACP
//! JSON-RPC to one persistent `agy acp --stdio` server shared by every turn;
//! it never reads Google tokens.
use super::{
    AgyError, Result,
    acp::{self, Acp, AppliedField, AppliedSettings, lock},
    config::AgyConfig,
    models::{ModelCatalog, ModelSnapshot},
    process::MAX_OUTPUT_BYTES,
    processes::{ACP_KEY, Processes},
};
use serde_json::{Value, json};
use std::{
    future::Future,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{mpsc, watch};

mod settings;

#[cfg(test)]
use super::acp::permission_reply;
pub(super) use super::acp::{PromptDelivery, PromptDeliveryState};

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
    let acp = Acp::spawn(
        stdin,
        stdout,
        config.projects.iter().map(|p| p.cwd.clone()).collect(),
        config.auto_approve,
    );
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
    settings::apply_session_settings(acp, config, &session, catalog).await?;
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
    let result = acp::result("session/prompt", response)?;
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

#[cfg(test)]
pub(in crate::agy) mod tests;

#[cfg(test)]
mod writer_delivery_tests {
    use super::*;
    use crate::agy::acp::test_harness::make_test_acp;
    use std::sync::atomic::AtomicBool;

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
}
