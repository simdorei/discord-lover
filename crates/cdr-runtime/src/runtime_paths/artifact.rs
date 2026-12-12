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

fn is_valid_cache_key_format(cache_key: &str) -> bool {
    let Some((version, hex16)) = cache_key.rsplit_once('-') else {
        return false;
    };
    !version.is_empty()
        && version.as_bytes()[0].is_ascii_digit()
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
        .and_then(|slot| slot.parse::<usize>().ok())
        .is_some_and(|slot| (1..=MAX_CORRUPT_FALLBACK_SLOTS).contains(&slot))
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

fn verify_cache_owner_marker(
    dir: &Path,
    expected_kind: &str,
    expected_cache_key: Option<&str>,
) -> bool {
    let Some(actual_name) = dir_entry_name(dir) else {
        return false;
    };
    if is_reparse_point(dir) {
        return false;
    }
    let marker_path = dir.join(NPM_CACHE_MARKER);
    if is_reparse_point(&marker_path) {
        return false;
    }
    let Ok(bytes) = std::fs::read(&marker_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    if val.get("protocol").and_then(serde_json::Value::as_str) != Some(NPM_CACHE_PROTOCOL) {
        return false;
    }
    if val.get("kind").and_then(serde_json::Value::as_str) != Some(expected_kind) {
        return false;
    }
    if val.get("dir_name").and_then(serde_json::Value::as_str) != Some(actual_name.as_str()) {
        return false;
    }
    let Some(cache_key) = val.get("cache_key").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if let Some(expected_key) = expected_cache_key
        && cache_key != expected_key
    {
        return false;
    }
    match expected_kind {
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
    }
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
    let manifest = super::discovery::parse_npm_vendor_manifest_bytes(&bytes).ok()?;
    manifest.version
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

pub(super) fn staged_cache_bundle_dir(exe_path: &Path, root: &Path) -> Option<PathBuf> {
    let canon_cache_root = verified_cache_root(root).ok()?;
    if !super::discovery::path_within_root(&canon_cache_root, exe_path) {
        return None;
    }
    let bin_dir = exe_path.parent()?;
    if !bin_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let bundle_dir = bin_dir.parent()?;
    if bundle_dir
        .parent()
        .is_none_or(|p| !cdr_windows_native::same_resolved_path(p, &canon_cache_root))
    {
        return None;
    }
    verify_cache_owner_marker(bundle_dir, "bundle", None).then(|| bundle_dir.to_owned())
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
    let expected_rel: Vec<(PathBuf, &ArtifactFile)> = selection
        .artifacts
        .iter()
        .map(|artifact| {
            let rel = artifact
                .path
                .strip_prefix(bundle_dir)
                .map_err(|_| failed("pinned staged npm artifact outside bundle root"))?;
            Ok((rel.to_owned(), artifact))
        })
        .collect::<Result<_, RuntimePathError>>()?;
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
        StagedDirStatus::Corrupt => Err(failed(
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
    let expected_rel: Vec<(PathBuf, &ArtifactFile)> = selection
        .artifacts
        .iter()
        .map(|artifact| {
            let rel = artifact
                .path
                .strip_prefix(&vendor_root)
                .map_err(|_| failed("npm artifact path outside vendor root"))?;
            Ok((rel.to_owned(), artifact))
        })
        .collect::<Result<_, RuntimePathError>>()?;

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

enum StagedDirStatus {
    Valid(Vec<ArtifactFile>),
    Corrupt,
    ObservationFailed(RuntimePathError),
}

/// Verifies every expected artifact inside `target_dir` AND rejects any unexpected
/// unobserved helper files left behind in the warm cache (NEW-M3), while strictly
/// distinguishing confirmed corruption from transient I/O or timeout observation failures (NEW-H1).
#[allow(
    clippy::too_many_lines,
    reason = "distinguishes confirmed corruption from observation failures across directory scan and artifact hashing"
)]
fn verify_staged_dir(
    target_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
    deadline: Instant,
) -> StagedDirStatus {
    match std::fs::symlink_metadata(target_dir) {
        Ok(meta) => {
            if !meta.is_dir() || is_reparse_point(target_dir) {
                return StagedDirStatus::Corrupt;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return StagedDirStatus::Corrupt;
        }
        Err(error) => {
            return StagedDirStatus::ObservationFailed(failed(format!(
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
                return StagedDirStatus::ObservationFailed(failed(format!(
                    "cannot enumerate staged npm dir {}: {error}",
                    current.display()
                )));
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return StagedDirStatus::ObservationFailed(failed(format!(
                        "cannot read staged npm entry in {}: {error}",
                        current.display()
                    )));
                }
            };
            let path = entry.path();
            if is_reparse_point(&path) {
                return StagedDirStatus::Corrupt;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) => {
                    return StagedDirStatus::ObservationFailed(failed(format!(
                        "cannot stat staged npm entry {}: {error}",
                        path.display()
                    )));
                }
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let Ok(rel) = path.strip_prefix(target_dir) else {
                    return StagedDirStatus::Corrupt;
                };
                let norm = rel
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase();
                if !expected_norm.contains(&norm) {
                    return StagedDirStatus::Corrupt;
                }
            } else {
                return StagedDirStatus::Corrupt;
            }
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
        // NEW-L1: reclaim expired abandoned staging/corrupt directories strictly verified by
        // UUID name format, matching marker kind/dir_name/cache_key, and exclusive non-use.
        if is_valid_uuid_prefixed_name(&name, ".staging-") {
            let expired = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE);
            if expired
                && verify_cache_owner_marker(&path, "staging", None)
                && !is_bundle_in_use(&path)
            {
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
            if expired
                && verify_cache_owner_marker(&path, "corrupt", None)
                && !is_bundle_in_use(&path)
            {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        // NEW-H1: never delete directories that lack CDR's bound ownership marker or are still in use.
        if !verify_cache_owner_marker(&path, "bundle", None) || is_bundle_in_use(&path) {
            continue;
        }
        let modified = meta.modified().ok();
        owned_bundles.push((modified, path));
    }
    owned_bundles.sort_by_key(|right| std::cmp::Reverse(right.0));
    for (_, old_dir) in owned_bundles.into_iter().skip(2) {
        if verify_cache_owner_marker(&old_dir, "bundle", None) && !is_bundle_in_use(&old_dir) {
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
    // NEW-H1: serialize staged-bundle lease acquisition with staging/pruning using the same
    // `.cdr-npm-cache.lock`, failing closed if a cache path cannot observe/acquire its lock.
    let _cache_lock = if let Some(first) = files.first()
        && let Some(cache_root) = cache_root_for_staged_artifact(&first.path)?
    {
        Some(acquire_cache_lock(&cache_root, deadline)?)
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

    #[test]
    fn prune_deletes_oldest_owned_bundle_while_protecting_forged_notes_and_in_use() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        std::fs::create_dir_all(&cache).unwrap();

        // Positive control: 3 deletable owned bundles besides `keep` so `.skip(2)` MUST delete 1.
        let keep = cache.join("0.177.3-aaaaaaaaaaaaaaaa");
        let b1 = cache.join("0.177.2-bbbbbbbbbbbbbbbb");
        let b2 = cache.join("0.177.1-cccccccccccccccc");
        let b3 = cache.join("0.177.0-eeeeeeeeeeeeeeee");
        let in_use = cache.join("0.176.0-dddddddddddddddd");
        let forged_mismatch = cache.join("user-unrelated-dir");
        let forged_notes = cache.join("notes");
        for (dir, key) in [
            (&b3, "0.177.0-eeeeeeeeeeeeeeee"),
            (&b2, "0.177.1-cccccccccccccccc"),
            (&b1, "0.177.2-bbbbbbbbbbbbbbbb"),
            (&keep, "0.177.3-aaaaaaaaaaaaaaaa"),
            (&in_use, "0.176.0-dddddddddddddddd"),
        ] {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("bin/codex.exe"), b"exe").unwrap();
            write_cache_owner_marker(dir, &dir_entry_name(dir).unwrap(), key, "bundle").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        // Forged marker copied from another directory (dir_name mismatch!).
        std::fs::create_dir_all(&forged_mismatch).unwrap();
        std::fs::write(forged_mismatch.join("important.txt"), b"keep").unwrap();
        write_cache_owner_marker(
            &forged_mismatch,
            "0.177.2-bbbbbbbbbbbbbbbb",
            "0.177.2-bbbbbbbbbbbbbbbb",
            "bundle",
        )
        .unwrap();
        // Forged marker matching its own non-cache-key directory name ("notes") MUST be rejected.
        std::fs::create_dir_all(&forged_notes).unwrap();
        std::fs::write(forged_notes.join("diary.txt"), b"keep").unwrap();
        write_cache_owner_marker(&forged_notes, "notes", "notes", "bundle").unwrap();

        // Hold a real FILE_SHARE_READ lease on `in_use`.
        let _lease = open_locked_file(&in_use.join("bin/codex.exe")).unwrap();
        prune_old_npm_cache(&cache, &keep);

        let surviving_deletables = [&b1, &b2, &b3].iter().filter(|d| d.exists()).count();
        assert_eq!(
            surviving_deletables, 2,
            "positive control: prune must actually delete 1 of the 3 deletable owned bundles"
        );
        assert!(keep.join("bin/codex.exe").is_file());
        assert!(
            forged_mismatch.join("important.txt").is_file(),
            "forged mismatch marker dir must never be deleted"
        );
        assert!(
            forged_notes.join("diary.txt").is_file(),
            "non-cache-key `notes` dir must never be deleted"
        );
        assert!(
            in_use.join("bin/codex.exe").is_file(),
            "in-use bundle must never be deleted"
        );
    }

    #[test]
    fn warm_cache_rejects_unobserved_extra_helper_and_distinguishes_timeout_observation_failure() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        let dir = cache.join("0.177.3-1234567890abcdef");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let exe = dir.join("bin/codex.exe");
        std::fs::write(&exe, b"codex").unwrap();
        let mut f = open_locked_file(&exe).unwrap();
        let art = fingerprint(
            &exe,
            &mut f,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        drop(f);
        let expected = vec![(PathBuf::from("bin/codex.exe"), &art)];
        let actual_key = bundle_cache_key("0.177.3", &expected);
        let exact_dir = cache.join(&actual_key);
        std::fs::rename(&dir, &exact_dir).unwrap();
        let exact_exe = exact_dir.join("bin/codex.exe");
        let mut f2 = open_locked_file(&exact_exe).unwrap();
        let art2 = fingerprint(
            &exact_exe,
            &mut f2,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        drop(f2);
        write_cache_owner_marker(&exact_dir, &actual_key, &actual_key, "bundle").unwrap();
        let expected2 = vec![(PathBuf::from("bin/codex.exe"), &art2)];

        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected2,
                Instant::now() + std::time::Duration::from_secs(5)
            ),
            StagedDirStatus::Valid(_)
        ));
        // Already-expired deadline must return ObservationFailed (NOT Corrupt!).
        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected2,
                Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap()
            ),
            StagedDirStatus::ObservationFailed(_)
        ));
        // Inject an unexpected unobserved helper file -> Corrupt AND pinned staged check rejects!
        std::fs::create_dir_all(exact_dir.join("codex-path")).unwrap();
        std::fs::write(exact_dir.join("codex-path/rg.exe"), b"stale").unwrap();
        assert!(matches!(
            verify_staged_dir(
                &exact_dir,
                &expected2,
                Instant::now() + std::time::Duration::from_secs(5)
            ),
            StagedDirStatus::Corrupt
        ));
        let pinned_selection = super::super::selection::CodexSelection {
            schema_version: 1,
            path: exact_exe,
            source: super::super::PathSource::Environment,
            version: "0.177.3".into(),
            candidates: vec![],
            artifacts: vec![art2],
            is_npm_bundle: true,
        };
        let err = stage_npm_vendor_bundle(
            &pinned_selection,
            root.path(),
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect_err("pinned staged cache bundle with extra helper must be rejected");
        assert!(err.to_string().contains("failed full integrity check"));
    }

    #[test]
    fn concurrent_lease_and_prune_serialize_via_shared_cache_lock() {
        use std::sync::Barrier;

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join(".cdr-codex-npm-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let keep = cache.join("0.177.3-aaaaaaaaaaaaaaaa");
        let b1 = cache.join("0.177.2-bbbbbbbbbbbbbbbb");
        let b2 = cache.join("0.177.1-cccccccccccccccc");
        let target = cache.join("0.176.0-dddddddddddddddd");
        for (dir, key) in [
            (&target, "0.176.0-dddddddddddddddd"),
            (&b2, "0.177.1-cccccccccccccccc"),
            (&b1, "0.177.2-bbbbbbbbbbbbbbbb"),
            (&keep, "0.177.3-aaaaaaaaaaaaaaaa"),
        ] {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("bin/codex.exe"), b"exe-bytes").unwrap();
            write_cache_owner_marker(dir, &dir_entry_name(dir).unwrap(), key, "bundle").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let target_exe = target.join("bin/codex.exe");
        let mut f = open_locked_file(&target_exe).unwrap();
        let art = fingerprint(
            &target_exe,
            &mut f,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        drop(f);

        // Hold the cache lock, let a lease thread queue on the lock while another thread waits
        // at a barrier; release the lock so lease acquires FIRST, then prune runs under lock and
        // MUST preserve the newly-leased target bundle.
        let barrier = Arc::new(Barrier::new(2));
        let b_worker = Arc::clone(&barrier);
        let arts = vec![art];
        let lease_thread = std::thread::spawn(move || {
            b_worker.wait();
            lease(&arts, Instant::now() + std::time::Duration::from_secs(5))
        });
        let held_lock =
            acquire_cache_lock(&cache, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        barrier.wait();
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(held_lock);
        let active_leases = lease_thread
            .join()
            .unwrap()
            .expect("lease must succeed once lock releases");
        let _prune_lock =
            acquire_cache_lock(&cache, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        prune_old_npm_cache(&cache, &keep);
        assert!(
            target_exe.is_file(),
            "newly leased bundle must survive subsequent prune"
        );
        drop(active_leases);
    }
}
