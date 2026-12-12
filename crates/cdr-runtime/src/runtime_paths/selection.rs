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
        return match pinned(&path, inputs, deadline) {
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

fn check_store_eligibility(path: &Path, inputs: &PathInputs) -> Result<(), RuntimePathError> {
    let norm_path = normalize(path);
    let stripped_norm = norm_path
        .strip_prefix("//?/")
        .or_else(|| norm_path.strip_prefix("//./"))
        .unwrap_or(&norm_path);
    if !windows_alias(path) && stripped_norm.contains("/windowsapps/openai.codex_") {
        let Some(eligible) = &inputs.eligible_store_executables else {
            if inputs.require_store_eligibility {
                return Err(failed(format!(
                    "store_eligibility_unverified: {}",
                    path.display()
                )));
            }
            return Ok(());
        };
        if !eligible.contains(stripped_norm) {
            return Err(failed(format!(
                "ineligible_store_package: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn probe_cached_bundle(
    path: &Path,
    inputs: &PathInputs,
    deadline: Instant,
) -> Result<(String, Vec<super::artifact::ArtifactFile>, Vec<fs::File>), RuntimePathError> {
    let (artifacts, npm_leases, bundle_dir, marker_key) =
        super::artifact::observe_and_verify_pinned_staged_bundle(path, &inputs.root, deadline)?;
    let version = probe_version(path, deadline)?;
    let probed_key =
        super::artifact::bundle_cache_key_for_selection(&bundle_dir, &version, &artifacts)?;
    if probed_key != marker_key {
        return Err(failed(
            "pinned staged npm bundle probed version does not match ownership key",
        ));
    }
    Ok((version, artifacts, npm_leases))
}

#[allow(
    clippy::too_many_lines,
    reason = "enforces cache-first verification, npm prefix trust, Store eligibility, and bundle integrity before probing"
)]
fn pinned(
    path: &Path,
    inputs: &PathInputs,
    deadline: Instant,
) -> Result<CodexSelection, RuntimePathError> {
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
    let original_in_cache = super::artifact::is_path_inside_npm_cache(path, &inputs.root);
    let original_is_npm = is_npm_vendor_codex(path) || npm_vendor_root(path).is_some();
    let path = cdr_windows_native::resolved_file_path(&version_lease)
        .map_err(|e| failed(e.to_string()))?;
    // M5: apply Store eligibility to explicit pins (including junction targets) BEFORE probe_version.
    check_store_eligibility(&path, inputs)?;
    if version_lease
        .metadata()
        .map_err(|e| failed(format!("cannot observe {}: {e}", path.display())))?
        .len()
        == 0
    {
        return Err(failed(format!("empty_executable_stub: {}", path.display())));
    }
    let require_host = require_host || requires_host(&path);
    let in_cache =
        original_in_cache || super::artifact::is_path_inside_npm_cache(&path, &inputs.root);
    if in_cache {
        // H1 + NEW-M3: ANY explicit pin inside `.cdr-codex-npm-cache` (even if `codex-package.json`
        // was removed or replaced by a directory) MUST complete full cache-locked marker, inventory,
        // manifest, and artifact-hash verification BEFORE `probe_version()` is ever executed.
        let (version, artifacts, _leases) = probe_cached_bundle(&path, inputs, deadline)?;
        return Ok(CodexSelection {
            schema_version: 1,
            path,
            source: PathSource::Environment,
            version,
            candidates: vec![],
            artifacts,
            is_npm_bundle: true,
        });
    }
    let is_npm_bundle =
        original_is_npm || is_npm_vendor_codex(&path) || npm_vendor_root(&path).is_some();
    if is_npm_bundle {
        // H1 + NEW-M3: explicit npm pins MUST pass the exact same trust verification as
        // automatic discovery (trusted OS/user npm prefix) BEFORE `probe_version()`.
        let (_, trusted_vendor_root) = super::discovery::trusted_npm_vendor_info(&path)
            .ok_or_else(|| {
                failed(format!(
                    "npm_bundle_outside_trusted_prefix: {}",
                    path.display()
                ))
            })?;
        let (artifacts, _npm_leases) =
            super::artifact::observe_npm_bundle_locked(&path, &trusted_vendor_root, deadline)?;
        let version = probe_version(&path, deadline)?;
        return Ok(CodexSelection {
            schema_version: 1,
            path,
            source: PathSource::Environment,
            version,
            candidates: vec![],
            artifacts,
            is_npm_bundle: true,
        });
    }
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
    let version = probe_version(&path, deadline)?;
    let artifacts = super::artifact::observe(&path, require_host, false, deadline)?;
    Ok(CodexSelection {
        schema_version: 1,
        path,
        source: PathSource::Environment,
        version,
        candidates: vec![],
        artifacts,
        is_npm_bundle: false,
    })
}

fn collect_candidates(
    home: &Path,
    inputs: &PathInputs,
    store_only: bool,
) -> Result<Vec<(PathBuf, PathSource, Option<super::NpmCandidate>)>, RuntimePathError> {
    let mut candidates = Vec::new();
    if !store_only {
        // M2: evaluate ALL npm candidates FIRST (before local_app/sandbox/generic PATH) so
        // hardlinks shared between a generic directory and an npm vendor bundle always preserve
        // npm trust classification and companion verification instead of being shadowed.
        candidates.extend(
            inputs
                .npm_candidates
                .iter()
                .map(|npm| (npm.executable.clone(), PathSource::Path, Some(npm.clone()))),
        );
        candidates.extend(
            inputs
                .path_candidates
                .iter()
                .filter(|p| is_npm_vendor_codex(p) || npm_vendor_root(p).is_some())
                .map(|p| (p.clone(), source(p, PathSource::Path), None)),
        );
    }
    candidates.extend(
        inputs
            .local_app_candidates
            .iter()
            .filter(|p| !store_only || official_store_executable(p))
            .map(|p| (p.clone(), source(p, PathSource::LocalAppBin), None)),
    );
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
                .filter(|p| !(is_npm_vendor_codex(p) || npm_vendor_root(p).is_some()))
                .map(|p| (p.clone(), source(p, PathSource::Path), None)),
        );
    }
    Ok(candidates)
}

struct RankedCandidate {
    parsed: Version,
    path: PathBuf,
    source: PathSource,
    version: String,
    rejection: Option<String>,
    require_host: bool,
    is_npm: bool,
    pre_observed_artifacts: Option<Vec<super::artifact::ArtifactFile>>,
    obs_index: usize,
}

#[allow(
    clippy::too_many_lines,
    reason = "automatic candidate evaluation keeps final-handle trust verification, Store eligibility, locked npm bundle observation, and downgrade holds atomic"
)]
fn automatic(
    home: &Path,
    inputs: &PathInputs,
    deadline: Instant,
    store_only: bool,
) -> Result<CodexSelection, RuntimePathError> {
    let candidates = collect_candidates(home, inputs, store_only)?;
    let mut observations = Vec::new();
    let mut ranked: Vec<RankedCandidate> = Vec::new();
    let mut seen_raw = std::collections::BTreeSet::new();
    let mut seen_resolved = std::collections::BTreeSet::new();
    let mut seen_file_ids = std::collections::BTreeSet::new();
    let mut version_leases = Vec::new();
    let mut alias = false;
    let mut incomplete_npm_unknown_version = false;
    for (path, source, npm_meta) in candidates {
        if !seen_raw.insert(normalize(&path)) {
            continue;
        }
        if windows_alias(&path) {
            alias = true;
            continue;
        }
        let require_host = requires_host(&path) || npm_meta.is_some();
        let original_is_npm =
            npm_meta.is_some() || is_npm_vendor_codex(&path) || npm_vendor_root(&path).is_some();
        let version_lease = match super::artifact::open_locked_file(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // NEW-M2: missing executable inside a discovered npm vendor dir still blocks
                // silent downgrade via locked manifest version or unknown-version hold.
                let declared_version = npm_meta
                    .as_ref()
                    .and_then(|npm| {
                        super::artifact::read_locked_npm_declared_version(&npm.trusted_vendor_root)
                    })
                    .filter(|raw| Version::parse(raw).is_some());
                let rejection = Some("missing_executable".into());
                let obs_index = observations.len();
                observations.push(CandidateObservation {
                    path: path.clone(),
                    source,
                    version: declared_version.clone(),
                    rejection: rejection.clone(),
                });
                if npm_meta.is_some() {
                    if let Some(version) = declared_version
                        && let Some(parsed) = Version::parse(&version)
                    {
                        ranked.push(RankedCandidate {
                            parsed,
                            path,
                            source,
                            version,
                            rejection,
                            require_host: true,
                            is_npm: true,
                            pre_observed_artifacts: None,
                            obs_index,
                        });
                    } else {
                        incomplete_npm_unknown_version = true;
                    }
                }
                continue;
            }
            Err(error) => {
                return Err(failed(format!(
                    "artifact unavailable {}: {error}",
                    path.display()
                )));
            }
        };
        let original_in_cache = super::artifact::is_path_inside_npm_cache(&path, &inputs.root);
        let file_id = cdr_windows_native::file_object_id(&version_lease)
            .map_err(|e| failed(e.to_string()))?;
        let path = cdr_windows_native::resolved_file_path(&version_lease)
            .map_err(|e| failed(e.to_string()))?;
        // M2: deduplicate by Windows kernel file object identity (handles hardlinks) AND
        // final resolved handle path after npm candidates ran first.
        if !seen_file_ids.insert(file_id) || !seen_resolved.insert(normalize(&path)) {
            continue;
        }
        // M5: apply Store eligibility to the FINAL resolved target of every candidate
        // (including .sandbox-bin and junctions) BEFORE probe_version.
        if let Err(err) = check_store_eligibility(&path, inputs) {
            if err.to_string().contains("store_eligibility_unverified:") {
                return Err(err);
            }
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
        let in_cache =
            original_in_cache || super::artifact::is_path_inside_npm_cache(&path, &inputs.root);
        let is_npm =
            original_is_npm || is_npm_vendor_codex(&path) || npm_vendor_root(&path).is_some();
        let require_host = require_host || requires_host(&path);
        version_leases.push(version_lease);
        if in_cache {
            let (version, artifacts, leases) = probe_cached_bundle(&path, inputs, deadline)?;
            version_leases.extend(leases);
            let parsed =
                Version::parse(&version).ok_or_else(|| failed("invalid semantic version"))?;
            let obs_index = observations.len();
            observations.push(CandidateObservation {
                path: path.clone(),
                source,
                version: Some(version.clone()),
                rejection: None,
            });
            ranked.push(RankedCandidate {
                parsed,
                path,
                source,
                version,
                rejection: None,
                require_host: true,
                is_npm: true,
                pre_observed_artifacts: Some(artifacts),
                obs_index,
            });
            continue;
        }
        if is_npm {
            // H1: EVERY npm candidate (including PATH duplicates) MUST have a verified trusted
            // user prefix & vendor root, and ALL artifacts locked & verified BEFORE probe_version.
            let trusted_pair = match &npm_meta {
                Some(npm)
                    if super::discovery::path_within_root(
                        &npm.trusted_prefix,
                        &npm.trusted_vendor_root,
                    ) && super::discovery::path_within_root(&npm.trusted_vendor_root, &path) =>
                {
                    Some((npm.trusted_prefix.clone(), npm.trusted_vendor_root.clone()))
                }
                Some(_) => None,
                None => super::discovery::trusted_npm_vendor_info(&path),
            };
            let Some((_, trusted_vendor_root)) = trusted_pair else {
                observations.push(CandidateObservation {
                    path,
                    source,
                    version: None,
                    rejection: Some("npm_bundle_outside_trusted_prefix".into()),
                });
                if npm_meta.is_some() {
                    incomplete_npm_unknown_version = true;
                }
                continue;
            };
            match super::artifact::observe_npm_bundle_locked(&path, &trusted_vendor_root, deadline)
            {
                Ok((artifacts, npm_leases)) => {
                    version_leases.extend(npm_leases);
                    let version = probe_version(&path, deadline)?;
                    let parsed = Version::parse(&version)
                        .ok_or_else(|| failed("invalid semantic version"))?;
                    let obs_index = observations.len();
                    observations.push(CandidateObservation {
                        path: path.clone(),
                        source,
                        version: Some(version.clone()),
                        rejection: None,
                    });
                    ranked.push(RankedCandidate {
                        parsed,
                        path,
                        source,
                        version,
                        rejection: None,
                        require_host: true,
                        is_npm: true,
                        pre_observed_artifacts: Some(artifacts),
                        obs_index,
                    });
                }
                Err(bundle_error) => {
                    // NEW-M2: do not execute an incomplete npm binary; read version safely from
                    // locked manifest inside trusted_vendor_root, otherwise hold downgrade.
                    let declared_version =
                        super::artifact::read_locked_npm_declared_version(&trusted_vendor_root)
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
                        ranked.push(RankedCandidate {
                            parsed,
                            path,
                            source,
                            version,
                            rejection,
                            require_host: true,
                            is_npm: true,
                            pre_observed_artifacts: None,
                            obs_index,
                        });
                    } else {
                        incomplete_npm_unknown_version = true;
                    }
                }
            }
            continue;
        }
        let version = probe_version(&path, deadline)?;
        let parsed = Version::parse(&version).ok_or_else(|| failed("invalid semantic version"))?;
        let rejection = complete_bundle_at(&path, require_host)
            .err()
            .map(|e| e.to_string());
        let obs_index = observations.len();
        observations.push(CandidateObservation {
            path: path.clone(),
            source,
            version: Some(version.clone()),
            rejection: rejection.clone(),
        });
        ranked.push(RankedCandidate {
            parsed,
            path,
            source,
            version,
            rejection,
            require_host,
            is_npm: false,
            pre_observed_artifacts: None,
            obs_index,
        });
    }
    if incomplete_npm_unknown_version {
        return Err(failed(format!(
            "incomplete npm Codex installation found without verifiable version; automatic downgrade held: {}",
            serde_json::to_string(&observations).unwrap_or_default()
        )));
    }
    ranked.sort_by(|left, right| {
        right
            .parsed
            .cmp(&left.parsed)
            .then(left.path.cmp(&right.path))
    });
    let Some(highest) = ranked.first().map(|v| v.parsed.clone()) else {
        return Err(if alias {
            RuntimePathError::WindowsAppsAliasOnly
        } else {
            RuntimePathError::ExecutableNotFound
        });
    };
    for candidate in ranked {
        if candidate.parsed != highest || candidate.rejection.is_some() {
            continue;
        }
        let observed = match candidate.pre_observed_artifacts {
            Some(artifacts) => Ok(artifacts),
            None => super::artifact::observe(
                &candidate.path,
                candidate.require_host,
                candidate.is_npm,
                deadline,
            ),
        };
        match observed {
            Ok(artifacts) => {
                return Ok(CodexSelection {
                    schema_version: 1,
                    path: candidate.path,
                    source: candidate.source,
                    version: candidate.version,
                    candidates: observations,
                    artifacts,
                    is_npm_bundle: candidate.is_npm,
                });
            }
            Err(error) => {
                observations[candidate.obs_index].rejection = Some(error.to_string());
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
    Ok(())
}

pub(super) fn is_npm_vendor_codex(path: &Path) -> bool {
    let normalized = normalize(path);
    (normalized.contains(
        "/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe",
    ) || normalized.contains(
        "/node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe",
    )) && !normalized.contains("/.cdr-codex-npm-cache/")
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
