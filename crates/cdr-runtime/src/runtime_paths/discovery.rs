use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use super::PathInputs;

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum PathDiscoveryError {
    #[error("could not determine the current user home from USERPROFILE or HOME")]
    UserHomeMissing,
    #[error("conflicting Windows environment values for {0}")]
    ConflictingEnvironmentValues(String),
    #[error("cannot observe Codex installation at {path}: {message}")]
    Observation { path: PathBuf, message: String },
}

pub fn discover_inputs(
    environment: &BTreeMap<String, String>,
    root: PathBuf,
) -> Result<PathInputs, PathDiscoveryError> {
    let user_home = first_path(environment, &["USERPROFILE", "HOME"])?
        .ok_or(PathDiscoveryError::UserHomeMissing)?;
    #[cfg(windows)]
    if super::helpers::env_path(environment, "CODEX_EXE")
        .map(super::helpers::clean_executable)
        .is_some_and(|value| !value.is_empty())
    {
        return Ok(PathInputs::new(root, user_home, vec![], vec![]));
    }
    let mut local_roots = Vec::new();
    if let Some(local) = first_path(environment, &["LOCALAPPDATA"])? {
        local_roots.push(local.join("OpenAI/Codex/bin"));
    }
    local_roots.push(user_home.join("AppData/Local/OpenAI/Codex/bin"));
    local_roots.push(user_home.join("Library/Application Support/OpenAI/Codex/bin"));
    if cfg!(target_os = "macos") {
        for applications in [
            PathBuf::from("/Applications"),
            user_home.join("Applications"),
        ] {
            local_roots.push(applications.join("Codex.app/Contents/Resources/bin"));
            local_roots.push(
                applications
                    .join("ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS"),
            );
        }
    }
    let mut local_app_candidates = Vec::new();
    for root in &local_roots {
        local_app_candidates.extend(executables_below(root)?);
    }
    let path_dirs: Vec<PathBuf> = environment_value(environment, "PATH")?
        .into_iter()
        .flat_map(|raw| env::split_paths(raw))
        .filter(|directory| allowed_path_entry(directory))
        .collect();
    let path_candidates: Vec<PathBuf> = path_dirs
        .iter()
        .map(|directory| directory.join(executable_name()))
        .map(|candidate| observed_file(&candidate).map(|exists| exists.then_some(candidate)))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    #[cfg(windows)]
    let inputs = {
        let mut inputs = PathInputs::new(
            root,
            user_home.clone(),
            local_app_candidates,
            path_candidates,
        );
        inputs.npm_candidates = npm_codex_candidates(environment, &user_home)?;
        inputs
    };
    #[cfg(not(windows))]
    let inputs = PathInputs::new(root, user_home, local_app_candidates, path_candidates);
    Ok(inputs)
}

#[cfg(windows)]
fn executables_below(root: &Path) -> Result<Vec<PathBuf>, PathDiscoveryError> {
    let direct = root.join(executable_name());
    let mut output = observed_file(&direct)?
        .then_some(direct)
        .into_iter()
        .collect::<Vec<_>>();
    let children = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(output),
        Err(error) => {
            return Err(PathDiscoveryError::Observation {
                path: root.to_owned(),
                message: error.to_string(),
            });
        }
    };
    for child in children {
        let child = child.map_err(|error| PathDiscoveryError::Observation {
            path: root.to_owned(),
            message: error.to_string(),
        })?;
        if !child
            .metadata()
            .map_err(|error| PathDiscoveryError::Observation {
                path: child.path(),
                message: error.to_string(),
            })?
            .is_dir()
        {
            continue;
        }
        let candidate = child.path().join(executable_name());
        if observed_file(&candidate)? {
            output.push(candidate);
        }
    }
    Ok(output)
}

#[cfg(windows)]
pub(super) struct NpmVendorManifest {
    pub(super) version: Option<String>,
    pub(super) resources_dir: String,
    pub(super) path_dir: Option<String>,
}

