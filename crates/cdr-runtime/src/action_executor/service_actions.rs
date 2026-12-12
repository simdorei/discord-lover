use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use cdr_app_server::requests::{list_models, rate_limits};
use sha2::{Digest, Sha256};

use super::model_catalog::reserve;
use super::{ActionError, ActionExecutor, ActionResult, immediate};
use crate::queue_runner::TurnBackend;
#[cfg(test)]
#[path = "diagnostic_connected_tests.rs"]
mod connected_tests;

#[cfg(windows)]
#[derive(Default)]
pub(super) struct CodexSelectionState {
    pub(super) active_selection: Option<crate::runtime_paths::selection::CodexSelection>,
    pub(super) active_paths: Option<crate::runtime_paths::RuntimePaths>,
    pub(super) pending: BTreeMap<u64, PendingCodexSelection>,
}

#[cfg(windows)]
pub(super) struct PendingCodexSelection {
    pub(super) selection: Option<crate::runtime_paths::selection::CodexSelection>,
    pub(super) paths: crate::runtime_paths::RuntimePaths,
    /// Non-owning marker of the `restart_codex` call that staged this entry. While it is
    /// alive the commit ID may not be published to the server config yet (immediate factory
    /// path), so `sync_with_server` must not prune it.
    pub(super) handoff: std::sync::Weak<()>,
}

/// The server keeps one pending plus at most 16 fallback configs; one more slot covers an
/// immediate factory selection that is staged before its ID is published.
#[cfg(windows)]
const MAX_PENDING_SELECTIONS: usize = 1 + 16 + 1;

#[cfg(windows)]
impl CodexSelectionState {
    fn stage(&mut self, commit_id: u64, selection: PendingCodexSelection) {
        self.pending.insert(commit_id, selection);
        while self.pending.len() > MAX_PENDING_SELECTIONS {
            let _ = self.pending.pop_first();
        }
    }

    fn sync_with_server(&mut self, server: &cdr_app_server::ResidentAppServer) {
        self.sync_with_snapshot(|| server.config_commit_snapshot());
    }

    fn sync_with_snapshot(&mut self, snapshot: impl FnOnce() -> (u64, Vec<u64>)) {
        // Sample live markers BEFORE the server snapshot: a marker is only dropped after its
        // restart call returned, i.e. after the ID was published, committed or cancelled, so a
        // marker seen dead here is always reflected by the snapshot taken next.
        let in_flight: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.handoff.strong_count() > 0)
            .map(|(id, _)| *id)
            .collect();
        let (committed_id, active) = snapshot();
        if committed_id != 0
            && let Some(committed) = self.pending.remove(&committed_id)
        {
            self.active_selection = committed.selection;
            self.active_paths = Some(committed.paths);
        }
        self.pending
            .retain(|id, _| active.contains(id) || in_flight.contains(id));
    }
}

// Shared with the blocking factory so cancellation cannot race a late stage().
#[cfg(windows)]
struct PendingSelectionCleanupGuard {
    state: Arc<std::sync::Mutex<CodexSelectionState>>,
    staged_id: AtomicU64,
    armed: AtomicBool,
}

#[cfg(windows)]
impl Drop for PendingSelectionCleanupGuard {
    fn drop(&mut self) {
        let id = *self.staged_id.get_mut();
        if *self.armed.get_mut()
            && id != 0
            && let Ok(mut state) = self.state.lock()
        {
            state.pending.remove(&id);
        }
    }
}

#[derive(Clone, Debug)]
pub struct CodexReloadContext {
    root: PathBuf,
    env_path: PathBuf,
    mirror_db: PathBuf,
    base_environment: BTreeMap<String, String>,
    process_codex_exe: Option<String>,
    codex_home: PathBuf,
    local_computer_enabled: bool,
}

