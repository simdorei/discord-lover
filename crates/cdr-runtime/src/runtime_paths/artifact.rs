use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::{RuntimePathError, selection::failed};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

pub(super) fn open_locked_file(path: &Path) -> std::io::Result<File> {
    // FILE_SHARE_READ only: no writer or rename/delete can race the retained lease.
    OpenOptions::new().read(true).share_mode(1).open(path)
}

pub(super) fn locked_file(path: &Path) -> Result<File, RuntimePathError> {
    open_locked_file(path)
        .map_err(|error| failed(format!("artifact unavailable {}: {error}", path.display())))
}

fn fingerprint(
    path: &Path,
    file: &mut File,
    deadline: Instant,
) -> Result<ArtifactFile, RuntimePathError> {
    let resolved =
        cdr_windows_native::resolved_file_path(file).map_err(|e| failed(e.to_string()))?;
    if !cdr_windows_native::same_resolved_path(path, &resolved) {
        return Err(failed(format!(
            "artifact path indirection is not stable: {}",
            path.display()
        )));
    }
    let mut hash = Sha256::new();
    let mut block = vec![0_u8; 65_536];
    let mut bytes = 0_u64;
    loop {
        if Instant::now() >= deadline {
            return Err(failed("artifact_probe_timeout"));
        }
        let count = file
            .read(&mut block)
            .map_err(|error| failed(format!("artifact read: {error}")))?;
        if count == 0 {
            break;
        }
        hash.update(&block[..count]);
        bytes += count as u64;
    }
    if bytes == 0 {
        return Err(failed(format!("empty_artifact: {}", path.display())));
    }
    Ok(ArtifactFile {
        path: path.to_owned(),
        bytes,
        sha256: hex::encode(hash.finalize()),
    })
}

const NPM_CACHE_MARKER: &str = ".cdr-npm-cache-owner.json";
const NPM_CACHE_PROTOCOL: &str = "cdr-npm-cache-v1";
const NPM_CACHE_LOCK: &str = ".cdr-npm-cache.lock";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const STALE_STAGING_AGE: std::time::Duration = std::time::Duration::from_mins(5);
const MAX_CORRUPT_FALLBACK_SLOTS: usize = 8;

fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
}

fn dir_entry_name(dir: &Path) -> Option<String> {
    dir.file_name().map(|n| n.to_string_lossy().into_owned())
}

fn is_valid_uuid_prefixed_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| uuid::Uuid::parse_str(rest).is_ok())
}

fn is_valid_safe_version(version: &str) -> bool {
    if super::version::Version::parse(version).is_some() {
        return true;
    }
    // `bundle_cache_key` maps SemVer `+build` metadata to `_build`.
    if let Some((base, build)) = version.split_once('_')
        && !base.contains('_')
        && !build.contains('_')
        && super::version::Version::parse(&format!("{base}+{build}")).is_some()
    {
        return true;
    }
    false
}

fn is_valid_cache_key_format(cache_key: &str) -> bool {
    let Some((version, hex16)) = cache_key.rsplit_once('-') else {
        return false;
    };
    is_valid_safe_version(version)
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && hex16.len() == 16
        && hex16
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_bundle_dir_name_for_key(dir_name: &str, cache_key: &str) -> bool {
    if !is_valid_cache_key_format(cache_key) {
        return false;
    }
    if dir_name == cache_key {
        return true;
    }
    dir_name
        .strip_prefix(cache_key)
        .and_then(|rest| rest.strip_prefix('~'))
        .is_some_and(|raw_slot| {
            raw_slot.len() == 1
                && raw_slot
                    .parse::<usize>()
                    .is_ok_and(|slot| (1..=MAX_CORRUPT_FALLBACK_SLOTS).contains(&slot))
        })
}

fn write_cache_owner_marker(
    dir: &Path,
    dir_name: &str,
    cache_key: &str,
    kind: &str,
) -> Result<(), RuntimePathError> {
    let payload = serde_json::json!({
        "protocol": NPM_CACHE_PROTOCOL,
        "kind": kind,
        "dir_name": dir_name,
        "cache_key": cache_key,
    })
    .to_string();
    std::fs::write(dir.join(NPM_CACHE_MARKER), payload).map_err(|error| {
        failed(format!(
            "cannot write npm cache ownership marker in {}: {error}",
            dir.display()
        ))
    })
}

fn read_verified_cache_owner_key(
    dir: &Path,
    expected_kind: &str,
    expected_cache_key: Option<&str>,
) -> Option<String> {
    let actual_name = dir_entry_name(dir)?;
    if is_reparse_point(dir) {
        return None;
    }
    let marker_path = dir.join(NPM_CACHE_MARKER);
    if is_reparse_point(&marker_path) {
        return None;
    }
    let bytes = std::fs::read(&marker_path).ok()?;
    let val = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    if val.get("protocol").and_then(serde_json::Value::as_str) != Some(NPM_CACHE_PROTOCOL) {
        return None;
    }
    if val.get("kind").and_then(serde_json::Value::as_str) != Some(expected_kind) {
        return None;
    }
    if val.get("dir_name").and_then(serde_json::Value::as_str) != Some(actual_name.as_str()) {
        return None;
    }
    let cache_key = val.get("cache_key").and_then(serde_json::Value::as_str)?;
    if let Some(expected_key) = expected_cache_key
        && cache_key != expected_key
    {
        return None;
    }
    let valid = match expected_kind {
        "bundle" => is_valid_bundle_dir_name_for_key(&actual_name, cache_key),
        "staging" => {
            is_valid_uuid_prefixed_name(&actual_name, ".staging-")
                && is_valid_cache_key_format(cache_key)
        }
        "corrupt" => {
            is_valid_uuid_prefixed_name(&actual_name, ".corrupt-")
                && is_valid_cache_key_format(cache_key)
        }
        _ => false,
    };
    valid.then(|| cache_key.to_owned())
}

fn verify_cache_owner_marker(
    dir: &Path,
    expected_kind: &str,
    expected_cache_key: Option<&str>,
) -> bool {
    read_verified_cache_owner_key(dir, expected_kind, expected_cache_key).is_some()
}

/// Fail-closed in-use check: walks every regular file in `dir` and verifies exclusive
/// open (`share_mode(0)`). Any sharing violation, observation error, or reparse point
/// is treated as in-use / non-deletable (NEW-H1).
fn is_bundle_in_use(dir: &Path) -> bool {
    if is_reparse_point(dir) {
        return true;
    }
    let mut stack = vec![dir.to_owned()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let path = entry.path();
            if is_reparse_point(&path) {
                return true;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return true;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                // Any live runtime/child holding a FILE_SHARE_READ lease causes share_mode(0) to fail.
                if OpenOptions::new()
                    .read(true)
                    .write(true)
                    .share_mode(0)
                    .open(&path)
                    .is_err()
                {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

fn acquire_cache_lock(cache_root: &Path, deadline: Instant) -> Result<File, RuntimePathError> {
    let lock_path = cache_root.join(NPM_CACHE_LOCK);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| {
            failed(format!(
                "cannot open npm cache lock {}: {error}",
                lock_path.display()
            ))
        })?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(failed("npm_cache_lock_timeout"));
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(failed(format!(
                    "cannot lock npm cache {}: {error}",
                    lock_path.display()
                )));
            }
        }
    }
}

/// Safely reads ONLY the declared version from a locked, non-escaping `codex-package.json`
/// inside `trusted_vendor_root` (used when an incomplete npm install blocks downgrade, NEW-M2).
pub(super) fn read_locked_npm_declared_version(trusted_vendor_root: &Path) -> Option<String> {
    read_locked_manifest(trusted_vendor_root)?.version
}

fn read_locked_manifest(trusted_vendor_root: &Path) -> Option<super::discovery::NpmVendorManifest> {
    let manifest_path = trusted_vendor_root.join("codex-package.json");
    if is_reparse_point(trusted_vendor_root) || is_reparse_point(&manifest_path) {
        return None;
    }
    let mut file = open_locked_file(&manifest_path).ok()?;
    let resolved = cdr_windows_native::resolved_file_path(&file).ok()?;
    if !super::discovery::path_within_root(trusted_vendor_root, &resolved)
        || !cdr_windows_native::same_resolved_path(&manifest_path, &resolved)
    {
        return None;
    }
    let len = file.metadata().ok()?.len();
    if len == 0 || len > 65_536 {
        return None;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).ok()?);
    file.read_to_end(&mut bytes).ok()?;
    super::discovery::parse_npm_vendor_manifest_bytes(&bytes).ok()
}

