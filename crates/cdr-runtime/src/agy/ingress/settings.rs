//! `!model` / `!thinking`: inside a thread only that thread's `sessions` row
//! changes; in a project room only the global `codex-agy.json` default changes.
use super::{MODEL_USAGE, THINKING_USAGE};
use crate::agy::{
    AgyError, AgyRuntime, Result, Room,
    config::{self, AgyConfig},
    models::ModelSnapshot,
    store::Session,
};
use std::fmt::Write;

/// `(model, thought_level)` a thread actually runs with. A tiered thread model
/// (`…-xhigh`) carries its own effort, so a different global level never overrides it.
pub(in crate::agy) fn resolve_effective_settings(
    session: &Session,
    config: &AgyConfig,
) -> (Option<String>, Option<String>) {
    let model = session.model.clone().or_else(|| config.model.clone());
    let level = session
        .thought_level
        .clone()
        .or_else(|| {
            session
                .model
                .as_deref()
                .and_then(config::embedded_tier)
                .map(str::to_owned)
        })
        .or_else(|| config.thought_level.clone());
    (model, level)
}

impl AgyRuntime {
    async fn catalog(&self, config: &AgyConfig) -> ModelSnapshot {
        let snapshot = self.models.snapshot();
        if snapshot.is_empty() {
            self.models.ensure_fresh(&config.executable, false).await.0
        } else {
            snapshot
        }
    }

    /// The thread's row inside a conversation; `None` in a project room.
    async fn thread_session(&self, channel: u64, room: &Room) -> Result<Option<Session>> {
        if !matches!(room, Room::Session(_)) {
            return Ok(None);
        }
        self.store
            .session(channel)
            .await?
            .ok_or_else(|| AgyError::Invalid("AGY session missing".into()))
            .map(Some)
    }

    async fn scope_lines(
        &self,
        text: &mut String,
        channel: u64,
        room: &Room,
        config: &AgyConfig,
    ) -> Result<()> {
        if let Some(session) = self.thread_session(channel, room).await? {
            let thread = if session.model.is_none() && session.thought_level.is_none() {
                "전역 설정 사용".to_owned()
            } else {
                let level = session.thought_level.as_deref().map_or_else(
                    || {
                        session
                            .model
                            .as_deref()
                            .and_then(config::embedded_tier)
                            .map_or_else(
                                || "전역 설정".to_owned(),
                                |tier| format!("{tier} (모델 기본)"),
                            )
                    },
                    str::to_owned,
                );
                format!(
                    "{} · 추론 {level}",
                    session.model.as_deref().unwrap_or("전역 설정"),
                )
            };
            let _ = write!(text, "\n- 이 스레드: {thread}");
        }
        let _ = write!(
            text,
            "\n- 전역 기본: {} · 추론 {}",
            config.model.as_deref().unwrap_or("AGY CLI 기본"),
            config.thought_level.as_deref().unwrap_or("기본")
        );
        Ok(())
    }

    pub(super) async fn model_view(
        &self,
        channel: u64,
        room: &Room,
        refresh: bool,
    ) -> Result<String> {
        let config = self.config()?;
        let (snapshot, fetch_error) = self.models.ensure_fresh(&config.executable, refresh).await;
        let mut text = String::from("AGY 모델 설정");
        self.scope_lines(&mut text, channel, room, &config).await?;
        if snapshot.is_empty() {
            let detail = fetch_error.unwrap_or_else(|| "모델 목록이 비어 있습니다.".into());
            let _ = write!(
                text,
                "\n⚠️ 사용 가능한 모델 목록을 조회하지 못했습니다({detail}). 모델 ID를 직접 입력해 설정할 수 있습니다."
            );
        } else {
            let _ = write!(
                text,
                "\n사용 가능한 모델 (동적 조회 · {}개):",
                snapshot.models.len()
            );
            for entry in &snapshot.models {
                let _ = write!(text, "\n- {}", entry.id);
            }
            if let Some(error) = fetch_error {
                let _ = write!(text, "\n⚠️ 최신 목록 갱신 실패(이전 캐시 표시): {error}");
            }
        }
        let _ = write!(text, "\n{MODEL_USAGE} · {THINKING_USAGE}");
        Ok(text)
    }

    pub(super) async fn thinking_view(&self, channel: u64, room: &Room) -> Result<String> {
        let config = self.config()?;
        let mut text = String::from("AGY 추론 수준");
        self.scope_lines(&mut text, channel, room, &config).await?;
        let _ = write!(text, "\n{THINKING_USAGE}");
        Ok(text)
    }

