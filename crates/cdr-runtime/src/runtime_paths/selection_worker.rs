//! The supported runtime entry points contain discovery and filesystem probes in a Job.
use super::{RuntimePathError, RuntimePaths, discovery, selection::failed};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize)]
struct Request {
    root: PathBuf,
    environment: BTreeMap<String, String>,
    remaining_ms: u64,
    #[serde(default)]
    lease: Option<LeaseRequest>,
    #[serde(default)]
    settings_home: Option<PathBuf>,
    #[serde(default)]
    command: Option<SelectedCommand>,
}

#[derive(Serialize, Deserialize)]
struct SelectedCommand {
    selection: super::selection::CodexSelection,
    arguments: Vec<String>,
    home: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn execute_selected_using(
    runtime: &Path,
    selection: super::selection::CodexSelection,
    arguments: Vec<String>,
    home: PathBuf,
    root: &Path,
    deadline: Instant,
) -> Result<CommandOutput, RuntimePathError> {
    if selection.schema_version != 1
        || !selection.path.is_absolute()
        || selection
            .artifacts
            .first()
            .is_none_or(|file| file.path != selection.path)
        || arguments.first().is_none_or(|arg| arg != "plugin")
    {
        return Err(failed("invalid selected plugin command"));
    }
    let request = Request {
        root: root.to_owned(),
        environment: BTreeMap::new(),
        remaining_ms: u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(u64::MAX),
        lease: None,
        settings_home: None,
        command: Some(SelectedCommand {
            selection,
            arguments,
            home,
        }),
    };
    let output = invoke(runtime, &request, deadline, Duration::from_secs(1))?;
    serde_json::from_str(&output).map_err(|e| failed(format!("invalid command response: {e}")))
}

#[derive(Serialize, Deserialize)]
struct LeaseRequest {
    selection: super::selection::CodexSelection,
    mapping: String,
    parent_pid: u32,
    parent_identity: String,
}

pub fn lease_using(
    runtime: &Path,
    selection: &super::selection::CodexSelection,
    root: &Path,
    deadline: Instant,
) -> Result<Vec<std::sync::Arc<std::fs::File>>, RuntimePathError> {
    let mapping = format!(
        "Local\\cdr-codex-lease-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let mut transfer =
        cdr_windows_native::FileLeaseTransfer::new(&mapping).map_err(|e| failed(e.to_string()))?;
    let remaining_ms = u64::try_from(
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    let request = Request {
        root: root.to_owned(),
        environment: BTreeMap::new(),
        remaining_ms,
        lease: Some(LeaseRequest {
            selection: selection.clone(),
            mapping,
            parent_pid: std::process::id(),
            parent_identity: cdr_windows_native::current_process_identity()
                .map_err(|e| failed(e.to_string()))?,
        }),
        settings_home: None,
        command: None,
    };
    let output = match invoke(runtime, &request, deadline, Duration::from_secs(1)) {
        Ok(output) => output,
        Err(error) => {
            if error.to_string().contains("cleanup_unconfirmed") {
                transfer.quarantine_until_process_exit();
                return Err(failed(format!(
                    "{error}; file leases held until process exit"
                )));
            }
            return Err(error);
        }
    };
    if output.trim() != "leases_verified" {
        return Err(failed("invalid file lease response"));
    }
    let files = transfer.take_files();
    if files.len() != selection.artifacts.len() {
        return Err(failed("file lease transfer incomplete"));
    }
    Ok(files.into_iter().map(std::sync::Arc::new).collect())
}

pub fn discover(
    environment: &BTreeMap<String, String>,
    root: &Path,
    deadline: Instant,
    cleanup: Duration,
) -> Result<RuntimePaths, RuntimePathError> {
    discover_using(
        &std::env::current_exe().map_err(|e| failed(e.to_string()))?,
        environment,
        root,
        deadline,
        cleanup,
    )
}

pub fn discover_using(
    runtime: &Path,
    environment: &BTreeMap<String, String>,
    root: &Path,
    deadline: Instant,
    cleanup: Duration,
) -> Result<RuntimePaths, RuntimePathError> {
    let work_end = deadline
        .checked_sub(cleanup)
        .ok_or_else(|| failed("selection_timeout_before_spawn"))?;
    let remaining_ms = u64::try_from(
        work_end
            .saturating_duration_since(Instant::now())
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    if remaining_ms == 0 {
        return Err(failed("selection_timeout_before_spawn"));
    }
    let keys = [
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "PATH",
        "CODEX_EXE",
        "CODEX_HOME",
        "CODEX_STATE_DB",
        "CODEX_DISCORD_ROOT",
        "CODEX_DISCORD_MIRROR_DB",
        "CODEX_BRIDGE_STATE",
        "CODEX_LOG_DB",
        "CODEX_GLOBAL_STATE",
        "CODEX_SESSION_INDEX",
        "CODEX_ARCHIVED_SESSIONS_DIR",
        "CODEX_MAINTENANCE_BACKUP_ROOT",
        "DISCORD_ATTACHMENT_DOWNLOAD_DIR",
    ];
    let environment = environment
        .iter()
        .filter(|(key, _)| keys.iter().any(|name| key.eq_ignore_ascii_case(name)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let request = Request {
        root: root.to_owned(),
        environment,
        remaining_ms,
        lease: None,
        settings_home: None,
        command: None,
    };
    let output = invoke(runtime, &request, deadline, cleanup)?;
    serde_json::from_str(&output).map_err(|e| failed(format!("invalid selection response: {e}")))
}

fn invoke(
    runtime: &Path,
    request: &Request,
    deadline: Instant,
    cleanup: Duration,
) -> Result<String, RuntimePathError> {
    let mut file = tempfile::NamedTempFile::new().map_err(|e| failed(e.to_string()))?;
    serde_json::to_writer(&mut file, &request).map_err(|e| failed(e.to_string()))?;
    file.flush().map_err(|e| failed(e.to_string()))?;
    let arguments = vec![
        "--admin".into(),
        "codex-selection-worker".into(),
        "--request-file".into(),
        file.path().display().to_string(),
        "--repo-root".into(),
        request.root.display().to_string(),
    ];
    let inherited: HashMap<_, _> = std::env::vars().collect();
    let output = cdr_windows_native::capture_bounded(
        runtime,
        &arguments,
        &request.root,
        &inherited,
        deadline,
        cleanup,
        if request.command.is_some() {
            16_777_216
        } else {
            65_536
        },
    )
    .map_err(|e| failed(e.to_string()))?;
    if output.code != 0 {
        return Err(failed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| failed(format!("invalid worker output: {e}")))
}

fn pin_resolves_to_store(configured: &str, inputs: &super::PathInputs) -> bool {
    if configured.is_empty() || configured.eq_ignore_ascii_case("auto") {
        return false;
    }
    let expanded = super::helpers::expand_home(configured, &inputs.user_home);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        inputs.root.join(expanded)
    };
    super::selection::official_store_executable(&candidate)
        || std::fs::canonicalize(&candidate).is_ok_and(|resolved| {
            !super::helpers::is_windowsapps_execution_alias(&resolved)
                && super::helpers::normalized_slash_lower(&resolved)
                    .contains("/windowsapps/openai.codex_")
        })
}

#[allow(
    clippy::too_many_lines,
    reason = "selection worker coordinates command, lease, Store eligibility retry, and npm staging dispatch"
)]
pub fn run(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > 65_536 {
        return Err("selection request too large".into());
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let maximum = if request.command.is_some() {
        115_000
    } else {
        45_000
    };
    let deadline = Instant::now() + Duration::from_millis(request.remaining_ms.min(maximum));
    if let Some(command) = request.command {
        let _files = command
            .selection
            .lease(deadline)
            .map_err(|e| e.to_string())?;
        let mut environment: HashMap<_, _> = std::env::vars().collect();
        environment.insert("CODEX_HOME".into(), command.home.display().to_string());
        let output = cdr_windows_native::capture_bounded(
            &command.selection.path,
            &command.arguments,
            &request.root,
            &environment,
            deadline,
            Duration::from_secs(1),
            2_097_152,
        )
        .map_err(|e| e.to_string())?;
        return serde_json::to_string(&CommandOutput {
            code: output.code,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
        .map_err(|e| e.to_string());
    }
    if let Some(lease) = request.lease {
        let files = lease.selection.lease(deadline).map_err(|e| e.to_string())?;
        for (index, file) in files.iter().enumerate() {
            cdr_windows_native::transfer_file_lease(
                &lease.mapping,
                lease.parent_pid,
                &lease.parent_identity,
                index,
                file,
            )
            .map_err(|e| e.to_string())?;
        }
        return Ok("leases_verified".into());
    }
    if let Some(home) = request.settings_home {
        return super::super::admin::codex_tools::settings_digest(&home);
    }
    let mut inputs = discovery::discover_inputs(&request.environment, request.root)
        .map_err(|e| e.to_string())?;
    inputs.require_store_eligibility = true;
    let configured = super::helpers::env_path(&request.environment, "CODEX_EXE")
        .map(super::helpers::clean_executable)
        .unwrap_or_default();
    let mut store_queried = false;
    if configured.is_empty()
        || configured.eq_ignore_ascii_case("auto")
        || super::selection::expired_official_store_pin(configured, &inputs)
        || pin_resolves_to_store(configured, &inputs)
    {
        let eligible_store = store_packages(deadline)?;
        filter_ineligible_store_candidates(&mut inputs, &eligible_store);
        inputs.local_app_candidates.extend(eligible_store);
        store_queried = true;
    }
    let mut paths = match RuntimePaths::resolve_before(&request.environment, &inputs, deadline) {
        Ok(paths) => paths,
        Err(super::RuntimePathError::SelectionFailed(message))
            if !store_queried && message.contains("store_eligibility_unverified:") =>
        {
            let eligible_store = store_packages(deadline)?;
            filter_ineligible_store_candidates(&mut inputs, &eligible_store);
            inputs.local_app_candidates.extend(eligible_store);
            RuntimePaths::resolve_before(&request.environment, &inputs, deadline)
                .map_err(|e| e.to_string())?
        }
        Err(
            super::RuntimePathError::ExecutableNotFound
            | super::RuntimePathError::ConfiguredExecutableMissing(_),
        ) if !store_queried
            && super::selection::is_configured_official_store_pin(configured, &inputs) =>
        {
            let eligible_store = store_packages(deadline)?;
            filter_ineligible_store_candidates(&mut inputs, &eligible_store);
            inputs.local_app_candidates.extend(eligible_store);
            RuntimePaths::resolve_before(&request.environment, &inputs, deadline)
                .map_err(|e| e.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };
    if let Some(selection) = paths.codex_selection.as_ref()
        && (selection.is_npm_bundle || super::selection::is_npm_vendor_codex(&selection.path))
    {
        let staged = super::artifact::stage_npm_vendor_bundle(selection, &paths.root, deadline)
            .map_err(|e| e.to_string())?;
        paths.codex_exe.clone_from(&staged.path);
        paths.codex_selection = Some(staged);
    }
    serde_json::to_string(&paths).map_err(|e| e.to_string())
}

pub fn settings_identity(home: &Path, root: &Path, deadline: Instant) -> Result<String, String> {
    let request = Request {
        root: root.to_owned(),
        environment: BTreeMap::new(),
        remaining_ms: 0,
        lease: None,
        settings_home: Some(home.to_owned()),
        command: None,
    };
    invoke(
        &std::env::current_exe().map_err(|e| e.to_string())?,
        &request,
        deadline,
        Duration::from_secs(1),
    )
    .map(|value| value.trim().to_owned())
    .map_err(|e| e.to_string())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AppxStatus {
    Bits(u32),
    Text(String),
}

// Microsoft.Windows.Appx.PackageManager.Commands.AppxStatus [Flags] Int32 values.
const APPX_LICENSE_ISSUE: u32 = 1;
const APPX_MODIFIED: u32 = 2;
const APPX_TAMPERED: u32 = 4;
const APPX_DISABLED: u32 = 8;
const APPX_PACKAGE_OFFLINE: u32 = 16;
const APPX_DEPLOYMENT_IN_PROGRESS: u32 = 32;
const APPX_DEPENDENCY_ISSUE: u32 = 64;
const APPX_DATA_OFFLINE: u32 = 128;
const APPX_IS_PARTIALLY_STAGED: u32 = 256;
const APPX_NOT_AVAILABLE: u32 = 512;
const APPX_SERVICING: u32 = 1024;
const APPX_NEEDS_REMEDIATION: u32 = 2048;

#[derive(Deserialize)]
struct StorePackageRecord {
    #[serde(alias = "PackageFullName")]
    package_full_name: String,
    #[serde(default, alias = "InstallLocation")]
    install_location: Option<String>,
    #[serde(default, alias = "Status")]
    status: Option<AppxStatus>,
    #[serde(default, alias = "IsPartiallyStaged")]
    is_partially_staged: Option<bool>,
}

fn appx_status_bits(status: &AppxStatus) -> Option<u32> {
    match status {
        AppxStatus::Bits(bits) => Some(*bits),
        AppxStatus::Text(text) => {
            let mut bits = 0_u32;
            let mut saw_any = false;
            for part in text.split(',') {
                let token = part.trim();
                if token.is_empty() {
                    return None;
                }
                saw_any = true;
                bits |= match token.to_ascii_lowercase().as_str() {
                    "ok" => 0,
                    "licenseissue" => APPX_LICENSE_ISSUE,
                    "modified" => APPX_MODIFIED,
                    "tampered" => APPX_TAMPERED,
                    "disabled" => APPX_DISABLED,
                    "packageoffline" => APPX_PACKAGE_OFFLINE,
                    "deploymentinprogress" => APPX_DEPLOYMENT_IN_PROGRESS,
                    "dependencyissue" => APPX_DEPENDENCY_ISSUE,
                    "dataoffline" => APPX_DATA_OFFLINE,
                    "ispartiallystaged" => APPX_IS_PARTIALLY_STAGED,
                    "notavailable" => APPX_NOT_AVAILABLE,
                    "servicing" => APPX_SERVICING,
                    "needsremediation" => APPX_NEEDS_REMEDIATION,
                    _ => return None,
                };
            }
            saw_any.then_some(bits)
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "Store Appx package parsing validates package identity, signature mode, and canonical root containment in one pass"
)]
fn parse_store_packages(stdout: &[u8]) -> Result<Vec<PathBuf>, String> {
    const HOLD_BITS: u32 = APPX_LICENSE_ISSUE | APPX_MODIFIED | APPX_TAMPERED;
    const INELIGIBLE_BITS: u32 = APPX_DISABLED
        | APPX_PACKAGE_OFFLINE
        | APPX_DEPLOYMENT_IN_PROGRESS
        | APPX_DEPENDENCY_ISSUE
        | APPX_DATA_OFFLINE
        | APPX_IS_PARTIALLY_STAGED
        | APPX_NOT_AVAILABLE
        | APPX_NEEDS_REMEDIATION;
    const KNOWN_BITS: u32 = HOLD_BITS | INELIGIBLE_BITS | APPX_SERVICING;
    let body = stdout.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(stdout);
    let rows: Vec<StorePackageRecord> = serde_json::from_slice(body)
        .map_err(|e| format!("invalid Store package observation: {e}"))?;
    let mut paths = Vec::new();
    for StorePackageRecord {
        package_full_name,
        install_location,
        status,
        is_partially_staged,
    } in rows
    {
        if let Some(status) = status.as_ref() {
            let Some(bits) = appx_status_bits(status) else {
                return Err(format!(
                    "Store package has unrecognised status ({package_full_name}); selection held"
                ));
            };
            if (bits & HOLD_BITS) != 0 || (bits & !KNOWN_BITS) != 0 {
                return Err(format!(
                    "Store package integrity/status requires attention ({package_full_name}); selection held"
                ));
            }
            if (bits & INELIGIBLE_BITS) != 0 {
                continue;
            }
        } else if is_partially_staged != Some(true) {
            return Err(format!(
                "Store package status missing ({package_full_name}); selection held"
            ));
        }
        if is_partially_staged == Some(true)
            || !super::helpers::is_official_store_package_dir_name(&package_full_name)
        {
            continue;
        }
        let Some(loc_text) = install_location
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let root = PathBuf::from(loc_text);
        if root
            .file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| !n.eq_ignore_ascii_case(&package_full_name))
        {
            continue;
        }
        let exe = root.join(r"app\resources\codex.exe");
        match std::fs::metadata(&exe) {
            Ok(meta) if meta.is_file() => {
                let canon_root = match std::fs::canonicalize(&root) {
                    Ok(path) => path,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(format!(
                            "cannot canonicalize Store package root {}: {err}",
                            root.display()
                        ));
                    }
                };
                let canon_exe = match std::fs::canonicalize(&exe) {
                    Ok(path) => path,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(format!(
                            "cannot canonicalize Store executable {}: {err}",
                            exe.display()
                        ));
                    }
                };
                if !canon_exe.starts_with(&canon_root) {
                    return Err(format!(
                        "Store executable escaped package root ({package_full_name}); selection held"
                    ));
                }
                paths.push(exe);
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "cannot observe Store executable {}: {err}",
                    exe.display()
                ));
            }
        }
    }
    Ok(paths)
}

fn normalized_store_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let norm = super::helpers::normalized_slash_lower(&resolved);
    norm.strip_prefix("//?/")
        .or_else(|| norm.strip_prefix("//./"))
        .unwrap_or(&norm)
        .to_owned()
}

fn filter_ineligible_store_candidates(inputs: &mut super::PathInputs, eligible_store: &[PathBuf]) {
    let eligible: std::collections::BTreeSet<String> = eligible_store
        .iter()
        .map(|path| normalized_store_key(path))
        .collect();
    let keep = |candidate: &PathBuf| {
        let norm = normalized_store_key(candidate);
        if !super::helpers::is_windowsapps_execution_alias(candidate)
            && norm.contains("/windowsapps/openai.codex_")
        {
            eligible.contains(&norm)
        } else {
            true
        }
    };
    inputs.path_candidates.retain(keep);
    inputs.local_app_candidates.retain(keep);
    inputs.eligible_store_executables = Some(eligible);
}

fn store_packages(deadline: Instant) -> Result<Vec<PathBuf>, String> {
    let windows =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("C:/Windows"), PathBuf::from);
    let shell = windows.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let script = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $p=@(Get-AppxPackage -Name OpenAI.Codex -ErrorAction Stop | Where-Object { $_.PackageFamilyName -eq 'OpenAI.Codex_2p2nqsd0c76g0' } | Select-Object PackageFullName,InstallLocation,Status,IsPartiallyStaged); ConvertTo-Json -InputObject $p -Compress";
    let output = cdr_windows_native::capture_bounded(
        &shell,
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ],
        &windows,
        &std::env::vars().collect(),
        deadline,
        Duration::from_millis(500),
        65_536,
    )
    .map_err(|e| e.to_string())?;
    if output.code != 0 {
        return Err("Store package registration not observable; automatic selection held".into());
    }
    parse_store_packages(&output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_store_packages_skips_empty_not_available_and_partial_and_holds_tampered() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_empty = "OpenAI.Codex_26.1100.0.0_x64__2p2nqsd0c76g0";
        let empty_root = dir.path().join(pkg_empty);
        std::fs::create_dir_all(&empty_root).unwrap();

        let pkg_ok = "OpenAI.Codex_26.1201.5006.0_x64__2p2nqsd0c76g0";
        let ok_root = dir.path().join(pkg_ok);
        let ok_exe = ok_root.join(r"app\resources\codex.exe");
        std::fs::create_dir_all(ok_exe.parent().unwrap()).unwrap();
        std::fs::write(&ok_exe, b"MZ").unwrap();

        let payload = serde_json::json!([
            {
                "PackageFullName": pkg_empty,
                "InstallLocation": empty_root,
                "Status": 0,
                "IsPartiallyStaged": false
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": "",
                "Status": 0,
                "IsPartiallyStaged": false
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": 512,
                "IsPartiallyStaged": false
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": 2048,
                "IsPartiallyStaged": false
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": "IsPartiallyStaged",
                "IsPartiallyStaged": false
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": 0,
                "IsPartiallyStaged": true
            },
            {
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": 1024,
                "IsPartiallyStaged": false
            }
        ]);
        let parsed = parse_store_packages(payload.to_string().as_bytes()).unwrap();
        assert_eq!(parsed, vec![ok_exe]);

        for held_status in [
            serde_json::json!(4),
            serde_json::json!("Modified"),
            serde_json::json!("Tampered"),
            serde_json::json!(4096),
        ] {
            let held = serde_json::json!([{
                "PackageFullName": pkg_ok,
                "InstallLocation": ok_root,
                "Status": held_status,
                "IsPartiallyStaged": false
            }]);
            assert!(parse_store_packages(held.to_string().as_bytes()).is_err());
        }
        assert!(parse_store_packages(br#"["C:\\fake\\codex.exe"]"#).is_err());
    }
}
