//! Local commands use OS pipe identity, a bounded replay ledger and runtime-owned writes.
use super::{
    AgyError, Result,
    lifecycle::Status,
    manager::{AgyManager, Command},
};
use cdr_windows_native::local_control as native;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer},
    sync::{Mutex, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
mod ledger;
use ledger::{Decision, Ledger};
const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 128 * 1024;
const MARKER: &str = ".codex_discord_agy.control.json";
const MARKER_LOCK: &str = ".codex_discord_agy.control.lock";

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn persist_marker_sync(
    marker: &Path,
    bytes: &[u8],
    cancel: &AtomicBool,
    deadline: std::time::Instant,
) -> Result<()> {
    use std::io::Write;
    let parent = marker.parent().expect("marker parent");
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join(MARKER_LOCK))?;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(AgyError::Invalid(
                        "AGY control marker write timed out".into(),
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    cdr_windows_native::atomic_replace(file.path(), marker)?;
    Ok(())
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    protocol: u32,
    root: PathBuf,
    runtime_uuid: String,
    pid: u32,
    creation: u64,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Status,
    Settings,
    Mutate { id: String, command: Command },
    Result { id: String },
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    binding: Binding,
    operation: Operation,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Response {
    binding: Binding,
    pub status: Status,
    pub outcome: String,
    pub error: Option<String>,
    pub settings: Option<super::config::Settings>,
}
pub(crate) struct Control {
    task: JoinHandle<Result<()>>,
    marker_thread: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
}
impl Control {
    pub(crate) fn start(
        manager: Arc<AgyManager>,
        root: PathBuf,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        let marker_thread = Arc::new(std::sync::Mutex::new(None));
        let marker_slot = Arc::clone(&marker_thread);
        let task = tokio::spawn(async move {
            let result = serve(Arc::clone(&manager), root, shutdown, marker_slot).await;
            if let Err(error) = &result {
                manager.fault(format!("AGY 로컬 제어 연결 실패: {error}"));
            }
            result
        });
        Self {
            task,
            marker_thread,
        }
    }
    pub(crate) async fn join(mut self, deadline: tokio::time::Instant) -> Result<()> {
        let outcome = tokio::time::timeout_at(deadline, &mut self.task)
            .await
            .map_err(|_| AgyError::CleanupUnconfirmed)?
            .map_err(|_| AgyError::CleanupUnconfirmed)?;
        // L4: never report clean shutdown while the marker OS thread is still alive or panicked.
        let handle = self
            .marker_thread
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            while !handle.is_finished() {
                if tokio::time::Instant::now() >= deadline {
                    if let Ok(mut slot) = self.marker_thread.lock() {
                        *slot = Some(handle);
                    }
                    return Err(AgyError::CleanupUnconfirmed);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if handle.join().is_err() {
                return Err(AgyError::CleanupUnconfirmed);
            }
        }
        outcome
    }
}
fn pipe_name(root: &Path) -> String {
    format!(
        r"\\.\pipe\cdr-agy-{}",
        hex::encode(Sha256::digest(
            root.to_string_lossy().to_lowercase().as_bytes()
        ))
    )
}
struct Mutation {
    id: String,
    command: Command,
}
#[derive(Clone)]
struct Endpoint {
    binding: Binding,
    own: native::Identity,
    manager: Arc<AgyManager>,
    ledger: Arc<Mutex<Ledger>>,
    mutations: mpsc::Sender<Mutation>,
    #[cfg(test)]
    settings_read: Option<Arc<tests::SettingsReadBarrier>>,
}
async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

async fn join_marker_thread(
    handle: std::thread::JoinHandle<()>,
    retained_slot: Option<&std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
) -> Option<bool> {
    let join_deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while !handle.is_finished() && tokio::time::Instant::now() < join_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if handle.is_finished() {
        Some(handle.join().is_ok())
    } else {
        if let Some(slot) = retained_slot
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(handle);
        }
        None
    }
}

async fn persist_control_marker(
    marker: PathBuf,
    bytes: Vec<u8>,
    listener: &mut Option<NamedPipeServer>,
    shutdown: &mut watch::Receiver<bool>,
    retained_slot: Option<&std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
) -> Result<bool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(Arc::clone(&cancel));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let thread_cancel = Arc::clone(&cancel);
    let sync_deadline = std::time::Instant::now() + super::blocking::DB_BUDGET;
    let handle = std::thread::Builder::new()
        .name("agy-control-marker".into())
        .spawn(move || {
            let _ = tx.send(persist_marker_sync(
                &marker,
                &bytes,
                &thread_cancel,
                sync_deadline,
            ));
        })?;
    let marker_deadline = tokio::time::Instant::now() + super::blocking::DB_BUDGET;
    let persisted = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown) => {
            cancel.store(true, Ordering::Release);
            drop(listener.take());
            // L4: if still finishing past 250ms, defer final judgment to Control::join(deadline)
            // when a retained slot exists; only fail immediately if panicked or no slot exists.
            return match join_marker_thread(handle, retained_slot).await {
                Some(true) => Ok(false),
                None if retained_slot.is_some() => Ok(false),
                Some(false) | None => Err(AgyError::CleanupUnconfirmed),
            };
        }
        result = tokio::time::timeout_at(marker_deadline, &mut rx) => result,
    };
    cancel.store(true, Ordering::Release);
    let joined = join_marker_thread(handle, retained_slot).await;
    let clean_or_deferred =
        matches!(joined, Some(true)) || (joined.is_none() && retained_slot.is_some());
    match persisted {
        Ok(Ok(Ok(()))) => Ok(true),
        Ok(Ok(Err(error))) => {
            drop(listener.take());
            Err(if clean_or_deferred {
                error
            } else {
                AgyError::CleanupUnconfirmed
            })
        }
        Ok(Err(_)) => {
            drop(listener.take());
            Err(if clean_or_deferred {
                AgyError::Invalid("AGY control marker worker exited unexpectedly".into())
            } else {
                AgyError::CleanupUnconfirmed
            })
        }
        Err(_) => {
            drop(listener.take());
            Err(if clean_or_deferred {
                AgyError::Invalid("AGY control marker write timed out".into())
            } else {
                AgyError::CleanupUnconfirmed
            })
        }
    }
}

