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

fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
}

fn write_cache_owner_marker(dir: &Path, cache_key: &str, kind: &str) -> Result<(), RuntimePathError> {
    let payload = serde_json::json!({
        "protocol": NPM_CACHE_PROTOCOL,
        "kind": kind,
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

fn has_valid_cache_owner_marker(dir: &Path, expected_kind: Option<&str>) -> bool {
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
    expected_kind.is_none_or(|kind| {
        val.get("kind").and_then(serde_json::Value::as_str) == Some(kind)
    })
}

fn is_bundle_in_use(dir: &Path) -> bool {
    let exe = dir.join("bin/codex.exe");
    if !exe.exists() {
        return false;
    }
    // share_mode(0) fails with sharing violation whenever any live runtime/child holds a read lease or executes codex.exe.
    OpenOptions::new().read(true).share_mode(0).open(&exe).is_err()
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

pub(super) fn observe(
    path: &Path,
    require_host: bool,
    is_npm_bundle: bool,
    deadline: Instant,
) -> Result<Vec<ArtifactFile>, RuntimePathError> {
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
    let treat_as_npm = is_npm_bundle
        || super::selection::is_npm_vendor_codex(path)
        || super::selection::npm_vendor_root(path).is_some();
    if treat_as_npm {
        // M1: once classified as an npm bundle, manifest read/observation failure MUST fail closed.
        let vendor_root = super::selection::npm_vendor_root(path)
            .ok_or_else(|| failed(format!("npm vendor root missing for {}", path.display())))?;
        let manifest = super::discovery::read_npm_vendor_manifest(&vendor_root).ok_or_else(|| {
            failed(format!(
                "invalid npm codex-package.json at {}",
                vendor_root.display()
            ))
        })?;
        let resources_dir = vendor_root.join(&manifest.resources_dir);
        let mut extras = vec![
            vendor_root.join("codex-package.json"),
            resources_dir.join("codex-command-runner.exe"),
            resources_dir.join("codex-windows-sandbox-setup.exe"),
        ];
        // NEW-M3: observe, hash, stage, and lease optional rg.exe inside the verified artifact set.
        if let Some(path_dir) = &manifest.path_dir {
            let rg = vendor_root.join(path_dir).join("rg.exe");
            match std::fs::metadata(&rg) {
                Ok(meta) if meta.is_file() && meta.len() > 0 => extras.push(rg),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                other => {
                    return Err(failed(format!(
                        "npm helper artifact observation {}: {other:?}",
                        rg.display()
                    )));
                }
            }
        }
        for extra in extras {
            if !files.iter().any(|existing| existing.path == extra) {
                match std::fs::metadata(&extra) {
                    Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                    other => {
                        return Err(failed(format!(
                            "npm bundle artifact observation {}: {other:?}",
                            extra.display()
                        )));
                    }
                }
                files.push(fingerprint(&extra, &mut locked_file(&extra)?, deadline)?);
            }
        }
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
                rel.to_string_lossy().replace('\\', "/").to_ascii_lowercase(),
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

#[allow(
    clippy::too_many_lines,
    reason = "npm bundle staging serializes cache lock, full-bundle key validation, corruption quarantine, and safe pruning atomically"
)]
pub(super) fn stage_npm_vendor_bundle(
    selection: &super::selection::CodexSelection,
    root: &Path,
    deadline: Instant,
) -> Result<super::selection::CodexSelection, RuntimePathError> {
    let already_staged = selection
        .path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
        .contains("/.cdr-codex-npm-cache/");
    if already_staged
        || !(selection.is_npm_bundle || super::selection::is_npm_vendor_codex(&selection.path))
    {
        return Ok(selection.clone());
    }
    let vendor_root = super::selection::npm_vendor_root(&selection.path)
        .ok_or_else(|| failed("npm vendor root missing for selected executable"))?;
    let _manifest = super::discovery::read_npm_vendor_manifest(&vendor_root)
        .ok_or_else(|| failed("invalid npm codex-package.json manifest"))?;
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

    let canon_root = std::fs::canonicalize(root)
        .map_err(|error| failed(format!("cannot resolve runtime root {}: {error}", root.display())))?;
    let cache_root = canon_root.join(".cdr-codex-npm-cache");
    if cache_root.exists() && is_reparse_point(&cache_root) {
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
    let _cache_lock = acquire_cache_lock(&canon_cache_root, deadline)?;

    let cache_key = bundle_cache_key(&selection.version, &expected_rel);
    let mut target_dir = canon_cache_root.join(&cache_key);

    let artifacts = if !is_reparse_point(&target_dir)
        && has_valid_cache_owner_marker(&target_dir, Some("bundle"))
        && let Some(verified) = verify_staged_dir(&target_dir, &expected_rel, deadline)
    {
        verified
    } else {
        // NEW-M1: if target_dir already exists and is corrupt, quarantine it (only if owned
        // and not a reparse point) or publish to a fresh unique sibling path so rename never wedges.
        if target_dir.exists() {
            if !is_reparse_point(&target_dir)
                && has_valid_cache_owner_marker(&target_dir, Some("bundle"))
                && !is_bundle_in_use(&target_dir)
            {
                let corrupt_dir =
                    canon_cache_root.join(format!(".corrupt-{}", uuid::Uuid::new_v4()));
                if std::fs::rename(&target_dir, &corrupt_dir).is_ok() {
                    let _ = std::fs::remove_dir_all(&corrupt_dir);
                } else {
                    target_dir = canon_cache_root.join(format!(
                        "{cache_key}-{}",
                        &uuid::Uuid::new_v4().simple().to_string()[..8]
                    ));
                }
            } else {
                target_dir = canon_cache_root.join(format!(
                    "{cache_key}-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..8]
                ));
            }
        }
        let staging_dir = canon_cache_root.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&staging_dir)
            .map_err(|error| failed(format!("cannot create npm staging dir: {error}")))?;
        write_cache_owner_marker(&staging_dir, &cache_key, "staging")?;
        if let Err(error) = copy_npm_stage_files(&vendor_root, &staging_dir, &expected_rel, deadline)
        {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
        write_cache_owner_marker(&staging_dir, &cache_key, "bundle")?;
        if let Err(error) = std::fs::rename(&staging_dir, &target_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(failed(format!(
                "cannot commit staged npm bundle {}: {error}",
                target_dir.display()
            )));
        }
        resolve_staged_artifacts(&target_dir, &expected_rel)?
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

fn verify_staged_dir(
    target_dir: &Path,
    expected_rel: &[(PathBuf, &ArtifactFile)],
    deadline: Instant,
) -> Option<Vec<ArtifactFile>> {
    if !target_dir.is_dir() || is_reparse_point(target_dir) {
        return None;
    }
    let mut verified = Vec::with_capacity(expected_rel.len());
    for (rel, expected) in expected_rel {
        let dest = target_dir.join(rel);
        if is_reparse_point(&dest) {
            return None;
        }
        let mut file = locked_file(&dest).ok()?;
        let resolved = cdr_windows_native::resolved_file_path(&file).ok()?;
        if !super::discovery::path_within_root(target_dir, &resolved) {
            return None;
        }
        let actual = fingerprint(&resolved, &mut file, deadline).ok()?;
        if actual.bytes != expected.bytes || actual.sha256 != expected.sha256 {
            return None;
        }
        verified.push(actual);
    }
    Some(verified)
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
                failed(format!(
                    "cannot read npm source {}: {error}",
                    src.display()
                ))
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
        // NEW-L1: reclaim expired abandoned staging/corrupt directories owned by CDR.
        if name.starts_with(".staging-") || name.starts_with(".corrupt-") {
            let expired = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE);
            if expired && has_valid_cache_owner_marker(&path, None) && !is_bundle_in_use(&path) {
                let _ = std::fs::remove_dir_all(&path);
            }
            continue;
        }
        // NEW-H1: never delete directories that lack CDR's verified ownership marker or are still in use.
        if !has_valid_cache_owner_marker(&path, Some("bundle")) || is_bundle_in_use(&path) {
            continue;
        }
        let modified = meta.modified().ok();
        owned_bundles.push((modified, path));
    }
    owned_bundles.sort_by_key(|right| std::cmp::Reverse(right.0));
    for (_, old_dir) in owned_bundles.into_iter().skip(2) {
        if !is_reparse_point(&old_dir) && !is_bundle_in_use(&old_dir) {
            let _ = std::fs::remove_dir_all(old_dir);
        }
    }
}

pub(super) fn lease(
    files: &[ArtifactFile],
    deadline: Instant,
) -> Result<Vec<Arc<File>>, RuntimePathError> {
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