impl CodexReloadContext {
    #[must_use]
    pub fn new(
        root: PathBuf,
        env_path: PathBuf,
        mirror_db: PathBuf,
        base_environment: BTreeMap<String, String>,
        codex_home: PathBuf,
        local_computer_enabled: bool,
    ) -> Self {
        Self {
            root,
            env_path,
            mirror_db,
            base_environment,
            process_codex_exe: std::env::var("CODEX_EXE").ok(),
            codex_home,
            local_computer_enabled,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_process_codex_exe(mut self, value: Option<String>) -> Self {
        self.process_codex_exe = value;
        self
    }

    pub(crate) fn reload_environment(&self) -> Result<BTreeMap<String, String>, ActionError> {
        let verified_env_text =
            read_verified_env_text(&self.root, &self.env_path, &self.mirror_db)?;
        let mut env = self.base_environment.clone();
        env.retain(|key, _| {
            !key.eq_ignore_ascii_case("CODEX_EXE") && !key.eq_ignore_ascii_case("CODEX_HOME")
        });
        if let Some(process_exe) = &self.process_codex_exe {
            env.insert("CODEX_EXE".into(), process_exe.clone());
        }
        let mut file_env = BTreeMap::new();
        if let Some(text) = verified_env_text {
            crate::config::merge_env_text(&mut file_env, &text);
        }
        if let Some((_, value)) = file_env.into_iter().find(|(key, _)| {
            key.trim_start_matches('\u{feff}')
                .eq_ignore_ascii_case("CODEX_EXE")
        }) {
            env.insert("CODEX_EXE".into(), value);
        }
        env.insert(
            "CODEX_HOME".into(),
            self.codex_home.to_string_lossy().into_owned(),
        );
        Ok(env)
    }

    fn discover_preview(&self) -> Result<crate::runtime_paths::RuntimePaths, ActionError> {
        let environment = self.reload_environment()?;
        let deadline = std::time::Instant::now() + cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
        let mut paths = crate::runtime_paths::RuntimePaths::discover(
            &environment,
            &self.root,
            deadline,
            std::time::Duration::from_secs(8),
        )
        .map_err(|error| ActionError::Invalid(format!("Codex 재탐색 실패: {error}")))?;
        paths.codex_home.clone_from(&self.codex_home);
        Ok(paths)
    }

    fn discover_app_server_config(
        &self,
    ) -> Result<
        (
            cdr_app_server::AppServerConfig,
            crate::runtime_paths::RuntimePaths,
        ),
        ActionError,
    > {
        let environment = self.reload_environment()?;
        let deadline = std::time::Instant::now() + cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
        let mut paths = crate::runtime_paths::RuntimePaths::discover(
            &environment,
            &self.root,
            deadline,
            std::time::Duration::from_secs(8),
        )
        .map_err(|error| ActionError::Invalid(format!("Codex 재탐색 실패: {error}")))?;
        paths.codex_home.clone_from(&self.codex_home);
        let config = crate::discord_runtime::build_app_server_config(
            &mut paths,
            &environment,
            &self.root,
            deadline,
            self.local_computer_enabled,
        )
        .map_err(|error| ActionError::Invalid(format!("Codex 설정 구성 실패: {error}")))?;
        Ok((config, paths))
    }
}

const MAX_COMPATIBILITY_REQUIRED_BYTES: usize = 128;
const MAX_COMPATIBILITY_CONTRACT_BYTES: usize = 16 * 1024;
const MAX_ENV_FILE_BYTES: usize = 256 * 1024;

fn read_bounded_bytes(path: &Path, limit: usize) -> Result<Vec<u8>, ActionError> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 검증 중 파일을 읽을 수 없습니다 ({}): {error}",
            path.display()
        ))
    })?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            ActionError::Invalid(format!(
                "compatibility 계약 검증 중 파일 읽기 실패 ({}): {error}",
                path.display()
            ))
        })?;
    if bytes.len() > limit {
        return Err(ActionError::Invalid(format!(
            "파일 크기가 상한({limit}B)을 초과했습니다: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

fn sha256_bytes_lower(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sha256_file_stream_lower(path: &Path) -> Result<String, ActionError> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 파일 해시 검증 실패 ({}): {error}",
            path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|error| {
            ActionError::Invalid(format!(
                "compatibility 계약 파일 읽기 실패 ({}): {error}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(windows)]
fn is_reparse_point(path: &Path) -> Result<bool, ActionError> {
    use std::os::windows::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 경로({})를 확인할 수 없습니다: {error}",
            path.display()
        ))
    })?;
    Ok((meta.file_attributes() & 0x0400) != 0)
}

#[cfg(not(windows))]
fn is_reparse_point(path: &Path) -> Result<bool, ActionError> {
    let meta = std::fs::symlink_metadata(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 경로({})를 확인할 수 없습니다: {error}",
            path.display()
        ))
    })?;
    Ok(meta.file_type().is_symlink())
}

fn canonical_verified_path(
    path: &Path,
    expect_dir: bool,
    field: &str,
) -> Result<PathBuf, ActionError> {
    let meta = std::fs::symlink_metadata(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 경로({field}: {})를 확인할 수 없습니다: {error}",
            path.display()
        ))
    })?;
    if is_reparse_point(path)?
        || path
            .parent()
            .map(is_reparse_point)
            .transpose()?
            .unwrap_or(false)
    {
        return Err(ActionError::Invalid(format!(
            "compatibility 계약 경로({field}: {})는 심볼릭 링크나 reparse point일 수 없습니다.",
            path.display()
        )));
    }
    if expect_dir {
        if !meta.is_dir() {
            return Err(ActionError::Invalid(format!(
                "compatibility 계약 경로({field}: {})가 디렉터리가 아닙니다.",
                path.display()
            )));
        }
    } else if !meta.is_file() {
        return Err(ActionError::Invalid(format!(
            "compatibility 계약 경로({field}: {})가 일반 파일이 아닙니다.",
            path.display()
        )));
    }
    std::fs::canonicalize(path).map_err(|error| {
        ActionError::Invalid(format!(
            "compatibility 계약 경로({field}: {}) 정규화 실패: {error}",
            path.display()
        ))
    })
}

fn same_canonical_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        cdr_windows_native::same_resolved_path(left, right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn comparable_preview_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy().replace('\\', "/");
        let stripped = text
            .strip_prefix("//?/")
            .or_else(|| text.strip_prefix("//./"))
            .unwrap_or(&text);
        stripped.trim_end_matches('/').to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        resolved.to_string_lossy().into_owned()
    }
}

fn require_contract_path_binding(
    contract: &serde_json::Value,
    field: &str,
    expected: &Path,
    expect_dir: bool,
) -> Result<(), ActionError> {
    let raw = contract
        .get(field)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ActionError::Invalid(format!("compatibility.json에 {field}가 없습니다.")))?;
    let declared = Path::new(raw);
    if !declared.is_absolute() {
        return Err(ActionError::Invalid(format!(
            "compatibility.json의 {field}는 절대 경로여야 합니다."
        )));
    }
    let declared_canon = canonical_verified_path(declared, expect_dir, field)?;
    let expected_canon = canonical_verified_path(expected, expect_dir, field)?;
    if !same_canonical_path(&declared_canon, &expected_canon) {
        return Err(ActionError::Invalid(format!(
            "compatibility.json의 {field} 바인딩이 실제 런타임 경로와 불일치합니다."
        )));
    }
    Ok(())
}

fn observe_contract_presence(path: &Path) -> Result<bool, ActionError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(ActionError::Invalid(format!(
            "compatibility 계약 경로({})가 일반 파일이 아닙니다.",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ActionError::Invalid(format!(
            "compatibility 계약 파일({})을 확인할 수 없어 재시작을 거부했습니다: {error}",
            path.display()
        ))),
    }
}