/// Atomically locks, verifies vendor containment, parses the single locked manifest snapshot,
/// and hashes EVERY required npm vendor file BEFORE `probe_version()` is allowed to execute
/// (H1, M1, NEW-M3).
pub(super) fn observe_npm_bundle_locked(
    exe_path: &Path,
    trusted_vendor_root: &Path,
    deadline: Instant,
) -> Result<(Vec<ArtifactFile>, Vec<File>), RuntimePathError> {
    if is_reparse_point(trusted_vendor_root) {
        return Err(failed(format!(
            "npm vendor root must not be a reparse point: {}",
            trusted_vendor_root.display()
        )));
    }
    let manifest_path = trusted_vendor_root.join("codex-package.json");
    if is_reparse_point(&manifest_path) {
        return Err(failed(format!(
            "npm manifest must not be a reparse point: {}",
            manifest_path.display()
        )));
    }
    let mut manifest_file = locked_file(&manifest_path)?;
    let resolved_manifest = cdr_windows_native::resolved_file_path(&manifest_file)
        .map_err(|e| failed(e.to_string()))?;
    if !super::discovery::path_within_root(trusted_vendor_root, &resolved_manifest)
        || !cdr_windows_native::same_resolved_path(&manifest_path, &resolved_manifest)
    {
        return Err(failed(format!(
            "npm manifest escaped trusted vendor root: {}",
            manifest_path.display()
        )));
    }
    let manifest_len = manifest_file
        .metadata()
        .map_err(|e| failed(format!("cannot stat {}: {e}", manifest_path.display())))?
        .len();
    if manifest_len == 0 || manifest_len > 65_536 {
        return Err(failed(format!(
            "invalid npm manifest size at {}",
            manifest_path.display()
        )));
    }
    let mut manifest_bytes = Vec::with_capacity(
        usize::try_from(manifest_len).map_err(|_| failed("manifest size overflow"))?,
    );
    manifest_file
        .read_to_end(&mut manifest_bytes)
        .map_err(|e| failed(format!("cannot read {}: {e}", manifest_path.display())))?;
    let manifest =
        super::discovery::parse_npm_vendor_manifest_bytes(&manifest_bytes).map_err(failed)?;
    let manifest_artifact = ArtifactFile {
        path: resolved_manifest,
        bytes: manifest_bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(&manifest_bytes)),
    };

    let mut required_rel = vec![
        PathBuf::from("bin/codex.exe"),
        PathBuf::from("bin/codex-code-mode-host.exe"),
        PathBuf::from(&manifest.resources_dir).join("codex-command-runner.exe"),
        PathBuf::from(&manifest.resources_dir).join("codex-windows-sandbox-setup.exe"),
    ];
    // NEW-M3: if `pathDir` is declared in manifest, `rg.exe` MUST exist inside vendor root.
    if let Some(path_dir) = &manifest.path_dir {
        required_rel.push(PathBuf::from(path_dir).join("rg.exe"));
    }

    let mut artifacts = Vec::with_capacity(required_rel.len() + 1);
    let mut leases = Vec::with_capacity(required_rel.len() + 1);
    for (index, rel) in required_rel.into_iter().enumerate() {
        let candidate = trusted_vendor_root.join(&rel);
        if is_reparse_point(&candidate) {
            return Err(failed(format!(
                "npm bundle artifact must not be a reparse point: {}",
                candidate.display()
            )));
        }
        let mut file = locked_file(&candidate)?;
        let resolved =
            cdr_windows_native::resolved_file_path(&file).map_err(|e| failed(e.to_string()))?;
        if !super::discovery::path_within_root(trusted_vendor_root, &resolved)
            || !cdr_windows_native::same_resolved_path(&candidate, &resolved)
        {
            return Err(failed(format!(
                "npm bundle artifact escaped trusted vendor root: {}",
                candidate.display()
            )));
        }
        if index == 0 && !cdr_windows_native::same_resolved_path(exe_path, &resolved) {
            return Err(failed(format!(
                "npm primary executable identity mismatch: {}",
                exe_path.display()
            )));
        }
        let observed = fingerprint(&resolved, &mut file, deadline)?;
        artifacts.push(observed);
        leases.push(file);
        if index == 1 {
            // Keep manifest directly after primary + host in stable order.
            artifacts.push(manifest_artifact.clone());
        }
    }
    leases.push(manifest_file);
    Ok((artifacts, leases))
}

pub(super) fn observe(
    path: &Path,
    require_host: bool,
    is_npm_bundle: bool,
    deadline: Instant,
) -> Result<Vec<ArtifactFile>, RuntimePathError> {
    if is_npm_bundle
        || super::selection::is_npm_vendor_codex(path)
        || super::selection::npm_vendor_root(path).is_some()
    {
        let vendor_root = super::selection::npm_vendor_root(path)
            .ok_or_else(|| failed(format!("npm vendor root missing for {}", path.display())))?;
        let (artifacts, _leases) = observe_npm_bundle_locked(path, &vendor_root, deadline)?;
        return Ok(artifacts);
    }
    let mut files = vec![];
    for name in [
        None,
        Some("codex-code-mode-host.exe"),
        Some("codex-command-runner.exe"),
        Some("codex-windows-sandbox-setup.exe"),
    ] {
        let candidate = name.map_or_else(|| path.to_owned(), |name| path.with_file_name(name));
        match std::fs::metadata(&candidate) {
            Ok(meta) if meta.is_file() => {}
            Err(error)
                if name.is_some()
                    && !(name == Some("codex-code-mode-host.exe") && require_host)
                    && error.kind() == std::io::ErrorKind::NotFound =>
            {
                continue;
            }
            other => {
                return Err(failed(format!(
                    "artifact observation {}: {other:?}",
                    candidate.display()
                )));
            }
        }
        files.push(fingerprint(
            &candidate,
            &mut locked_file(&candidate)?,
            deadline,
        )?);
    }
    Ok(files)
}

