use super::{AgyError, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Upper bound on configured projects, including live `!project add`s.
pub const MAX_PROJECTS: usize = 20;

/// Values accepted by `session/set_config_option` `thought_level`.
pub const THOUGHT_LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// Base AGY model families offered in `/model` autocomplete alongside tiered IDs.
pub const BASE_MODELS: &[&str] = &[
    "gemini-4-neon",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "gemini-4-hydrogen",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3.8-flash",
];

/// Major AGY model IDs shown by `!model`; other IDs are accepted with a warning.
pub const KNOWN_MODELS: &[&str] = &[
    "gemini-4-neon-xhigh",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "claude-opus-5-5-high",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-low",
    "claude-sonnet-5-5-high",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-low",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-high",
    "gemini-4-carbon-high",
    "gemini-4-argon-high",
    "gemini-pro-orchestrator-neon",
    "gemini-3.8-flash-high",
    "gpt-oss-120b-medium",
];

/// The known sibling of a base or tiered model ID (`…-high` or base → `…-xhigh`), if any.
#[must_use]
pub fn retier(model: &str, level: &str) -> Option<String> {
    if !THOUGHT_LEVELS.contains(&level) {
        return None;
    }
    let base = if BASE_MODELS.contains(&model) {
        model
    } else {
        let (base, tier) = model.rsplit_once('-')?;
        if !THOUGHT_LEVELS.contains(&tier) {
            return None;
        }
        base
    };
    let next = format!("{base}-{level}");
    (next != model && KNOWN_MODELS.contains(&next.as_str())).then_some(next)
}

/// The thinking tier suffix (`"low" | "medium" | "high" | "xhigh"`) of a tiered model ID, if any.
#[must_use]
pub fn model_tier(model: &str) -> Option<&str> {
    let (_, tier) = model.rsplit_once('-')?;
    THOUGHT_LEVELS.contains(&tier).then_some(tier)
}

/// Resolves a base or tiered model name with an optional thinking level.
#[must_use]
pub fn resolve_model(model: &str, level: Option<&str>) -> String {
    if let Some(level) = level
        && let Some(tiered) = retier(model, level)
    {
        return tiered;
    }
    if BASE_MODELS.contains(&model) {
        for fallback in ["high", "medium", "low"] {
            if let Some(tiered) = retier(model, fallback) {
                return tiered;
            }
        }
    }
    model.to_owned()
}

/// Optional local CLI configuration. No bot token or Google credentials live here.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgyConfig {
    pub executable: PathBuf,
    pub projects: Vec<Project>,
    #[serde(default)]
    pub category_id: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thought_level: Option<String>,
    #[serde(default)]
    pub auto_approve: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mcp: Option<super::workspace_mcp::WorkspaceMcp>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub channel_id: Option<u64>,
}

