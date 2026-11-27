use super::{
    AgyConfig, AgyError, AgyRuntime, Arc, Phase, PreparedAgy, ProbeFuture, Resources, Result,
    Settings,
};

pub(super) enum Activation {
    Blocked(Phase, String),
    Prepared(PreparedAgy, u64),
}
#[derive(Debug)]
pub(in crate::agy) enum Evidence {
    Unverified(String),
    Missing,
    Verified { cutoff: u64 },
}
pub(in crate::agy) trait Probe: Send + Sync {
    /// Must return `Err(AgyError::Stopped)` promptly, with nothing left running, once `cancel` is set.
    fn check<'a>(
        &'a self,
        config: &'a AgyConfig,
        cancel: &'a std::sync::atomic::AtomicBool,
    ) -> ProbeFuture<'a>;
}
const UNVERIFIED: &str = "CLI의 안전한 인증 조회와 입력 시작 경계가 아직 실증되지 않았습니다. 로그인 종료·버전 출력만으로 활성화하지 않습니다.";
/// Discord snowflake for the current instant: messages newer than this were sent after activation.
/// Never decreases within the process, even if the wall clock steps back.
pub(in crate::agy) fn discord_snowflake_now() -> u64 {
    static LAST_CUTOFF: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let now = (u64::try_from(millis)
        .unwrap_or(u64::MAX)
        .saturating_sub(1_420_070_400_000)
        << 22)
        .max(1);
    LAST_CUTOFF
        .fetch_max(now, std::sync::atomic::Ordering::AcqRel)
        .max(now)
}
/// Proves the CLI speaks ACP and holds a usable login via `initialize` + read-only `session/list`.
pub(in crate::agy) struct AcpProbe;
impl Probe for AcpProbe {
    fn check<'a>(
        &'a self,
        config: &'a AgyConfig,
        cancel: &'a std::sync::atomic::AtomicBool,
    ) -> ProbeFuture<'a> {
        Box::pin(async move {
            let cwd = config
                .projects
                .first()
                .map_or_else(|| std::path::Path::new("."), |p| p.cwd.as_path());
            let (mut child, stdin, stdout, mut stderr) = crate::agy::runner::process::launch_piped(
                &config.executable,
                &["acp".into(), "--stdio".into()],
                cwd,
            )?;
            // Diagnostics may contain credentials: drain them unread to avoid pipe deadlock.
            tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
            let stopped = async {
                while !cancel.load(std::sync::atomic::Ordering::Acquire) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            let evidence = tokio::select! {
                biased;
                () = stopped => Err(AgyError::Stopped),
                evidence = acp_handshake(stdin, stdout) => evidence,
            };
            // Every outcome, including cancellation, reaps the probe tree first.
            let _ = child.kill();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !child.terminate_tree_now().unwrap_or(false) {
                if tokio::time::Instant::now() >= deadline {
                    return Err(AgyError::CleanupUnconfirmed);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            evidence
        })
    }
}
/// Before `initialize` succeeds any failure only means "not proven"; once the
/// binary has proven it is an ACP server, a broken `session/list` is a protocol fault.
#[allow(
    clippy::too_many_lines,
    reason = "two-step initialize + session/list handshake keeps pre/post-init fault boundary explicit"
)]
async fn acp_handshake(
    mut stdin: crate::agy::runner::process::Writer,
    stdout: crate::agy::runner::process::Reader,
) -> Result<Evidence> {
    use tokio::io::AsyncWriteExt;
    async fn send(
        stdin: &mut crate::agy::runner::process::Writer,
        line: &str,
    ) -> std::io::Result<()> {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }
    let fail = |initialized: bool, reason: &str| {
        if initialized {
            Err(AgyError::Protocol(format!(
                "AGY ACP session/list failed after initialize: {reason}"
            )))
        } else {
            Ok(Evidence::Unverified(UNVERIFIED.into()))
        }
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut stdout = tokio::io::BufReader::new(stdout);
    let mut buffer = Vec::new();
    if send(&mut stdin, "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}\n").await.is_err() {
        return fail(false, "write failed");
    }
    let mut initialized = false;
    // Non-JSON log lines and server notifications/requests are skipped.
    loop {
        let line = match tokio::time::timeout_at(
            deadline,
            crate::agy::runner::bounded_line(&mut stdout, &mut buffer),
        )
        .await
        {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => return fail(initialized, "server exited"),
            Ok(Err(_)) => return fail(initialized, "unreadable output"),
            Err(_) => return fail(initialized, "timed out"),
        };
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if message.get("method").is_some() {
            continue;
        }
        let id = message.get("id").and_then(serde_json::Value::as_u64);
        if !matches!(id, Some(1 | 2)) {
            continue;
        }
        if let Some(error) = message.get("error") {
            let text = error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_lowercase();
            if [
                "not logged in",
                "unauthenticated",
                "unauthorized",
                "login required",
                "auth required",
            ]
            .iter()
            .any(|needle| text.contains(needle))
            {
                return Ok(Evidence::Missing);
            }
            let detail: String = text.chars().take(300).collect();
            return fail(initialized, &detail);
        }
        let result = message.get("result");
        match id {
            Some(1) if !initialized => {
                if result.and_then(|r| r.get("protocolVersion")) != Some(&serde_json::json!(1)) {
                    return fail(false, "unsupported protocolVersion");
                }
                initialized = true;
                if send(
                    &mut stdin,
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/list\",\"params\":{}}\n",
                )
                .await
                .is_err()
                {
                    return fail(true, "write failed");
                }
            }
            Some(2) if initialized => {
                return if result
                    .and_then(|r| r.get("sessions"))
                    .is_some_and(serde_json::Value::is_array)
                {
                    Ok(Evidence::Verified {
                        cutoff: discord_snowflake_now(),
                    })
                } else {
                    fail(true, "result.sessions is not an array")
                };
            }
            _ => return fail(initialized, "unexpected response id"),
        }
    }
}
pub(super) async fn prepare(
    resources: Resources,
    settings: Settings,
    worker: crate::agy::blocking::BlockingWorker,
    probe: Arc<dyn Probe>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    provisioning: Arc<std::sync::atomic::AtomicBool>,
    writer: Option<Arc<crate::agy::configuration::Configuration>>,
) -> Result<Activation> {
    let config = settings.config;
    let validated = config.clone();
    if let Err(error) = worker.call(move || validated.validate()).await {
        return Ok(Activation::Blocked(Phase::SetupRequired, error.to_string()));
    }
    match probe.check(&config, &cancel).await? {
        Evidence::Missing => Ok(Activation::Blocked(
            Phase::AuthRequired,
            "AGY 로그인이 필요합니다.".into(),
        )),
        Evidence::Unverified(reason) => {
            Ok(Activation::Blocked(Phase::VerificationRequired, reason))
        }
        Evidence::Verified { cutoff } => {
            if cancel.load(std::sync::atomic::Ordering::Acquire) {
                return Err(AgyError::Stopped);
            }
            provisioning.store(true, std::sync::atomic::Ordering::Release);
            let remote: Arc<dyn crate::mirror_sync::MirrorTransport> = Arc::new(
                crate::mirror_sync::DiscordMirrorTransport::new(Arc::clone(&resources.http)),
            );
            #[cfg(test)]
            let remote = resources.remote.unwrap_or(remote);
            let prepared = AgyRuntime::prepare(
                config,
                resources.policy,
                &resources.root,
                resources.mirror_db,
                resources.http,
                resources.admission,
                cancel,
                remote,
                writer,
            )
            .await?;
            Ok(Activation::Prepared(prepared, cutoff))
        }
    }
}
