use super::{
    AgyConfig, AgyError, AgyRuntime, Arc, Phase, PreparedAgy, ProbeFuture, Resources, Result,
    Settings,
};

pub(super) enum Activation {
    Blocked(Phase, String),
    Prepared(PreparedAgy, u64),
}
pub(in crate::agy) enum Evidence {
    Unverified(String),
    Missing,
    Verified { cutoff: u64 },
}
pub(in crate::agy) trait Probe: Send + Sync {
    fn check<'a>(&'a self, config: &'a AgyConfig) -> ProbeFuture<'a>;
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
    fn check<'a>(&'a self, config: &'a AgyConfig) -> ProbeFuture<'a> {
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
            let evidence = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                acp_handshake(stdin, stdout),
            )
            .await
            .unwrap_or_else(|_| Evidence::Unverified(UNVERIFIED.into()));
            let _ = child.kill();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !child.terminate_tree_now().unwrap_or(false) {
                if tokio::time::Instant::now() >= deadline {
                    return Err(AgyError::CleanupUnconfirmed);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Ok(evidence)
        })
    }
}
async fn acp_handshake(
    mut stdin: crate::agy::runner::process::Writer,
    stdout: crate::agy::runner::process::Reader,
) -> Evidence {
    use tokio::io::AsyncWriteExt;
    async fn send(
        stdin: &mut crate::agy::runner::process::Writer,
        line: &str,
    ) -> std::io::Result<()> {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }
    let unverified = || Evidence::Unverified(UNVERIFIED.into());
    let mut stdout = tokio::io::BufReader::new(stdout);
    let mut buffer = Vec::new();
    if send(&mut stdin, "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{}}}\n").await.is_err() {
        return unverified();
    }
    let mut initialized = false;
    // Non-JSON log lines and server notifications/requests are skipped;
    // EOF, oversized lines or read errors mean unverified.
    while let Ok(Some(line)) = crate::agy::runner::bounded_line(&mut stdout, &mut buffer).await {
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
            return if ["not logged in", "unauthenticated", "login required"]
                .iter()
                .any(|needle| text.contains(needle))
            {
                Evidence::Missing
            } else {
                unverified()
            };
        }
        let result = message.get("result");
        match id {
            Some(1) if !initialized => {
                if result.and_then(|r| r.get("protocolVersion")) != Some(&serde_json::json!(1)) {
                    return unverified();
                }
                initialized = true;
                if send(
                    &mut stdin,
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/list\",\"params\":{}}\n",
                )
                .await
                .is_err()
                {
                    return unverified();
                }
            }
            Some(2) if initialized => {
                return if result
                    .and_then(|r| r.get("sessions"))
                    .is_some_and(serde_json::Value::is_array)
                {
                    Evidence::Verified {
                        cutoff: discord_snowflake_now(),
                    }
                } else {
                    unverified()
                };
            }
            _ => return unverified(),
        }
    }
    unverified()
}
pub(super) async fn prepare(
    resources: Resources,
    settings: Settings,
    worker: crate::agy::blocking::BlockingWorker,
    probe: Arc<dyn Probe>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    provisioning: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Activation> {
    let config = settings.config;
    let validated = config.clone();
    if let Err(error) = worker.call(move || validated.validate()).await {
        return Ok(Activation::Blocked(Phase::SetupRequired, error.to_string()));
    }
    match probe.check(&config).await? {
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
            )
            .await?;
            Ok(Activation::Prepared(prepared, cutoff))
        }
    }
}
