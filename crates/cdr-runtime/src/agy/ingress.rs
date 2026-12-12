use super::{AgyError, AgyRuntime, Result, Room, config, models};
use std::{fmt::Write, sync::Arc};
use twilight_model::{
    application::{
        command::{CommandOptionChoice, CommandOptionChoiceValue},
        interaction::{
            Interaction, InteractionData, InteractionType, application_command::CommandOptionValue,
        },
    },
    channel::Message,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};

const HELP: &str = "AGY 전용 채널입니다. 프로젝트 채널에 질문하면 새 대화가 생기고, 대화 안에서는 이어서 답합니다.\n!new 질문 · !task 질문 · !ask 질문 · !interview 질문 · !stop · !status · !list [개수] · !archived_list [개수] · !archive · !resume\n실행 중인 대화에 메시지(또는 !steer 지시)를 보내면 현재 단계를 중단하고 새 지시로 이어서 실행합니다.\n/model [model] [effort] · !model [모델ID|default] [none|low|medium|high|xhigh|max|default] · !thinking [none|low|medium|high|xhigh|max|default] (별칭 !effort · !thought)\n/usage [days] (!usage [일수]) · /context [all_threads] [limit] (!context [개수]) · /runners (!runners) · /doctor (!doctor)\n!project add 이름 [경로] · !project list (경로 생략 시 ~/.gemini/projects/이름 을 만듭니다)\n/new · /ask · /interview · /stop · /status · /where · /model · /usage · /context · /list · /archived_list · /runners · /doctor 도 사용할 수 있습니다.";
const MODEL_USAGE: &str = "사용법: /model · !model [refresh] · !model 모델ID [none|low|medium|high|xhigh|max|default] · !model default";
const THINKING_USAGE: &str = "사용법: !thinking none|low|medium|high|xhigh|max|default";
const INTERVIEW_PREFIX: &str = include_str!("../action_executor/interview_prompt.txt");

#[derive(Debug, PartialEq, Eq)]
#[allow(
    clippy::option_option,
    reason = "outer Option indicates whether effort was specified; inner Option is Some(level) vs None (default)"
)]
pub(super) enum Action {
    Prompt {
        prompt: String,
        new: bool,
    },
    Stop,
    Status,
    Help,
    List {
        limit: u32,
        archived: bool,
    },
    Archive,
    Unarchive,
    Usage {
        days: u32,
    },
    Context {
        all_threads: bool,
        limit: u32,
    },
    Runners,
    Doctor,
    ProjectAdd {
        name: String,
        path: Option<String>,
    },
    ProjectList,
    ModelView {
        refresh: bool,
    },
    /// `None` returns to the AGY CLI default model; `effort` optionally updates `thought_level` in the same call.
    SetModel {
        model: Option<String>,
        effort: Option<Option<String>>,
    },
    ThinkingView,
    /// `None` returns to the model's default thought level.
    SetThinking(Option<String>),
    Reject(&'static str),
}

impl Action {
    pub(super) const fn is_control(&self) -> bool {
        matches!(
            self,
            Self::Stop
                | Self::Status
                | Self::Help
                | Self::List { .. }
                | Self::Archive
                | Self::Unarchive
                | Self::Usage { .. }
                | Self::Context { .. }
                | Self::Runners
                | Self::Doctor
                | Self::ModelView { .. }
                | Self::SetModel { .. }
                | Self::ThinkingView
                | Self::SetThinking(_)
        )
    }
}

fn parse_effort_token(raw: &str) -> std::result::Result<Option<String>, &'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "default" | "reset" => Ok(None),
        level if config::is_valid_thought_level(level) => Ok(Some(level.into())),
        _ => Err(THINKING_USAGE),
    }
}

fn parse_model_token(raw: &str) -> std::result::Result<Option<String>, &'static str> {
    match raw {
        "default" | "reset" => Ok(None),
        id if models::valid_model_id(id) => Ok(Some(id.into())),
        _ => Err(MODEL_USAGE),
    }
}

fn parse_model(body: &str) -> Action {
    match body {
        "" | "list" => return Action::ModelView { refresh: false },
        "refresh" => return Action::ModelView { refresh: true },
        _ => {}
    }
    let mut parts = body.split_whitespace();
    let Some(first) = parts.next() else {
        return Action::ModelView { refresh: false };
    };
    let second = parts.next();
    if parts.next().is_some() {
        return Action::Reject(MODEL_USAGE);
    }
    let Ok(model) = parse_model_token(first) else {
        return Action::Reject(MODEL_USAGE);
    };
    let effort = match second {
        Some(raw) => {
            let Ok(level) = parse_effort_token(raw) else {
                return Action::Reject(MODEL_USAGE);
            };
            Some(level)
        }
        None => None,
    };
    Action::SetModel { model, effort }
}

