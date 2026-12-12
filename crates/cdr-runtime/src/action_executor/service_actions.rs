use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cdr_app_server::requests::{list_models, rate_limits};

use super::model_catalog::reserve;
use super::{ActionError, ActionExecutor, ActionResult, immediate};
use crate::queue_runner::TurnBackend;
#[cfg(test)]
#[path = "diagnostic_connected_tests.rs"]
mod connected_tests;

#[derive(Clone, Debug)]
pub struct CodexReloadContext {
    root: PathBuf,
    env_path: PathBuf,
    base_environment: BTreeMap<String, String>,
    process_codex_exe: Option<String>,
    codex_home: PathBuf,
    local_computer_enabled: bool,
}

impl CodexReloadContext {
    #[must_use]
    pub fn new(
        root: PathBuf,
        env_path: PathBuf,
        base_environment: BTreeMap<String, String>,
        codex_home: PathBuf,
        local_computer_enabled: bool,
    ) -> Self {
        Self {
            root,
            env_path,
            base_environment,
            process_codex_exe: std::env::var("CODEX_EXE").ok(),
            codex_home,
            local_computer_enabled,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_process_codex_exe(mut self, value: Option<String>) -> Self {
        self.process_codex_exe = value;
        self
    }

    pub(crate) fn reload_environment(&self) -> Result<BTreeMap<String, String>, ActionError> {
        let mut env = self.base_environment.clone();
        env.retain(|key, _| {
            !key.eq_ignore_ascii_case("CODEX_EXE") && !key.eq_ignore_ascii_case("CODEX_HOME")
        });
        if let Some(process_exe) = &self.process_codex_exe {
            env.insert("CODEX_EXE".into(), process_exe.clone());
        }
        let mut file_env = BTreeMap::new();
        crate::startup::merge_env_file(&mut file_env, &self.env_path)
            .map_err(|error| ActionError::Invalid(error.to_string()))?;
        if let Some((_, value)) = file_env
            .into_iter()
            .find(|(key, _)| key.trim_start_matches('\u{feff}').eq_ignore_ascii_case("CODEX_EXE"))
        {
            env.insert("CODEX_EXE".into(), value);
        }
        env.insert(
            "CODEX_HOME".into(),
            self.codex_home.to_string_lossy().into_owned(),
        );
        Ok(env)
    }

    fn discover_app_server_config(
        &self,
    ) -> Result<(cdr_app_server::AppServerConfig, crate::runtime_paths::RuntimePaths), ActionError>
    {
        let environment = self.reload_environment()?;
        let deadline = std::time::Instant::now() + cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
        let mut paths = crate::runtime_paths::RuntimePaths::discover(
            &environment,
            &self.root,
            deadline,
            std::time::Duration::from_secs(8),
        )
        .map_err(|error| ActionError::Invalid(format!("Codex 재탐색 실패: {error}")))?;
        paths.codex_home.clone_from(&self.codex_home);
        let config = crate::discord_runtime::build_app_server_config(
            &mut paths,
            &environment,
            &self.root,
            deadline,
            self.local_computer_enabled,
        )
        .map_err(|error| ActionError::Invalid(format!("Codex 설정 구성 실패: {error}")))?;
        Ok((config, paths))
    }
}

#[cfg(windows)]
fn same_normalized_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .replace('\\', "/")
        .eq_ignore_ascii_case(&right.to_string_lossy().replace('\\', "/"))
}

impl<B: TurnBackend> ActionExecutor<B> {
    pub(super) async fn doctor(&self) -> Result<ActionResult, ActionError> {
        let text = crate::diagnostic_report::report(crate::diagnostic_report::Paths {
            state: self.state_db.clone(),
            mirror: self.mirror_db.clone(),
            bridge: self.bridge_state.path().to_owned(),
        })
        .await
        .map_err(ActionError::Invalid)?;
        let lifecycle = if let Some(server) = &self.server {
            format!("{:?}", server.lifecycle_snapshot().await)
        } else {
            "미확인: app-server 연결 없음".into()
        };
        let text = format!(
            "{text}\napp_server: {lifecycle}\nruntime_pid: {}",
            std::process::id()
        );
        #[cfg(windows)]
        let mut text = text;
        #[cfg(windows)]
        if let Some(server) = &self.server
            && let Some(selection) = self.current_codex_selection(server)
        {
            let snapshot = server.lifecycle_snapshot().await;
            let observed = snapshot.process_id.and_then(|pid| {
                cdr_windows_native::query_live_process_metadata(pid)
                    .ok()
                    .flatten()
            });
            if snapshot.healthy
                && observed
                    .as_ref()
                    .is_some_and(|process| same_normalized_path(&process.executable_path, &selection.path))
            {
                use std::fmt::Write;
                let _ = write!(
                    text,
                    "\ncodex_cli: {} ({:?})\ncodex_path: {}\ncodex_tools: NOT_CHECKED (local-tools-v1; this running instance)",
                    selection.version,
                    selection.source,
                    selection.path.display()
                );
            } else {
                text.push_str("\ncodex_cli: UNVERIFIED\ncodex_tools: NOT_CHECKED");
            }
        }
        Ok(immediate(text))
    }