#[cfg(windows)]
pub(super) fn parse_npm_vendor_manifest_bytes(bytes: &[u8]) -> Result<NpmVendorManifest, String> {
    const EXPECTED_TARGET: &str = if cfg!(target_arch = "aarch64") {
        "aarch64-pc-windows-msvc"
    } else {
        "x86_64-pc-windows-msvc"
    };
    if bytes.is_empty() || bytes.len() > 65_536 {
        return Err("npm codex-package.json size out of bounds".into());
    }
    let json: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("invalid npm codex-package.json: {e}"))?;
    if json
        .get("layoutVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
        || json.get("variant").and_then(serde_json::Value::as_str) != Some("codex")
        || json.get("target").and_then(serde_json::Value::as_str) != Some(EXPECTED_TARGET)
        || json.get("entrypoint").and_then(serde_json::Value::as_str) != Some("bin/codex.exe")
    {
        return Err("npm codex-package.json metadata mismatch".into());
    }
    let version = json
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let resources_dir = json
        .get("resourcesDir")
        .and_then(serde_json::Value::as_str)
        .filter(|value| is_single_safe_dir_name(value))
        .ok_or_else(|| "invalid npm resourcesDir in codex-package.json".to_owned())?
        .to_owned();
    // NEW-M3: distinguish absent/null pathDir from malformed pathDir (fail closed).
    let path_dir = match json.get("pathDir") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(raw)) if is_single_safe_dir_name(raw) => Some(raw.clone()),
        Some(_) => {
            return Err("invalid npm pathDir in codex-package.json".into());
        }
    };
    Ok(NpmVendorManifest {
        version,
        resources_dir,
        path_dir,
    })
}

#[cfg(windows)]
fn is_single_safe_dir_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && name.chars().all(|ch| !ch.is_control())
}

#[cfg(windows)]
fn is_local_drive_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    ) && matches!(components.next(), Some(Component::RootDir))
}

#[cfg(windows)]
pub(super) fn is_trusted_user_appdata_root(path: &Path) -> bool {
    if !is_local_drive_path(path) {
        return false;
    }
    let first = path.components().find_map(|component| match component {
        std::path::Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    });
    if matches!(
        first.as_deref(),
        None | Some(
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "system volume information"
                | "$recycle.bin"
        )
    ) {
        return false;
    }
    let in_known_roaming = cdr_windows_native::roaming_appdata_known_folder()
        .ok()
        .and_then(|known| fs::canonicalize(known).ok())
        .is_some_and(|known| path_within_root(&known, path));
    // H1: inside real OS FOLDERID_RoamingAppData allow current user OR BUILTIN\Administrators
    // (for elevated `npm install -g`); for redirected AppData require exact current-user SID.
    cdr_windows_native::is_trusted_user_directory(path, in_known_roaming).unwrap_or(false)
}

#[cfg(windows)]
pub(super) fn trusted_npm_vendor_info(exe_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let bin_dir = exe_path.parent()?;
    if !bin_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let vendor_root = bin_dir.parent()?;
    let canon_vendor = fs::canonicalize(vendor_root).ok()?;
    let normalized = canon_vendor.to_string_lossy().replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let idx = lower.find("/node_modules/@openai/")?;
    let prefix = PathBuf::from(&normalized[..idx]);
    let canon_prefix = fs::canonicalize(&prefix).ok()?;
    if !path_within_root(&canon_prefix, &canon_vendor) {
        return None;
    }
    if !is_trusted_user_appdata_root(&canon_prefix) {
        return None;
    }
    Some((canon_prefix, canon_vendor))
}

