use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::helpers::{
    clean_executable, env_path, expand_home, is_official_store_package_dir_name,
    is_windowsapps_execution_alias, normalized_slash_lower,
};
use super::version::Version;
use super::{PathInputs, PathSource, RuntimePathError};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CandidateObservation {
    pub path: PathBuf,
    pub source: PathSource,
    pub version: Option<String>,
    pub rejection: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodexSelection {
    pub schema_version: u32,
    pub path: PathBuf,
    pub source: PathSource,
    pub version: String,
    pub candidates: Vec<CandidateObservation>,
    pub artifacts: Vec<super::artifact::ArtifactFile>,
    #[serde(default)]
    pub is_npm_bundle: bool,
}

impl CodexSelection {
    pub fn lease(
        &self,
        deadline: Instant,
    ) -> Result<Vec<std::sync::Arc<std::fs::File>>, RuntimePathError> {
        super::artifact::lease(&self.artifacts, deadline)
    }
}

pub(super) fn select(
    environment: &BTreeMap<String, String>,
    home: &Path,
    inputs: &PathInputs,
    deadline: Instant,
) -> Result<CodexSelection, RuntimePathError> {
    if let Some(raw) = env_path(environment, "CODEX_EXE")
        .map(clean_executable)
        .filter(|v| !v.is_empty())
    {
        if raw.eq_ignore_ascii_case("auto") || expired_official_store_pin(raw, inputs) {
            return automatic(home, inputs, deadline, true);
        }
        let configured = expand_home(raw, &inputs.user_home);
        let path = if configured.is_absolute() {
            configured
        } else {
            inputs.root.join(configured)
        };
        return match pinned(&path, deadline) {
            Ok(selection) => Ok(selection),
            Err(RuntimePathError::ConfiguredExecutableMissing(missing))
                if official_store_executable(&missing) =>
            {
                automatic(home, inputs, deadline, true)
            }
            Err(error) => Err(error),
        };
    }
    automatic(home, inputs, deadline, false)
}

/// A removed Store update is the only explicit missing pin eligible for
/// rebinding. Unknown paths and unreadable pins still fail closed.
pub(super) fn expired_official_store_pin(raw: &str, inputs: &PathInputs) -> bool {
    configured_official_store_pin_path(raw, inputs).is_some_and(|path| {
        matches!(fs::metadata(&path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    })
}

pub(super) fn is_configured_official_store_pin(raw: &str, inputs: &PathInputs) -> bool {
    configured_official_store_pin_path(raw, inputs).is_some()
}

fn configured_official_store_pin_path(raw: &str, inputs: &PathInputs) -> Option<PathBuf> {
    let configured = expand_home(raw, &inputs.user_home);
    let path = if configured.is_absolute() {
        configured
    } else {
        inputs.root.join(configured)
    };
    official_store_executable(&path).then_some(path)
}

pub(crate) fn official_store_executable(path: &Path) -> bool {
    let normalized = normalize(path);
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 7 {
        return false;
    }
    let n = parts.len();
    parts[n - 6] == "program files"
        && parts[n - 5] == "windowsapps"
        && is_official_store_package_dir_name(parts[n - 4])
        && parts[n - 3] == "app"
        && parts[n - 2] == "resources"
        && parts[n - 1] == "codex.exe"
}

fn pinned(path: &Path, deadline: Instant) -> Result<CodexSelection, RuntimePathError> {
    if path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "cmd" | "bat" | "ps1"))
    {
        return Err(failed(
            "script launcher cannot certify executable identity; set CODEX_EXE to the native codex.exe",
        ));
    }
    let version_lease = super::artifact::open_locked_file(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            RuntimePathError::ConfiguredExecutableMissing(path.to_path_buf())
        } else {
            failed(format!("artifact unavailable {}: {error}", path.display()))
        }
    })?;
    let require_host = requires_host(path);
    let path = cdr_windows_native::resolved_file_path(&version_lease)
        .map_err(|e| failed(e.to_string()))?;
    if version_lease
        .metadata()
        .map_err(|e| failed(format!("cannot observe {}: {e}", path.display())))?
        .len()
        == 0
    {
        return Err(failed(format!("empty_executable_stub: {}", path.display())));
    }
    let require_host = require_host || requires_host(&path);
    if let Err(error) = complete_bundle_at(&path, require_host) {
        // If an official Store package vanished mid-check, convert CodeModeHostMissing
        // into ConfiguredExecutableMissing so the caller can rebind to the new Store package.
        if matches!(error, RuntimePathError::CodeModeHostMissing(_))
            && official_store_executable(&path)
            && matches!(fs::metadata(&path), Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(RuntimePathError::ConfiguredExecutableMissing(path));
        }
        return Err(error);
    }
    let is_npm_bundle = is_npm_vendor_codex(&path);
    let version = probe_version(&path, deadline)?;
    let artifacts = super::artifact::observe(&path, require_host, is_npm_bundle, deadline)?;
    Ok(CodexSelection {
        schema_version: 1,
        path,
        source: PathSource::Environment,
        version,
        candidates: vec![],
        artifacts,
        is_npm_bundle,
    })
}