impl AgyConfig {
    #[must_use]
    pub fn discover_executable() -> Option<PathBuf> {
        let candidates = if cfg!(windows) {
            &["agy.exe", "agy.cmd"][..]
        } else {
            &["agy"][..]
        };
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                for name in candidates {
                    let path = dir.join(name);
                    if path.is_absolute() && path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
        for (var, suffix) in [
            ("USERPROFILE", r".gemini\bin\agy.exe"),
            ("LOCALAPPDATA", r"Programs\Antigravity\agy.exe"),
        ] {
            if let Some(base) = std::env::var_os(var) {
                let path = PathBuf::from(base).join(suffix);
                if path.is_absolute() && path.is_file() {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Zero-config AGY is a single general chat project; Codex projects are never imported.
    #[must_use]
    pub fn default_projects(root: &Path) -> Vec<Project> {
        default_projects_in(gemini_home().as_deref(), root)
    }

    pub fn discover_default(root: &Path) -> Result<Self> {
        let executable = Self::discover_executable().ok_or_else(|| {
            AgyError::Invalid(
                "AGY 실행 파일(agy.exe)을 PATH 또는 기본 설치 경로에서 찾지 못했습니다. 트레이의 AGY settings... 에서 지정해 주세요."
                    .into(),
            )
        })?;
        let config = Self {
            executable,
            projects: Self::default_projects(root),
            category_id: None,
            model: None,
            thought_level: None,
            auto_approve: true,
            workspace_mcp: None,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn from_environment(
        environment: &BTreeMap<String, String>,
        root: &Path,
    ) -> Result<Option<Self>> {
        let Some(path) = environment
            .get("DISCORD_AGY_CONFIG")
            .filter(|p| !p.trim().is_empty())
        else {
            return Ok(None);
        };
        let path = root.join(path);
        let settings = Settings::read(&path)?;
        // A path is only a location, never permission to launch the optional CLI.
        Ok(settings.enabled.then_some(settings.config))
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(mcp) = &self.workspace_mcp {
            mcp.validate(&self.projects)?;
        }
        if self.category_id == Some(0) {
            return Err(AgyError::Invalid("AGY category ID must be nonzero".into()));
        }
        let mut ids = BTreeSet::new();
        if !self.executable.is_absolute() || !self.executable.is_file() {
            return Err(AgyError::Invalid(
                "AGY executable must be an existing absolute path".into(),
            ));
        }
        if self.projects.is_empty() || self.projects.len() > MAX_PROJECTS {
            return Err(AgyError::Invalid(
                "AGY requires 1–20 explicitly configured projects".into(),
            ));
        }
        let mut names = BTreeSet::new();
        for project in &self.projects {
            if let Some(id) = project.channel_id
                && (id == 0 || Some(id) == self.category_id || !ids.insert(id))
            {
                return Err(AgyError::Invalid(
                    "AGY project room IDs must be distinct and nonzero".into(),
                ));
            }
            if project.name.is_empty()
                || project.name.len() > 60
                || !project
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                || !names.insert(&project.name)
            {
                return Err(AgyError::Invalid("AGY project names must be unique lowercase letters, numbers or hyphens (1–60 characters)".into()));
            }
            if !project.cwd.is_absolute() || !project.cwd.is_dir() {
                return Err(AgyError::Invalid(format!(
                    "AGY project {} needs an existing absolute workspace path",
                    project.name
                )));
            }
        }
        if self
            .model
            .as_ref()
            .is_some_and(|m| m.trim().is_empty() || m.contains('\0'))
        {
            return Err(AgyError::Invalid(
                "AGY model must be nonempty when specified".into(),
            ));
        }
        if self
            .thought_level
            .as_deref()
            .is_some_and(|level| !THOUGHT_LEVELS.contains(&level))
        {
            return Err(AgyError::Invalid(
                "AGY thought_level must be low, medium, high or xhigh".into(),
            ));
        }
        Ok(())
    }
}

/// Persisted user intent is independent of observed readiness/authentication.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub version: u32,
    pub revision: u64,
    #[serde(default)]
    pub enabled: bool,
    pub config: AgyConfig,
}

impl Settings {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = read_bounded(path)?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        // The unpublished legacy development format never implied persisted On.
        let settings = if value.get("version").is_some() {
            serde_json::from_value::<Self>(value)?
        } else {
            Self {
                version: 1,
                revision: 0,
                enabled: false,
                config: serde_json::from_value(value)?,
            }
        };
        if settings.version != 1 {
            return Err(AgyError::Invalid("Unsupported AGY settings version".into()));
        }
        Ok(settings)
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let parent = path
            .parent()
            .ok_or_else(|| AgyError::Invalid("AGY settings need a parent directory".into()))?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.as_file().sync_all()?;
        #[cfg(windows)]
        if path.try_exists()? {
            cdr_windows_native::copy_file_access_rules(path, file.path())?;
        }
        #[cfg(windows)]
        cdr_windows_native::atomic_replace(file.path(), path)?;
        #[cfg(not(windows))]
        std::fs::rename(file.path(), path)?;
        Ok(())
    }
}

pub(super) fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(128 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 128 * 1024 {
        return Err(AgyError::Invalid("AGY settings exceed 128 KiB".into()));
    }
    Ok(bytes)
}

/// `%USERPROFILE%\.gemini` when the profile path is usable.
fn gemini_home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".gemini"))
}

fn absolute(root: &Path) -> PathBuf {
    root.canonicalize()
        .or_else(|_| std::path::absolute(root))
        .unwrap_or_else(|_| root.to_owned())
}

fn default_projects_in(gemini: Option<&Path>, root: &Path) -> Vec<Project> {
    let cwd = gemini
        .filter(|dir| std::fs::create_dir_all(dir).is_ok())
        .map_or_else(|| absolute(root), Path::to_owned);
    vec![Project {
        name: "gemini".into(),
        cwd,
        channel_id: None,
    }]
}

/// Parent of auto-created project folders: `%USERPROFILE%\.gemini\projects`, else `<root>\.agy-projects`.
#[must_use]
pub fn projects_base(root: &Path) -> PathBuf {
    gemini_home().map_or_else(
        || absolute(root).join(".agy-projects"),
        |g| g.join("projects"),
    )
}

/// Resolves a project folder (omitted → `base/name`, relative → under `base`),
/// refuses traversal, non-disk prefixes and system locations (also through
/// 8.3 aliases, symlinks and junctions), then creates it if missing.
pub fn ensure_project_dir(base: &Path, name: &str, path: Option<&str>) -> Result<PathBuf> {
    use std::path::Component;
    let raw = path.map(str::trim).filter(|p| !p.is_empty());
    let candidate = Path::new(raw.unwrap_or(name));
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(AgyError::Invalid(
            "AGY 프로젝트 경로에 상위 폴더(..)나 현재 폴더(.)를 쓸 수 없습니다.".into(),
        ));
    }
    // `\escaped` and `C:escaped` are not absolute, yet joining them leaves `base`.
    if !candidate.is_absolute()
        && candidate
            .components()
            .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
    {
        return Err(refused(candidate));
    }
    let cwd = if candidate.is_absolute() {
        candidate.to_owned()
    } else {
        base.join(candidate)
    };
    if !cwd.is_absolute() || !plain_disk_path(&cwd) || under_system_root(&cwd) {
        return Err(refused(&cwd));
    }
    // 8.3 aliases, symlinks and junctions only reveal their target on disk.
    if let Some(existing) = cwd.ancestors().find(|a| a.exists())
        && under_system_root(&existing.canonicalize()?)
    {
        return Err(refused(&cwd));
    }
    std::fs::create_dir_all(&cwd)?;
    if under_system_root(&cwd.canonicalize()?) {
        return Err(refused(&cwd));
    }
    Ok(cwd)
}

/// Windows system roots, and their 8.3 aliases, no project may live under.
const SYSTEM_ROOTS: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "progra~1",
    "progra~2",
    "progra~3",
    "progra~4",
    "system volume information",
    "$recycle.bin",
    "recovery",
    "perflogs",
];

