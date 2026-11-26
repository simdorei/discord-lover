use super::{AgyError, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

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
    pub auto_approve: bool,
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

    #[must_use]
    pub fn default_projects(root: &Path, mirror_db: &Path) -> Vec<Project> {
        let mut projects = Vec::new();
        let mut names = BTreeSet::new();
        let mut seen_cwds = BTreeSet::new();
        let mut push = |raw_name: &str, cwd: PathBuf, projects: &mut Vec<Project>| {
            if projects.len() >= 20 || !cwd.is_absolute() || !cwd.is_dir() {
                return;
            }
            let key = cwd.to_string_lossy().to_lowercase();
            if !seen_cwds.insert(key) {
                return;
            }
            let base = sanitize_project_name(raw_name);
            let mut name = base.clone();
            let mut index = 2usize;
            while !names.insert(name.clone()) {
                let suffix = format!("-{index}");
                let limit = 60usize.saturating_sub(suffix.len());
                let stem: String = base.chars().take(limit).collect();
                name = format!("{stem}{suffix}");
                index += 1;
            }
            projects.push(Project {
                name,
                cwd,
                channel_id: None,
            });
        };
        if mirror_db.is_file()
            && let Ok(db) = rusqlite::Connection::open_with_flags(
                mirror_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            && let Ok(mut stmt) = db.prepare(
                "SELECT project_key, COALESCE(project_name, '') FROM mirror_projects ORDER BY rowid ASC",
            )
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
        {
            for (cwd_raw, label) in rows.flatten() {
                let cwd = PathBuf::from(&cwd_raw);
                let raw_name = if label.trim().is_empty() {
                    cwd.file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("workspace")
                        .to_owned()
                } else {
                    label.trim().to_owned()
                };
                push(&raw_name, cwd, &mut projects);
            }
        }
        if projects.is_empty() {
            let fallback = root
                .canonicalize()
                .or_else(|_| std::path::absolute(root))
                .unwrap_or_else(|_| root.to_owned());
            let name = fallback
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("default")
                .to_owned();
            push(&name, fallback, &mut projects);
        }
        projects
    }

    pub fn discover_default(root: &Path, mirror_db: &Path) -> Result<Self> {
        let executable = Self::discover_executable().ok_or_else(|| {
            AgyError::Invalid(
                "AGY 실행 파일(agy.exe)을 PATH 또는 기본 설치 경로에서 찾지 못했습니다. 트레이의 AGY settings... 에서 지정해 주세요."
                    .into(),
            )
        })?;
        let config = Self {
            executable,
            projects: Self::default_projects(root, mirror_db),
            category_id: None,
            model: None,
            auto_approve: true,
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
        if self.category_id == Some(0) {
            return Err(AgyError::Invalid("AGY category ID must be nonzero".into()));
        }
        let mut ids = BTreeSet::new();
        if !self.executable.is_absolute() || !self.executable.is_file() {
            return Err(AgyError::Invalid(
                "AGY executable must be an existing absolute path".into(),
            ));
        }
        if self.projects.is_empty() || self.projects.len() > 20 {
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

fn sanitize_project_name(raw: &str) -> String {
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