#[cfg(windows)]
pub(super) fn path_within_root(root: &Path, candidate: &Path) -> bool {
    let normalize = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        if let Some(unc) = s.strip_prefix("//?/UNC/") {
            return format!("//{}", unc.trim_end_matches('/').to_ascii_lowercase());
        }
        let stripped = s
            .strip_prefix("//?/")
            .or_else(|| s.strip_prefix("//./"))
            .unwrap_or(&s);
        stripped.trim_end_matches('/').to_ascii_lowercase()
    };
    let root_norm = normalize(root);
    let cand_norm = normalize(candidate);
    cand_norm == root_norm
        || (cand_norm.starts_with(&root_norm)
            && cand_norm.as_bytes().get(root_norm.len()) == Some(&b'/'))
}

#[cfg(windows)]
fn npm_codex_candidates(
    environment: &BTreeMap<String, String>,
    user_home: &Path,
) -> Result<Vec<super::NpmCandidate>, PathDiscoveryError> {
    const VENDOR_SUFFIXES: &[&str] = if cfg!(target_arch = "aarch64") {
        &[
            "node_modules/@openai/codex/node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc",
            "node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc",
        ]
    } else {
        &[
            "node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc",
            "node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc",
        ]
    };
    // H1: Only inspect verified local user global npm prefixes (OS Known Folder or user-owned APPDATA).
    let mut trusted_roots = Vec::new();
    if let Some(appdata) = first_path(environment, &["APPDATA"])? {
        trusted_roots.push(appdata);
    }
    if let Ok(known) = cdr_windows_native::roaming_appdata_known_folder() {
        trusted_roots.push(known);
    }
    trusted_roots.push(user_home.join("AppData/Roaming"));

    let mut candidates = Vec::new();
    for appdata_root in trusted_roots {
        let Ok(canon_appdata) = fs::canonicalize(&appdata_root) else {
            continue;
        };
        if !is_trusted_user_appdata_root(&canon_appdata) {
            continue;
        }
        let prefix = canon_appdata.join("npm");
        if !prefix.join("node_modules").is_dir() {
            continue;
        }
        let Ok(canon_prefix) = fs::canonicalize(&prefix) else {
            continue;
        };
        if !is_trusted_user_appdata_root(&canon_prefix)
            || !path_within_root(&canon_appdata, &canon_prefix)
        {
            continue;
        }
        for suffix in VENDOR_SUFFIXES {
            let vendor_root = canon_prefix.join(suffix);
            let Ok(canon_vendor) = fs::canonicalize(&vendor_root) else {
                continue;
            };
            if !path_within_root(&canon_prefix, &canon_vendor) {
                continue;
            }
            if !canon_vendor.join("codex-package.json").is_file()
                && !canon_vendor.join("bin").is_dir()
            {
                continue;
            }
            let exe = canon_vendor.join("bin/codex.exe");
            // NEW-M2: keep incomplete npm installs (even with missing/escaping bin/codex.exe)
            // visible to selection so a broken newer npm install blocks silent downgrade.
            let candidate_exe = match fs::canonicalize(&exe) {
                Ok(canon_exe) if path_within_root(&canon_vendor, &canon_exe) => canon_exe,
                _ => exe,
            };
            if !candidates
                .iter()
                .any(|existing: &super::NpmCandidate| existing.trusted_vendor_root == canon_vendor)
            {
                candidates.push(super::NpmCandidate {
                    executable: candidate_exe,
                    trusted_vendor_root: canon_vendor,
                    trusted_prefix: canon_prefix.clone(),
                });
            }
        }
    }
    Ok(candidates)
}

#[cfg(windows)]
fn allowed_path_entry(dir: &Path) -> bool {
    use std::path::{Component, Prefix};
    if dir.as_os_str().is_empty() {
        return false;
    }
    let mut components = dir.components();
    let prefix_ok = matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                Prefix::Disk(_)
                    | Prefix::VerbatimDisk(_)
                    | Prefix::UNC(_, _)
                    | Prefix::VerbatimUNC(_, _)
            )
    );
    if !prefix_ok || !matches!(components.next(), Some(Component::RootDir)) {
        return false;
    }
    components.all(|component| match component {
        Component::Normal(seg) => seg
            .to_string_lossy()
            .chars()
            .all(|ch| !ch.is_control() && !matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')),
        _ => false,
    })
}