    pub(super) async fn settings_options(
        &self,
        channel_id: u64,
        reference: Option<&str>,
        field: Option<&str>,
    ) -> Result<ActionResult, ActionError> {
        tokio::time::timeout(
            self.app_server_resume_timeout
                .min(std::time::Duration::from_secs(8)),
            self.settings_options_inner(channel_id, reference, field),
        )
        .await
        .map_err(|_| {
            ActionError::Invalid(
                "settings options timed out while waiting for the server; lookup cancelled".into(),
            )
        })?
    }

    async fn settings_options_inner(
        &self,
        channel_id: u64,
        reference: Option<&str>,
        field: Option<&str>,
    ) -> Result<ActionResult, ActionError> {
        let target = if reference.is_some() || matches!(field, Some("effort" | "reasoning")) {
            Some(self.resolve_thread(channel_id, reference)?)
        } else {
            None
        };
        let server = self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        let generation = server.generation();
        super::settings_action::ready(server, generation).await?;
        let mut catalog = server.execute(list_models(), Some(generation)).await?;
        self.update_autocomplete_from_catalog(&catalog);
        let mut reserve_listed = false;
        // Optional quota discovery must not turn an unavailable Reserve read into a normal-model outage.
        if matches!(field, None | Some("model"))
            && let Ok(Ok(rates)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                server.execute(rate_limits(), Some(generation)),
            )
            .await
            && let Ok(extended) = reserve::catalog(&catalog, &rates)
        {
            catalog = extended;
            reserve_listed = true;
        }
        let mut text = if let Some(target) = &target {
            if matches!(field, Some("effort" | "reasoning")) {
                let observation = server.observed_thread_settings(&target.id, generation)?;
                let (model, source) = if let Some((_, value)) = &observation {
                    (
                        value
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .ok_or_else(|| {
                                ActionError::Invalid(
                                    "observed model is malformed; no effort options confirmed"
                                        .into(),
                                )
                            })?,
                        "마지막 서버 확인 모델",
                    )
                } else {
                    (
                        target.model.as_str(),
                        "마지막 저장 모델 · 현재 실행값 미확인",
                    )
                };
                if model == reserve::MODEL {
                    let rates = server.execute(rate_limits(), Some(generation)).await?;
                    catalog = reserve::catalog(&catalog, &rates)?;
                }
                format!(
                    "대화: {}\n{source}: {model}\n{}",
                    target.id,
                    super::model_catalog::effort_options(&catalog, model)?
                )
            } else {
                format!(
                    "대화: {}\n{}",
                    target.id,
                    super::model_catalog::options(&catalog, field)?
                )
            }
        } else {
            super::model_catalog::options(&catalog, field)?
        };
        if reserve_listed {
            text.push_str("\nLuna Reserve: !settings --model reserve (gpt-reserve, standard; 일반 Luna와 별도)");
        }
        super::settings_action::ready(server, generation).await?;
        if reference.is_none()
            && let Some(target) = target
            && self.target(channel_id)?.0 != target.id
        {
            return Err(ActionError::Invalid(
                "settings option target changed".into(),
            ));
        }
        Ok(immediate(text))
    }

