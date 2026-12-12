//! Dynamic AGY model catalog populated from `agy models` and ACP session responses.
use super::runner::process;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::watch};

pub(crate) const CACHE_TTL: Duration = Duration::from_mins(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CLI_OUTPUT_BYTES: u64 = 256 * 1024;
pub(crate) const FALLBACK_THOUGHT_LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const KNOWN_TIER_ORDER: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
const DEFAULT_TIER_FALLBACKS: [&str; 6] = ["high", "medium", "low", "xhigh", "max", "none"];

#[must_use]
pub(crate) fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelEntry {
    pub id: String,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelSnapshot {
    pub models: Vec<ModelEntry>,
    pub base_models: Vec<String>,
    pub thought_levels: Vec<String>,
    pub default_model: Option<String>,
    pub default_thought_level: Option<String>,
}

fn push_unique(target: &mut Vec<String>, value: &str) {
    if !target.iter().any(|existing| existing == value) {
        target.push(value.to_owned());
    }
}

fn derive_bases_and_tiers(models: &[ModelEntry]) -> (Vec<String>, Vec<String>) {
    let mut bases = Vec::new();
    let mut seen_tiers = Vec::new();
    for entry in models {
        if let Some((base, tier)) = entry.id.rsplit_once('-')
            && !base.is_empty()
            && KNOWN_TIER_ORDER.contains(&tier)
        {
            if !models.iter().any(|m| m.id == base) {
                push_unique(&mut bases, base);
            }
            push_unique(&mut seen_tiers, tier);
        }
    }
    let tiers: Vec<String> = KNOWN_TIER_ORDER
        .iter()
        .filter(|tier| seen_tiers.iter().any(|seen| seen == **tier))
        .map(|tier| (*tier).to_owned())
        .collect();
    (bases, tiers)
}

impl ModelSnapshot {
    #[must_use]
    pub(crate) fn parse_cli_tsv(stdout: &str) -> Self {
        let mut models: Vec<ModelEntry> = Vec::new();
        for raw_line in stdout.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let (id, label) = match line.split_once('\t') {
                Some((id, rest)) => {
                    let label = rest.trim();
                    (id.trim(), (!label.is_empty()).then(|| label.to_owned()))
                }
                None => (line, None),
            };
            if !valid_model_id(id) || models.iter().any(|m| m.id == id) {
                continue;
            }
            models.push(ModelEntry {
                id: id.to_owned(),
                label,
            });
        }
        let (base_models, thought_levels) = derive_bases_and_tiers(&models);
        Self {
            models,
            base_models,
            thought_levels,
            default_model: None,
            default_thought_level: None,
        }
    }

    #[must_use]
    pub(crate) fn parse_acp_session(result: &Value, is_new_session: bool) -> Option<Self> {
        let mut models: Vec<ModelEntry> = Vec::new();
        if let Some(items) = result
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
        {
            for item in items {
                let Some(id) = item.get("modelId").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if !valid_model_id(id) || models.iter().any(|m| m.id == id) {
                    continue;
                }
                let label = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                models.push(ModelEntry {
                    id: id.to_owned(),
                    label,
                });
            }
        }
        if models.is_empty() {
            return None;
        }
        let (derived_bases, derived_tiers) = derive_bases_and_tiers(&models);
        let mut config_bases = Vec::new();
        let mut config_tiers = Vec::new();
        let mut default_thought_level = None;
        if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
            for option in options {
                match option.get("id").and_then(Value::as_str) {
                    Some("model") => {
                        if let Some(choices) = option.get("options").and_then(Value::as_array) {
                            for choice in choices {
                                if let Some(val) =
                                    choice.get("value").and_then(Value::as_str).map(str::trim)
                                    && valid_model_id(val)
                                    && !models.iter().any(|m| m.id == val)
                                {
                                    push_unique(&mut config_bases, val);
                                }
                            }
                        }
                    }
                    Some("thought_level") => {
                        if let Some(choices) = option.get("options").and_then(Value::as_array) {
                            for choice in choices {
                                if let Some(val) =
                                    choice.get("value").and_then(Value::as_str).map(str::trim)
                                    && !val.is_empty()
                                {
                                    push_unique(&mut config_tiers, &val.to_ascii_lowercase());
                                }
                            }
                        }
                        if is_new_session {
                            default_thought_level = option
                                .get("currentValue")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_ascii_lowercase);
                        }
                    }
                    _ => {}
                }
            }
        }
        let default_model = is_new_session
            .then(|| {
                result
                    .pointer("/models/currentModelId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| valid_model_id(s))
                    .map(str::to_owned)
            })
            .flatten();
        Some(Self {
            models,
            base_models: if config_bases.is_empty() {
                derived_bases
            } else {
                config_bases
            },
            thought_levels: if config_tiers.is_empty() {
                derived_tiers
            } else {
                config_tiers
            },
            default_model,
            default_thought_level,
        })
    }

    #[must_use]
    pub(crate) fn parse_cli_default_model(
        stdout: &str,
    ) -> Option<(Option<String>, Option<String>)> {
        let start = stdout.find('{')?;
        let val: Value = serde_json::from_str(&stdout[start..]).ok()?;
        let data = val.pointer("/command/data")?;
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| valid_model_id(s))
            .map(str::to_owned);
        let effort = data
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        (id.is_some() || effort.is_some()).then_some((id, effort))
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    #[must_use]
    pub(crate) fn contains_model(&self, id: &str) -> bool {
        self.models.iter().any(|entry| entry.id == id)
    }

    #[must_use]
    pub(crate) fn is_base_model(&self, id: &str) -> bool {
        !self.contains_model(id) && self.base_models.iter().any(|base| base == id)
    }

    #[must_use]
    pub(crate) fn active_thought_levels(&self) -> Vec<&str> {
        if self.thought_levels.is_empty() {
            FALLBACK_THOUGHT_LEVELS.to_vec()
        } else {
            self.thought_levels.iter().map(String::as_str).collect()
        }
    }

    #[must_use]
    pub(crate) fn is_valid_thought_level(&self, level: &str) -> bool {
        self.active_thought_levels().contains(&level)
    }

    #[must_use]
    pub(crate) fn model_tier<'a>(&self, model: &'a str) -> Option<&'a str> {
        let (_, tier) = model.rsplit_once('-')?;
        (self.is_valid_thought_level(tier) || KNOWN_TIER_ORDER.contains(&tier)).then_some(tier)
    }

    #[must_use]
    pub(crate) fn retier(&self, model: &str, level: &str) -> Option<String> {
        if !self.is_valid_thought_level(level) {
            return None;
        }
        let base = if self.is_base_model(model) {
            model
        } else {
            let (base, tier) = model.rsplit_once('-')?;
            if !self.is_valid_thought_level(tier) && !KNOWN_TIER_ORDER.contains(&tier) {
                return None;
            }
            base
        };
        let next = format!("{base}-{level}");
        (next != model && self.contains_model(&next)).then_some(next)
    }

    #[must_use]
    pub(crate) fn resolve_model(&self, model: &str, level: Option<&str>) -> String {
        if let Some(level) = level
            && let Some(tiered) = self.retier(model, level)
        {
            return tiered;
        }
        if self.is_base_model(model) {
            for fallback in DEFAULT_TIER_FALLBACKS {
                if let Some(tiered) = self.retier(model, fallback) {
                    return tiered;
                }
            }
        }
        model.to_owned()
    }

    #[must_use]
    pub(crate) fn autocomplete_models(&self, query: &str) -> Vec<String> {
        let q = query.trim().to_ascii_lowercase();
        let mut results = Vec::new();
        for base in &self.base_models {
            if self.contains_model(base) {
                continue;
            }
            if q.is_empty() || base.to_ascii_lowercase().contains(&q) {
                push_unique(&mut results, base);
            }
        }
        for entry in &self.models {
            let matches = q.is_empty()
                || entry.id.to_ascii_lowercase().contains(&q)
                || entry
                    .label
                    .as_deref()
                    .is_some_and(|label| label.to_ascii_lowercase().contains(&q));
            if matches {
                push_unique(&mut results, &entry.id);
            }
        }
        if q.is_empty() || "default".contains(&q) {
            push_unique(&mut results, "default");
        }
        results.truncate(25);
        results
    }

    #[must_use]
    pub(crate) fn supported_efforts_for(&self, selected_model: Option<&str>) -> Vec<String> {
        let mut out: Vec<String> = self
            .active_thought_levels()
            .into_iter()
            .rev()
            .filter(|candidate| {
                let Some(model) = selected_model else {
                    return true;
                };
                if !self.is_empty()
                    && (self.is_base_model(model) || self.model_tier(model).is_some())
                {
                    let resolved = self.resolve_model(model, Some(candidate));
                    resolved.ends_with(&format!("-{candidate}")) && self.contains_model(&resolved)
                } else {
                    true
                }
            })
            .map(str::to_owned)
            .collect();
        out.push("default".into());
        out
    }
}