fn refused(path: &Path) -> AgyError {
    AgyError::Invalid(format!(
        "AGY 프로젝트 경로로 사용할 수 없는 위치입니다: {}",
        path.display()
    ))
}

/// Only `C:\...`-style paths: no UNC, `\\?\` or `\\.\` prefix, and on Windows
/// no component Win32 would silently strip a trailing dot or space from.
fn plain_disk_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.components().all(|c| match c {
        Component::Prefix(prefix) => matches!(prefix.kind(), Prefix::Disk(_)),
        Component::RootDir => true,
        Component::Normal(part) => {
            let part = part.to_string_lossy();
            !part.is_empty() && !(cfg!(windows) && (part.ends_with('.') || part.ends_with(' ')))
        }
        Component::CurDir | Component::ParentDir => false,
    })
}

/// A drive/filesystem root itself, or anything under a Windows system root.
/// Prefixes (including the `\\?\` that `canonicalize` adds) are skipped.
fn under_system_root(path: &Path) -> bool {
    let first = path.components().find_map(|c| match c {
        std::path::Component::Normal(part) => Some(
            part.to_string_lossy()
                .trim_end_matches(['.', ' '])
                .to_lowercase(),
        ),
        _ => None,
    });
    first.is_none_or(|first| cfg!(windows) && SYSTEM_ROOTS.contains(&first.as_str()))
}

