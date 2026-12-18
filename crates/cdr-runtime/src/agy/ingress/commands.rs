//! Read-only status, listing, archive, telemetry, runner, and doctor commands for AGY rooms.
use crate::agy::{AgyRuntime, Result, Room, progress, store, telemetry};
use std::fmt::Write;

impl AgyRuntime {
    pub(super) fn project_list(&self) -> Result<String> {
        let mut text = String::from("AGY 프로젝트 목록");
        for project in self.config()?.projects {
            let room = self
                .rooms
                .project(&project.name)?
                .map_or_else(|| "채널 없음".to_owned(), |id| format!("<#{id}>"));
            let _ = write!(
                text,
                "\n- {} · {room} · {}",
                project.name,
                project.cwd.display()
            );
        }
        Ok(text)
    }

    pub(super) async fn status(&self, channel: u64) -> Result<String> {
        let running = self
            .active()?
            .values()
            .any(|a| a.origin == channel || a.target == Some(channel));
        let mut text = if let Some(session) = self.store.session(channel).await? {
            let mut text = format!(
                "AGY · {}\n대화: {}\n작업 폴더: {}",
                if running { "실행 중" } else { "대기 중" },
                session
                    .conversation
                    .as_deref()
                    .unwrap_or("아직 시작하지 않음"),
                session.cwd.display()
            );
            if session.blocked {
                text.push_str("\n이전 실행의 대화 번호를 확인할 수 없어 이 대화의 재실행을 보류했습니다. !new 질문 을 사용해 주세요.");
            }
            text
        } else {
            format!(
                "AGY 프로젝트 채널 · {}",
                if running {
                    "실행 중"
                } else {
                    "질문을 보내면 새 대화를 만듭니다."
                }
            )
        };
        if let Some((state, result)) = self.store.last_result(channel).await? {
            let _ = write!(text, "\n마지막 상태: {state}");
            if matches!(
                state.as_str(),
                "failed"
                    | "interrupted"
                    | "delivery_pending"
                    | "delivery_failed"
                    | "delivery_uncertain"
                    | "stopped"
            ) {
                let safe_result = progress::redact_sensitive_text(&result);
                let _ = write!(text, "\n{safe_result}");
            }
        }
        Ok(text)
    }

    pub(super) async fn list_sessions(&self, limit: u32, archived: bool) -> Result<String> {
        let mut sessions: Vec<_> = self
            .store
            .sessions()
            .await?
            .into_iter()
            .filter(|s| s.archived == archived)
            .collect();
        sessions.reverse();
        let active_channels: Vec<(u64, Option<u64>)> = self
            .active()?
            .values()
            .map(|a| (a.origin, a.target))
            .collect();
        let config = self.config()?;
        let label = if archived {
            "AGY 보관된 대화 목록"
        } else {
            "AGY 대화 목록"
        };
        let mut text = format!(
            "{label} (최근 {}개 / 전체 {}개)",
            sessions.len().min(limit as usize),
            sessions.len()
        );
        if sessions.is_empty() {
            if archived {
                text.push_str(
                    "\n보관된 AGY 대화가 없습니다. 대화 스레드에서 !archive 로 보관할 수 있습니다.",
                );
            } else {
                text.push_str("\n아직 생성된 AGY 대화가 없습니다. 프로젝트 채널에 질문을 보내면 새 대화가 만들어집니다.");
            }
            return Ok(text);
        }
        for session in sessions.into_iter().take(limit as usize) {
            let running = active_channels
                .iter()
                .any(|(o, t)| *o == session.channel || *t == Some(session.channel));
            let state = if running {
                "실행 중"
            } else if session.blocked {
                "보류됨"
            } else if session.archived {
                "보관됨"
            } else {
                "대기 중"
            };
            let (model, level) = store::resolve_effective_settings(&session, &config);
            let model = progress::label(model.as_deref(), level.as_deref());
            let conv = session.conversation.as_deref().unwrap_or("시작 전");
            let _ = write!(
                text,
                "\n- <#{}> · {} · {state} · {model} · {conv}",
                session.channel, session.project
            );
        }
        Ok(text)
    }