fn bundle_cache_key(version: &str, expected_rel: &[(PathBuf, &ArtifactFile)]) -> String {
    let safe_version: String = version
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let mut entries: Vec<(String, u64, &str)> = expected_rel
        .iter()
        .map(|(rel, art)| {
            (
                rel.to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase(),
                art.bytes,
                art.sha256.as_str(),
            )
        })
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    for (rel, bytes, sha) in entries {
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(bytes.to_le_bytes());
        hasher.update(sha.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hex::encode(hasher.finalize());
    format!("{safe_version}-{}", &digest[..16])
}

/// Detects whether `path` targets the runtime's `.cdr-codex-npm-cache` tree even if
/// `codex-package.json` was removed or tampered with (H1, NEW-M3).
pub(super) fn is_path_inside_npm_cache(path: &Path, root: &Path) -> bool {
    let normalized = super::helpers::normalized_slash_lower(path);
    if normalized.contains("/.cdr-codex-npm-cache/") {
        return true;
    }
    verified_cache_root(root)
        .is_ok_and(|canon_cache_root| super::discovery::path_within_root(&canon_cache_root, path))
}

fn rel_artifacts_for_bundle<'a>(
    bundle_dir: &Path,
    artifacts: &'a [ArtifactFile],
) -> Result<Vec<(PathBuf, &'a ArtifactFile)>, RuntimePathError> {
    artifacts
        .iter()
        .map(|artifact| {
            // Handle paths omit the verbatim drive/UNC prefix returned by canonicalize.
            let root = artifact
                .path
                .ancestors()
                .find(|parent| cdr_windows_native::same_resolved_path(parent, bundle_dir))
                .ok_or_else(|| failed("staged npm artifact outside bundle root"))?;
            let rel = artifact
                .path
                .strip_prefix(root)
                .map_err(|_| failed("staged npm artifact outside bundle root"))?;
            Ok((rel.to_owned(), artifact))
        })
        .collect()
}

pub(super) fn bundle_cache_key_for_selection(
    bundle_dir: &Path,
    version: &str,
    artifacts: &[ArtifactFile],
) -> Result<String, RuntimePathError> {
    let expected_rel = rel_artifacts_for_bundle(bundle_dir, artifacts)?;
    Ok(bundle_cache_key(version, &expected_rel))
}

/// Verifies an explicitly pinned staged npm cache bundle UNDER `.cdr-npm-cache.lock` BEFORE
/// `probe_version()` is ever permitted to run (H1, NEW-M3).
pub(super) fn observe_and_verify_pinned_staged_bundle(
    exe_path: &Path,
    root: &Path,
    deadline: Instant,
) -> Result<(Vec<ArtifactFile>, Vec<File>, PathBuf, String), RuntimePathError> {
    let canon_cache_root = verified_cache_root(root)?;
    if !super::discovery::path_within_root(&canon_cache_root, exe_path) {
        return Err(failed(format!(
            "pinned npm cache path escaped runtime cache root: {}",
            exe_path.display()
        )));
    }
    let bin_dir = exe_path
        .parent()
        .filter(|dir| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
        })
        .ok_or_else(|| failed("pinned staged npm bundle missing bin directory"))?;
    let bundle_dir = bin_dir
        .parent()
        .ok_or_else(|| failed("pinned staged npm bundle missing bundle directory"))?;
    if bundle_dir
        .parent()
        .is_none_or(|p| !cdr_windows_native::same_resolved_path(p, &canon_cache_root))
        || is_reparse_point(bundle_dir)
    {
        return Err(failed(
            "pinned staged npm bundle has invalid cache directory layout",
        ));
    }
    let _cache_lock = acquire_cache_lock(&canon_cache_root, deadline)?;
    let marker_key = read_verified_cache_owner_key(bundle_dir, "bundle", None)
        .ok_or_else(|| failed("pinned staged npm bundle ownership marker mismatch"))?;
    let (marker_version, _) = marker_key
        .rsplit_once('-')
        .ok_or_else(|| failed("pinned staged npm bundle ownership key malformed"))?;
    let (artifacts, leases) = observe_npm_bundle_locked(exe_path, bundle_dir, deadline)?;
    let expected_rel = rel_artifacts_for_bundle(bundle_dir, &artifacts)?;
    match check_staged_dir_inventory(bundle_dir, &expected_rel) {
        InventoryStatus::Exact => {}
        InventoryStatus::UnexpectedFiles => {
            return Err(failed(
                "pinned staged npm bundle contains unexpected files and failed full integrity check",
            ));
        }
        InventoryStatus::Corrupt => {
            return Err(failed(
                "pinned staged npm bundle failed full integrity check",
            ));
        }
        InventoryStatus::ObservationFailed(error) => return Err(error),
    }
    let computed_key = bundle_cache_key(marker_version, &expected_rel);
    if computed_key != marker_key {
        return Err(failed(
            "pinned staged npm bundle artifact hash does not match ownership key",
        ));
    }
    Ok((artifacts, leases, bundle_dir.to_owned(), marker_key))
}

fn verify_pinned_staged_bundle(
    selection: &super::selection::CodexSelection,
    canon_cache_root: &Path,
    deadline: Instant,
) -> Result<Option<super::selection::CodexSelection>, RuntimePathError> {
    if !super::discovery::path_within_root(canon_cache_root, &selection.path) {
        return Ok(None);
    }
    let bin_dir = selection
        .path
        .parent()
        .ok_or_else(|| failed("pinned staged npm bundle missing bin directory"))?;
    let bundle_dir = bin_dir
        .parent()
        .ok_or_else(|| failed("pinned staged npm bundle missing bundle directory"))?;
    if bundle_dir
        .parent()
        .is_none_or(|p| !cdr_windows_native::same_resolved_path(p, canon_cache_root))
        || is_reparse_point(bundle_dir)
    {
        return Err(failed(
            "pinned staged npm bundle has invalid cache directory layout",
        ));
    }
    let expected_rel = rel_artifacts_for_bundle(bundle_dir, &selection.artifacts)?;
    let _cache_lock = acquire_cache_lock(canon_cache_root, deadline)?;
    let cache_key = bundle_cache_key(&selection.version, &expected_rel);
    if !verify_cache_owner_marker(bundle_dir, "bundle", Some(&cache_key)) {
        return Err(failed("pinned staged npm bundle ownership marker mismatch"));
    }
    match verify_staged_dir(bundle_dir, &expected_rel, deadline) {
        StagedDirStatus::Valid(verified) => {
            let resolved_staged_exe = verified
                .first()
                .map(|artifact| artifact.path.clone())
                .ok_or_else(|| failed("staged npm bundle missing primary executable"))?;
            Ok(Some(super::selection::CodexSelection {
                schema_version: selection.schema_version,
                path: resolved_staged_exe,
                source: selection.source,
                version: selection.version.clone(),
                candidates: selection.candidates.clone(),
                artifacts: verified,
                is_npm_bundle: true,
            }))
        }
        StagedDirStatus::Corrupt | StagedDirStatus::UnexpectedFiles => Err(failed(
            "pinned staged npm bundle failed full integrity check",
        )),
        StagedDirStatus::ObservationFailed(error) => Err(error),
    }
}