/// Reads `.env` once and, when the root is armed with launch compatibility files,
/// verifies all watchdog bindings, capability manifest fields, DB path binding, and
/// hashes against the exact same bytes (H2).
#[allow(
    clippy::too_many_lines,
    reason = "single-read compatibility contract validation and env verification stay atomic to eliminate TOCTOU"
)]
fn read_verified_env_text(
    root: &Path,
    env_path: &Path,
    mirror_db: &Path,
) -> Result<Option<String>, ActionError> {
    let required_path = root.join(".codex_discord_rust.compatibility.required");
    let contract_path = root.join(".codex_discord_rust.compatibility.json");
    let required_exists = observe_contract_presence(&required_path)?;
    let contract_exists = observe_contract_presence(&contract_path)?;
    if !required_exists && !contract_exists {
        return match std::fs::read_to_string(env_path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ActionError::Invalid(format!(
                "could not read environment file {}: {error}",
                env_path.display()
            ))),
        };
    }
    if !required_exists || !contract_exists {
        return Err(ActionError::Invalid(
            "compatibility 계약 파일(.required/.json)이 불완전해 !restart_codex를 중단했습니다."
                .into(),
        ));
    }
    let required_bytes = read_bounded_bytes(&required_path, MAX_COMPATIBILITY_REQUIRED_BYTES)?;
    let expected_contract_sha = String::from_utf8(required_bytes)
        .map_err(|_| ActionError::Invalid("compatibility.required가 UTF-8이 아닙니다.".into()))?
        .trim()
        .to_ascii_lowercase();
    let contract_bytes = read_bounded_bytes(&contract_path, MAX_COMPATIBILITY_CONTRACT_BYTES)?;
    if sha256_bytes_lower(&contract_bytes) != expected_contract_sha {
        return Err(ActionError::Invalid(
            "compatibility.json 해시가 .required와 일치하지 않아 !restart_codex를 중단했습니다."
                .into(),
        ));
    }
    let contract: serde_json::Value = serde_json::from_slice(&contract_bytes)
        .map_err(|error| ActionError::Invalid(format!("compatibility.json 파싱 실패: {error}")))?;
    if contract.get("protocol").and_then(serde_json::Value::as_str) != Some("cdr-runtime-launch-v1")
    {
        return Err(ActionError::Invalid(
            "compatibility.json protocol이 cdr-runtime-launch-v1이 아닙니다.".into(),
        ));
    }
    require_contract_path_binding(&contract, "root", root, true)?;
    require_contract_path_binding(&contract, "environment_path", env_path, false)?;
    require_contract_path_binding(&contract, "database_path", mirror_db, false)?;
    let current_exe = std::env::current_exe().map_err(|error| {
        ActionError::Invalid(format!("현재 런타임 경로를 확인할 수 없습니다: {error}"))
    })?;
    require_contract_path_binding(&contract, "candidate_path", &current_exe, false)?;
    let expected_candidate_sha = contract
        .get("candidate_sha256")
        .and_then(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            ActionError::Invalid("compatibility.json에 candidate_sha256이 없습니다.".into())
        })?;
    if sha256_file_stream_lower(&current_exe)? != expected_candidate_sha {
        return Err(ActionError::Invalid(
            "실행 중인 바이너리가 compatibility.json의 candidate_sha256과 불일치합니다.".into(),
        ));
    }
    let cap_raw = contract
        .get("capability_path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ActionError::Invalid("compatibility.json에 capability_path가 없습니다.".into())
        })?;
    let cap_path = Path::new(cap_raw);
    if !cap_path.is_absolute() {
        return Err(ActionError::Invalid(
            "compatibility.json의 capability_path는 절대 경로여야 합니다.".into(),
        ));
    }
    let expected_cap_sha = contract
        .get("capability_sha256")
        .and_then(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            ActionError::Invalid("compatibility.json에 capability_sha256이 없습니다.".into())
        })?;
    let verified_cap_path = canonical_verified_path(cap_path, false, "capability_path")?;
    let cap_bytes = read_bounded_bytes(&verified_cap_path, MAX_COMPATIBILITY_CONTRACT_BYTES)?;
    if sha256_bytes_lower(&cap_bytes) != expected_cap_sha {
        return Err(ActionError::Invalid(
            "capability 파일이 compatibility.json의 capability_sha256과 불일치합니다.".into(),
        ));
    }
    let cap: serde_json::Value = serde_json::from_slice(&cap_bytes)
        .map_err(|error| ActionError::Invalid(format!("capability 파일 파싱 실패: {error}")))?;
    if cap.get("protocol").and_then(serde_json::Value::as_str)
        != Some("cdr-artifact-capabilities-v1")
        || cap
            .get("artifact_sha256")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
            != Some(expected_candidate_sha.as_str())
        || cap
            .get("async_resolution_max_format")
            .and_then(serde_json::Value::as_i64)
            != Some(1)
        || cap
            .get("async_recovery_policy_max_format")
            .and_then(serde_json::Value::as_i64)
            != Some(1)
    {
        return Err(ActionError::Invalid(
            "capability 매니페스트 계약(protocol/artifact_sha256/format)이 유효하지 않아 !restart_codex를 중단했습니다."
                .into(),
        ));
    }
    let expected_env_sha = contract
        .get("environment_sha256")
        .and_then(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            ActionError::Invalid("compatibility.json에 environment_sha256이 없습니다.".into())
        })?;
    let env_bytes = read_bounded_bytes(env_path, MAX_ENV_FILE_BYTES)?;
    if sha256_bytes_lower(&env_bytes) != expected_env_sha {
        return Err(ActionError::Invalid(
            "라이브 .env가 armed launch compatibility 계약(environment_sha256)과 불일치합니다. \
             .env를 직접 수정하면 다음 watchdog 재기동이 차단되므로 maintenance 절차로 계약을 갱신한 뒤 재시작하세요."
                .into(),
        ));
    }
    let env_text = String::from_utf8(env_bytes)
        .map_err(|_| ActionError::Invalid(".env 파일이 올바른 UTF-8이 아닙니다.".into()))?;
    Ok(Some(env_text))
}

#[derive(Clone, Eq, PartialEq)]
struct PreviewCodexIdentity {
    codex_exe: String,
    #[cfg(windows)]
    version: Option<String>,
    #[cfg(windows)]
    artifacts: Vec<(String, u64, String)>,
    #[cfg(not(windows))]
    exe_bytes: u64,
    #[cfg(not(windows))]
    exe_sha256: String,
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "non-Windows preview_identity hashes the executable file fallibly"
)]
fn preview_identity(
    paths: &crate::runtime_paths::RuntimePaths,
) -> Result<PreviewCodexIdentity, ActionError> {
    #[cfg(windows)]
    let artifacts = paths
        .codex_selection
        .as_ref()
        .map(|s| {
            let mut items: Vec<_> = s
                .artifacts
                .iter()
                .map(|a| (comparable_preview_path(&a.path), a.bytes, a.sha256.clone()))
                .collect();
            items.sort();
            items
        })
        .unwrap_or_default();
    #[cfg(not(windows))]
    let exe_bytes = std::fs::metadata(&paths.codex_exe)
        .map_err(|error| ActionError::Invalid(format!("Codex 바이너리 크기 확인 실패: {error}")))?
        .len();
    #[cfg(not(windows))]
    let exe_sha256 = sha256_file_stream_lower(&paths.codex_exe)?;
    Ok(PreviewCodexIdentity {
        codex_exe: comparable_preview_path(&paths.codex_exe),
        #[cfg(windows)]
        version: paths.codex_selection.as_ref().map(|s| s.version.clone()),
        #[cfg(windows)]
        artifacts,
        #[cfg(not(windows))]
        exe_bytes,
        #[cfg(not(windows))]
        exe_sha256,
    })
}