    /// Inside a thread only its row changes; in a project room only the global default.
    #[allow(
        clippy::option_option,
        reason = "outer Option indicates whether effort was specified; inner Option is Some(level) vs None (default)"
    )]
    pub(super) async fn set_model(
        &self,
        channel: u64,
        room: &Room,
        model: Option<String>,
        effort: Option<Option<String>>,
    ) -> Result<String> {
        let config = self.config()?;
        let snapshot = self.catalog(&config).await;
        let thread = self.thread_session(channel, room).await?;
        // A base family name combines with the effort that scope currently runs with.
        let current_level = thread.as_ref().map_or_else(
            || config.thought_level.clone(),
            |session| resolve_effective_settings(session, &config).1,
        );
        let resolved = model.as_deref().map(|raw| match &effort {
            Some(level) => snapshot.resolve_model(raw, level.as_deref()),
            None => snapshot.resolve_model(
                raw,
                current_level
                    .as_deref()
                    .filter(|_| snapshot.is_base_model(raw)),
            ),
        });
        let inferred_effort = match &effort {
            Some(level) => Some(level.clone()),
            None => resolved
                .as_deref()
                .and_then(|id| snapshot.model_tier(id))
                .map(|tier| Some(tier.to_owned())),
        };
        let warning = if let Some(session) = &thread {
            let level = if model.is_none() {
                // `!model default` drops the whole thread override.
                effort.clone().flatten()
            } else {
                inferred_effort.unwrap_or_else(|| session.thought_level.clone())
            };
            self.store
                .set_session_settings(channel, resolved.clone(), level)
                .await?;
            String::new()
        } else {
            self.update_config(|c| {
                c.model.clone_from(&resolved);
                if let Some(level) = &inferred_effort {
                    c.thought_level.clone_from(level);
                }
            })
            .await?
            .1
        };
        let (scope, kept, unset) = scope_words(thread.is_some());
        let shown = resolved.as_deref().unwrap_or(unset);
        let mut text = if let Some(level) = &effort {
            format!(
                "{scope}AGY 모델을 {shown}(으)로, 추론 수준을 {}(으)로 변경했습니다{kept}. 다음 실행부터 적용됩니다.",
                level.as_deref().unwrap_or("기본")
            )
        } else {
            format!("{scope}AGY 모델을 {shown}(으)로 변경했습니다{kept}. 다음 실행부터 적용됩니다.")
        };
        if !snapshot.is_empty()
            && resolved
                .as_deref()
                .is_some_and(|m| !snapshot.contains_model(m))
        {
            text.push_str(
                "\n⚠️ 조회된 모델 목록에 없는 ID입니다. AGY가 거부하면 기본 모델로 실행됩니다.",
            );
        }
        text.push_str(&warning);
        Ok(text)
    }

    /// Sets the thought level; a tiered model ID (`…-high`) moves to the
    /// matching known tier, otherwise `session/set_config_option` carries it.
    pub(super) async fn set_thinking(
        &self,
        channel: u64,
        room: &Room,
        level: Option<String>,
    ) -> Result<String> {
        let config = self.config()?;
        let snapshot = self.catalog(&config).await;
        let thread = self.thread_session(channel, room).await?;
        let (model, warning) = if let Some(session) = &thread {
            let tiered = level.as_deref().and_then(|level| {
                let effective = session.model.as_deref().or(config.model.as_deref())?;
                snapshot.retier(effective, level)
            });
            let model = tiered.or_else(|| session.model.clone());
            self.store
                .set_session_settings(channel, model.clone(), level.clone())
                .await?;
            (model.or(config.model), String::new())
        } else {
            let (next, warning) = self
                .update_config(|c| {
                    c.thought_level.clone_from(&level);
                    if let (Some(model), Some(level)) = (c.model.as_deref(), &level)
                        && let Some(tiered) = snapshot.retier(model, level)
                    {
                        c.model = Some(tiered);
                    }
                })
                .await?;
            (next.model, warning)
        };
        let (scope, kept, _) = scope_words(thread.is_some());
        let mut text = format!(
            "{scope}AGY 추론 수준을 {}(으)로 변경했습니다{kept}. 다음 실행부터 적용됩니다.",
            level.as_deref().unwrap_or("기본")
        );
        if let Some(model) = model {
            let _ = write!(text, "\n적용 모델: {model}");
        }
        text.push_str(&warning);
        Ok(text)
    }
}

/// `(prefix, suffix, unset model label)` for thread vs global confirmations.
const fn scope_words(thread: bool) -> (&'static str, &'static str, &'static str) {
    if thread {
        ("이 스레드의 ", " (전역 설정 유지)", "전역 설정")
    } else {
        ("전역 기본 ", "", "AGY CLI 기본")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_tiered_thread_keeps_its_tier_over_a_different_global_level() {
        let session = Session {
            channel: 1,
            project: "test".into(),
            cwd: "C:/w".into(),
            conversation: None,
            blocked: false,
            model: Some("gemini-4-neon-xhigh".into()),
            thought_level: None,
            archived: false,
        };
        let mut config = AgyConfig {
            executable: "agy.exe".into(),
            projects: Vec::new(),
            category_id: None,
            model: Some("claude-opus-5-5-high".into()),
            thought_level: Some("low".into()),
            auto_approve: false,
        };
        let some = |m: &str, l: &str| (Some(m.to_owned()), Some(l.to_owned()));
        assert_eq!(
            resolve_effective_settings(&session, &config),
            some("gemini-4-neon-xhigh", "xhigh")
        );
        let explicit = Session {
            thought_level: Some("medium".into()),
            ..session.clone()
        };
        assert_eq!(
            resolve_effective_settings(&explicit, &config),
            some("gemini-4-neon-xhigh", "medium")
        );
        let inheriting = Session {
            model: None,
            ..session
        };
        assert_eq!(
            resolve_effective_settings(&inheriting, &config),
            some("claude-opus-5-5-high", "low")
        );
        config.thought_level = None;
        assert_eq!(
            resolve_effective_settings(&inheriting, &config),
            (Some("claude-opus-5-5-high".to_owned()), None)
        );
    }
}