    pub(super) async fn restart_codex(&self) -> Result<ActionResult, ActionError> {
        let server = self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        let Some(reload) = &self.codex_reload else {
            let restarted = server.force_restart_if_quiescent().await?;
            return Ok(immediate(if restarted {
                "Resident Codex app-server restarted.".to_owned()
            } else {
                "Codex app-server restart is pending until active turns and approvals finish."
                    .to_owned()
            }));
        };
        let reload = Arc::clone(reload);
        let (config, paths) = tokio::task::spawn_blocking(move || reload.discover_app_server_config())
            .await
            .map_err(|error| ActionError::Invalid(format!("Codex 재탐색 작업 실패: {error}")))??;
        let summary = format_codex_target(&paths);
        #[cfg(windows)]
        self.record_codex_reload_snapshot(server, &paths);
        let restarted = server
            .force_restart_with_config_if_quiescent(config)
            .await?;
        if restarted {
            self.refresh_autocomplete_best_effort(server).await;
            Ok(immediate(format!(
                "Resident Codex app-server restarted.\n{summary}"
            )))
        } else {
            Ok(immediate(format!(
                "Codex app-server restart is pending until active turns and approvals finish.\nstaged {summary}"
            )))
        }
    }

    fn update_autocomplete_from_catalog(&self, catalog: &serde_json::Value) {
        if let Some(autocomplete) = &self.autocomplete
            && let Ok(mut guard) = autocomplete.write()
        {
            *guard = Arc::new(
                crate::discord_dispatch::AutocompleteCatalog::from_model_list(catalog),
            );
        }
    }

    async fn refresh_autocomplete_best_effort(&self, server: &cdr_app_server::ResidentAppServer) {
        if self.autocomplete.is_none() {
            return;
        }
        let generation = server.generation();
        if let Ok(Ok(catalog)) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            server.execute(list_models(), Some(generation)),
        )
        .await
        {
            self.update_autocomplete_from_catalog(&catalog);
        }
    }

    #[cfg(windows)]
    fn current_codex_selection(
        &self,
        server: &cdr_app_server::ResidentAppServer,
    ) -> Option<crate::runtime_paths::selection::CodexSelection> {
        let active_exe = server.current_executable();
        let guard = self.codex_selections.lock().ok()?;
        guard
            .iter()
            .rev()
            .find(|selection| same_normalized_path(&selection.path, &active_exe))
            .cloned()
            .or_else(|| (guard.len() == 1).then(|| guard[0].clone()))
    }

    #[cfg(windows)]
    fn record_codex_reload_snapshot(
        &self,
        server: &cdr_app_server::ResidentAppServer,
        paths: &crate::runtime_paths::RuntimePaths,
    ) {
        let active_exe = server.current_executable();
        if let Some(selection) = &paths.codex_selection
            && let Ok(mut guard) = self.codex_selections.lock()
        {
            guard.retain(|item| !same_normalized_path(&item.path, &selection.path));
            guard.push(selection.clone());
            trim_keeping_active(&mut guard, &active_exe, |item| &item.path);
        }
        if let Ok(mut guard) = self.runtime_paths_snapshots.lock() {
            guard.retain(|item| !same_normalized_path(&item.codex_exe, &paths.codex_exe));
            guard.push(paths.clone());
            trim_keeping_active(&mut guard, &active_exe, |item| &item.codex_exe);
        }
    }

    #[cfg(windows)]
    pub(crate) async fn refresh_codex_receipt_best_effort(
        &self,
        server: &cdr_app_server::ResidentAppServer,
    ) {
        let active_exe = server.current_executable();
        let snapshot = self.runtime_paths_snapshots.lock().ok().and_then(|guard| {
            guard
                .iter()
                .rev()
                .find(|item| same_normalized_path(&item.codex_exe, &active_exe))
                .cloned()
        });
        let Some(paths) = snapshot else {
            return;
        };
        let deadline = std::time::Instant::now() + cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
        if let Err(error) =
            crate::runtime_paths::receipt::write_best_effort(&paths, server, deadline).await
        {
            eprintln!("codex_selection_receipt_refresh_failed: {error}");
        }
    }

