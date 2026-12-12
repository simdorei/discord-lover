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

pub(super) fn observe(
    path: &Path,
    require_host: bool,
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
    if let Some(vendor_root) = super::selection::npm_vendor_root(path)
        && let Some(manifest) = super::discovery::read_npm_vendor_manifest(&vendor_root)
    {
        let resources_dir = vendor_root.join(&manifest.resources_dir);
        for extra in [
            vendor_root.join("codex-package.json"),
            resources_dir.join("codex-command-runner.exe"),
            resources_dir.join("codex-windows-sandbox-setup.exe"),
        ] {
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

pub(super) fn stage_npm_vendor_bundle(
    selection: &super::selection::CodexSelection,
    root: &Path,
    deadline: Instant,
) -> Result<super::selection::CodexSelection, RuntimePathError> {
    if !super::selection::is_npm_vendor_codex(&selection.path) {
        return Ok(selection.clone());
    }
    let vendor_root = super::selection::npm_vendor_root(&selection.path)
        .ok_or_else(|| failed("npm vendor root missing for selected executable"))?;
    let manifest = super::discovery::read_npm_vendor_manifest(&vendor_root)
        .ok_or_else(|| failed("invalid npm codex-package.json manifest"))?;
    let exe_sha = selection
        .artifacts
        .first()
        .map(|artifact| artifact.sha256.as_str())
        .filter(|sha| sha.len() >= 12)
        .ok_or_else(|| failed("npm selection missing verified executable digest"))?;
    let safe_version: String = selection
        .version
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cache_root = root.join(".cdr-codex-npm-cache");
    std::fs::create_dir_all(&cache_root)
        .map_err(|error| failed(format!("cannot create npm runtime cache: {error}")))?;
    let target_dir = cache_root.join(format!("{safe_version}-{}", &exe_sha[..12]));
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

    let artifacts = if let Some(verified) = verify_staged_dir(&target_dir, &expected_rel, deadline) {
        verified
    } else {
        let staging_dir = cache_root.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        if let Err(error) = copy_npm_stage_files(
            &vendor_root,
            &staging_dir,
            &expected_rel,
            manifest.path_dir.as_deref(),
            deadline,
        ) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&staging_dir, &target_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            verify_staged_dir(&target_dir, &expected_rel, deadline).ok_or_else(|| {
                failed(format!(
                    "cannot commit staged npm bundle {}: {error}",
                    target_dir.display()
                ))
            })?
        } else {
            prune_old_npm_cache(&cache_root, &target_dir);
            resolve_staged_artifacts(&target_dir, &expected_rel)?
        }
    };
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
    if !target_dir.is_dir() {
        return None;
    }
    let mut verified = Vec::with_capacity(expected_rel.len());
    for (rel, expected) in expected_rel {
        let dest = target_dir.join(rel);
        let mut file = locked_file(&dest).ok()?;
        let resolved = cdr_windows_native::resolved_file_path(&file).ok()?;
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
    path_dir: Option<&str>,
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
    if let Some(path_dir) = path_dir {
        let rg_rel = PathBuf::from(path_dir).join("rg.exe");
        let rg_src = vendor_root.join(&rg_rel);
        if std::fs::metadata(&rg_src).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            let rg_dst = staging_dir.join(&rg_rel);
            if let Some(parent) = rg_dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&rg_src, &rg_dst);
        }
    }
    Ok(())
}

fn prune_old_npm_cache(cache_root: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    let mut dirs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let path = entry.path();
            path != keep
                && !entry.file_name().to_string_lossy().starts_with(".staging-")
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| {
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok());
            (modified, entry.path())
        })
        .collect();
    dirs.sort_by_key(|right| std::cmp::Reverse(right.0));
    for (_, old_dir) in dirs.into_iter().skip(2) {
        let _ = std::fs::remove_dir_all(old_dir);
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