async fn serve(
    manager: Arc<AgyManager>,
    root: PathBuf,
    mut shutdown: watch::Receiver<bool>,
    marker_thread: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
) -> Result<()> {
    if *shutdown.borrow() || shutdown.has_changed().is_err() {
        return Ok(());
    }
    let root = root.canonicalize()?;
    let own = native::identity(std::process::id())?;
    let binding = Binding {
        protocol: PROTOCOL,
        root: root.clone(),
        runtime_uuid: manager.status().runtime_uuid,
        pid: own.pid,
        creation: own.creation,
    };
    let name = pipe_name(&root);
    let mut listener_slot = Some(native::pipe(&name, true)?);
    let marker = root.join(MARKER);
    let bytes = serde_json::to_vec(&binding)?;
    if !persist_control_marker(
        marker,
        bytes,
        &mut listener_slot,
        &mut shutdown,
        Some(marker_thread.as_ref()),
    )
    .await?
    {
        return Ok(());
    }
    let mut listener = listener_slot.expect("listener retained after marker persistence");
    let (mutations, mut requests) = mpsc::channel(32);
    let endpoint = Endpoint {
        binding,
        own,
        manager,
        ledger: Arc::new(Mutex::new(Ledger::default())),
        mutations,
        #[cfg(test)]
        settings_read: None,
    };
    let mut clients = JoinSet::new();
    let mut changes = JoinSet::new();
    let mut listener_failure = None;
    loop {
        tokio::select! {
            biased;
            _=shutdown.changed()=>break,
            Some(_)=clients.join_next(),if !clients.is_empty()=>{},
            Some(result)=changes.join_next(),if !changes.is_empty()=>{if result.is_err(){endpoint.manager.fault("AGY 제어 작업이 비정상 종료되었습니다.".into());}},
            Some(request)=requests.recv(),if changes.len()<32=>{
                let endpoint=endpoint.clone();changes.spawn(async move {
                    use futures_util::FutureExt;
                    let result=std::panic::AssertUnwindSafe(endpoint.manager.command(request.command)).catch_unwind().await
                        .unwrap_or_else(|_|Err("AGY command task panicked; status must be rechecked".into()));
                    endpoint.ledger.lock().await.complete(&request.id,result.map(|_|()),native::monotonic_millis());
                });
            }
            result=listener.connect(),if clients.len()<12=>{
                if let Err(error)=result { listener_failure=Some(error);break; }
                let next=match native::pipe(&name,false) {
                    Ok(pipe)=>pipe,
                    Err(error)=>{listener_failure=Some(error);break;}
                };
                let connected=std::mem::replace(&mut listener,next);
                let endpoint=endpoint.clone();clients.spawn(async move {
                    // Only connection I/O is cancelled. Accepted mutations belong to changes.
                    let _=tokio::time::timeout(Duration::from_secs(3),endpoint.connection(connected)).await;
                });
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    drop(listener);
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    requests.close();
    while let Ok(request) = requests.try_recv() {
        endpoint.ledger.lock().await.complete(
            &request.id,
            Err("브릿지 종료 중: 접수되지 않았습니다.".into()),
            native::monotonic_millis(),
        );
    }
    while changes.join_next().await.is_some() {}
    // Stale marker is harmless: clients also check PID, creation identity and live binding.
    listener_failure.map_or(Ok(()), |error| Err(error.into()))
}
impl Endpoint {
    async fn connection(&self, mut pipe: NamedPipeServer) -> Result<()> {
        let peer = native::peer(&pipe, true)?;
        if peer.sid != self.own.sid || peer.executable != self.own.executable {
            return Err(AgyError::Invalid("Untrusted AGY control client".into()));
        }
        let request: Request = read_frame(&mut pipe).await?;
        if native::peer(&pipe, true)? != peer || request.binding != self.binding {
            return Err(AgyError::Invalid(
                "AGY control runtime/peer identity changed".into(),
            ));
        }
        let mut response = Response {
            binding: self.binding.clone(),
            status: self.manager.status(),
            outcome: "status".into(),
            error: None,
            settings: None,
        };
        match request.operation {
            Operation::Status => {}
            Operation::Settings => {
                response.settings = self.manager.settings()?;
                #[cfg(test)]
                if let Some(barrier) = &self.settings_read {
                    barrier.read.notify_one();
                    barrier.release.notified().await;
                }
            }
            Operation::Result { id } => {
                let (outcome, error) = self
                    .ledger
                    .lock()
                    .await
                    .lookup(&id, native::monotonic_millis());
                response.outcome = outcome;
                response.error = error;
            }
            Operation::Mutate { id, command } => {
                let payload = serde_json::to_vec(&command)?;
                let decision = self.ledger.lock().await.reserve(
                    &self.binding.runtime_uuid,
                    &id,
                    &payload,
                    native::monotonic_millis(),
                );
                match decision {
                    Decision::New => {
                        if self
                            .mutations
                            .try_send(Mutation {
                                id: id.clone(),
                                command,
                            })
                            .is_err()
                        {
                            self.ledger.lock().await.complete(
                                &id,
                                Err("AGY 제어 대기열이 가득 찼습니다.".into()),
                                native::monotonic_millis(),
                            );
                        }
                    }
                    Decision::Existing => {}
                    Decision::Rejected(error) => {
                        response.outcome = "rejected".into();
                        response.error = Some(error);
                        return write_frame(&mut pipe, &response).await;
                    }
                }
                let (outcome, error) = self
                    .ledger
                    .lock()
                    .await
                    .lookup(&id, native::monotonic_millis());
                response.outcome = outcome;
                response.error = error;
            }
        }
        response.status = self.manager.status();
        write_frame(&mut pipe, &response).await
    }
}
async fn read_frame<T: serde::de::DeserializeOwned>(
    io: &mut (impl AsyncRead + Unpin),
) -> Result<T> {
    let size = io.read_u32_le().await? as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(AgyError::Invalid(
            "AGY control frame too large/empty".into(),
        ));
    }
    let mut bytes = vec![0; size];
    io.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
async fn write_frame(io: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err(AgyError::Invalid("AGY control response too large".into()));
    }
    io.write_u32_le(u32::try_from(bytes.len()).expect("bounded control frame"))
        .await?;
    io.write_all(&bytes).await?;
    io.flush().await?;
    Ok(())
}
pub async fn client(root: &Path, operation: Operation) -> Result<Response> {
    let root = root.canonicalize()?;
    let binding: Binding =
        serde_json::from_slice(&super::config::read_bounded(&root.join(MARKER))?)?;
    if binding.protocol != PROTOCOL || binding.root != root {
        return Err(AgyError::Invalid(
            "AGY control root/protocol mismatch".into(),
        ));
    }
    let own = native::identity(std::process::id())?;
    let connect_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut pipe = loop {
        match ClientOptions::new().open(pipe_name(&root)) {
            Ok(pipe) => break pipe,
            Err(error)
                if error.raw_os_error() == Some(231)
                    && tokio::time::Instant::now() < connect_deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let peer = native::peer(&pipe, false)?;
    if peer.pid != binding.pid
        || peer.creation != binding.creation
        || peer.sid != own.sid
        || peer.executable != own.executable
    {
        return Err(AgyError::Invalid(
            "AGY control server OS identity mismatch".into(),
        ));
    }
    let request = Request {
        binding: binding.clone(),
        operation,
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        write_frame(&mut pipe, &request).await?;
        let response: Response = read_frame(&mut pipe).await?;
        if response.binding != binding
            || response.status.runtime_uuid != binding.runtime_uuid
            || native::peer(&pipe, false)? != peer
        {
            return Err(AgyError::Invalid(
                "AGY control response identity mismatch".into(),
            ));
        }
        Ok(response)
    })
    .await
    .map_err(|_| {
        AgyError::Invalid("AGY control timeout; inspect status/result before retrying".into())
    })?
}
/// Used only by the tray's hidden helper process, never the bot startup path.
pub async fn cli() -> Result<()> {
    use std::io::Read;
    let mut input = Vec::new();
    std::io::stdin()
        .take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > MAX_FRAME {
        return Err(AgyError::Invalid("AGY control input too large".into()));
    }
    let operation: Operation = serde_json::from_slice(&input)?;
    let response = client(&std::env::current_dir()?, operation).await?;
    println!("{}", serde_json::to_string(&response)?);
    Ok(())
}

#[cfg(test)]
mod tests;