    pub(super) fn force_restart_codex() -> Result<ActionResult, ActionError> {
        #[cfg(windows)]
        {
            let executable = std::env::current_exe()?;
            let root = std::env::current_dir()?;
            if executable.canonicalize()?
                != root.join("target/release/cdr-runtime.exe").canonicalize()?
            {
                return Err(ActionError::Invalid(
                    "force restart is only supported for this installed Windows bridge".into(),
                ));
            }
            let identity = cdr_windows_native::current_process_identity()
                .map_err(|error| ActionError::Invalid(error.to_string()))?;
            drop(spawn_force_restart(&root, &identity)?);
            Ok(immediate(
                "강제 재시작을 요청했습니다. 진행 중인 작업과 승인 대기를 중단하고 봇·앱서버를 다시 시작합니다.",
            ))
        }
        #[cfg(not(windows))]
        Err(ActionError::Invalid(
            "force restart is currently supported only on Windows".into(),
        ))
    }

    pub(super) async fn resources(&self) -> Result<ActionResult, ActionError> {
        let lifecycle = if let Some(server) = &self.server {
            format!("{:?}", server.lifecycle_snapshot().await)
        } else {
            "unavailable".into()
        };
        let path = self
            .state_db
            .parent()
            .ok_or_else(|| ActionError::Invalid("resource disk path has no parent".into()))?
            .to_owned();
        let host = crate::resource_report::report(path)
            .await
            .map_err(ActionError::Invalid)?;
        let runners = crate::diagnostic_report::queue_report(self.mirror_db.clone())
            .await
            .unwrap_or_else(|error| format!("runner 조회 실패: {error}"));
        Ok(immediate(format!(
            "Rust runtime resources\nruntime_pid: {}\napp_server: {lifecycle}\n{host}\n{runners}",
            std::process::id()
        )))
    }

    pub(super) async fn host_reboot(&self) -> Result<ActionResult, ActionError> {
        if !self.host_commands {
            return Err(ActionError::Invalid(
                "host commands are disabled by DISCORD_ENABLE_HOST_COMMANDS".into(),
            ));
        }
        if !cfg!(windows) {
            return Err(ActionError::Invalid(
                "host reboot is currently supported only on Windows".into(),
            ));
        }
        let status = tokio::process::Command::new("shutdown.exe")
            .args([
                "/r",
                "/t",
                "5",
                "/c",
                "Codex Discord Remote requested restart",
            ])
            .status()
            .await?;
        if !status.success() {
            return Err(ActionError::Invalid(format!(
                "shutdown.exe returned {status}"
            )));
        }
        Ok(immediate("Windows host restart scheduled in 5 seconds."))
    }
}

fn format_codex_target(paths: &crate::runtime_paths::RuntimePaths) -> String {
    #[cfg(windows)]
    if let Some(selection) = &paths.codex_selection {
        return format!(
            "codex_cli: {} ({:?})\ncodex_path: {}",
            selection.version,
            selection.source,
            selection.path.display()
        );
    }
    format!(
        "codex_source: {:?}\ncodex_path: {}",
        paths.codex_exe_source,
        paths.codex_exe.display()
    )
}

#[cfg(windows)]
fn trim_keeping_active<T>(items: &mut Vec<T>, active_exe: &Path, path_of: impl Fn(&T) -> &Path) {
    const MAX_ENTRIES: usize = 4;
    while items.len() > MAX_ENTRIES {
        if let Some(index) = items
            .iter()
            .position(|item| !same_normalized_path(path_of(item), active_exe))
        {
            items.remove(index);
        } else {
            items.remove(0);
        }
    }
}