fn verified_cache_root(root: &Path) -> Result<PathBuf, RuntimePathError> {
    let canon_root = std::fs::canonicalize(root).map_err(|error| {
        failed(format!(
            "cannot resolve runtime root {}: {error}",
            root.display()
        ))
    })?;
    let cache_root = canon_root.join(".cdr-codex-npm-cache");
    if std::fs::symlink_metadata(&cache_root).is_ok() && is_reparse_point(&cache_root) {
        return Err(failed(
            "npm runtime cache root must not be a reparse point or symlink",
        ));
    }
    std::fs::create_dir_all(&cache_root)
        .map_err(|error| failed(format!("cannot create npm runtime cache: {error}")))?;
    let canon_cache_root = std::fs::canonicalize(&cache_root)
        .map_err(|error| failed(format!("cannot resolve npm runtime cache: {error}")))?;
    if !super::discovery::path_within_root(&canon_root, &canon_cache_root)
        || is_reparse_point(&canon_cache_root)
    {
        return Err(failed(
            "npm runtime cache root escaped trusted runtime root",
        ));
    }
    Ok(canon_cache_root)
}

fn candidate_slot_names(cache_key: &str) -> Vec<String> {
    let mut names = Vec::with_capacity(MAX_CORRUPT_FALLBACK_SLOTS + 1);
    names.push(cache_key.to_owned());
    for slot in 1..=MAX_CORRUPT_FALLBACK_SLOTS {
        names.push(format!("{cache_key}~{slot}"));
    }
    names
}

#[allow(
    clippy::too_many_lines,
    reason = "npm bundle staging serializes cache lock, full-bundle key validation, deterministic fallback slots, and safe pruning"
)]
pub(super) fn stage_npm_vendor_bundle(
    selection: &super::selection::CodexSelection,
    root: &Path,
    deadline: Instant,
) -> Result<super::selection::CodexSelection, RuntimePathError> {
    if !(selection.is_npm_bundle || super::selection::is_npm_vendor_codex(&selection.path)) {
        return Ok(selection.clone());
    }
    let canon_cache_root = verified_cache_root(root)?;
    if let Some(verified_pin) = verify_pinned_staged_bundle(selection, &canon_cache_root, deadline)?
    {
        return Ok(verified_pin);
    }
    let vendor_root = super::selection::npm_vendor_root(&selection.path)
        .ok_or_else(|| failed("npm vendor root missing for selected executable"))?;
    let expected_rel = rel_artifacts_for_bundle(&vendor_root, &selection.artifacts)?;

    let _cache_lock = acquire_cache_lock(&canon_cache_root, deadline)?;

    let cache_key = bundle_cache_key(&selection.version, &expected_rel);
    let slot_names = candidate_slot_names(&cache_key);

    // NEW-M1 + NEW-H1: reuse any deterministic slot already verified for this exact bundle key,
    // failing closed on transient observation/timeout errors so healthy caches are never deleted.
    let mut reused: Option<(PathBuf, Vec<ArtifactFile>)> = None;
    let mut primary_corrupt = false;
    for slot_name in &slot_names {
        let candidate_dir = canon_cache_root.join(slot_name);
        if verify_cache_owner_marker(&candidate_dir, "bundle", Some(&cache_key)) {
            match verify_staged_dir(&candidate_dir, &expected_rel, deadline) {
                StagedDirStatus::Valid(verified) => {
                    reused = Some((candidate_dir, verified));
                    break;
                }
                StagedDirStatus::Corrupt => {
                    if slot_name == &cache_key {
                        primary_corrupt = true;
                    }
                }
                // NEW-H1: NEVER quarantine or delete a cache slot containing unexpected extra files
                // (could be user-kept files); leave it untouched and use a deterministic fallback slot.
                StagedDirStatus::UnexpectedFiles => {}
                StagedDirStatus::ObservationFailed(error) => return Err(error),
            }
        }
    }

    let (target_dir, artifacts) = if let Some(pair) = reused {
        pair
    } else {
        // Choose primary slot if absent or confirmed corrupt and safely quarantinable;
        // otherwise pick the first free deterministic fallback slot (`<cache_key>~1..~8`).
        let mut chosen: Option<(PathBuf, String)> = None;
        let primary_dir = canon_cache_root.join(&cache_key);
        match std::fs::symlink_metadata(&primary_dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                chosen = Some((primary_dir, cache_key.clone()));
            }
            Err(error) => {
                return Err(failed(format!(
                    "cannot observe primary npm cache slot {}: {error}",
                    primary_dir.display()
                )));
            }
            Ok(_) => {
                if primary_corrupt
                    && verify_cache_owner_marker(&primary_dir, "bundle", Some(&cache_key))
                    && !is_bundle_in_use(&primary_dir)
                {
                    let corrupt_name = format!(".corrupt-{}", uuid::Uuid::new_v4());
                    let corrupt_dir = canon_cache_root.join(&corrupt_name);
                    // NEW-H1: rename FIRST, then update marker to "corrupt" so a failed rename
                    // never leaves an active directory with a mismatched marker.
                    if std::fs::rename(&primary_dir, &corrupt_dir).is_ok() {
                        let _ = write_cache_owner_marker(
                            &corrupt_dir,
                            &corrupt_name,
                            &cache_key,
                            "corrupt",
                        );
                        let _ = std::fs::remove_dir_all(&corrupt_dir);
                        chosen = Some((primary_dir, cache_key.clone()));
                    }
                }
            }
        }
        if chosen.is_none() {
            for slot_name in slot_names.iter().skip(1) {
                let candidate_dir = canon_cache_root.join(slot_name);
                match std::fs::symlink_metadata(&candidate_dir) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        chosen = Some((candidate_dir, slot_name.clone()));
                        break;
                    }
                    _ => {}
                }
            }
        }
        let (target_dir, target_name) = chosen.ok_or_else(|| {
            failed(format!(
                "no available npm cache slot for {cache_key} under {}",
                canon_cache_root.display()
            ))
        })?;

        let staging_name = format!(".staging-{}", uuid::Uuid::new_v4());
        let staging_dir = canon_cache_root.join(&staging_name);
        std::fs::create_dir_all(&staging_dir)
            .map_err(|error| failed(format!("cannot create npm staging dir: {error}")))?;
        write_cache_owner_marker(&staging_dir, &staging_name, &cache_key, "staging")?;
        if let Err(error) =
            copy_npm_stage_files(&vendor_root, &staging_dir, &expected_rel, deadline)
        {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
        write_cache_owner_marker(&staging_dir, &target_name, &cache_key, "bundle")?;
        if let Err(error) = std::fs::rename(&staging_dir, &target_dir) {
            let _ = write_cache_owner_marker(&staging_dir, &staging_name, &cache_key, "staging");
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(failed(format!(
                "cannot commit staged npm bundle {}: {error}",
                target_dir.display()
            )));
        }
        let staged_artifacts = resolve_staged_artifacts(&target_dir, &expected_rel)?;
        (target_dir, staged_artifacts)
    };
    prune_old_npm_cache(&canon_cache_root, &target_dir);
    let resolved_staged_exe = artifacts
        .first()
        .map(|artifact| artifact.path.clone())
        .ok_or_else(|| failed("staged npm bundle missing primary executable"))?;
    Ok(super::selection::CodexSelection {
        schema_version: selection.schema_version,
        path: resolved_staged_exe,
        source: selection.source,
        version: selection.version.clone(),
        candidates: selection.candidates.clone(),
        artifacts,
        is_npm_bundle: true,
    })
}