fn parse_thinking(body: &str) -> Action {
    if body.is_empty() {
        return Action::ThinkingView;
    }
    match parse_effort_token(body) {
        Ok(level) => Action::SetThinking(level),
        Err(usage) => Action::Reject(usage),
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

fn parse_bounded_u32(
    body: &str,
    default: u32,
    min: u32,
    max: u32,
    usage: &'static str,
) -> std::result::Result<u32, &'static str> {
    if body.is_empty() {
        return Ok(default);
    }
    body.parse::<u32>()
        .ok()
        .map(|v| v.clamp(min, max))
        .ok_or(usage)
}

fn parse_context_body(body: &str) -> Action {
    if body.is_empty() {
        return Action::Context {
            all_threads: false,
            limit: 10,
        };
    }
    let mut all_threads = false;
    let mut limit = 10u32;
    for token in body.split_whitespace() {
        match token {
            "all" | "--all" | "--all-threads" => all_threads = true,
            "--refresh" | "refresh" => {}
            raw => {
                let Ok(parsed) = raw.parse::<u32>() else {
                    return Action::Reject("사용법: !context [all] [개수]");
                };
                limit = parsed.clamp(1, 30);
            }
        }
    }
    Action::Context { all_threads, limit }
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
        "!interview" if !body.is_empty() => Action::Prompt {
            prompt: format!("{}\n{body}", INTERVIEW_PREFIX.trim_end()),
            new: false,
        },
        "!interview" => {
            Action::Reject("명령 뒤에 질문을 입력해 주세요. 예: !interview 요구사항 정리해 줘")
        }
        // Steers a running turn; otherwise it simply continues the conversation.
        "!steer" if !body.is_empty() => Action::Prompt {
            prompt: body.into(),
            new: false,
        },
        "!steer" => Action::Reject("!steer 뒤에 새 지시사항을 입력해 주세요."),
        "!model" => parse_model(body),
        "!thinking" | "!effort" | "!thought" => parse_thinking(body),
        "!list" => match parse_bounded_u32(body, 10, 1, 30, "사용법: !list [1-30]") {
            Ok(limit) => Action::List {
                limit,
                archived: false,
            },
            Err(usage) => Action::Reject(usage),
        },
        "!archived_list" | "!archive_list" => {
            match parse_bounded_u32(body, 10, 1, 50, "사용법: !archived_list [1-50]") {
                Ok(limit) => Action::List {
                    limit,
                    archived: true,
                },
                Err(usage) => Action::Reject(usage),
            }
        }
        "!archive" if body.is_empty() => Action::Archive,
        "!archive" => {
            Action::Reject("사용법: 보관할 AGY 대화 스레드 안에서 !archive 를 입력해 주세요.")
        }
        "!resume" | "!unarchive" if body.is_empty() => Action::Unarchive,
        "!resume" | "!unarchive" => {
            Action::Reject("사용법: 복구할 AGY 대화 스레드 안에서 !resume 을 입력해 주세요.")
        }
        "!usage" => match parse_bounded_u32(body, 7, 1, 30, "사용법: !usage [1-30]") {
            Ok(days) => Action::Usage { days },
            Err(usage) => Action::Reject(usage),
        },
        "!context" => parse_context_body(body),
        "!runners" if body.is_empty() => Action::Runners,
        "!doctor" if body.is_empty() => Action::Doctor,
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

    async fn model_view(&self, channel: u64, room: &Room, refresh: bool) -> Result<String> {
        let config = self.config()?;
        let (snapshot, fetch_error) = self.models.ensure_fresh(&config.executable, refresh).await;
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
            "\n- 전역 기본: {}\n- 추론 수준: {}",
            config.model.as_deref().unwrap_or("AGY CLI 기본"),
            config.thought_level.as_deref().unwrap_or("기본")
        );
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

    /// Sets the global model (and optional thinking effort) and, inside a conversation,
    /// its session override too, so the change reaches this thread's next turn and every new thread.
    #[allow(
        clippy::option_option,
        reason = "outer Option indicates whether effort was specified; inner Option is Some(level) vs None (default)"
    )]
    async fn set_model(
        &self,
        channel: u64,
        room: &Room,
        model: Option<String>,
        effort: Option<Option<String>>,
    ) -> Result<String> {
        let config = self.config()?;
        let snapshot = if self.models.snapshot().is_empty() {
            self.models.ensure_fresh(&config.executable, false).await.0
        } else {
            self.models.snapshot()
        };
        let resolved = match (&model, &effort) {
            (Some(raw), Some(level)) => Some(snapshot.resolve_model(raw, level.as_deref())),
            (Some(raw), None) => {
                // Only combine with the current thought_level when the user typed a base family name.
                let fallback_level = snapshot
                    .is_base_model(raw)
                    .then(|| self.config().ok().and_then(|c| c.thought_level))
                    .flatten();
                Some(snapshot.resolve_model(raw, fallback_level.as_deref()))
            }
            (None, _) => None,
        };
        let inferred_effort = match &effort {
            Some(level) => Some(level.clone()),
            None => resolved
                .as_deref()
                .and_then(|id| snapshot.model_tier(id))
                .map(|tier| Some(tier.to_owned())),
        };
        let (_, warning) = self
            .update_config(|c| {
                c.model.clone_from(&resolved);
                if let Some(level) = &inferred_effort {
                    c.thought_level.clone_from(level);
                }
            })
            .await?;
        if matches!(room, Room::Session(_)) {
            self.store
                .set_session_model(channel, resolved.clone())
                .await?;
        }
        let mut text = if let Some(level) = &effort {
            format!(
                "AGY 모델을 {}(으)로, 추론 수준을 {}(으)로 변경했습니다. 다음 실행부터 적용됩니다.",
                resolved.as_deref().unwrap_or("AGY CLI 기본"),
                level.as_deref().unwrap_or("기본")
            )
        } else {
            format!(
                "AGY 모델을 {}(으)로 변경했습니다. 다음 실행부터 적용됩니다.",
                resolved.as_deref().unwrap_or("AGY CLI 기본")
            )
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
    async fn set_thinking(
        &self,
        channel: u64,
        room: &Room,
        level: Option<String>,
    ) -> Result<String> {
        let config = self.config()?;
        let snapshot = if self.models.snapshot().is_empty() {
            self.models.ensure_fresh(&config.executable, false).await.0
        } else {
            self.models.snapshot()
        };
        let mut session_model = if matches!(room, Room::Session(_)) {
            self.store.session(channel).await?.and_then(|s| s.model)
        } else {
            None
        };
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
        if matches!(room, Room::Session(_))
            && let (Some(model), Some(level)) = (&session_model, &level)
            && let Some(tiered) = snapshot.retier(model, level)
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
                "failed"
                    | "interrupted"
                    | "delivery_pending"
                    | "delivery_failed"
                    | "delivery_uncertain"
                    | "stopped"
            ) {
                let safe_result = super::progress::redact_sensitive_text(&result);
                let _ = write!(text, "\n{safe_result}");
            }
        }
        Ok(text)
    }

    async fn list_sessions(&self, limit: u32, archived: bool) -> Result<String> {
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
        let global_model = self.config()?.model;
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
            let model = session
                .model
                .as_deref()
                .or(global_model.as_deref())
                .unwrap_or("기본 모델");
            let conv = session.conversation.as_deref().unwrap_or("시작 전");
            let _ = write!(
                text,
                "\n- <#{}> · {} · {state} · {model} · {conv}",
                session.channel, session.project
            );
        }
        Ok(text)
    }

    async fn set_archived(&self, channel: u64, room: &Room, archived: bool) -> Result<String> {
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

    async fn usage(&self, days: u32) -> Result<String> {
        let config = self.config()?;
        let session_count = self.store.sessions().await?.len();
        let today = chrono::Utc::now().date_naive();
        super::telemetry::run_bounded(move || {
            super::telemetry::format_usage(
                super::telemetry::brain_root().as_deref(),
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

    async fn context(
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
        super::telemetry::run_bounded(move || {
            super::telemetry::format_context(
                super::telemetry::brain_root().as_deref(),
                &sessions,
                config.model.as_deref(),
                config.thought_level.as_deref(),
                now,
            )
        })
        .await
    }

    async fn runners(&self) -> Result<String> {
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

    async fn doctor(&self) -> Result<String> {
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

fn slash_model_action(
    options: &[twilight_model::application::interaction::application_command::CommandDataOption],
) -> Action {
    if options
        .iter()
        .any(|option| !matches!(option.name.as_str(), "model" | "effort"))
    {
        return Action::Reject(MODEL_USAGE);
    }
    let find_str = |name: &str| {
        options.iter().find_map(|o| {
            if o.name == name
                && let CommandOptionValue::String(value) = &o.value
            {
                let trimmed = value.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            } else {
                None
            }
        })
    };
    let raw_model = find_str("model");
    let raw_effort = find_str("effort");
    match (raw_model, raw_effort) {
        (None, None) => Action::ModelView { refresh: false },
        (None, Some(raw_effort)) => match parse_effort_token(raw_effort) {
            Ok(level) => Action::SetThinking(level),
            Err(usage) => Action::Reject(usage),
        },
        (Some(raw_model), raw_effort) => {
            let Ok(model) = parse_model_token(raw_model) else {
                return Action::Reject(MODEL_USAGE);
            };
            let effort = match raw_effort {
                Some(raw) => {
                    let Ok(level) = parse_effort_token(raw) else {
                        return Action::Reject(THINKING_USAGE);
                    };
                    Some(level)
                }
                None => None,
            };
            Action::SetModel { model, effort }
        }
    }
}

fn opt_int(
    options: &[twilight_model::application::interaction::application_command::CommandDataOption],
    name: &str,
    default: i64,
    min: i64,
    max: i64,
) -> u32 {
    let clamped = options
        .iter()
        .find_map(|o| match (&o.value, o.name == name) {
            (CommandOptionValue::Integer(v), true) => Some(*v),
            _ => None,
        })
        .unwrap_or(default)
        .clamp(min, max);
    u32::try_from(clamped).unwrap_or_default()
}

fn opt_bool(
    options: &[twilight_model::application::interaction::application_command::CommandDataOption],
    name: &str,
) -> bool {
    options
        .iter()
        .find_map(|o| match (&o.value, o.name == name) {
            (CommandOptionValue::Boolean(v), true) => Some(*v),
            _ => None,
        })
        .unwrap_or(false)
}

pub(super) fn slash_action(event: &Interaction) -> Action {
    let Some(InteractionData::ApplicationCommand(data)) = &event.data else {
        return Action::Reject("이 버튼은 AGY 대화에서 사용할 수 없습니다.");
    };
    if event.kind != InteractionType::ApplicationCommand {
        return Action::Reject("AGY 명령 형식이 올바르지 않습니다.");
    }
    if data.name == "model" {
        return slash_model_action(&data.options);
    }
    let check_opts = |allowed: &[&str]| -> bool {
        data.options
            .iter()
            .all(|option| allowed.contains(&option.name.as_str()))
    };
    match data.name.as_str() {
        "new" | "task" | "ask" | "interview" => {
            if !check_opts(&["prompt"]) {
                return Action::Reject(
                    "AGY 명령은 다른 대화 지정이나 Codex 설정 옵션을 지원하지 않습니다.",
                );
            }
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
                    prompt: if data.name == "interview" {
                        format!("{}\n{prompt}", INTERVIEW_PREFIX.trim_end())
                    } else {
                        prompt.into()
                    },
                    new: matches!(data.name.as_str(), "new" | "task"),
                },
            )
        }
        "list" if check_opts(&["limit"]) => Action::List {
            limit: opt_int(&data.options, "limit", 10, 1, 30),
            archived: false,
        },
        "archived_list" if check_opts(&["limit"]) => Action::List {
            limit: opt_int(&data.options, "limit", 10, 1, 50),
            archived: true,
        },
        "usage" if check_opts(&["days"]) => Action::Usage {
            days: opt_int(&data.options, "days", 7, 1, 30),
        },
        "context" if check_opts(&["all_threads", "refresh", "limit"]) => Action::Context {
            all_threads: opt_bool(&data.options, "all_threads"),
            limit: opt_int(&data.options, "limit", 10, 1, 30),
        },
        "runners" if data.options.is_empty() => Action::Runners,
        "doctor" if data.options.is_empty() => Action::Doctor,
        "stop" if data.options.is_empty() => Action::Stop,
        "status" | "where" if data.options.is_empty() => Action::Status,
        "help" if data.options.is_empty() => Action::Help,
        "list" | "archived_list" | "usage" | "context" | "status" | "where" | "stop" | "help"
        | "runners" | "doctor" => {
            Action::Reject("AGY 명령은 다른 대화 지정이나 Codex 설정 옵션을 지원하지 않습니다.")
        }
        _ => Action::Reject("이 명령은 AGY에서 지원하지 않습니다. Codex 채널에서 실행해 주세요."),
    }
}

pub(super) fn autocomplete(
    event: &Interaction,
    catalog: Option<&models::ModelSnapshot>,
) -> InteractionResponse {
    let empty = models::ModelSnapshot::default();
    let catalog = catalog.unwrap_or(&empty);
    let choices = if event.kind == InteractionType::ApplicationCommandAutocomplete
        && let Some(InteractionData::ApplicationCommand(data)) = &event.data
        && data.name == "model"
    {
        let focused = data.options.iter().find_map(|option| {
            if let CommandOptionValue::Focused(current, _) = &option.value {
                Some((option.name.as_str(), current.trim().to_ascii_lowercase()))
            } else {
                None
            }
        });
        let selected_model = data.options.iter().find_map(|option| {
            if option.name == "model"
                && let CommandOptionValue::String(value) = &option.value
            {
                let trimmed = value.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            } else {
                None
            }
        });
        match focused {
            Some(("model", query)) => catalog
                .autocomplete_models(&query)
                .into_iter()
                .map(|candidate| CommandOptionChoice {
                    name: candidate.clone(),
                    name_localizations: None,
                    value: CommandOptionChoiceValue::String(candidate),
                })
                .collect(),
            Some(("effort", query)) => catalog
                .supported_efforts_for(selected_model)
                .into_iter()
                .filter(|candidate| {
                    candidate == "default" || config::is_valid_thought_level(candidate)
                })
                .filter(|candidate| {
                    query.is_empty() || candidate.to_ascii_lowercase().contains(&query)
                })
                .map(|candidate| CommandOptionChoice {
                    name: candidate.clone(),
                    name_localizations: None,
                    value: CommandOptionChoiceValue::String(candidate),
                })
                .collect(),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    InteractionResponse {
        kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
        data: Some(InteractionResponseData {
            choices: Some(choices),
            ..Default::default()
        }),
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
    #[allow(clippy::too_many_lines)]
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
        assert_eq!(
            slash_action(&command(
                "usage",
                &serde_json::json!([{"name":"days","type":4,"value":14}])
            )),
            Action::Usage { days: 14 }
        );
        assert_eq!(
            slash_action(&command(
                "context",
                &serde_json::json!([
                    {"name":"all_threads","type":5,"value":true},
                    {"name":"limit","type":4,"value":5}
                ])
            )),
            Action::Context {
                all_threads: true,
                limit: 5
            }
        );
        assert_eq!(
            slash_action(&command(
                "list",
                &serde_json::json!([{"name":"limit","type":4,"value":12}])
            )),
            Action::List {
                limit: 12,
                archived: false
            }
        );
        assert_eq!(
            slash_action(&command(
                "archived_list",
                &serde_json::json!([{"name":"limit","type":4,"value":8}])
            )),
            Action::List {
                limit: 8,
                archived: true
            }
        );
        assert_eq!(
            slash_action(&command("runners", &serde_json::json!([]))),
            Action::Runners
        );
        assert_eq!(
            slash_action(&command("doctor", &serde_json::json!([]))),
            Action::Doctor
        );
        assert!(matches!(
            slash_action(&command(
                "interview",
                &serde_json::json!([{"name":"prompt","type":3,"value":"아키텍처 인터뷰"}])
            )),
            Action::Prompt { new: false, .. }
        ));
        assert_eq!(parse("!usage 14"), Action::Usage { days: 14 });
        assert_eq!(
            parse("!context all 5"),
            Action::Context {
                all_threads: true,
                limit: 5
            }
        );
        assert_eq!(
            parse("!list 3"),
            Action::List {
                limit: 3,
                archived: false
            }
        );
        assert_eq!(
            parse("!archived_list 5"),
            Action::List {
                limit: 5,
                archived: true
            }
        );
        assert_eq!(parse("!archive"), Action::Archive);
        assert_eq!(parse("!resume"), Action::Unarchive);
        assert_eq!(parse("!unarchive"), Action::Unarchive);
        assert_eq!(parse("!runners"), Action::Runners);
        assert_eq!(parse("!doctor"), Action::Doctor);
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
        assert_eq!(parse("!model"), Action::ModelView { refresh: false });
        assert_eq!(parse("!model list"), Action::ModelView { refresh: false });
        assert_eq!(parse("!model refresh"), Action::ModelView { refresh: true });
        for id in [
            "claude-opus-5-5-high",
            "gemini-4-neon-xhigh",
            "gemini-3.8-flash-high",
        ] {
            assert_eq!(
                parse(&format!("!model {id}")),
                Action::SetModel {
                    model: Some(id.into()),
                    effort: None
                }
            );
        }
        assert_eq!(
            parse("!model gemini-4-neon XHIGH"),
            Action::SetModel {
                model: Some("gemini-4-neon".into()),
                effort: Some(Some("xhigh".into()))
            }
        );
        assert_eq!(
            parse("!model claude-opus-5-5 default"),
            Action::SetModel {
                model: Some("claude-opus-5-5".into()),
                effort: Some(None)
            }
        );
        assert_eq!(
            parse("!model default"),
            Action::SetModel {
                model: None,
                effort: None
            }
        );
        assert_eq!(
            parse("!model reset"),
            Action::SetModel {
                model: None,
                effort: None
            }
        );
        assert_eq!(
            parse("!model default default"),
            Action::SetModel {
                model: None,
                effort: Some(None)
            }
        );
        for bad in [
            "!model a b",
            "!model gemini-4-neon high extra",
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
                Action::SetThinking(Some("max".into()))
            );
            assert_eq!(
                parse(&format!("{command} none")),
                Action::SetThinking(Some("none".into()))
            );
            assert_eq!(
                parse(&format!("{command} turbo")),
                Action::Reject(THINKING_USAGE)
            );
        }
        assert!(HELP.contains("!model") && HELP.contains("!thinking") && HELP.contains("!steer"));
    }

    #[test]
    fn model_autocomplete_filters_models_and_supported_efforts() {
        let catalog = models::ModelSnapshot::parse_cli_tsv(
            "gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n\
             gemini-4-neon-high\tGemini 4 Neon (High)\n\
             claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
             claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n",
        );
        assert_eq!(
            slash_action(&command("model", &serde_json::json!([]))),
            Action::ModelView { refresh: false }
        );
        assert_eq!(
            slash_action(&command(
                "model",
                &serde_json::json!([
                    {"name":"model","type":3,"value":"gemini-4-neon"},
                    {"name":"effort","type":3,"value":"xhigh"}
                ])
            )),
            Action::SetModel {
                model: Some("gemini-4-neon".into()),
                effort: Some(Some("xhigh".into()))
            }
        );
        assert_eq!(
            slash_action(&command(
                "model",
                &serde_json::json!([{"name":"effort","type":3,"value":"high"}])
            )),
            Action::SetThinking(Some("high".into()))
        );
        let auto_event: Interaction = serde_json::from_value(serde_json::json!({
            "id":"1","application_id":"2","type":4,"token":"local-test","version":1,
            "authorizing_integration_owners":{},"entitlements":[],
            "channel_id":"3","guild_id":"4","user":{"id":"7","username":"tester","discriminator":"0001","avatar":null},
            "data":{"id":"5","name":"model","type":1,"options":[{"name":"model","type":3,"value":"neon","focused":true}]}
        }))
        .unwrap();
        let choices = autocomplete(&auto_event, Some(&catalog))
            .data
            .and_then(|d| d.choices)
            .unwrap();
        assert!(choices.iter().any(|c| c.name == "gemini-4-neon"));
        assert!(choices.iter().any(|c| c.name == "gemini-4-neon-xhigh"));
        let opus_effort_event: Interaction = serde_json::from_value(serde_json::json!({
            "id":"1","application_id":"2","type":4,"token":"local-test","version":1,
            "authorizing_integration_owners":{},"entitlements":[],
            "channel_id":"3","guild_id":"4","user":{"id":"7","username":"tester","discriminator":"0001","avatar":null},
            "data":{"id":"5","name":"model","type":1,"options":[
                {"name":"model","type":3,"value":"claude-opus-5-5"},
                {"name":"effort","type":3,"value":"","focused":true}
            ]}
        }))
        .unwrap();
        let effort_choices = autocomplete(&opus_effort_event, Some(&catalog))
            .data
            .and_then(|d| d.choices)
            .unwrap();
        assert!(!effort_choices.iter().any(|c| c.name == "xhigh"));
        assert!(effort_choices.iter().any(|c| c.name == "high"));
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