#[cfg(not(windows))]
const fn allowed_path_entry(_dir: &Path) -> bool {
    true
}

#[cfg(windows)]
fn observed_file(path: &Path) -> Result<bool, PathDiscoveryError> {
    const ERROR_CANT_ACCESS_FILE: i32 = 1920;
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error)
            if error.raw_os_error() == Some(ERROR_CANT_ACCESS_FILE)
                && super::helpers::is_windowsapps_execution_alias(path) =>
        {
            Ok(true)
        }
        Err(error) => Err(PathDiscoveryError::Observation {
            path: path.to_owned(),
            message: error.to_string(),
        }),
    }
}

#[cfg(not(windows))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "preserve portable discovery while sharing the Windows interface"
)]
fn observed_file(path: &Path) -> Result<bool, PathDiscoveryError> {
    Ok(path.is_file())
}

#[cfg(not(windows))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "preserve portable discovery while sharing the Windows interface"
)]
fn executables_below(root: &Path) -> Result<Vec<PathBuf>, PathDiscoveryError> {
    let direct = root.join(executable_name());
    let mut output: Vec<_> = direct.is_file().then_some(direct).into_iter().collect();
    for child in fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let candidate = child.path().join(executable_name());
        if candidate.is_file() {
            output.push(candidate);
        }
    }
    Ok(output)
}

fn environment_value<'a>(
    environment: &'a BTreeMap<String, String>,
    name: &str,
) -> Result<Option<&'a str>, PathDiscoveryError> {
    if let Some(value) = environment.get(name) {
        return Ok(Some(value));
    }
    if !cfg!(windows) {
        return Ok(None);
    }
    let mut matches = environment
        .iter()
        .filter_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()));
    let value = matches.next();
    if matches.any(|other| Some(other) != value) {
        return Err(PathDiscoveryError::ConflictingEnvironmentValues(
            name.into(),
        ));
    }
    Ok(value)
}

fn first_path(
    environment: &BTreeMap<String, String>,
    names: &[&str],
) -> Result<Option<PathBuf>, PathDiscoveryError> {
    for name in names {
        if let Some(value) = environment_value(environment, name)?
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(Some(PathBuf::from(value)));
        }
    }
    Ok(None)
}