fn resolve_staged_artifacts(
    target_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
) -> Result<Vec<ArtifactFile>, RuntimePathError> {
    expected_rel
        .iter()
        .map(|(rel, expected)| {
            let dest = target_dir.join(rel);
            let lease = open_locked_file(&dest).map_err(|error| {
                failed(format!(
                    "staged npm artifact unavailable {}: {error}",
                    dest.display()
                ))
            })?;
            let resolved = cdr_windows_native::resolved_file_path(&lease)
                .map_err(|error| failed(error.to_string()))?;
            let bytes = lease
                .metadata()
                .map_err(|error| failed(format!("cannot stat {}: {error}", resolved.display())))?
                .len();
            if bytes != expected.bytes {
                return Err(failed(format!(
                    "staged npm artifact size changed for {}",
                    resolved.display()
                )));
            }
            Ok(ArtifactFile {
                path: resolved,
                bytes: expected.bytes,
                sha256: expected.sha256.clone(),
            })
        })
        .collect()
}

enum InventoryStatus {
    Exact,
    UnexpectedFiles,
    Corrupt,
    ObservationFailed(RuntimePathError),
}

enum StagedDirStatus {
    Valid(Vec<ArtifactFile>),
    Corrupt,
    UnexpectedFiles,
    ObservationFailed(RuntimePathError),
}

fn check_staged_dir_inventory(
    target_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
) -> InventoryStatus {
    match std::fs::symlink_metadata(target_dir) {
        Ok(meta) => {
            if !meta.is_dir() || is_reparse_point(target_dir) {
                return InventoryStatus::Corrupt;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return InventoryStatus::Corrupt;
        }
        Err(error) => {
            return InventoryStatus::ObservationFailed(failed(format!(
                "cannot observe staged npm dir {}: {error}",
                target_dir.display()
            )));
        }
    }
    let expected_norm: std::collections::BTreeSet<String> = expected_rel
        .iter()
        .map(|(rel, _)| {
            rel.to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase()
        })
        .chain(std::iter::once(NPM_CACHE_MARKER.to_ascii_lowercase()))
        .collect();
    let mut stack = vec![target_dir.to_owned()];
    while let Some(current) = stack.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) => {
                return InventoryStatus::ObservationFailed(failed(format!(
                    "cannot enumerate staged npm dir {}: {error}",
                    current.display()
                )));
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return InventoryStatus::ObservationFailed(failed(format!(
                        "cannot read staged npm entry in {}: {error}",
                        current.display()
                    )));
                }
            };
            let path = entry.path();
            if is_reparse_point(&path) {
                return InventoryStatus::Corrupt;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) => {
                    return InventoryStatus::ObservationFailed(failed(format!(
                        "cannot stat staged npm entry {}: {error}",
                        path.display()
                    )));
                }
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let Ok(rel) = path.strip_prefix(target_dir) else {
                    return InventoryStatus::Corrupt;
                };
                let norm = rel
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase();
                if !expected_norm.contains(&norm) {
                    return InventoryStatus::UnexpectedFiles;
                }
            } else {
                return InventoryStatus::Corrupt;
            }
        }
    }
    InventoryStatus::Exact
}

/// Verifies every expected artifact inside `target_dir` AND rejects any unexpected
/// unobserved files left behind in the warm cache (NEW-M3), while strictly separating
/// unexpected files (never auto-deleted) and transient I/O errors from confirmed corruption (NEW-H1).
fn verify_staged_dir(
    target_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
    deadline: Instant,
) -> StagedDirStatus {
    match check_staged_dir_inventory(target_dir, expected_rel) {
        InventoryStatus::Exact => {}
        InventoryStatus::UnexpectedFiles => return StagedDirStatus::UnexpectedFiles,
        InventoryStatus::Corrupt => return StagedDirStatus::Corrupt,
        InventoryStatus::ObservationFailed(error) => {
            return StagedDirStatus::ObservationFailed(error);
        }
    }
    let mut verified = Vec::with_capacity(expected_rel.len());
    for (rel, expected) in expected_rel {
        let dest = target_dir.join(rel);
        if is_reparse_point(&dest) {
            return StagedDirStatus::Corrupt;
        }
        let mut file = match open_locked_file(&dest) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return StagedDirStatus::Corrupt;
            }
            Err(error) => {
                return StagedDirStatus::ObservationFailed(failed(format!(
                    "staged npm artifact unavailable {}: {error}",
                    dest.display()
                )));
            }
        };
        let resolved = match cdr_windows_native::resolved_file_path(&file) {
            Ok(resolved) => resolved,
            Err(error) => return StagedDirStatus::ObservationFailed(failed(error.to_string())),
        };
        if !super::discovery::path_within_root(target_dir, &resolved) {
            return StagedDirStatus::Corrupt;
        }
        let actual = match fingerprint(&resolved, &mut file, deadline) {
            Ok(actual) => actual,
            Err(error) => {
                let text = error.to_string();
                if text.contains("empty_artifact:") || text.contains("indirection is not stable") {
                    return StagedDirStatus::Corrupt;
                }
                return StagedDirStatus::ObservationFailed(error);
            }
        };
        if actual.bytes != expected.bytes || actual.sha256 != expected.sha256 {
            return StagedDirStatus::Corrupt;
        }
        verified.push(actual);
    }
    StagedDirStatus::Valid(verified)
}