impl<B: TurnBackend> ActionExecutor<B> {
    pub(super) async fn doctor(&self) -> Result<ActionResult, ActionError> {
        let text = crate::diagnostic_report::report(crate::diagnostic_report::Paths {
            state: self.state_db.clone(),
            mirror: self.mirror_db.clone(),
            bridge: self.bridge_state.path().to_owned(),
        })
        .await
        .map_err(ActionError::Invalid)?;
        let lifecycle = if let Some(server) = &self.server {
            format!("{:?}", server.lifecycle_snapshot().await)
        } else {
            "미확인: app-server 연결 없음".into()
        };
        let text = format!(
            "{text}\napp_server: {lifecycle}\nruntime_pid: {}",
            std::process::id()
        );
        #[cfg(windows)]
        let mut text = text;
        #[cfg(windows)]
        if let Some(server) = &self.server
            && let Some(selection) = self.current_codex_selection(server)
        {
            let snapshot = server.lifecycle_snapshot().await;
            let observed = snapshot.process_id.and_then(|pid| {
                cdr_windows_native::query_live_process_metadata(pid)
                    .ok()
                    .flatten()
            });
            if snapshot.healthy
                && observed.as_ref().is_some_and(|process| {
                    cdr_windows_native::same_resolved_path(
                        &process.executable_path,
                        &selection.path,
                    )
                })
            {
                use std::fmt::Write;
                let _ = write!(
                    text,
                    "\ncodex_cli: {} ({:?})\ncodex_path: {}\ncodex_tools: NOT_CHECKED (local-tools-v1; this running instance)",
                    selection.version,
                    selection.source,
                    selection.path.display()
                );
            } else {
                text.push_str("\ncodex_cli: UNVERIFIED\ncodex_tools: NOT_CHECKED");
            }
        }
        Ok(immediate(text))
    }

    pub(super) async fn settings_options(
        &self,
        channel_id: u64,
        reference: Option<&str>,
        field: Option<&str>,
    ) -> Result<ActionResult, ActionError> {
        tokio::time::timeout(
            self.app_server_resume_timeout
                .min(std::time::Duration::from_secs(8)),
            self.settings_options_inner(channel_id, reference, field),
        )
        .await
        .map_err(|_| {
            ActionError::Invalid(
                "settings options timed out while waiting for the server; lookup cancelled".into(),
            )
        })?
    }