pub(super) fn sanitize_project_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_hyphen = false;
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            Some('-')
        } else {
            None
        };
        if let Some(c) = mapped {
            if c == '-' {
                if !out.is_empty() && !prev_hyphen {
                    out.push('-');
                    prev_hyphen = true;
                }
            } else {
                out.push(c);
                prev_hyphen = false;
            }
        }
        if out.len() >= 55 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "workspace".into()
    } else {
        trimmed.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retier_moves_only_between_known_tiers() {
        assert_eq!(
            retier("gemini-4-neon-high", "xhigh").as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        assert_eq!(
            retier("claude-opus-5-5-high", "low").as_deref(),
            Some("claude-opus-5-5-low")
        );
        // No xhigh Opus exists, untiered IDs stay, and an unchanged tier is no-op.
        assert_eq!(retier("claude-opus-5-5-high", "xhigh"), None);
        assert_eq!(retier("gemini-pro-orchestrator-neon", "high"), None);
        assert_eq!(retier("gemini-4-neon-high", "high"), None);
    }

    #[test]
    fn default_projects_ignore_codex_mirror_and_default_to_gemini() {
        let temp = tempfile::tempdir().unwrap();
        // A populated Codex mirror next to the root must not leak into AGY defaults.
        let codex = temp.path().join("codex-project");
        std::fs::create_dir(&codex).unwrap();
        cdr_store::mapping::upsert_project(
            &temp.path().join("discord_mirror.sqlite"),
            &codex.to_string_lossy(),
            "codex-project",
            90,
            1.0,
            |a, b| a == b,
        )
        .unwrap();
        let gemini = temp.path().join("profile").join(".gemini");
        let projects = default_projects_in(Some(&gemini), temp.path());
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "gemini");
        assert_eq!(projects[0].cwd, gemini);
        assert_eq!(projects[0].channel_id, None);
        assert!(gemini.is_dir(), "missing ~/.gemini is created");
        let fallback = default_projects_in(None, temp.path());
        assert_eq!(fallback[0].name, "gemini");
        assert_eq!(fallback[0].cwd, absolute(temp.path()));
        let live = AgyConfig::default_projects(temp.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].name, "gemini");
        assert!(live[0].cwd.is_absolute() && live[0].cwd.is_dir());
        assert_ne!(live[0].cwd, codex);
    }

    #[test]
    fn ensure_project_dir_creates_missing_folders_and_rejects_unsafe_paths() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("projects");
        let named = ensure_project_dir(&base, "alpha", None).unwrap();
        assert_eq!(named, base.join("alpha"));
        assert!(named.is_dir());
        let nested = ensure_project_dir(&base, "beta", Some("  team/beta  ")).unwrap();
        assert_eq!(nested, base.join("team").join("beta"));
        assert!(nested.is_dir());
        let explicit = temp.path().join("explicit").join("deep");
        assert_eq!(
            ensure_project_dir(&base, "gamma", Some(&explicit.to_string_lossy())).unwrap(),
            explicit
        );
        assert!(explicit.is_dir());
        assert!(ensure_project_dir(&base, "x", Some("../escape")).is_err());
        assert!(ensure_project_dir(&base, "x", Some("a/../../escape")).is_err());
        assert!(!temp.path().join("escape").exists());
        #[cfg(windows)]
        for path in [
            r"C:\",
            r"C:\Windows",
            r"c:\windows\System32\agy",
            r"C:\Program Files",
            r"C:\Program Files (x86)\agy",
            r"C:\ProgramData",
        ] {
            assert!(
                ensure_project_dir(&base, "x", Some(path)).is_err(),
                "{path} must be rejected"
            );
        }
        #[cfg(not(windows))]
        assert!(ensure_project_dir(&base, "x", Some("/")).is_err());
    }

    #[test]
    fn ensure_project_dir_rejects_rooted_prefixed_trailing_and_aliased_system_paths() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("projects");
        for path in [".", "./x", "a/./../b"] {
            assert!(
                ensure_project_dir(&base, "x", Some(path)).is_err(),
                "{path} must be rejected"
            );
        }
        assert!(!base.exists(), "nothing is created for a refused path");
        #[cfg(windows)]
        {
            for path in [
                r"\escaped",
                "/escaped",
                r"C:escaped",
                r"C:\Windows.\agy",
                r"C:\Windows \agy",
                r"C:\Program Files \agy",
                r"C:\PROGRA~1\agy",
                r"C:\progra~2\agy",
                r"C:\PROGRA~3\agy",
                r"C:\$Recycle.Bin\agy",
                r"C:\System Volume Information\agy",
                r"C:\work.\agy",
                r"C:\work \agy",
                r"\\server\share\dir",
                r"\\?\C:\work\agy",
                r"\\?\UNC\server\share\dir",
                r"\\.\pipe\agy",
            ] {
                assert!(
                    ensure_project_dir(&base, "x", Some(path)).is_err(),
                    "{path} must be rejected"
                );
            }
            assert!(!Path::new(r"C:\escaped").exists());
            assert!(!Path::new(r"C:\work").exists());
            // A junction into a system root is caught through its canonical target.
            let link = temp.path().join("sys-link");
            let windir = std::env::var_os("SystemRoot").unwrap();
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(&link)
                .arg(&windir)
                .output()
                .unwrap()
                .status;
            assert!(status.success());
            let through = link.join("agy-project-dir-test");
            assert!(ensure_project_dir(&base, "x", Some(&through.to_string_lossy())).is_err());
            assert!(!Path::new(&windir).join("agy-project-dir-test").exists());
            std::fs::remove_dir(&link).unwrap();
        }
    }
}