#[derive(Default)]
struct CatalogState {
    snapshot: ModelSnapshot,
    fetched_at: Option<Instant>,
    last_error: Option<String>,
}

pub(crate) struct ModelCatalog {
    state: RwLock<CatalogState>,
    refresh_lock: tokio::sync::Mutex<()>,
    bg_inflight: AtomicBool,
    cancel: watch::Sender<bool>,
}

impl Default for ModelCatalog {
    fn default() -> Self {
        Self::new()
    }
}

struct ClearBgInflight(Arc<ModelCatalog>);
impl Drop for ClearBgInflight {
    fn drop(&mut self) {
        self.0.bg_inflight.store(false, Ordering::Release);
    }
}

struct KillOnDrop(Option<process::Child>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.terminate_tree_now();
        }
    }
}

async fn fetch_cli_output(
    executable: &Path,
    args: &[String],
    timeout: Duration,
) -> std::result::Result<String, String> {
    #[cfg(test)]
    if std::env::current_exe().ok().as_deref() == Some(executable) {
        return Err("test binary is not an AGY CLI executable".into());
    }
    if !executable.is_absolute() || !executable.is_file() {
        return Err("AGY executable path is unavailable".into());
    }
    let cwd = executable.parent().unwrap_or_else(|| Path::new("."));
    let (child, stdin, stdout, mut stderr) = process::launch_piped(executable, args, cwd)
        .map_err(|e| format!("failed to launch AGY CLI: {e}"))?;
    drop(stdin);
    // Diagnostics may contain credentials: drain stderr unread to avoid pipe deadlock.
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    });
    let mut guard = KillOnDrop(Some(child));
    let deadline = tokio::time::Instant::now() + timeout;
    let mut bytes = Vec::new();
    tokio::time::timeout_at(deadline, async {
        stdout
            .take(MAX_CLI_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
    })
    .await
    .map_err(|_| "AGY CLI 조회 시간이 초과되었습니다.".to_owned())?
    .map_err(|e| format!("AGY CLI 출력 읽기 실패: {e}"))?;
    if bytes.len() as u64 > MAX_CLI_OUTPUT_BYTES {
        return Err("AGY CLI output exceeded size limit".into());
    }
    let exit_code = loop {
        let status = guard
            .0
            .as_mut()
            .expect("child present")
            .try_wait()
            .map_err(|e| format!("AGY CLI 상태 확인 실패: {e}"))?;
        if let Some(code) = status {
            guard.0 = None;
            break code;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("AGY CLI 종료 대기 시간이 초과되었습니다.".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    if exit_code != 0 {
        return Err(format!(
            "AGY CLI가 오류 코드({exit_code})로 종료되었습니다."
        ));
    }
    String::from_utf8(bytes).map_err(|_| "AGY CLI output is not valid UTF-8".into())
}

impl ModelCatalog {
    #[must_use]
    pub(crate) fn new() -> Self {
        let (cancel, _) = watch::channel(false);
        Self {
            state: RwLock::new(CatalogState::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
            bg_inflight: AtomicBool::new(false),
            cancel,
        }
    }

    pub(crate) fn cancel_background(&self) {
        let _ = self.cancel.send(true);
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> ModelSnapshot {
        self.state
            .read()
            .map(|s| s.snapshot.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub(crate) fn is_stale(&self) -> bool {
        self.state
            .read()
            .is_ok_and(|s| s.fetched_at.is_none_or(|t| t.elapsed() >= CACHE_TTL))
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn last_error(&self) -> Option<String> {
        self.state.read().ok().and_then(|s| s.last_error.clone())
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, snapshot: ModelSnapshot) {
        if let Ok(mut state) = self.state.write() {
            state.snapshot = snapshot;
            state.fetched_at = Some(Instant::now());
            state.last_error = None;
        }
    }

    pub(crate) fn merge_acp(&self, result: &Value, is_new_session: bool) {
        let Some(mut parsed) = ModelSnapshot::parse_acp_session(result, is_new_session) else {
            return;
        };
        if let Ok(mut state) = self.state.write() {
            if parsed.default_model.is_none() {
                parsed
                    .default_model
                    .clone_from(&state.snapshot.default_model);
            }
            if parsed.default_thought_level.is_none() {
                parsed
                    .default_thought_level
                    .clone_from(&state.snapshot.default_thought_level);
            }
            state.snapshot = parsed;
            state.fetched_at = Some(Instant::now());
            state.last_error = None;
        }
    }

    pub(crate) async fn refresh_from_cli(
        &self,
        executable: &Path,
    ) -> std::result::Result<ModelSnapshot, String> {
        let _guard = self.refresh_lock.lock().await;
        let result = fetch_cli_output(executable, &["models".into()], FETCH_TIMEOUT)
            .await
            .and_then(|stdout| {
                let parsed = ModelSnapshot::parse_cli_tsv(&stdout);
                if parsed.is_empty() {
                    Err("AGY CLI에서 사용 가능한 모델 목록을 찾지 못했습니다.".into())
                } else {
                    Ok(parsed)
                }
            });
        match result {
            Ok(mut parsed) => {
                if let Ok(mut state) = self.state.write() {
                    parsed
                        .default_model
                        .clone_from(&state.snapshot.default_model);
                    parsed
                        .default_thought_level
                        .clone_from(&state.snapshot.default_thought_level);
                    state.snapshot = parsed.clone();
                    state.fetched_at = Some(Instant::now());
                    state.last_error = None;
                }
                Ok(parsed)
            }
            Err(error) => {
                if let Ok(mut state) = self.state.write() {
                    state.last_error = Some(error.clone());
                }
                Err(error)
            }
        }
    }

    pub(crate) async fn ensure_fresh(
        &self,
        executable: &Path,
        force: bool,
    ) -> (ModelSnapshot, Option<String>) {
        if !force && !self.is_stale() && !self.snapshot().is_empty() {
            return (self.snapshot(), None);
        }
        match self.refresh_from_cli(executable).await {
            Ok(snap) => (snap, None),
            Err(err) => (self.snapshot(), Some(err)),
        }
    }

    pub(crate) fn spawn_background_refresh(self: &Arc<Self>, executable: PathBuf) {
        if *self.cancel.borrow() || (!self.is_stale() && !self.snapshot().is_empty()) {
            return;
        }
        if self
            .bg_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let catalog = Arc::clone(self);
        let mut cancel = self.cancel.subscribe();
        tokio::spawn(async move {
            let _clear = ClearBgInflight(Arc::clone(&catalog));
            if *cancel.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = cancel.changed() => {}
                _ = catalog.refresh_from_cli(&executable) => {}
            }
        });
    }

    /// Resolves the live AGY CLI default `(model, effort)` without hardcoding model IDs.
    pub(crate) async fn resolve_cli_default(
        &self,
        executable: &Path,
    ) -> (Option<String>, Option<String>) {
        let current = self.snapshot();
        if current.default_model.is_some() {
            return (current.default_model, current.default_thought_level);
        }
        let args = [
            "-p".into(),
            "/model".into(),
            "--output-format".into(),
            "json".into(),
        ];
        let Ok(stdout) = fetch_cli_output(executable, &args, FETCH_TIMEOUT).await else {
            return (None, None);
        };
        let Some((model, effort)) = ModelSnapshot::parse_cli_default_model(&stdout) else {
            return (None, None);
        };
        if let Ok(mut state) = self.state.write() {
            if model.is_some() {
                state.snapshot.default_model.clone_from(&model);
            }
            if effort.is_some() {
                state.snapshot.default_thought_level.clone_from(&effort);
            }
        }
        (model, effort)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE_TSV: &str = "\
future-9-nova-high\tFuture 9 Nova (High)
future-9-nova-xhigh\tFuture 9 Nova (XHigh)
future-9-nova-low\tFuture 9 Nova (Low)
future-9-nova-high\tDuplicate Ignored
claude-opus-9-high\tClaude Opus 9 (High)
claude-opus-9-low\tClaude Opus 9 (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
bad id with spaces\tIgnored
";

    #[test]
    fn parse_cli_tsv_extracts_models_labels_base_families_and_tiers() {
        let snap = ModelSnapshot::parse_cli_tsv(SAMPLE_TSV);
        let ids: Vec<&str> = snap.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "future-9-nova-high",
                "future-9-nova-xhigh",
                "future-9-nova-low",
                "claude-opus-9-high",
                "claude-opus-9-low",
                "gemini-pro-orchestrator-neon",
            ]
        );
        assert_eq!(
            snap.models[0].label.as_deref(),
            Some("Future 9 Nova (High)")
        );
        assert_eq!(snap.base_models, ["future-9-nova", "claude-opus-9"]);
        assert!(snap.is_base_model("future-9-nova"));
        assert!(!snap.is_base_model("gemini-pro-orchestrator-neon"));
        assert_eq!(snap.thought_levels, ["low", "high", "xhigh"]);
    }

    #[test]
    fn parse_acp_session_extracts_models_defaults_and_config_options() {
        let payload = json!({
            "sessionId": "s1",
            "models": {
                "availableModels": [
                    {"modelId": "future-9-nova-high", "name": "Future 9 Nova (High)"},
                    {"modelId": "future-9-nova-xhigh", "name": "Future 9 Nova (XHigh)"},
                    {"modelId": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)"}
                ],
                "currentModelId": "future-9-nova-high"
            },
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "future-9-nova",
                    "options": [
                        {"value": "future-9-nova", "name": "Future 9 Nova"},
                        {"value": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)"}
                    ]
                },
                {
                    "id": "thought_level",
                    "currentValue": "high",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "medium", "name": "Medium"},
                        {"value": "high", "name": "High"},
                        {"value": "xhigh", "name": "Extra"}
                    ]
                }
            ]
        });

        let new_snap = ModelSnapshot::parse_acp_session(&payload, true).unwrap();
        assert_eq!(
            new_snap.default_model.as_deref(),
            Some("future-9-nova-high")
        );
        assert_eq!(new_snap.default_thought_level.as_deref(), Some("high"));
        assert_eq!(new_snap.base_models, ["future-9-nova"]);
        assert_eq!(new_snap.thought_levels, ["low", "medium", "high", "xhigh"]);

        let resumed_snap = ModelSnapshot::parse_acp_session(&payload, false).unwrap();
        assert_eq!(resumed_snap.default_model, None);
        assert_eq!(resumed_snap.default_thought_level, None);

        // Minimal test stub payload with no models must not overwrite an existing catalog.
        assert_eq!(
            ModelSnapshot::parse_acp_session(&json!({"sessionId": "acp-conv-1"}), true),
            None
        );
    }

    #[test]
    fn parse_cli_default_model_extracts_id_and_effort() {
        let raw = r#"noise {"status":"SUCCESS","command":{"name":"model","data":{"id":"future-9-nova-high","effort":"high"}}}"#;
        let parsed = ModelSnapshot::parse_cli_default_model(raw).unwrap();
        assert_eq!(
            parsed,
            (Some("future-9-nova-high".into()), Some("high".into()))
        );
    }

    #[test]
    fn retier_and_resolve_model_follow_dynamic_catalog_only() {
        let snap = ModelSnapshot::parse_cli_tsv(SAMPLE_TSV);
        assert_eq!(
            snap.retier("future-9-nova-high", "xhigh").as_deref(),
            Some("future-9-nova-xhigh")
        );
        assert_eq!(
            snap.retier("future-9-nova", "low").as_deref(),
            Some("future-9-nova-low")
        );
        // claude-opus-9 has no xhigh in SAMPLE_TSV.
        assert_eq!(snap.retier("claude-opus-9-high", "xhigh"), None);
        assert_eq!(snap.retier("gemini-pro-orchestrator-neon", "high"), None);
        assert_eq!(snap.retier("future-9-nova-high", "high"), None);
        assert_eq!(
            snap.resolve_model("future-9-nova", None),
            "future-9-nova-high"
        );
        assert_eq!(
            snap.resolve_model("future-9-nova", Some("xhigh")),
            "future-9-nova-xhigh"
        );
        assert_eq!(
            snap.resolve_model("gemini-pro-orchestrator-neon", Some("xhigh")),
            "gemini-pro-orchestrator-neon"
        );
    }

    #[test]
    fn autocomplete_dedupes_standalone_and_filters_efforts_dynamically() {
        let snap = ModelSnapshot::parse_cli_tsv(SAMPLE_TSV);
        let orch = snap.autocomplete_models("orchestrator");
        assert_eq!(orch, ["gemini-pro-orchestrator-neon"]);
        let nova = snap.autocomplete_models("nova");
        assert_eq!(
            nova,
            [
                "future-9-nova",
                "future-9-nova-high",
                "future-9-nova-xhigh",
                "future-9-nova-low",
            ]
        );
        assert_eq!(
            snap.supported_efforts_for(Some("claude-opus-9")),
            ["high", "low", "default"]
        );
        assert_eq!(
            snap.supported_efforts_for(Some("future-9-nova")),
            ["xhigh", "high", "low", "default"]
        );
    }

    #[tokio::test]
    async fn catalog_refuses_recursive_current_exe_invocation() {
        let catalog = ModelCatalog::new();
        let exe = std::env::current_exe().unwrap();
        let err = catalog.refresh_from_cli(&exe).await.unwrap_err();
        assert!(err.contains("test binary"), "{err}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn catalog_refresh_from_cli_updates_cache_and_preserves_cache_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake-agy.ps1");
        let mode_file = temp.path().join("mode.txt");
        std::fs::write(&mode_file, "ok").unwrap();
        std::fs::write(
            &script,
            r#"
$mode = Get-Content (Join-Path $PSScriptRoot 'mode.txt') -Raw
if ($mode.Trim() -eq 'fail') {
  [Console]::Error.WriteLine('network down')
  exit 1
}
if ($args[0] -eq 'models') {
  [Console]::Error.WriteLine('Fetching available models...')
  [Console]::Out.WriteLine("future-9-nova-high`tFuture 9 Nova (High)")
  [Console]::Out.WriteLine("future-9-nova-xhigh`tFuture 9 Nova (XHigh)")
  exit 0
}
if ($args[0] -eq '-p' -and $args[1] -eq '/model') {
  [Console]::Out.WriteLine('{"status":"SUCCESS","command":{"name":"model","data":{"id":"future-9-nova-high","effort":"high"}}}')
  exit 0
}
exit 2
"#,
        )
        .unwrap();

        let catalog = ModelCatalog::new();
        let snap = catalog.refresh_from_cli(&script).await.unwrap();
        assert_eq!(snap.models.len(), 2);
        assert_eq!(snap.models[0].id, "future-9-nova-high");
        assert!(!catalog.is_stale());

        let defaults = catalog.resolve_cli_default(&script).await;
        assert_eq!(
            defaults,
            (Some("future-9-nova-high".into()), Some("high".into()))
        );

        std::fs::write(&mode_file, "fail").unwrap();
        let err = catalog.refresh_from_cli(&script).await.unwrap_err();
        assert!(!err.is_empty());
        // Previous cached snapshot stays intact on transient CLI failure.
        assert_eq!(catalog.snapshot().models.len(), 2);
        assert!(catalog.last_error().is_some());

        // Background refresh populates a fresh catalog and respects cancellation.
        std::fs::write(&mode_file, "ok").unwrap();
        let bg = Arc::new(ModelCatalog::new());
        bg.spawn_background_refresh(script.clone());
        tokio::time::timeout(Duration::from_secs(10), async {
            while bg.snapshot().is_empty() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("background refresh should populate catalog");
        assert_eq!(bg.snapshot().models.len(), 2);

        let cancelled = Arc::new(ModelCatalog::new());
        cancelled.cancel_background();
        cancelled.spawn_background_refresh(script);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(cancelled.snapshot().is_empty());
    }
}