fn copy_npm_stage_files(
    vendor_root: &Path,
    staging_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
    deadline: Instant,
) -> Result<(), RuntimePathError> {
    use std::io::Write as _;
    let mut buffer = vec![0_u8; 64 * 1024];
    for (rel, expected) in expected_rel {
        if Instant::now() >= deadline {
            return Err(failed("npm_bundle_staging_timeout"));
        }
        let src = vendor_root.join(rel);
        let dst = staging_dir.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                failed(format!(
                    "cannot prepare staged dir {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let mut src_file = locked_file(&src)?;
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .map_err(|error| {
                failed(format!(
                    "cannot create staged file {}: {error}",
                    dst.display()
                ))
            })?;
        let mut hasher = Sha256::new();
        let mut copied = 0_u64;
        loop {
            if Instant::now() >= deadline {
                return Err(failed("npm_bundle_staging_timeout"));
            }
            let read = src_file.read(&mut buffer).map_err(|error| {
                failed(format!("cannot read npm source {}: {error}", src.display()))
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            dst_file.write_all(&buffer[..read]).map_err(|error| {
                failed(format!(
                    "cannot write staged file {}: {error}",
                    dst.display()
                ))
            })?;
            copied = copied.saturating_add(read as u64);
        }
        dst_file.sync_all().map_err(|error| {
            failed(format!(
                "cannot flush staged file {}: {error}",
                dst.display()
            ))
        })?;
        drop(dst_file);
        if copied != expected.bytes {
            return Err(failed(format!(
                "staged file size mismatch for {}",
                dst.display()
            )));
        }
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != expected.sha256 {
            return Err(failed(format!(
                "staged file hash mismatch for {}",
                dst.display()
            )));
        }
    }
    Ok(())
}

/// Verifies that a directory inside `.cdr-codex-npm-cache` is cryptographically bound to its
/// marker `cache_key` AND contains ZERO unexpected files before recursive pruning is ever allowed (NEW-H1).
fn verify_prunable_owned_bundle(dir: &Path) -> bool {
    let Some(marker_key) = read_verified_cache_owner_key(dir, "bundle", None) else {
        return false;
    };
    let Some((marker_version, _)) = marker_key.rsplit_once('-') else {
        return false;
    };
    if is_bundle_in_use(dir) {
        return false;
    }
    let exe_path = dir.join("bin/codex.exe");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let Ok((artifacts, leases)) = observe_npm_bundle_locked(&exe_path, dir, deadline) else {
        return false;
    };
    let Ok(expected_rel) = rel_artifacts_for_bundle(dir, &artifacts) else {
        return false;
    };
    let exact_inventory = matches!(
        check_staged_dir_inventory(dir, &expected_rel),
        InventoryStatus::Exact
    );
    let computed_key = bundle_cache_key(marker_version, &expected_rel);
    drop(leases);
    exact_inventory && computed_key == marker_key
}

/// Verifies an abandoned `.staging-*` or `.corrupt-*` directory contains ONLY recognized
/// CDR bundle files (never arbitrary user files such as `diary.txt`) and no reparse points (NEW-H1).
fn is_safe_prunable_temp_dir(dir: &Path, kind: &str) -> bool {
    if !verify_cache_owner_marker(dir, kind, None) || is_bundle_in_use(dir) {
        return false;
    }
    let (resources, path_dir) = match std::fs::symlink_metadata(dir.join("codex-package.json")) {
        Ok(meta) if meta.is_file() => {
            let Some(manifest) = read_locked_manifest(dir) else {
                return false;
            };
            (manifest.resources_dir, manifest.path_dir)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            ("codex-resources".into(), Some("codex-path".into()))
        }
        _ => return false,
    };
    let mut allowed = vec![
        dir.join(NPM_CACHE_MARKER),
        dir.join("codex-package.json"),
        dir.join("bin/codex.exe"),
        dir.join("bin/codex-code-mode-host.exe"),
        dir.join(&resources).join("codex-command-runner.exe"),
        dir.join(&resources).join("codex-windows-sandbox-setup.exe"),
    ];
    if let Some(path_dir) = path_dir {
        allowed.push(dir.join(path_dir).join("rg.exe"));
    }
    let mut stack = vec![dir.to_owned()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            if is_reparse_point(&path) {
                return false;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.is_dir() && allowed.iter().any(|file| file.parent() == Some(&path)) {
                stack.push(path);
            } else if !meta.is_file() || !allowed.contains(&path) {
                return false;
            }
        }
    }
    true
}

fn prune_old_npm_cache(cache_root: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    let mut owned_bundles = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path == keep || is_reparse_point(&path) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // NEW-L1 / NEW-H1: reclaim expired abandoned staging/corrupt directories strictly verified
        // by UUID name format, matching marker, recognized-files-only inventory, and exclusive non-use.
        if is_valid_uuid_prefixed_name(&name, ".staging-") {
            let expired = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE);
            if expired && is_safe_prunable_temp_dir(&path, "staging") {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        if is_valid_uuid_prefixed_name(&name, ".corrupt-") {
            let expired = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE);
            if expired && is_safe_prunable_temp_dir(&path, "corrupt") {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        // NEW-H1: NEVER prune any directory whose manifest + artifacts + recomputed cache key +
        // exact file inventory are not cryptographically bound to CDR's ownership marker.
        if !verify_prunable_owned_bundle(&path) {
            continue;
        }
        let modified = meta.modified().ok();
        owned_bundles.push((modified, path));
    }
    owned_bundles.sort_by_key(|right| std::cmp::Reverse(right.0));
    for (_, old_dir) in owned_bundles.into_iter().skip(2) {
        if verify_prunable_owned_bundle(&old_dir) {
            let _ = std::fs::remove_dir_all(old_dir);
        }
    }
}

fn cache_root_for_staged_artifact(path: &Path) -> Result<Option<PathBuf>, RuntimePathError> {
    let Some(cache_root) = path.ancestors().find(|ancestor| {
        ancestor
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(".cdr-codex-npm-cache"))
    }) else {
        return Ok(None);
    };
    if is_reparse_point(cache_root) {
        return Err(failed(
            "npm cache root must not be a reparse point during lease acquisition",
        ));
    }
    let lock_path = cache_root.join(NPM_CACHE_LOCK);
    match std::fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.is_file() && !is_reparse_point(&lock_path) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(failed(format!(
                "npm cache lock path is not a regular file: {}",
                lock_path.display()
            )));
        }
        Err(error) => {
            return Err(failed(format!(
                "cannot observe npm cache lock {}: {error}",
                lock_path.display()
            )));
        }
    }
    Ok(Some(cache_root.to_owned()))
}

pub(super) fn lease(
    files: &[ArtifactFile],
    deadline: Instant,
) -> Result<Vec<Arc<File>>, RuntimePathError> {
    // NEW-H1 + NEW-M3: serialize staged-bundle lease acquisition with staging/pruning using the
    // same `.cdr-npm-cache.lock`, and re-verify exact directory inventory so no unexpected helper
    // was injected between discovery and launch.
    let _cache_lock = if let Some(first) = files.first()
        && let Some(cache_root) = cache_root_for_staged_artifact(&first.path)?
    {
        let lock = acquire_cache_lock(&cache_root, deadline)?;
        let bundle_dir = first
            .path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| failed("staged npm lease path missing bundle root"))?;
        if bundle_dir
            .parent()
            .is_none_or(|p| !cdr_windows_native::same_resolved_path(p, &cache_root))
            || !verify_cache_owner_marker(bundle_dir, "bundle", None)
        {
            return Err(failed(
                "staged npm lease bundle failed ownership verification",
            ));
        }
        let expected_rel = rel_artifacts_for_bundle(bundle_dir, files)?;
        match check_staged_dir_inventory(bundle_dir, &expected_rel) {
            InventoryStatus::Exact => {}
            InventoryStatus::UnexpectedFiles => {
                return Err(failed(
                    "artifact_unexpected_files: staged npm bundle modified before lease",
                ));
            }
            InventoryStatus::Corrupt => {
                return Err(failed(
                    "artifact_corrupt: staged npm bundle layout invalid before lease",
                ));
            }
            InventoryStatus::ObservationFailed(error) => return Err(error),
        }
        Some(lock)
    } else {
        None
    };
    files
        .iter()
        .map(|expected| {
            let mut file = open_locked_file(&expected.path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    failed(format!("artifact_vanished: {}", expected.path.display()))
                } else {
                    failed(format!(
                        "artifact unavailable {}: {error}",
                        expected.path.display()
                    ))
                }
            })?;
            if fingerprint(&expected.path, &mut file, deadline)? != *expected {
                return Err(failed(format!(
                    "artifact_changed: {}",
                    expected.path.display()
                )));
            }
            Ok(Arc::new(file))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_real_cached_bundle(
        cache: &Path,
        version: &str,
        payload_tag: &str,
    ) -> (PathBuf, String, Vec<ArtifactFile>) {
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-msvc"
        };
        let temp_dir = cache.join(format!(".tmp-build-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(temp_dir.join("bin")).unwrap();
        std::fs::create_dir_all(temp_dir.join("codex-resources")).unwrap();
        std::fs::write(
            temp_dir.join("bin/codex.exe"),
            format!("exe-{version}-{payload_tag}"),
        )
        .unwrap();
        std::fs::write(
            temp_dir.join("bin/codex-code-mode-host.exe"),
            format!("host-{version}-{payload_tag}"),
        )
        .unwrap();
        std::fs::write(
            temp_dir.join("codex-resources/codex-command-runner.exe"),
            format!("runner-{version}-{payload_tag}"),
        )
        .unwrap();
        std::fs::write(
            temp_dir.join("codex-resources/codex-windows-sandbox-setup.exe"),
            format!("sandbox-{version}-{payload_tag}"),
        )
        .unwrap();
        std::fs::write(
            temp_dir.join("codex-package.json"),
            format!(
                r#"{{"layoutVersion":1,"version":"{version}","target":"{target}","variant":"codex","entrypoint":"bin/codex.exe","resourcesDir":"codex-resources"}}"#
            ),
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let (arts, leases) =
            observe_npm_bundle_locked(&temp_dir.join("bin/codex.exe"), &temp_dir, deadline)
                .unwrap();
        let rel = rel_artifacts_for_bundle(&temp_dir, &arts).unwrap();
        let key = bundle_cache_key(version, &rel);
        drop(leases);
        let final_dir = cache.join(&key);
        std::fs::rename(&temp_dir, &final_dir).unwrap();
        write_cache_owner_marker(&final_dir, &key, &key, "bundle").unwrap();
        let (final_arts, final_leases) =
            observe_npm_bundle_locked(&final_dir.join("bin/codex.exe"), &final_dir, deadline)
                .unwrap();
        drop(final_leases);
        (final_dir, key, final_arts)
    }

    #[test]
    fn prune_deletes_only_cryptographically_bound_owned_bundles_and_protects_forged_dirs() {
        assert!(!is_valid_cache_key_format("1notes-0123456789abcdef"));
        assert!(!is_valid_cache_key_format("notes"));
        assert!(is_valid_cache_key_format("0.177.0-0123456789abcdef"));
        assert!(is_valid_cache_key_format(
            "0.177.0-alpha.1-0123456789abcdef"
        ));
        assert!(!is_valid_bundle_dir_name_for_key(
            "0.177.0-0123456789abcdef~01",
            "0.177.0-0123456789abcdef"
        ));
        assert!(!is_valid_bundle_dir_name_for_key(
            "0.177.0-0123456789abcdef~+1",
            "0.177.0-0123456789abcdef"
        ));
        assert!(is_valid_bundle_dir_name_for_key(
            "0.177.0-0123456789abcdef~1",
            "0.177.0-0123456789abcdef"
        ));

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        std::fs::create_dir_all(&cache).unwrap();

        // Positive control: 3 real cryptographically bound owned bundles besides `keep`.
        let (b3, _, _) = create_real_cached_bundle(&cache, "0.177.0", "b3");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let (b2, _, _) = create_real_cached_bundle(&cache, "0.177.1", "b2");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let (b1, _, _) = create_real_cached_bundle(&cache, "0.177.2", "b1");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let (keep, _, _) = create_real_cached_bundle(&cache, "0.177.3", "keep");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let (in_use, _, _) = create_real_cached_bundle(&cache, "0.176.0", "inuse");

        // NEW-H1: forged directory with VALID cache-key format & matching marker + user diary.txt!
        let forged_valid_key = cache.join("0.177.0-eeeeeeeeeeeeeeee");
        std::fs::create_dir_all(&forged_valid_key).unwrap();
        std::fs::write(forged_valid_key.join("diary.txt"), b"personal data").unwrap();
        write_cache_owner_marker(
            &forged_valid_key,
            "0.177.0-eeeeeeeeeeeeeeee",
            "0.177.0-eeeeeeeeeeeeeeee",
            "bundle",
        )
        .unwrap();

        // NEW-L1: forged directory with non-semver key `1notes-0123456789abcdef` + diary.txt!
        let forged_bad_semver = cache.join("1notes-0123456789abcdef");
        std::fs::create_dir_all(&forged_bad_semver).unwrap();
        std::fs::write(forged_bad_semver.join("diary.txt"), b"keep").unwrap();
        write_cache_owner_marker(
            &forged_bad_semver,
            "1notes-0123456789abcdef",
            "1notes-0123456789abcdef",
            "bundle",
        )
        .unwrap();

        // Real bundle that gained a user file `diary.txt` MUST NOT be auto-deleted either!
        let (bundle_with_user_file, _, _) = create_real_cached_bundle(&cache, "0.175.0", "user");
        std::fs::write(bundle_with_user_file.join("diary.txt"), b"keep").unwrap();

        let _lease = open_locked_file(&in_use.join("bin/codex.exe")).unwrap();
        let canonical = std::fs::canonicalize(&cache).unwrap();
        let canonical_keep = std::fs::canonicalize(&keep).unwrap();
        assert!(verify_prunable_owned_bundle(
            &std::fs::canonicalize(&b3).unwrap()
        ));
        prune_old_npm_cache(&canonical, &canonical_keep);

        let surviving_deletables = [&b1, &b2, &b3].iter().filter(|d| d.exists()).count();
        assert_eq!(
            surviving_deletables, 2,
            "positive control: prune must delete 1 of the 3 cryptographically bound owned bundles"
        );
        assert!(keep.join("bin/codex.exe").is_file());
        assert!(
            forged_valid_key.join("diary.txt").is_file(),
            "valid-format forged marker dir with diary.txt must NEVER be deleted"
        );
        assert!(
            forged_bad_semver.join("diary.txt").is_file(),
            "non-semver forged dir must NEVER be deleted"
        );
        assert!(
            bundle_with_user_file.join("diary.txt").is_file(),
            "owned bundle containing unexpected user file must NEVER be auto-deleted"
        );
        assert!(
            in_use.join("bin/codex.exe").is_file(),
            "in-use bundle must never be deleted"
        );
    }

    #[test]
    fn staging_never_owns_nested_personal_tools() {
        let root = tempfile::tempdir().unwrap();
        let name = format!(".staging-{}", uuid::Uuid::new_v4());
        let dir = root.path().join(&name);
        std::fs::create_dir_all(dir.join("codex-path")).unwrap();
        write_cache_owner_marker(&dir, &name, "0.177.0-0123456789abcdef", "staging").unwrap();
        std::fs::write(dir.join("codex-path/rg.exe"), b"expected").unwrap();
        assert!(is_safe_prunable_temp_dir(&dir, "staging"));
        std::fs::create_dir_all(dir.join("personal/tools")).unwrap();
        let personal = dir.join("personal/tools/rg.exe");
        std::fs::write(&personal, b"personal").unwrap();
        assert!(!is_safe_prunable_temp_dir(&dir, "staging"));
        let handle = OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000)
            .open(&dir)
            .unwrap();
        handle
            .set_modified(
                std::time::SystemTime::now()
                    - STALE_STAGING_AGE
                    - std::time::Duration::from_secs(1),
            )
            .unwrap();
        drop(handle);
        prune_old_npm_cache(root.path(), &root.path().join("keep"));
        assert_eq!(std::fs::read(personal).unwrap(), b"personal");
    }

    #[test]
    fn warm_cache_preserves_unexpected_files_on_fallback_and_rejects_pinned_or_leased_tampering() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let (exact_dir, actual_key, arts) = create_real_cached_bundle(&cache, "0.177.3", "warm");
        let expected = rel_artifacts_for_bundle(&exact_dir, &arts).unwrap();

        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected,
                Instant::now() + std::time::Duration::from_secs(5)
            ),
            StagedDirStatus::Valid(_)
        ));
        // Already-expired deadline must return ObservationFailed (NOT Corrupt!).
        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected,
                Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap()
            ),
            StagedDirStatus::ObservationFailed(_)
        ));
        // Inject an unexpected file -> UnexpectedFiles (NOT Corrupt!), never deleted on staging,
        // and BOTH pinned pre-probe verification AND lease acquisition fail closed!
        std::fs::create_dir_all(exact_dir.join("codex-path")).unwrap();
        std::fs::write(exact_dir.join("codex-path/rg.exe"), b"stale").unwrap();
        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected,
                Instant::now() + std::time::Duration::from_secs(5)
            ),
            StagedDirStatus::UnexpectedFiles
        ));
        let pin_err = observe_and_verify_pinned_staged_bundle(
            &exact_dir.join("bin/codex.exe"),
            root.path(),
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect_err("pre-probe pinned staged verification must reject unexpected files");
        assert!(
            pin_err.to_string().contains("unexpected files"),
            "{pin_err}"
        );
        let lease_err = lease(&arts, Instant::now() + std::time::Duration::from_secs(5))
            .expect_err("lease must reject staged bundle with unexpected extra files");
        assert!(
            lease_err.to_string().contains("artifact_unexpected_files"),
            "{lease_err}"
        );
        // Verify non-pinned re-staging leaves primary slot untouched and uses fallback slot ~1!
        let src_dir = root.path().join("src-vendor");
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        std::fs::create_dir_all(src_dir.join("codex-resources")).unwrap();
        for (rel, _) in &expected {
            std::fs::copy(exact_dir.join(rel), src_dir.join(rel)).unwrap();
        }
        let (src_arts, src_leases) = observe_npm_bundle_locked(
            &src_dir.join("bin/codex.exe"),
            &src_dir,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        drop(src_leases);
        let src_selection = super::super::selection::CodexSelection {
            schema_version: 1,
            path: src_dir.join("bin/codex.exe"),
            source: super::super::PathSource::Path,
            version: "0.177.3".into(),
            candidates: vec![],
            artifacts: src_arts,
            is_npm_bundle: true,
        };
        let staged = stage_npm_vendor_bundle(
            &src_selection,
            root.path(),
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert!(
            staged
                .path
                .to_string_lossy()
                .contains(&format!("{actual_key}~1")),
            "expected fallback slot ~1, got {}",
            staged.path.display()
        );
        assert!(
            exact_dir.join("codex-path/rg.exe").is_file(),
            "primary slot with unexpected file must NEVER be auto-deleted"
        );
    }

    #[test]
    fn concurrent_lease_and_prune_actually_block_on_shared_cache_lock_in_both_orders() {
        use std::sync::{
            Barrier,
            atomic::{AtomicBool, Ordering},
        };

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let (target, _, target_arts) = create_real_cached_bundle(&cache, "0.176.0", "t");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (_b2, _, _) = create_real_cached_bundle(&cache, "0.177.1", "b2");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (_b1, _, _) = create_real_cached_bundle(&cache, "0.177.2", "b1");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (keep, _, _) = create_real_cached_bundle(&cache, "0.177.3", "k");

        // Order A: while main holds `.cdr-npm-cache.lock`, `lease()` MUST genuinely block until
        // lock release (proving serialization does NOT rely solely on open file handles).
        let lease_done = Arc::new(AtomicBool::new(false));
        let lease_done_worker = Arc::clone(&lease_done);
        let lease_barrier = Arc::new(Barrier::new(2));
        let lease_barrier_worker = Arc::clone(&lease_barrier);
        let arts_a = target_arts.clone();
        let held_a =
            acquire_cache_lock(&cache, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        let lease_thread = std::thread::spawn(move || {
            lease_barrier_worker.wait();
            let res = lease(&arts_a, Instant::now() + std::time::Duration::from_secs(5));
            lease_done_worker.store(true, Ordering::Release);
            res
        });
        lease_barrier.wait();
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            !lease_done.load(Ordering::Acquire),
            "lease MUST remain blocked while .cdr-npm-cache.lock is held"
        );
        drop(held_a);
        let active_leases = lease_thread
            .join()
            .unwrap()
            .expect("lease must succeed once lock releases");
        assert!(lease_done.load(Ordering::Acquire));

        // Order B: while main holds `.cdr-npm-cache.lock`, prune thread MUST genuinely block on
        // the same lock, and once released MUST preserve the leased `target` bundle.
        let prune_done = Arc::new(AtomicBool::new(false));
        let prune_done_worker = Arc::clone(&prune_done);
        let prune_barrier = Arc::new(Barrier::new(2));
        let prune_barrier_worker = Arc::clone(&prune_barrier);
        let cache_b = cache.clone();
        let keep_b = keep.clone();
        let held_b =
            acquire_cache_lock(&cache, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        let prune_thread = std::thread::spawn(move || {
            prune_barrier_worker.wait();
            let _lock =
                acquire_cache_lock(&cache_b, Instant::now() + std::time::Duration::from_secs(5))
                    .unwrap();
            prune_old_npm_cache(&cache_b, &keep_b);
            prune_done_worker.store(true, Ordering::Release);
        });
        prune_barrier.wait();
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            !prune_done.load(Ordering::Acquire),
            "prune MUST remain blocked while .cdr-npm-cache.lock is held"
        );
        drop(held_b);
        prune_thread.join().unwrap();
        assert!(prune_done.load(Ordering::Acquire));
        assert!(
            target.join("bin/codex.exe").is_file(),
            "leased bundle must survive serialized prune"
        );
        drop(active_leases);

        // Reverse order: prune owns the lock while a new lease waits for the old bundle.
        let held =
            acquire_cache_lock(&cache, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        let waiting = std::thread::spawn(move || {
            ready.send(()).unwrap();
            lease(
                &target_arts,
                Instant::now() + std::time::Duration::from_secs(5),
            )
        });
        started.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(!waiting.is_finished());
        prune_old_npm_cache(&cache, &keep);
        assert!(!target.exists());
        assert!(!waiting.is_finished());
        drop(held);
        let err = waiting.join().unwrap().unwrap_err();
        assert!(err.to_string().contains("ownership verification"), "{err}");
    }
}