#[cfg(windows)]
fn spawn_force_restart(
    root: &std::path::Path,
    identity: &str,
) -> Result<std::process::Child, ActionError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let script = root.join("codex-discord-rust-restart.ps1");
    if !script.is_file() {
        return Err(ActionError::Invalid(
            "force restart controller is missing".into(),
        ));
    }
    // The script binds this exact process, then hands off via Windows to escape
    // the runtime's job tree. No app-server request or graceful drain is awaited.
    let child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(script)
        .arg("-RepoRoot")
        .arg(root)
        .arg("-Force")
        .arg("-ExpectedBotIdentity")
        .arg(identity)
        .current_dir(root)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(child)
}

#[cfg(all(test, windows))]
mod force_tests {
    #[test]
    fn force_launch_passes_exact_identity_without_an_app_server_or_queue_wait() {
        let root = tempfile::Builder::new()
            .prefix("cdr force command ")
            .tempdir()
            .unwrap();
        std::fs::write(root.path().join("codex-discord-rust-restart.ps1"), r"
param($RepoRoot,[switch]$Force,$ExpectedBotIdentity)
$ErrorActionPreference='Stop'
[IO.File]::WriteAllText((Join-Path $RepoRoot 'received.json'),(@{root=$RepoRoot;force=[bool]$Force;identity=$ExpectedBotIdentity}|ConvertTo-Json -Compress))
").unwrap();
        let identity = cdr_windows_native::current_process_identity().unwrap();
        let mut child = super::spawn_force_restart(root.path(), &identity).unwrap();
        let receipt = root.path().join("received.json");
        // Only this disposable controller's startup is awaited. The production
        // caller drops its process handle immediately and never waits for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "fixture controller failed: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fixture controller did not finish startup before the deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let received: serde_json::Value =
            serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
        assert_eq!(received["identity"], identity);
        assert_eq!(received["root"], root.path().to_str().unwrap());
        assert_eq!(received["force"], true);
    }
}

#[cfg(test)]
mod reload_tests {
    use std::collections::BTreeMap;

    use super::CodexReloadContext;

    #[test]
    fn reload_environment_picks_up_codex_exe_changes_and_preserves_codex_home() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let codex_home = dir.path().join("home");
        std::fs::write(
            &env_path,
            "CODEX_EXE=C:\\new\\codex.exe\nCODEX_HOME=C:\\mutated\\home\nDISCORD_BOT_TOKEN=mutated\n",
        )
        .unwrap();

        let base = BTreeMap::from([
            ("CODEX_EXE".to_owned(), "auto".to_owned()),
            ("CODEX_HOME".to_owned(), codex_home.display().to_string()),
            ("DISCORD_BOT_TOKEN".to_owned(), "original".to_owned()),
        ]);
        let ctx = CodexReloadContext::new(
            dir.path().to_owned(),
            env_path.clone(),
            base,
            codex_home.clone(),
            false,
        )
        .with_process_codex_exe(Some("C:\\proc\\codex.exe".to_owned()));

        let reloaded = ctx.reload_environment().unwrap();
        assert_eq!(
            reloaded.get("CODEX_EXE").map(String::as_str),
            Some("C:\\new\\codex.exe")
        );
        assert_eq!(
            reloaded.get("CODEX_HOME").map(String::as_str),
            Some(codex_home.to_string_lossy().as_ref())
        );
        assert_eq!(
            reloaded.get("DISCORD_BOT_TOKEN").map(String::as_str),
            Some("original")
        );

        std::fs::write(&env_path, "CODEX_EXE=\n").unwrap();
        let cleared = ctx.reload_environment().unwrap();
        assert_eq!(cleared.get("CODEX_EXE").map(String::as_str), Some(""));

        std::fs::write(&env_path, "DISCORD_BOT_TOKEN=other\n").unwrap();
        let fallback_process = ctx.reload_environment().unwrap();
        assert_eq!(
            fallback_process.get("CODEX_EXE").map(String::as_str),
            Some("C:\\proc\\codex.exe")
        );

        let no_process = ctx.with_process_codex_exe(None);
        let absent = no_process.reload_environment().unwrap();
        assert!(!absent.contains_key("CODEX_EXE"));
    }
}