fn collect_candidates(
    home: &Path,
    inputs: &PathInputs,
    store_only: bool,
) -> Result<Vec<(PathBuf, PathSource, Option<super::NpmCandidate>)>, RuntimePathError> {
    let mut candidates: Vec<_> = inputs
        .local_app_candidates
        .iter()
        .filter(|p| !store_only || official_store_executable(p))
        .map(|p| (p.clone(), source(p, PathSource::LocalAppBin), None))
        .collect();
    if !store_only {
        let sandbox = home.join(".sandbox-bin/codex.exe");
        match fs::metadata(&sandbox) {
            Ok(meta) if meta.is_file() => candidates.push((sandbox, PathSource::SandboxBin, None)),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(format!(
                    "cannot observe {}: {error}",
                    sandbox.display()
                )));
            }
            _ => {}
        }
        candidates.extend(
            inputs
                .path_candidates
                .iter()
                .map(|p| (p.clone(), source(p, PathSource::Path), None)),
        );
        candidates.extend(
            inputs
                .npm_candidates
                .iter()
                .map(|npm| (npm.executable.clone(), PathSource::Path, Some(npm.clone()))),
        );
    }
    Ok(candidates)
}

#[allow(
    clippy::too_many_lines,
    reason = "automatic candidate evaluation keeps final-handle trust verification, Store eligibility, bundle checks, and downgrade holds atomic"
)]
fn automatic(
    home: &Path,
    inputs: &PathInputs,
    deadline: Instant,
    store_only: bool,
) -> Result<CodexSelection, RuntimePathError> {
    let candidates = collect_candidates(home, inputs, store_only)?;
    let mut observations = Vec::new();
    let mut ranked = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut version_leases = Vec::new();
    let mut alias = false;
    let mut incomplete_npm_unknown_version = false;
    for (path, source, npm_meta) in candidates {
        if !seen.insert(normalize(&path)) {
            continue;
        }
        if windows_alias(&path) {
            alias = true;
            continue;
        }
        let require_host = requires_host(&path) || npm_meta.is_some();
        let version_lease = match super::artifact::open_locked_file(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                observations.push(CandidateObservation {
                    path,
                    source,
                    version: None,
                    rejection: Some("missing_executable".into()),
                });
                continue;
            }
            Err(error) => {
                return Err(failed(format!(
                    "artifact unavailable {}: {error}",
                    path.display()
                )));
            }
        };
        let path = cdr_windows_native::resolved_file_path(&version_lease)
            .map_err(|e| failed(e.to_string()))?;
        let norm_path = normalize(&path);
        let stripped_norm = norm_path
            .strip_prefix("//?/")
            .or_else(|| norm_path.strip_prefix("//./"))
            .unwrap_or(&norm_path);
        // M5: apply Store eligibility to the FINAL resolved target of every candidate
        // (including .sandbox-bin and junctions).
        if !windows_alias(&path)
            && stripped_norm.contains("/windowsapps/openai.codex_")
            && let Some(eligible) = &inputs.eligible_store_executables
            && !eligible.contains(stripped_norm)
        {
            observations.push(CandidateObservation {
                path,
                source: PathSource::StorePackage,
                version: None,
                rejection: Some("ineligible_store_package".into()),
            });
            continue;
        }
        if version_lease
            .metadata()
            .map_err(|e| failed(format!("cannot observe {}: {e}", path.display())))?
            .len()
            == 0
        {
            return Err(failed(format!("empty_executable_stub: {}", path.display())));
        }
        let is_npm = npm_meta.is_some() || is_npm_vendor_codex(&path);
        // H1: verify final resolved handle stays strictly inside the trusted npm vendor root
        // and complete bundle exists BEFORE executing probe_version.
        if let Some(npm) = &npm_meta
            && (!super::discovery::path_within_root(&npm.trusted_prefix, &npm.trusted_vendor_root)
                || !super::discovery::path_within_root(&npm.trusted_vendor_root, &path))
        {
            observations.push(CandidateObservation {
                path,
                source,
                version: None,
                rejection: Some("npm_bundle_outside_trusted_prefix".into()),
            });
            continue;
        }
        let require_host = require_host || requires_host(&path);
        version_leases.push(version_lease);
        if is_npm
            && let Err(bundle_error) = complete_bundle_at(&path, true)
        {
            // NEW-M2: do not execute an incomplete npm binary; read version safely from
            // manifest if available, otherwise hold automatic downgrade.
            let declared_version = npm_vendor_root(&path)
                .and_then(|root| super::discovery::read_npm_vendor_manifest(&root))
                .and_then(|manifest| manifest.version)
                .filter(|raw| Version::parse(raw).is_some());
            let rejection = Some(bundle_error.to_string());
            let obs_index = observations.len();
            observations.push(CandidateObservation {
                path: path.clone(),
                source,
                version: declared_version.clone(),
                rejection: rejection.clone(),
            });
            if let Some(version) = declared_version
                && let Some(parsed) = Version::parse(&version)
            {
                ranked.push((
                    parsed,
                    path,
                    source,
                    version,
                    rejection,
                    true,
                    true,
                    obs_index,
                ));
            } else {
                incomplete_npm_unknown_version = true;
            }
            continue;
        }
        let version = probe_version(&path, deadline)?;
        let parsed = Version::parse(&version).ok_or_else(|| failed("invalid semantic version"))?;
        let rejection = if is_npm {
            None
        } else {
            complete_bundle_at(&path, require_host)
                .err()
                .map(|e| e.to_string())
        };
        let obs_index = observations.len();
        observations.push(CandidateObservation {
            path: path.clone(),
            source,
            version: Some(version.clone()),
            rejection: rejection.clone(),
        });
        ranked.push((
            parsed,
            path,
            source,
            version,
            rejection,
            require_host,
            is_npm,
            obs_index,
        ));
    }
    if incomplete_npm_unknown_version {
        return Err(failed(format!(
            "incomplete npm Codex installation found without verifiable version; automatic downgrade held: {}",
            serde_json::to_string(&observations).unwrap_or_default()
        )));
    }
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    let Some(highest) = ranked.first().map(|v| v.0.clone()) else {
        return Err(if alias {
            RuntimePathError::WindowsAppsAliasOnly
        } else {
            RuntimePathError::ExecutableNotFound
        });
    };
    for (parsed, path, source, version, rejection, require_host, is_npm, obs_index) in ranked {
        if parsed != highest || rejection.is_some() {
            continue;
        }
        match super::artifact::observe(&path, require_host, is_npm, deadline) {
            Ok(artifacts) => {
                return Ok(CodexSelection {
                    schema_version: 1,
                    path,
                    source,
                    version,
                    candidates: observations,
                    artifacts,
                    is_npm_bundle: is_npm,
                });
            }
            Err(error) => {
                observations[obs_index].rejection = Some(error.to_string());
            }
        }
    }
    Err(failed(format!(
        "highest installed Codex version is incomplete; automatic downgrade held: {}",
        serde_json::to_string(&observations).unwrap_or_default()
    )))
}

