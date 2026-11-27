use super::{AgyError, AgyRuntime, Result, Room, config};
use std::{fmt::Write, sync::Arc};
use twilight_model::{
    application::interaction::{
        Interaction, InteractionData, InteractionType, application_command::CommandOptionValue,
    },
    channel::Message,
    http::interaction::InteractionResponse,
};

const HELP: &str = "AGY 전용 채널입니다. 프로젝트 채널에 질문하면 새 대화가 생기고, 대화 안에서는 이어서 답합니다.\n!new 질문 · !task 질문 · !ask 질문 · !stop · !status\n실행 중인 대화에 메시지(또는 !steer 지시)를 보내면 현재 단계를 중단하고 새 지시로 이어서 실행합니다.\n!model [모델ID|default] · !thinking [low|medium|high|xhigh|default] (별칭 !effort · !thought)\n!project add 이름 [경로] · !project list (경로 생략 시 ~/.gemini/projects/이름 을 만듭니다)\n/new · /ask · /stop · /status 도 사용할 수 있습니다. Codex sync는 Codex 채널에서 실행해 주세요.";
const MODEL_USAGE: &str = "사용법: !model · !model 모델ID · !model default";
const THINKING_USAGE: &str = "사용법: !thinking low|medium|high|xhigh|default";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Prompt {
        prompt: String,
        new: bool,
    },
    Stop,
    Status,
    Help,
    ProjectAdd {
        name: String,
        path: Option<String>,
    },
    ProjectList,
    ModelView,
    /// `None` returns to the AGY CLI default model.
    SetModel(Option<String>),
    ThinkingView,
    /// `None` returns to the model's default thought level.
    SetThinking(Option<String>),
    Reject(&'static str),
}

fn parse_model(body: &str) -> Action {
    match body {
        "" | "list" => Action::ModelView,
        "default" | "reset" => Action::SetModel(None),
        id if id.len() <= 100
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')) =>
        {
            Action::SetModel(Some(id.into()))
        }
        _ => Action::Reject(MODEL_USAGE),
    }
}

fn parse_thinking(body: &str) -> Action {
    match body.to_ascii_lowercase().as_str() {
        "" => Action::ThinkingView,
        "default" | "reset" => Action::SetThinking(None),
        level if config::THOUGHT_LEVELS.contains(&level) => Action::SetThinking(Some(level.into())),
        _ => Action::Reject(THINKING_USAGE),
    }
}

