use super::{AgyError, AgyRuntime, Result, Room};
use parse::{HELP, parse, strip_bot_mention};
use std::sync::Arc;
use twilight_model::{
    application::interaction::Interaction, channel::Message, http::interaction::InteractionResponse,
};

mod commands;
mod parse;
mod settings;

pub(super) use parse::{Action, autocomplete, slash_action};

impl AgyRuntime {
    pub(crate) async fn report_message_failure(
        &self,
        message: &Message,
        error: &AgyError,
    ) -> Result<()> {
        self.messenger.send(message.channel_id.get(),&format!("message:{}:error",message.id),
            &format!("AGY 메시지 처리 중 오류가 발생했습니다: {error}\n실행 여부는 !status 로 확인해 주세요.")).await
    }
    pub(crate) async fn handle_message(
        self: &Arc<Self>,
        message: &Message,
        bot: Option<u64>,
    ) -> Result<bool> {
        if message.author.bot
            || !self.policy.enable_message_content
            || message.webhook_id.is_some()
            || message.guild_id.map(twilight_model::id::Id::get) != Some(self.guild)
            || !self.user_allowed(Some(message.author.id.get()))
        {
            return Ok(false);
        }
        let room = match self.resolve_room(message.channel_id.get()).await? {
            Ok(Some(room)) => room,
            Ok(None) => return Ok(false),
            Err(reason) => {
                self.messenger
                    .send(
                        message.channel_id.get(),
                        &format!("message:{}:receipt", message.id),
                        &format!("AGY 프로젝트 연결 실패: {reason}"),
                    )
                    .await?;
                return Ok(true);
            }
        };
        let text = strip_bot_mention(&message.content, bot);
        let action = if message.attachments.is_empty() {
            parse(text)
        } else {
            Action::Reject(
                "AGY 첨부파일 전달은 아직 지원하지 않습니다. 작업 폴더의 파일 경로를 질문에 적어 주세요.",
            )
        };
        let id = format!("message:{}", message.id);
        let response = self.act(&id, message.channel_id.get(), room, action).await;
        let text = match response {
            Ok(text) => text,
            Err(error) => format!("AGY: {error}"),
        };
        if !text.is_empty() {
            self.messenger
                .send(message.channel_id.get(), &format!("{id}:receipt"), &text)
                .await?;
        }
        Ok(true)
    }

    #[allow(deprecated, reason = "older Discord interactions use channel_id")]
    pub(super) async fn complete_interaction(
        &self,
        event: &Interaction,
        action: Action,
        interactions: &dyn super::transport::Interactions,
    ) -> Result<()> {
        let channel = event
            .channel
            .as_ref()
            .map(|c| c.id)
            .or(event.channel_id)
            .ok_or_else(|| AgyError::Invalid("AGY interaction lacks room".into()))?;
        let room = match self.resolve_room(channel.get()).await? {
            Ok(room) => room.unwrap_or(Room::Unsupported),
            Err(reason) => {
                let text = format!("AGY 프로젝트 연결 실패: {reason}");
                let text = cdr_discord::text::fit_single_message(
                    &text,
                    cdr_discord::text::DISCORD_MAX_LEN,
                );
                return interactions.update(event, &text).await;
            }
        };
        let id = format!("interaction:{}", event.id);
        let response = match self.act(&id, channel.get(), room, action).await {
            Ok(text) => text,
            Err(error) => format!("AGY: {error}"),
        };
        let response =
            cdr_discord::text::fit_single_message(&response, cdr_discord::text::DISCORD_MAX_LEN);
        interactions
            .update(
                event,
                if response.is_empty() {
                    "AGY 요청을 접수했습니다."
                } else {
                    &response
                },
            )
            .await
    }

    async fn act(&self, id: &str, channel: u64, room: Room, action: Action) -> Result<String> {
        if action == Action::Stop {
            let input_id = id
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| AgyError::Invalid("Invalid AGY control identity".into()))?;
            if input_id <= self.acceptance.lock().await.cutoff {
                return Err(AgyError::Invalid(
                    "활성화 이전 중단 요청은 현재 작업에 적용하지 않습니다.".into(),
                ));
            }
        }
        if room == Room::Unsupported {
            return Ok(
                "AGY 설정에 등록되지 않은 채널입니다. 등록된 AGY 프로젝트 채널을 사용해 주세요."
                    .into(),
            );
        }
        if let Action::Prompt { prompt, new } = action {
            if matches!(room, Room::Session(_)) {
                let _ = self.store.set_session_archived(channel, false).await;
            }
            return self
                .submit(id, channel, room, prompt, new)
                .await
                .map(|message| {
                    if message == "AGY 요청을 접수했습니다." {
                        String::new()
                    } else {
                        message.into()
                    }
                });
        }
        let _permit = self.admission.try_enter_control()?;
        if !self.store.claim_control(id, channel).await? {
            return Ok(String::new());
        }
        let response = match action {
            Action::Stop => {
                let mut active = self.active()?;
                let job = active
                    .values_mut()
                    .find(|a| a.origin == channel || a.target == Some(channel));
                if let Some(job) = job {
                    // A pending steer would otherwise restart the turn.
                    job.steerable = false;
                    job.steer = None;
                    let _ = job.stop.send(true);
                    "AGY 중단을 요청했습니다.".into()
                } else {
                    "실행 중인 AGY 작업이 없습니다.".into()
                }
            }
            Action::Status => self.status(channel).await?,
            Action::Help => HELP.into(),
            Action::List { limit, archived } => self.list_sessions(limit, archived).await?,
            Action::Archive => self.set_archived(channel, &room, true).await?,
            Action::Unarchive => self.set_archived(channel, &room, false).await?,
            Action::Usage { days } => self.usage(days).await?,
            Action::Context { all_threads, limit } => {
                self.context(channel, &room, all_threads, limit).await?
            }
            Action::Runners => self.runners().await?,
            Action::Doctor => self.doctor().await?,
            Action::ModelView { refresh } => self.model_view(channel, &room, refresh).await?,
            Action::SetModel { model, effort } => {
                self.set_model(channel, &room, model, effort).await?
            }
            Action::ThinkingView => self.thinking_view(channel, &room).await?,
            Action::SetThinking(level) => self.set_thinking(channel, &room, level).await?,
            Action::ProjectAdd { name, path } => {
                match self.add_project(&name, path.as_deref(), None).await {
                    Ok((project, id, warning)) => format!(
                        "AGY 프로젝트 추가 완료: #agy-{} (<#{id}>)\n작업 폴더: {}{warning}",
                        project.name,
                        project.cwd.display()
                    ),
                    Err(error) => format!("AGY 프로젝트 추가 실패: {error}"),
                }
            }
            Action::ProjectList => self.project_list()?,
            Action::Reject(message) => message.into(),
            Action::Prompt { .. } => unreachable!(),
        };
        self.store.finish(id, "control", &response).await?;
        Ok(response)
    }
}

pub(super) async fn acknowledge(
    interactions: &dyn super::transport::Interactions,
    event: &Interaction,
    response: &InteractionResponse,
    deadline: tokio::time::Instant,
) -> Result<()> {
    if tokio::time::Instant::now() >= deadline {
        return Err(AgyError::Discord(
            "AGY acknowledgment expired; command not executed".into(),
        ));
    }
    tokio::time::timeout_at(deadline, interactions.acknowledge(event, response))
        .await
        .map_err(|_| {
            AgyError::Discord("AGY acknowledgment deadline exceeded; command not executed".into())
        })?
        .map_err(|_| AgyError::Discord("AGY acknowledgment failed; command not executed".into()))?;
    Ok(())
}
