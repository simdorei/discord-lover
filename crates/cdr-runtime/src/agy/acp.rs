//! Pure ACP JSON-RPC stdio client transport shared across concurrent turns.
use super::{AgyError, Result, process};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

pub(super) type Settings = (Option<String>, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AppliedField {
    Unknown,
    Default,
    Explicit(String),
}

impl AppliedField {
    pub(super) fn from_desired(value: Option<&str>) -> Self {
        match value {
            Some(v) => Self::Explicit(v.to_owned()),
            None => Self::Default,
        }
    }

    pub(super) fn needs_default_reset(&self, desired: &Self) -> bool {
        matches!(desired, Self::Default) && !matches!(self, Self::Default)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AppliedSettings {
    pub(super) model: AppliedField,
    pub(super) level: AppliedField,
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

    pub(super) fn try_cancel_before_write(&self) -> bool {
        self.0
            .compare_exchange(
                PromptDelivery::NotSent as u8,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn mark_written(&self) {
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
    pub(super) sessions: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    pub(super) loaded: Mutex<HashSet<String>>,
    /// Confirmed `(model, thought_level)` per session, distinguishing `Default` from `Unknown` (M15).
    pub(super) applied: Mutex<HashMap<String, AppliedSettings>>,
    /// Live CLI default `(model, thought_level)` observed from ACP `session/new`.
    pub(super) default_settings: Mutex<Settings>,
    /// Workspaces granted by `--add-dir` when this server was launched.
    pub(super) dirs: HashSet<PathBuf>,
    pub(super) closed: AtomicBool,
    /// Turns holding a turn claim: counted from `connect`, so a turn still
    /// opening its session keeps the server from being relaunched or retired.
    pub(super) active_turns: AtomicUsize,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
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
    pub(super) fn spawn(
        stdin: process::Writer,
        stdout: process::Reader,
        dirs: HashSet<PathBuf>,
        auto_approve: bool,
    ) -> Arc<Self> {
        let (writer, lines) = mpsc::channel::<WriterItem>(64);
        let acp = Arc::new(Self {
            writer,
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            sessions: Mutex::default(),
            loaded: Mutex::default(),
            applied: Mutex::default(),
            default_settings: Mutex::default(),
            dirs,
            closed: AtomicBool::new(false),
            active_turns: AtomicUsize::new(0),
        });
        spawn_stdin_writer(Arc::downgrade(&acp), stdin, lines);
        tokio::spawn(read(Arc::clone(&acp), stdout, auto_approve));
        acp
    }

    pub(super) async fn write(&self, message: &Value) -> Result<()> {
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

    pub(super) async fn send_tracked(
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

    pub(super) async fn send(&self, method: &str, params: Value) -> Result<Request<'_>> {
        self.send_tracked(method, params, None).await
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut request = self.send(method, params).await?;
        result(method, (&mut request.response).await)
    }

    pub(super) fn close(&self) {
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
pub(super) struct Request<'a> {
    acp: &'a Acp,
    id: u64,
    pub(super) response: oneshot::Receiver<Value>,
}
impl Drop for Request<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.acp.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

pub(super) fn result(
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

pub(super) fn permission_reply(auto_approve: bool, id: &Value, params: &Value) -> Value {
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
    while let Ok(Some(line)) = process::bounded_line(&mut stdout, &mut buffer).await {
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

#[cfg(test)]
pub(super) mod test_harness {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;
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

    pub(in crate::agy) struct TestAcpHarness {
        pub(in crate::agy) acp: Arc<Acp>,
        pub(in crate::agy) written: Arc<Mutex<Vec<u8>>>,
        pub(in crate::agy) entered_write: Arc<AtomicBool>,
        pub(in crate::agy) wake: Arc<tokio::sync::Notify>,
    }

    pub(in crate::agy) fn make_test_acp(
        allow_write: Arc<AtomicBool>,
        allow_flush: Arc<AtomicBool>,
    ) -> TestAcpHarness {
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