fn parse_project(body: &str) -> Action {
    let (sub, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
    let rest = rest.trim();
    match sub {
        "list" if rest.is_empty() => Action::ProjectList,
        "add" if !rest.is_empty() => {
            let (name, path) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            // The path is the remainder so folders with spaces need no quoting.
            let path = path.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            Action::ProjectAdd {
                name: name.into(),
                path: (!path.is_empty()).then(|| path.into()),
            }
        }
        _ => Action::Reject("사용법: !project add 이름 [경로] · !project list"),
    }
}

fn parse(text: &str) -> Action {
    let text = text.trim();
    if text.is_empty() {
        return Action::Reject("질문을 함께 입력해 주세요.");
    }
    if !text.starts_with('!') {
        return Action::Prompt {
            prompt: text.into(),
            new: false,
        };
    }
    let (command, body) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let body = body.trim();
    match command {
        "!new" | "!task" | "!ask" if !body.is_empty() => Action::Prompt {
            prompt: body.into(),
            new: matches!(command, "!new" | "!task"),
        },
        "!new" | "!task" | "!ask" => {
            Action::Reject("명령 뒤에 질문을 입력해 주세요. 예: !new 이 프로젝트를 살펴봐")
        }
        // Steers a running turn; otherwise it simply continues the conversation.
        "!steer" if !body.is_empty() => Action::Prompt {
            prompt: body.into(),
            new: false,
        },
        "!steer" => Action::Reject("!steer 뒤에 새 지시사항을 입력해 주세요."),
        "!model" => parse_model(body),
        "!thinking" | "!effort" | "!thought" => parse_thinking(body),
        "!stop" if body.is_empty() => Action::Stop,
        "!status" | "!where" if body.is_empty() => Action::Status,
        "!help" if body.is_empty() => Action::Help,
        "!project" => parse_project(body),
        _ => Action::Reject("AGY에서 지원하지 않는 명령입니다. !help 로 사용법을 확인해 주세요."),
    }
}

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
        if !self.store.claim(id, channel).await? {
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
            Action::ModelView => self.model_view(channel, &room).await?,
            Action::SetModel(model) => self.set_model(channel, &room, model).await?,
            Action::ThinkingView => format!(
                "AGY 추론 수준: {}\n{THINKING_USAGE}",
                self.config()?.thought_level.as_deref().unwrap_or("기본")
            ),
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

    async fn model_view(&self, channel: u64, room: &Room) -> Result<String> {
        let config = self.config()?;
        let mut text = String::from("AGY 모델 설정");
        if matches!(room, Room::Session(_)) {
            let session = self.store.session(channel).await?;
            let _ = write!(
                text,
                "\n- 이 대화: {}",
                session
                    .and_then(|s| s.model)
                    .as_deref()
                    .unwrap_or("전역 설정 사용")
            );
        }
        let _ = write!(
            text,
            "\n- 전역 기본: {}\n- 추론 수준: {}\n사용 가능한 주요 모델:",
            config.model.as_deref().unwrap_or("AGY CLI 기본"),
            config.thought_level.as_deref().unwrap_or("기본")
        );
        for model in config::KNOWN_MODELS {
            let _ = write!(text, "\n- {model}");
        }
        let _ = write!(text, "\n{MODEL_USAGE} · {THINKING_USAGE}");
        Ok(text)
    }

    /// Sets the global model and, inside a conversation, its override too, so
    /// the change reaches this thread's next turn and every new thread.
    async fn set_model(&self, channel: u64, room: &Room, model: Option<String>) -> Result<String> {
        let (_, warning) = self.update_config(|c| c.model.clone_from(&model)).await?;
        if matches!(room, Room::Session(_)) {
            self.store.set_session_model(channel, model.clone()).await?;
        }
        let mut text = format!(
            "AGY 모델을 {}(으)로 변경했습니다. 다음 실행부터 적용됩니다.",
            model.as_deref().unwrap_or("AGY CLI 기본")
        );
        if model
            .as_deref()
            .is_some_and(|m| !config::KNOWN_MODELS.contains(&m))
        {
            text.push_str(
                "\n⚠️ 주요 모델 목록에 없는 ID입니다. AGY가 거부하면 기본 모델로 실행됩니다.",
            );
        }
        text.push_str(&warning);
        Ok(text)
    }

    /// Sets the thought level; a tiered model ID (`…-high`) moves to the
    /// matching known tier, otherwise `session/set_config_option` carries it.
    async fn set_thinking(
        &self,
        channel: u64,
        room: &Room,
        level: Option<String>,
    ) -> Result<String> {
        let mut session_model = if matches!(room, Room::Session(_)) {
            self.store.session(channel).await?.and_then(|s| s.model)
        } else {
            None
        };
        let (next, warning) = self
            .update_config(|c| {
                c.thought_level.clone_from(&level);
                if let (Some(model), Some(level)) = (c.model.as_deref(), &level)
                    && let Some(tiered) = config::retier(model, level)
                {
                    c.model = Some(tiered);
                }
            })
            .await?;
        if matches!(room, Room::Session(_))
            && let (Some(model), Some(level)) = (&session_model, &level)
            && let Some(tiered) = config::retier(model, level)
        {
            self.store
                .set_session_model(channel, Some(tiered.clone()))
                .await?;
            session_model = Some(tiered);
        }
        let mut text = format!(
            "AGY 추론 수준을 {}(으)로 변경했습니다. 다음 실행부터 적용됩니다.",
            level.as_deref().unwrap_or("기본")
        );
        if let Some(model) = session_model.or(next.model) {
            let _ = write!(text, "\n적용 모델: {model}");
        }
        text.push_str(&warning);
        Ok(text)
    }

    fn project_list(&self) -> Result<String> {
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

    async fn status(&self, channel: u64) -> Result<String> {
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
                "failed" | "interrupted" | "delivery_failed" | "stopped"
            ) {
                let _ = write!(text, "\n{result}");
            }
        }
        Ok(text)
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

fn strip_bot_mention(text: &str, bot: Option<u64>) -> &str {
    let text = text.trim();
    if let Some(bot) = bot {
        for mention in [format!("<@{bot}>"), format!("<@!{bot}>")] {
            if let Some(rest) = text.strip_prefix(&mention) {
                return rest.trim();
            }
        }
    }
    text
}

pub(super) fn slash_action(event: &Interaction) -> Action {
    let Some(InteractionData::ApplicationCommand(data)) = &event.data else {
        return Action::Reject("이 버튼은 AGY 대화에서 사용할 수 없습니다.");
    };
    if event.kind != InteractionType::ApplicationCommand {
        return Action::Reject("AGY 명령 형식이 올바르지 않습니다.");
    }
    if data.options.iter().any(|option| option.name != "prompt") {
        return Action::Reject(
            "AGY 명령은 다른 대화 지정이나 Codex 설정 옵션을 지원하지 않습니다.",
        );
    }
    match data.name.as_str() {
        "new" | "task" | "ask" => {
            let prompt = data.options.iter().find_map(|o| {
                if let CommandOptionValue::String(value) = &o.value {
                    Some(value.trim())
                } else {
                    None
                }
            });
            prompt.filter(|s| !s.is_empty()).map_or(
                Action::Reject("질문을 입력해 주세요."),
                |prompt| Action::Prompt {
                    prompt: prompt.into(),
                    new: matches!(data.name.as_str(), "new" | "task"),
                },
            )
        }
        "stop" => Action::Stop,
        "status" | "where" => Action::Status,
        "help" => Action::Help,
        _ => Action::Reject("이 명령은 AGY에서 지원하지 않습니다. Codex 채널에서 실행해 주세요."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, options: &serde_json::Value) -> Interaction {
        serde_json::from_value(serde_json::json!({
            "id":"1","application_id":"2","type":2,"token":"local-test","version":1,
            "authorizing_integration_owners":{},"entitlements":[],
            "channel_id":"3","guild_id":"4","user":{"id":"7","username":"tester","discriminator":"0001","avatar":null},
            "data":{"id":"5","name":name,"type":1,"options":options}
        })).unwrap()
    }

    #[test]
    fn slash_commands_preserve_prompt_and_reject_codex_options() {
        assert_eq!(
            slash_action(&command(
                "new",
                &serde_json::json!([{"name":"prompt","type":3,"value":"한글 질문"}])
            )),
            Action::Prompt {
                prompt: "한글 질문".into(),
                new: true
            }
        );
        assert_eq!(
            slash_action(&command("stop", &serde_json::json!([]))),
            Action::Stop
        );
        assert!(matches!(
            slash_action(&command("bridge_sync", &serde_json::json!([]))),
            Action::Reject(_)
        ));
        assert!(matches!(
            slash_action(&command(
                "status",
                &serde_json::json!([{"name":"ref","type":3,"value":"codex-id"}])
            )),
            Action::Reject(_)
        ));
        assert!(matches!(parse("!new"), Action::Reject(_)));
        assert_eq!(strip_bot_mention("<@!42> !ask test", Some(42)), "!ask test");
    }

    #[test]
    fn steer_model_and_thinking_commands_parse() {
        assert_eq!(
            parse("!steer  이 방향으로 바꿔 "),
            Action::Prompt {
                prompt: "이 방향으로 바꿔".into(),
                new: false
            }
        );
        assert!(matches!(parse("!steer"), Action::Reject(_)));
        assert_eq!(parse("!model"), Action::ModelView);
        assert_eq!(parse("!model list"), Action::ModelView);
        for id in [
            "claude-opus-5-5-high",
            "gemini-4-neon-xhigh",
            "gemini-3.8-flash-high",
        ] {
            assert_eq!(
                parse(&format!("!model {id}")),
                Action::SetModel(Some(id.into()))
            );
        }
        assert_eq!(parse("!model default"), Action::SetModel(None));
        assert_eq!(parse("!model reset"), Action::SetModel(None));
        for bad in [
            "!model a b",
            "!model x;y",
            &format!("!model {}", "a".repeat(101)),
        ] {
            assert_eq!(parse(bad), Action::Reject(MODEL_USAGE), "{bad}");
        }
        assert_eq!(parse("!thinking"), Action::ThinkingView);
        for command in ["!thinking", "!effort", "!thought"] {
            assert_eq!(
                parse(&format!("{command} XHIGH")),
                Action::SetThinking(Some("xhigh".into()))
            );
            assert_eq!(
                parse(&format!("{command} default")),
                Action::SetThinking(None)
            );
            assert_eq!(
                parse(&format!("{command} max")),
                Action::Reject(THINKING_USAGE)
            );
        }
        assert!(HELP.contains("!model") && HELP.contains("!thinking") && HELP.contains("!steer"));
    }

    #[test]
    fn project_commands_parse_name_optional_path_and_list() {
        assert_eq!(
            parse("!project add web"),
            Action::ProjectAdd {
                name: "web".into(),
                path: None
            }
        );
        assert_eq!(
            parse("  !project   add  web   C:\\My Work\\web  "),
            Action::ProjectAdd {
                name: "web".into(),
                path: Some("C:\\My Work\\web".into())
            }
        );
        assert_eq!(
            parse("!project add api \"D:\\code\\api server\""),
            Action::ProjectAdd {
                name: "api".into(),
                path: Some("D:\\code\\api server".into())
            }
        );
        assert_eq!(
            parse("!project add docs team/docs"),
            Action::ProjectAdd {
                name: "docs".into(),
                path: Some("team/docs".into())
            }
        );
        assert_eq!(parse("!project list"), Action::ProjectList);
        for bad in [
            "!project",
            "!project add",
            "!project list extra",
            "!project remove x",
        ] {
            assert!(matches!(parse(bad), Action::Reject(_)), "{bad}");
        }
        assert!(HELP.contains("!project add"));
    }
}