    async fn settings_options_inner(
        &self,
        channel_id: u64,
        reference: Option<&str>,
        field: Option<&str>,
    ) -> Result<ActionResult, ActionError> {
        let target = if reference.is_some() || matches!(field, Some("effort" | "reasoning")) {
            Some(self.resolve_thread(channel_id, reference)?)
        } else {
            None
        };
        let server = self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        let generation = server.generation();
        super::settings_action::ready(server, generation).await?;
        let mut catalog = server.execute(list_models(), Some(generation)).await?;
        self.update_autocomplete_from_catalog(generation, &catalog);
        let mut reserve_listed = false;
        // Optional quota discovery must not turn an unavailable Reserve read into a normal-model outage.
        if matches!(field, None | Some("model"))
            && let Ok(Ok(rates)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                server.execute(rate_limits(), Some(generation)),
            )
            .await
            && let Ok(extended) = reserve::catalog(&catalog, &rates)
        {
            catalog = extended;
            reserve_listed = true;
        }
        let mut text = if let Some(target) = &target {
            if matches!(field, Some("effort" | "reasoning")) {
                let observation = server.observed_thread_settings(&target.id, generation)?;
                let (model, source) = if let Some((_, value)) = &observation {
                    (
                        value
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .ok_or_else(|| {
                                ActionError::Invalid(
                                    "observed model is malformed; no effort options confirmed"
                                        .into(),
                                )
                            })?,
                        "마지막 서버 확인 모델",
                    )
                } else {
                    (
                        target.model.as_str(),
                        "마지막 저장 모델 · 현재 실행값 미확인",
                    )
                };
                if model == reserve::MODEL {
                    let rates = server.execute(rate_limits(), Some(generation)).await?;
                    catalog = reserve::catalog(&catalog, &rates)?;
                }
                format!(
                    "대화: {}\n{source}: {model}\n{}",
                    target.id,
                    super::model_catalog::effort_options(&catalog, model)?
                )
            } else {
                format!(
                    "대화: {}\n{}",
                    target.id,
                    super::model_catalog::options(&catalog, field)?
                )
            }
        } else {
            super::model_catalog::options(&catalog, field)?
        };
        if reserve_listed {
            text.push_str("\nLuna Reserve: !settings --model reserve (gpt-reserve, standard; 일반 Luna와 별도)");
        }
        super::settings_action::ready(server, generation).await?;
        if reference.is_none()
            && let Some(target) = target
            && self.target(channel_id)?.0 != target.id
        {
            return Err(ActionError::Invalid(
                "settings option target changed".into(),
            ));
        }
        Ok(immediate(text))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "coordinates blocking preview discovery, drift-checked config factory, RAII pending cleanup, and autocomplete refresh"
    )]
    pub(super) async fn restart_codex(&self) -> Result<ActionResult, ActionError> {
        let server = self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        let Some(reload) = &self.codex_reload else {
            let restarted = server.force_restart_if_quiescent().await?;
            return Ok(immediate(if restarted {
                "Resident Codex app-server restarted.".to_owned()
            } else {
                "Codex app-server restart is pending until active turns and approvals finish."
                    .to_owned()
            }));
        };
        let preview_reload = Arc::clone(reload);
        let (preview_paths, expected_identity) = tokio::task::spawn_blocking(move || {
            let preview_paths = preview_reload.discover_preview()?;
            let identity = preview_identity(&preview_paths)?;
            Ok::<_, ActionError>((preview_paths, identity))
        })
        .await
        .map_err(|error| ActionError::Invalid(format!("Codex 재탐색 작업 실패: {error}")))??;
        let summary = format_codex_target(&preview_paths);
        let factory_reload = Arc::clone(reload);
        #[cfg(windows)]
        let cleanup = Arc::new(PendingSelectionCleanupGuard {
            state: Arc::clone(&self.codex_selection_state),
            staged_id: AtomicU64::new(0),
            armed: AtomicBool::new(true),
        });
        #[cfg(windows)]
        let factory_cleanup = Arc::clone(&cleanup);
        // Lives until the restart call returns, i.e. until the ID is published, committed or
        // cancelled; a factory that runs later (deferred/late) only stores a dead marker.
        #[cfg(windows)]
        let handoff = Arc::new(());
        #[cfg(windows)]
        let factory_handoff = Arc::downgrade(&handoff);
        let factory: Arc<
            dyn Fn(u64) -> Result<cdr_app_server::AppServerConfig, cdr_app_server::AppServerError>
                + Send
                + Sync,
        > = Arc::new(move |commit_id| {
            let (config, paths) = factory_reload
                .discover_app_server_config()
                .map_err(|error| cdr_app_server::AppServerError::StartupHeld(error.to_string()))?;
            let current_identity = preview_identity(&paths)
                .map_err(|error| cdr_app_server::AppServerError::StartupHeld(error.to_string()))?;
            if current_identity != expected_identity {
                #[cfg(windows)]
                if let Ok(mut guard) = factory_cleanup.state.lock() {
                    guard.pending.remove(&commit_id);
                }
                return Err(cdr_app_server::AppServerError::StartupHeld(
                    "Codex binary changed while restart was queued; rerun !restart_codex to confirm the new target."
                        .to_owned(),
                ));
            }
            #[cfg(windows)]
            if let Ok(mut guard) = factory_cleanup.state.lock() {
                factory_cleanup
                    .staged_id
                    .store(commit_id, Ordering::Release);
                guard.stage(
                    commit_id,
                    PendingCodexSelection {
                        selection: paths.codex_selection.clone(),
                        paths,
                        handoff: factory_handoff.clone(),
                    },
                );
            }
            #[cfg(not(windows))]
            let _ = (commit_id, paths);
            Ok(config)
        });
        let restart_result = server
            .force_restart_with_factory_if_quiescent(factory)
            .await;
        #[cfg(windows)]
        drop(handoff);
        #[cfg(windows)]
        if restart_result.is_ok() {
            cleanup.armed.store(false, Ordering::Release);
        }
        match restart_result {
            Ok(true) => {
                #[cfg(windows)]
                if let Ok(mut guard) = self.codex_selection_state.lock() {
                    guard.sync_with_server(server);
                }
                self.refresh_autocomplete_best_effort(server).await;
                Ok(immediate(format!(
                    "Resident Codex app-server restarted.\n{summary}"
                )))
            }
            Ok(false) => Ok(immediate(format!(
                "Codex app-server restart is pending until active turns and approvals finish.\nstaged {summary}"
            ))),
            Err(error) => {
                #[cfg(windows)]
                if let Ok(mut guard) = self.codex_selection_state.lock() {
                    guard.sync_with_server(server);
                }
                Err(error.into())
            }
        }
    }

    fn update_autocomplete_from_catalog(&self, generation: u64, catalog: &serde_json::Value) {
        if let Some(autocomplete) = &self.autocomplete
            && let Ok(mut guard) = autocomplete.write()
            && generation >= guard.generation
        {
            guard.generation = generation;
            guard.catalog =
                Arc::new(crate::discord_dispatch::AutocompleteCatalog::from_model_list(catalog));
        }
    }

    async fn refresh_autocomplete_best_effort(&self, server: &cdr_app_server::ResidentAppServer) {
        if self.autocomplete.is_none() {
            return;
        }
        let generation = server.generation();
        if let Ok(Ok(catalog)) = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            server.execute(list_models(), Some(generation)),
        )
        .await
        {
            self.update_autocomplete_from_catalog(generation, &catalog);
        }
    }

    #[cfg(windows)]
    fn current_codex_selection(
        &self,
        server: &cdr_app_server::ResidentAppServer,
    ) -> Option<crate::runtime_paths::selection::CodexSelection> {
        let mut guard = self.codex_selection_state.lock().ok()?;
        guard.sync_with_server(server);
        guard.active_selection.clone()
    }

    #[cfg(windows)]
    pub(crate) async fn refresh_codex_receipt_best_effort(
        &self,
        server: &cdr_app_server::ResidentAppServer,
    ) -> bool {
        let snapshot = self
            .codex_selection_state
            .lock()
            .ok()
            .and_then(|mut guard| {
                guard.sync_with_server(server);
                guard.active_paths.clone()
            });
        let Some(paths) = snapshot else {
            return false;
        };
        let deadline = std::time::Instant::now() + cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
        match crate::runtime_paths::receipt::write_best_effort(&paths, server, deadline).await {
            Ok(()) => true,
            Err(error) => {
                eprintln!("codex_selection_receipt_refresh_failed: {error}");
                false
            }
        }
    }

    pub(super) fn force_restart_codex() -> Result<ActionResult, ActionError> {
        #[cfg(windows)]
        {
            let executable = std::env::current_exe()?;
            let root = std::env::current_dir()?;
            if executable.canonicalize()?
                != root.join("target/release/cdr-runtime.exe").canonicalize()?
            {
                return Err(ActionError::Invalid(
                    "force restart is only supported for this installed Windows bridge".into(),
                ));
            }
            let identity = cdr_windows_native::current_process_identity()
                .map_err(|error| ActionError::Invalid(error.to_string()))?;
            drop(spawn_force_restart(&root, &identity)?);
            Ok(immediate(
                "강제 재시작을 요청했습니다. 진행 중인 작업과 승인 대기를 중단하고 봇·앱서버를 다시 시작합니다.",
            ))
        }
        #[cfg(not(windows))]
        Err(ActionError::Invalid(
            "force restart is currently supported only on Windows".into(),
        ))
    }

    pub(super) async fn resources(&self) -> Result<ActionResult, ActionError> {
        let lifecycle = if let Some(server) = &self.server {
            format!("{:?}", server.lifecycle_snapshot().await)
        } else {
            "unavailable".into()
        };
        let path = self
            .state_db
            .parent()
            .ok_or_else(|| ActionError::Invalid("resource disk path has no parent".into()))?
            .to_owned();
        let host = crate::resource_report::report(path)
            .await
            .map_err(ActionError::Invalid)?;
        let runners = crate::diagnostic_report::queue_report(self.mirror_db.clone())
            .await
            .unwrap_or_else(|error| format!("runner 조회 실패: {error}"));
        Ok(immediate(format!(
            "Rust runtime resources\nruntime_pid: {}\napp_server: {lifecycle}\n{host}\n{runners}",
            std::process::id()
        )))
    }

    pub(super) async fn host_reboot(&self) -> Result<ActionResult, ActionError> {
        if !self.host_commands {
            return Err(ActionError::Invalid(
                "host commands are disabled by DISCORD_ENABLE_HOST_COMMANDS".into(),
            ));
        }
        if !cfg!(windows) {
            return Err(ActionError::Invalid(
                "host reboot is currently supported only on Windows".into(),
            ));
        }
        let status = tokio::process::Command::new("shutdown.exe")
            .args([
                "/r",
                "/t",
                "5",
                "/c",
                "Codex Discord Remote requested restart",
            ])
            .status()
            .await?;
        if !status.success() {
            return Err(ActionError::Invalid(format!(
                "shutdown.exe returned {status}"
            )));
        }
        Ok(immediate("Windows host restart scheduled in 5 seconds."))
    }
}