    pub(super) async fn set_archived(
        &self,
        channel: u64,
        room: &Room,
        archived: bool,
    ) -> Result<String> {
        if !matches!(room, Room::Session(_)) {
            return Ok("AGY 대화 스레드 안에서만 !archive / !resume 을 실행할 수 있습니다.".into());
        }
        if archived
            && self
                .active()?
                .values()
                .any(|a| a.origin == channel || a.target == Some(channel))
        {
            return Ok(
                "현재 실행 중인 AGY 작업이 있습니다. 완료 후 또는 !stop 으로 중단한 뒤 !archive 를 실행해 주세요."
                    .into(),
            );
        }
        self.store.set_session_archived(channel, archived).await?;
        let mut discord_note = String::new();
        if let Ok(Some(remote_channel)) = self.remote.channel(channel).await
            && remote_channel.kind.is_thread()
            && remote_channel.archived != archived
            && let Err(error) = self
                .remote
                .update(
                    &remote_channel,
                    &remote_channel.name,
                    remote_channel.topic.as_deref(),
                    archived,
                )
                .await
        {
            let _ = write!(discord_note, " (Discord 스레드 상태 반영 실패: {error})");
        }
        Ok(if archived {
            format!(
                "AGY 대화를 보관(archive) 처리했습니다. /archived_list 로 조회하거나 메시지를 보내 다시 이어갈 수 있습니다.{discord_note}"
            )
        } else {
            format!("AGY 대화 보관을 해제했습니다.{discord_note}")
        })
    }

    pub(super) async fn usage(&self, days: u32) -> Result<String> {
        let config = self.config()?;
        let session_count = self.store.sessions().await?.len();
        let today = chrono::Utc::now().date_naive();
        telemetry::run_bounded(move || {
            telemetry::format_usage(
                telemetry::brain_root().as_deref(),
                Some(config.executable.as_path()),
                days,
                session_count,
                config.model.as_deref(),
                config.thought_level.as_deref(),
                today,
            )
        })
        .await
    }

    pub(super) async fn context(
        &self,
        channel: u64,
        room: &Room,
        all_threads: bool,
        limit: u32,
    ) -> Result<String> {
        let config = self.config()?;
        let sessions = if !all_threads && matches!(room, Room::Session(_)) {
            self.store.session(channel).await?.into_iter().collect()
        } else {
            let mut all = self.store.sessions().await?;
            all.reverse();
            all.truncate(limit.clamp(1, 30) as usize);
            all
        };
        let now = chrono::Utc::now();
        telemetry::run_bounded(move || {
            telemetry::format_context(telemetry::brain_root().as_deref(), &sessions, &config, now)
        })
        .await
    }

    pub(super) async fn runners(&self) -> Result<String> {
        let active_rows: Vec<(String, u64, Option<u64>, bool, bool)> = self
            .active()?
            .iter()
            .map(|(id, a)| {
                (
                    id.clone(),
                    a.origin,
                    a.target,
                    a.steerable,
                    a.steer.is_some(),
                )
            })
            .collect();
        let counts = self.store.request_counts().await?;
        let acp_alive = self.processes.acp_running();
        let mut text = format!(
            "AGY runners\nactive_jobs: {}\nacp_server: {}",
            active_rows.len(),
            if acp_alive {
                "running (persistent stdio)"
            } else {
                "idle (starts on next prompt)"
            }
        );
        for (id, origin, target, steerable, has_steer) in &active_rows {
            let room = target.unwrap_or(*origin);
            let _ = write!(
                text,
                "\n- {id} · <#{room}> · steerable={steerable} · pending_steer={has_steer}"
            );
        }
        if !counts.is_empty() {
            text.push_str("\nrequest_history:");
            for (state, count) in counts {
                let _ = write!(text, "\n- {state}: {count}");
            }
        }
        Ok(text)
    }

    pub(super) async fn doctor(&self) -> Result<String> {
        let config = self.config()?;
        let exe_ok = config.executable.is_absolute() && config.executable.is_file();
        let acp_alive = self.processes.acp_running();
        let sessions = self.store.sessions().await?;
        let blocked = sessions.iter().filter(|s| s.blocked).count();
        let active_count = self.active()?.len();
        let mut text = format!(
            "AGY doctor\nruntime_pid: {}\nagy_executable: {} ({})\nacp_server: {}\ndefault_model: {}\nthought_level: {}\nauto_approve: {}\nactive_turns: {}\nsessions: {} (blocked: {})\nprojects ({}):",
            std::process::id(),
            config.executable.display(),
            if exe_ok { "OK" } else { "MISSING" },
            if acp_alive {
                "running (persistent stdio)"
            } else {
                "idle (spawns on demand)"
            },
            config.model.as_deref().unwrap_or("AGY CLI 기본"),
            config.thought_level.as_deref().unwrap_or("기본"),
            config.auto_approve,
            active_count,
            sessions.len(),
            blocked,
            config.projects.len()
        );
        for project in &config.projects {
            let dir_ok = project.cwd.is_absolute() && project.cwd.is_dir();
            let room = self
                .rooms
                .project(&project.name)?
                .map_or_else(|| "채널 미연결".to_owned(), |id| format!("<#{id}>"));
            let _ = write!(
                text,
                "\n- {} · {room} · {} ({})",
                project.name,
                project.cwd.display(),
                if dir_ok { "OK" } else { "MISSING" }
            );
        }
        Ok(text)
    }
}