const fn executable_name() -> &'static str {
    if cfg!(windows) { "codex.exe" } else { "codex" }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_path_filter_skips_empty_relative_device_and_bad_chars() {
        assert!(allowed_path_entry(Path::new(r"C:\bin")));
        assert!(allowed_path_entry(Path::new(r"\\server\share\bin")));
        for bad in [
            "",
            ".",
            "rel\\bin",
            r"\root-rel",
            r"C:drive-rel",
            r"C:\bin\..\other",
            r"C:\Windows\bad|name",
            r"\\.\pipe\codex",
            r"\\?\GlobalRoot\Device\HarddiskVolume1\bin",
        ] {
            assert!(!allowed_path_entry(Path::new(bad)), "should reject {bad}");
        }
    }

    #[test]
    fn windows_discovery_finds_only_verified_global_npm_codex_when_codex_exe_is_blank() {
        let dir = tempfile::tempdir().unwrap();
        let appdata = dir.path().join("AppData/Roaming");
        let vendor = appdata.join(
            "npm/node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc",
        );
        let nested = vendor.join("bin/codex.exe");
        fs::create_dir_all(vendor.join("bin")).unwrap();
        fs::create_dir_all(vendor.join("codex-resources")).unwrap();
        fs::write(
            vendor.join("codex-package.json"),
            r#"{"layoutVersion":1,"version":"0.177.3","target":"x86_64-pc-windows-msvc","variant":"codex","entrypoint":"bin/codex.exe","resourcesDir":"codex-resources","pathDir":"codex-path"}"#,
        )
        .unwrap();
        fs::write(&nested, b"stub").unwrap();
        fs::write(vendor.join("bin/codex-code-mode-host.exe"), b"host").unwrap();
        fs::write(
            vendor.join("codex-resources/codex-command-runner.exe"),
            b"runner",
        )
        .unwrap();
        fs::write(
            vendor.join("codex-resources/codex-windows-sandbox-setup.exe"),
            b"sandbox",
        )
        .unwrap();

        // Arbitrary PATH entries must NEVER be treated as npm prefixes (H1).
        let untrusted_path_prefix = dir.path().join("untrusted-path-npm");
        let untrusted_vendor = untrusted_path_prefix
            .join("node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc");
        fs::create_dir_all(untrusted_vendor.join("bin")).unwrap();
        fs::create_dir_all(untrusted_vendor.join("codex-resources")).unwrap();
        fs::write(
            untrusted_vendor.join("codex-package.json"),
            r#"{"layoutVersion":1,"version":"0.999.0","target":"x86_64-pc-windows-msvc","variant":"codex","entrypoint":"bin/codex.exe","resourcesDir":"codex-resources"}"#,
        )
        .unwrap();
        let untrusted_exe = untrusted_vendor.join("bin/codex.exe");
        fs::write(&untrusted_exe, b"evil").unwrap();
        fs::write(
            untrusted_vendor.join("bin/codex-code-mode-host.exe"),
            b"host",
        )
        .unwrap();
        fs::write(
            untrusted_vendor.join("codex-resources/codex-command-runner.exe"),
            b"runner",
        )
        .unwrap();
        fs::write(
            untrusted_vendor.join("codex-resources/codex-windows-sandbox-setup.exe"),
            b"sandbox",
        )
        .unwrap();

        let env = BTreeMap::from([
            ("USERPROFILE".into(), dir.path().display().to_string()),
            ("APPDATA".into(), appdata.display().to_string()),
            ("PATH".into(), untrusted_path_prefix.display().to_string()),
            ("CODEX_EXE".into(), String::new()),
        ]);
        let inputs = discover_inputs(&env, dir.path().to_owned()).unwrap();
        let canon_nested = fs::canonicalize(&nested).unwrap();
        assert!(
            inputs
                .npm_candidates
                .iter()
                .any(|c| c.executable == canon_nested),
            "trusted global npm install must be recorded in npm_candidates"
        );
        assert!(
            !inputs.npm_candidates.iter().any(|c| c
                .executable
                .to_string_lossy()
                .contains("untrusted-path-npm"))
                && !inputs
                    .path_candidates
                    .iter()
                    .any(|p| p.to_string_lossy().contains("untrusted-path-npm")),
            "arbitrary PATH entry must not be scanned as npm prefix"
        );

        // Incomplete npm install stays visible in npm_candidates so selection can
        // observe it and block silent downgrade instead of ignoring it (NEW-M2).
        fs::remove_file(vendor.join("codex-resources/codex-windows-sandbox-setup.exe")).unwrap();
        let incomplete = discover_inputs(&env, dir.path().to_owned()).unwrap();
        assert!(
            incomplete
                .npm_candidates
                .iter()
                .any(|c| c.executable == canon_nested)
        );

        let auto_env = BTreeMap::from([
            ("USERPROFILE".into(), dir.path().display().to_string()),
            ("APPDATA".into(), appdata.display().to_string()),
            ("PATH".into(), untrusted_path_prefix.display().to_string()),
            ("CODEX_EXE".into(), "auto".into()),
        ]);
        let auto_inputs = discover_inputs(&auto_env, dir.path().to_owned()).unwrap();
        assert!(auto_inputs.path_candidates.is_empty());
        assert!(auto_inputs.npm_candidates.is_empty());
    }
}
