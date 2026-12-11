use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::PathInputs;
#[cfg(not(windows))]
use super::{PathSource, RuntimePathError};

pub(super) fn resolved_codex_path(
    env: &BTreeMap<String, String>,
    name: &str,
    codex_home: &Path,
    default_name: &str,
    inputs: &PathInputs,
) -> PathBuf {
    env_path(env, name).map_or_else(
        || codex_home.join(default_name),
        |path| expand_home(path, &inputs.user_home),
    )
}

#[cfg(not(windows))]
pub(super) fn resolve_executable(
    env: &BTreeMap<String, String>,
    codex_home: &Path,
    inputs: &PathInputs,
) -> Result<(PathBuf, PathSource), RuntimePathError> {
    resolve_portable_executable(env, codex_home, inputs)
}

#[cfg(not(windows))]
fn resolve_portable_executable(
    env: &BTreeMap<String, String>,
    codex_home: &Path,
    inputs: &PathInputs,
) -> Result<(PathBuf, PathSource), RuntimePathError> {
    let mut missing_host = None;
    let mut usable = |candidate, source| match validate_executable(candidate, source) {
        Ok(resolved) => Some(resolved),
        Err(error) => {
            missing_host.get_or_insert(error);
            None
        }
    };
    if let Some(raw) = env_path(env, "CODEX_EXE") {
        let configured = clean_executable(raw);
        if !configured.is_empty() {
            let candidate = expand_home(configured, &inputs.user_home);
            if !is_file(&candidate) {
                return Err(RuntimePathError::ConfiguredExecutableMissing(candidate));
            }
            if let Some(resolved) = usable(candidate, PathSource::Environment) {
                return Ok(resolved);
            }
        }
    }
    for candidate in newest_existing(&inputs.local_app_candidates) {
        if let Some(resolved) = usable(candidate, PathSource::LocalAppBin) {
            return Ok(resolved);
        }
    }
    let sandbox = codex_home.join(".sandbox-bin").join(executable_name());
    if is_file(&sandbox)
        && let Some(resolved) = usable(sandbox, PathSource::SandboxBin)
    {
        return Ok(resolved);
    }
    let mut saw_windowsapps = false;
    for candidate in &inputs.path_candidates {
        if !is_file(candidate) {
            continue;
        }
        if is_windowsapps(candidate) {
            saw_windowsapps = true;
        } else if let Some(resolved) = usable(candidate.clone(), PathSource::Path) {
            return Ok(resolved);
        }
    }
    if let Some(error) = missing_host {
        Err(error)
    } else if saw_windowsapps {
        Err(RuntimePathError::WindowsAppsAliasOnly)
    } else {
        Err(RuntimePathError::ExecutableNotFound)
    }
}

#[cfg(not(windows))]
fn validate_executable(
    candidate: PathBuf,
    source: PathSource,
) -> Result<(PathBuf, PathSource), RuntimePathError> {
    let normalized = candidate
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase();
    if cfg!(windows)
        && (normalized.contains("/openai/codex/bin/") || normalized.contains("/.sandbox-bin/"))
    {
        let host = candidate.with_file_name("codex-code-mode-host.exe");
        if !is_file(&host) {
            return Err(RuntimePathError::CodeModeHostMissing(host));
        }
    }
    Ok((candidate, source))
}

pub(super) fn latest_state_db(codex_home: &Path) -> PathBuf {
    let mut candidates = fs::read_dir(codex_home)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            path.is_file()
                && name.starts_with("state_")
                && name.ends_with(".sqlite")
                && !name.ends_with(".sqlite-shm")
                && !name.ends_with(".sqlite-wal")
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|path| (modified(path), path.file_name().map(ToOwned::to_owned)));
    candidates
        .pop()
        .unwrap_or_else(|| codex_home.join("state_5.sqlite"))
}

#[cfg(not(windows))]
fn newest_existing(candidates: &[PathBuf]) -> impl Iterator<Item = PathBuf> {
    let mut candidates = candidates
        .iter()
        .filter(|path| is_file(path))
        .cloned()
        .collect::<Vec<_>>();
    candidates.sort_by_key(|path| (modified(path), path.clone()));
    candidates.into_iter().rev()
}

fn modified(path: &Path) -> SystemTime {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH)
}

pub(super) fn env_path<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name)
        .or_else(|| {
            if cfg!(windows) {
                env.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            } else {
                None
            }
        })
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn clean_executable(raw: &str) -> &str {
    raw.trim()
        .trim_matches(['"', '\''])
        .strip_suffix(",0")
        .unwrap_or(raw.trim().trim_matches(['"', '\'']))
}

pub(super) fn expand_home(path: &str, user_home: &Path) -> PathBuf {
    if path == "~" {
        user_home.to_owned()
    } else if let Some(tail) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        user_home.join(tail)
    } else {
        PathBuf::from(path)
    }
}

#[cfg(windows)]
pub(super) fn normalized_slash_lower(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

#[cfg(windows)]
pub(super) fn is_windowsapps_execution_alias(path: &Path) -> bool {
    let normalized = normalized_slash_lower(path);
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    let n = parts.len();
    (n >= 2 && parts[n - 2] == "windowsapps") || (n >= 3 && parts[n - 3] == "windowsapps")
}

#[cfg(windows)]
pub(super) fn is_official_store_package_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('_').collect();
    parts.len() == 5
        && parts[0] == "openai.codex"
        && parts[1].split('.').count() == 4
        && parts[1]
            .split('.')
            .all(|piece| !piece.is_empty() && piece.bytes().all(|byte| byte.is_ascii_digit()))
        && matches!(parts[2], "x64" | "arm64" | "x86")
        && parts[3].is_empty()
        && parts[4] == "2p2nqsd0c76g0"
}

#[cfg(not(windows))]
fn is_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|metadata| metadata.is_file())
}

#[cfg(not(windows))]
fn is_windowsapps(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/").to_lowercase();
    normalized.contains("/windowsapps/")
}

#[cfg(not(windows))]
const fn executable_name() -> &'static str {
    if cfg!(windows) { "codex.exe" } else { "codex" }
}