fn format_codex_target(paths: &crate::runtime_paths::RuntimePaths) -> String {
    #[cfg(windows)]
    if let Some(selection) = &paths.codex_selection {
        return format!(
            "codex_cli: {} ({:?})\ncodex_path: {}",
            selection.version,
            selection.source,
            selection.path.display()
        );
    }
    format!(
        "codex_source: {:?}\ncodex_path: {}",
        paths.codex_exe_source,
        paths.codex_exe.display()
    )
}

#[cfg(windows)]
fn spawn_force_restart(
    root: &std::path::Path,
    identity: &str,
) -> Result<std::process::Child, ActionError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let script = root.join("codex-discord-rust-restart.ps1");
    if !script.is_file() {
        return Err(ActionError::Invalid(
            "force restart controller is missing".into(),
        ));
    }
    // The script binds this exact process, then hands off via Windows to escape
    // the runtime's job tree. No app-server request or graceful drain is awaited.
    let child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(script)
        .arg("-RepoRoot")
        .arg(root)
        .arg("-Force")
        .arg("-ExpectedBotIdentity")
        .arg(identity)
        .current_dir(root)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(child)
}

#[cfg(all(test, windows))]
mod force_tests {
    #[test]
    fn force_launch_passes_exact_identity_without_an_app_server_or_queue_wait() {
        let root = tempfile::Builder::new()
            .prefix("cdr force command ")
            .tempdir()
            .unwrap();
        std::fs::write(root.path().join("codex-discord-rust-restart.ps1"), r"
param($RepoRoot,[switch]$Force,$ExpectedBotIdentity)
$ErrorActionPreference='Stop'
[IO.File]::WriteAllText((Join-Path $RepoRoot 'received.json'),(@{root=$RepoRoot;force=[bool]$Force;identity=$ExpectedBotIdentity}|ConvertTo-Json -Compress))
").unwrap();
        let identity = cdr_windows_native::current_process_identity().unwrap();
        let mut child = super::spawn_force_restart(root.path(), &identity).unwrap();
        let receipt = root.path().join("received.json");
        // Only this disposable controller's startup is awaited. The production
        // caller drops its process handle immediately and never waits for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "fixture controller failed: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fixture controller did not finish startup before the deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let received: serde_json::Value =
            serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
        assert_eq!(received["identity"], identity);
        assert_eq!(received["root"], root.path().to_str().unwrap());
        assert_eq!(received["force"], true);
    }
}

#[cfg(test)]
mod reload_tests {
    use std::collections::BTreeMap;

    use super::CodexReloadContext;