fn normalize(path: &Path) -> String {
    normalized_slash_lower(path)
}

pub(super) fn source(path: &Path, otherwise: PathSource) -> PathSource {
    if !is_windowsapps_execution_alias(path)
        && normalize(path).contains("/windowsapps/openai.codex_")
    {
        PathSource::StorePackage
    } else {
        otherwise
    }
}

fn windows_alias(path: &Path) -> bool {
    is_windowsapps_execution_alias(path)
}

fn complete_bundle_at(path: &Path, require_host: bool) -> Result<(), RuntimePathError> {
    if require_host || requires_host(path) {
        let host = path.with_file_name("codex-code-mode-host.exe");
        match fs::metadata(&host) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(format!(
                    "cannot observe {}: {error}",
                    host.display()
                )));
            }
            _ => return Err(RuntimePathError::CodeModeHostMissing(host)),
        }
    }
    if is_npm_vendor_codex(path) || npm_vendor_root(path).is_some() {
        let vendor_root = npm_vendor_root(path)
            .ok_or_else(|| failed(format!("npm bundle manifest missing for {}", path.display())))?;
        let manifest = super::discovery::read_npm_vendor_manifest(&vendor_root)
            .ok_or_else(|| failed(format!("invalid npm codex-package.json at {}", vendor_root.display())))?;
        let resources_dir = vendor_root.join(&manifest.resources_dir);
        for required in ["codex-command-runner.exe", "codex-windows-sandbox-setup.exe"] {
            let file = resources_dir.join(required);
            match fs::metadata(&file) {
                Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(failed(format!(
                        "cannot observe {}: {error}",
                        file.display()
                    )));
                }
                _ => {
                    return Err(failed(format!(
                        "npm Codex installation is incomplete: missing {}",
                        file.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn is_npm_vendor_codex(path: &Path) -> bool {
    let normalized = normalize(path);
    (normalized.contains("/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe")
        || normalized.contains("/node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe"))
        && !normalized.contains("/.cdr-codex-npm-cache/")
}

pub(super) fn npm_vendor_root(path: &Path) -> Option<PathBuf> {
    let bin_dir = path.parent()?;
    if !bin_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let vendor_root = bin_dir.parent()?;
    vendor_root
        .join("codex-package.json")
        .is_file()
        .then(|| vendor_root.to_owned())
}

pub(super) fn requires_host(path: &Path) -> bool {
    let normalized = normalize(path);
    normalized.contains("/openai/codex/bin/")
        || normalized.contains("/.sandbox-bin/")
        || is_npm_vendor_codex(path)
        || npm_vendor_root(path).is_some()
        || (!is_windowsapps_execution_alias(path)
            && normalized.contains("/windowsapps/openai.codex_"))
}

pub fn probe_version(path: &Path, deadline: Instant) -> Result<String, RuntimePathError> {
    let lease = super::artifact::locked_file(path)?;
    let path = cdr_windows_native::resolved_file_path(&lease).map_err(|e| failed(e.to_string()))?;
    let deadline = deadline.min(Instant::now() + Duration::from_secs(2));
    let environment: HashMap<_, _> = std::env::vars().collect();
    let output = cdr_windows_native::capture_bounded(
        &path,
        &["--version".into()],
        path.parent().unwrap_or(Path::new(".")),
        &environment,
        deadline,
        Duration::from_millis(500),
        65_536,
    )
    .map_err(|error| failed(format!("{}: {error}", path.display())))?;
    if output.code != 0 {
        return Err(failed(format!(
            "{}: version probe exited {}",
            path.display(),
            output.code
        )));
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| failed("version output is not UTF-8"))?
        .trim();
    let version = text
        .strip_prefix("codex-cli ")
        .filter(|raw| Version::parse(raw).is_some())
        .ok_or_else(|| failed(format!("{}: version not observable", path.display())))?;
    Ok(version.to_owned())
}

pub(super) fn failed(message: impl Into<String>) -> RuntimePathError {
    RuntimePathError::SelectionFailed(message.into())
}