    #[cfg(windows)]
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "covers pre-commit pruning, the pre-publication window, promotion and failed cleanup"
    )]
    async fn sync_prunes_failed_and_cancelled_selections_even_before_first_commit() {
        use super::{CodexSelectionState, PendingCodexSelection};
        use crate::runtime_paths::{PathSource, RuntimePaths};
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex, Weak};
        let temp = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::native_fixture::config("repair");
        config.environment.insert(
            "CDR_REPAIR_RPC_LOG".into(),
            temp.path().join("rpc.jsonl").to_string_lossy().into(),
        );
        config
            .environment
            .insert("CDR_REPAIR_MODE".into(), "idle".into());
        let factory_config = config.clone();
        let server = Arc::new(
            cdr_app_server::ResidentAppServer::start(config)
                .await
                .unwrap(),
        );
        let state = Arc::new(Mutex::new(CodexSelectionState::default()));
        let paths = RuntimePaths {
            root: PathBuf::new(),
            codex_home: PathBuf::new(),
            mirror_db: PathBuf::new(),
            state_db: PathBuf::new(),
            bridge_state: PathBuf::new(),
            log_db: PathBuf::new(),
            global_state: PathBuf::new(),
            session_index: PathBuf::new(),
            archived_sessions: PathBuf::new(),
            maintenance_backup_root: PathBuf::new(),
            attachment_dir: PathBuf::new(),
            codex_exe: PathBuf::new(),
            codex_exe_source: PathSource::Environment,
            codex_selection: None,
        };
        {
            // Failed/cancelled (dead marker, unpublished) entries are pruned before any commit.
            let mut state = state.lock().unwrap();
            for id in [1000, 1001] {
                state.stage(
                    id,
                    PendingCodexSelection {
                        selection: None,
                        paths: paths.clone(),
                        handoff: Weak::new(),
                    },
                );
            }
            assert_eq!(server.config_commit_snapshot(), (0, Vec::new()));
            state.sync_with_server(&server);
            assert!(state.pending.is_empty());
            assert!(state.active_paths.is_none());
        }

        // A concurrent sync inside the immediate factory (ID allocated, selection staged,
        // not yet published to the server config) must keep the in-flight selection.
        let make_factory = |exe: &str,
                            fail: bool,
                            handoff: Weak<()>|
         -> Arc<
            dyn Fn(u64) -> Result<cdr_app_server::AppServerConfig, cdr_app_server::AppServerError>
                + Send
                + Sync,
        > {
            let (state, server, config) = (
                Arc::clone(&state),
                Arc::clone(&server),
                factory_config.clone(),
            );
            let mut paths = paths.clone();
            paths.codex_exe = PathBuf::from(exe);
            Arc::new(move |id: u64| {
                let mut state = state.lock().unwrap();
                state.stage(
                    id,
                    PendingCodexSelection {
                        selection: None,
                        paths: paths.clone(),
                        handoff: handoff.clone(),
                    },
                );
                let unpublished = !server.config_commit_snapshot().1.contains(&id);
                state.sync_with_server(&server);
                if !unpublished || !state.pending.contains_key(&id) {
                    return Err(cdr_app_server::AppServerError::StartupHeld(
                        "in-flight selection was pruned before publication".into(),
                    ));
                }
                if fail {
                    return Err(cdr_app_server::AppServerError::StartupHeld("drift".into()));
                }
                Ok(config.clone())
            })
        };
        let handoff = Arc::new(());
        let factory = make_factory("promoted.exe", false, Arc::downgrade(&handoff));
        assert!(
            server
                .force_restart_with_factory_if_quiescent(factory)
                .await
                .unwrap()
        );
        drop(handoff);
        {
            let mut state = state.lock().unwrap();
            state.sync_with_server(&server);
            assert!(state.pending.is_empty());
            assert_eq!(
                state.active_paths.as_ref().map(|p| p.codex_exe.clone()),
                Some(PathBuf::from("promoted.exe"))
            );
        }

        // A failing in-flight factory is dropped once the restart call returns.
        let handoff = Arc::new(());
        let factory = make_factory("failed.exe", true, Arc::downgrade(&handoff));
        assert!(
            server
                .force_restart_with_factory_if_quiescent(factory)
                .await
                .is_err()
        );
        drop(handoff);
        {
            let mut state = state.lock().unwrap();
            state.sync_with_server(&server);
            assert!(state.pending.is_empty());
            assert_eq!(
                state.active_paths.as_ref().map(|p| p.codex_exe.clone()),
                Some(PathBuf::from("promoted.exe"))
            );
        }
        assert!(server.config_commit_snapshot().1.is_empty());
        server.close().await.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn marker_dropped_after_stale_snapshot_still_promotes_on_next_sync() {
        use super::{CodexSelectionState, PendingCodexSelection};
        use crate::runtime_paths::{PathSource, RuntimePaths};
        use std::path::PathBuf;
        use std::sync::{Arc, Weak};
        let paths = |exe: &str| RuntimePaths {
            root: PathBuf::new(),
            codex_home: PathBuf::new(),
            mirror_db: PathBuf::new(),
            state_db: PathBuf::new(),
            bridge_state: PathBuf::new(),
            log_db: PathBuf::new(),
            global_state: PathBuf::new(),
            session_index: PathBuf::new(),
            archived_sessions: PathBuf::new(),
            maintenance_backup_root: PathBuf::new(),
            attachment_dir: PathBuf::new(),
            codex_exe: PathBuf::from(exe),
            codex_exe_source: PathSource::Environment,
            codex_selection: None,
        };
        let mut state = CodexSelectionState::default();
        let handoff = Arc::new(());
        state.stage(
            1,
            PendingCodexSelection {
                selection: None,
                paths: paths("promoted.exe"),
                handoff: Arc::downgrade(&handoff),
            },
        );
        state.stage(
            2,
            PendingCodexSelection {
                selection: None,
                paths: paths("failed.exe"),
                handoff: Weak::new(),
            },
        );
        // Snapshot taken while ID 1 is unpublished; the server then commits it and the restart
        // task drops its marker before this sync finishes.
        state.sync_with_snapshot(move || {
            let previous_snapshot = (0, Vec::new());
            drop(handoff);
            previous_snapshot
        });
        assert!(state.pending.contains_key(&1));
        assert!(!state.pending.contains_key(&2));
        state.sync_with_snapshot(|| (1, Vec::new()));
        assert!(state.pending.is_empty());
        assert_eq!(
            state.active_paths.map(|p| p.codex_exe),
            Some(PathBuf::from("promoted.exe"))
        );
    }

    #[test]
    fn reload_environment_picks_up_codex_exe_changes_and_preserves_codex_home() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let codex_home = dir.path().join("home");
        std::fs::write(
            &env_path,
            "CODEX_EXE=C:\\new\\codex.exe\nCODEX_HOME=C:\\mutated\\home\nDISCORD_BOT_TOKEN=mutated\n",
        )
        .unwrap();

        let base = BTreeMap::from([
            ("CODEX_EXE".to_owned(), "auto".to_owned()),
            ("CODEX_HOME".to_owned(), codex_home.display().to_string()),
            ("DISCORD_BOT_TOKEN".to_owned(), "original".to_owned()),
        ]);
        let ctx = CodexReloadContext::new(
            dir.path().to_owned(),
            env_path.clone(),
            dir.path().join("discord_mirror.sqlite"),
            base,
            codex_home.clone(),
            false,
        )
        .with_process_codex_exe(Some("C:\\proc\\codex.exe".to_owned()));

        let reloaded = ctx.reload_environment().unwrap();
        assert_eq!(
            reloaded.get("CODEX_EXE").map(String::as_str),
            Some("C:\\new\\codex.exe")
        );
        assert_eq!(
            reloaded.get("CODEX_HOME").map(String::as_str),
            Some(codex_home.to_string_lossy().as_ref())
        );
        assert_eq!(
            reloaded.get("DISCORD_BOT_TOKEN").map(String::as_str),
            Some("original")
        );

        std::fs::write(&env_path, "CODEX_EXE=\n").unwrap();
        let cleared = ctx.reload_environment().unwrap();
        assert_eq!(cleared.get("CODEX_EXE").map(String::as_str), Some(""));

        std::fs::write(&env_path, "DISCORD_BOT_TOKEN=other\n").unwrap();
        let fallback_process = ctx.reload_environment().unwrap();
        assert_eq!(
            fallback_process.get("CODEX_EXE").map(String::as_str),
            Some("C:\\proc\\codex.exe")
        );

        let no_process = ctx.with_process_codex_exe(None);
        let absent = no_process.reload_environment().unwrap();
        assert!(!absent.contains_key("CODEX_EXE"));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "covers matching contract, distinct DB mismatch, capability junction, empty capability, env drift, and missing/dir DB"
    )]
    fn armed_env_compatibility_blocks_drifted_env_and_allows_matching_env() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let codex_home = dir.path().join("home");
        let cap_path = dir.path().join("capabilities.json");
        let db_path = dir.path().join("discord_mirror.sqlite");
        let exe_path = std::env::current_exe().unwrap();
        std::fs::write(&env_path, "CODEX_EXE=\n").unwrap();
        std::fs::write(&db_path, b"SQLite format 3\0").unwrap();
        let exe_sha = super::sha256_file_stream_lower(&exe_path).unwrap();
        let valid_cap = serde_json::json!({
            "protocol": "cdr-artifact-capabilities-v1",
            "artifact_sha256": exe_sha,
            "async_resolution_max_format": 1,
            "async_recovery_policy_max_format": 1
        })
        .to_string();
        std::fs::write(&cap_path, &valid_cap).unwrap();
        let env_sha = super::sha256_file_stream_lower(&env_path).unwrap();
        let cap_sha = super::sha256_file_stream_lower(&cap_path).unwrap();

        let contract_path = dir.path().join(".codex_discord_rust.compatibility.json");
        let required_path = dir
            .path()
            .join(".codex_discord_rust.compatibility.required");
        let write_contract = |db: &std::path::Path, c_sha: &str, cap_path: &std::path::Path| {
            let contract = serde_json::json!({
                "protocol": "cdr-runtime-launch-v1",
                "root": dir.path(),
                "candidate_path": exe_path,
                "candidate_sha256": exe_sha,
                "environment_path": env_path,
                "environment_sha256": env_sha,
                "capability_path": cap_path,
                "capability_sha256": c_sha,
                "database_path": db,
            })
            .to_string();
            std::fs::write(&contract_path, &contract).unwrap();
            let contract_sha = super::sha256_file_stream_lower(&contract_path).unwrap();
            std::fs::write(&required_path, format!("{contract_sha}\n")).unwrap();
        };
        write_contract(&db_path, &cap_sha, &cap_path);

        let ctx = CodexReloadContext::new(
            dir.path().to_owned(),
            env_path.clone(),
            db_path.clone(),
            BTreeMap::new(),
            codex_home.clone(),
            false,
        )
        .with_process_codex_exe(None);

        // Matching armed .env, DB binding, and capability manifest pass cleanly.
        assert!(ctx.reload_environment().is_ok());

        // P0: mismatched database_path fails closed.
        let other_db = dir.path().join("other.sqlite");
        std::fs::write(&other_db, b"SQLite format 3\0").unwrap();
        let wrong_db_ctx = CodexReloadContext::new(
            dir.path().to_owned(),
            env_path.clone(),
            other_db,
            BTreeMap::new(),
            codex_home,
            false,
        )
        .with_process_codex_exe(None);
        let err = wrong_db_ctx.reload_environment().unwrap_err().to_string();
        assert!(
            err.contains("database_path 바인딩이 실제 런타임 경로와 불일치"),
            "distinct valid DB must fail on binding mismatch, not file absence: {err}"
        );

        #[cfg(windows)]
        {
            let junction = dir.path().join("cap-link");
            let target = dir.path().join("cap-target");
            std::fs::create_dir(&target).unwrap();
            std::fs::copy(&cap_path, target.join("capabilities.json")).unwrap();
            let output = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&target)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            write_contract(&db_path, &cap_sha, &junction.join("capabilities.json"));
            let err = ctx.reload_environment().unwrap_err();
            assert!(err.to_string().contains("reparse"), "{err}");
        }

        // P0: empty `{}` capability manifest fails closed even if its SHA matches.
        std::fs::write(&cap_path, "{}\n").unwrap();
        let empty_cap_sha = super::sha256_file_stream_lower(&cap_path).unwrap();
        write_contract(&db_path, &empty_cap_sha, &cap_path);
        assert!(ctx.reload_environment().is_err());

        // Restore valid capability, then drift .env -> fails closed (H2).
        std::fs::write(&cap_path, &valid_cap).unwrap();
        write_contract(&db_path, &cap_sha, &cap_path);
        std::fs::write(&env_path, "CODEX_EXE=C:\\other\\codex.exe\n").unwrap();
        let err = ctx.reload_environment().unwrap_err();
        assert!(
            err.to_string().contains("environment_sha256"),
            "unexpected error: {err}"
        );

        // P0: DB file missing even when path matches contract MUST fail closed (H2).
        std::fs::write(&env_path, "CODEX_EXE=\n").unwrap();
        std::fs::write(&cap_path, &valid_cap).unwrap();
        write_contract(&db_path, &cap_sha, &cap_path);
        std::fs::remove_file(&db_path).unwrap();
        assert!(
            ctx.reload_environment().is_err(),
            "missing DB file at matching path must fail closed"
        );
        // P0: DB path replaced by a directory MUST fail closed (H2).
        std::fs::create_dir(&db_path).unwrap();
        assert!(
            ctx.reload_environment().is_err(),
            "directory at DB path must fail closed"
        );
        std::fs::remove_dir(&db_path).unwrap();
        std::fs::write(&db_path, b"").unwrap();

        // P0: non-file directory at contract path fails closed (never falls through to unguarded read).
        std::fs::remove_file(&required_path).unwrap();
        std::fs::remove_file(&contract_path).unwrap();
        std::fs::create_dir(&contract_path).unwrap();
        assert!(ctx.reload_environment().is_err());
    }
}
