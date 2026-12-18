//! Pure synchronous parsing for AGY prefix commands, slash interactions, and model autocomplete.
use crate::agy::{config, models};
use twilight_model::application::{
    command::{CommandOptionChoice, CommandOptionChoiceValue},
    interaction::{
        Interaction, InteractionData, InteractionType,
        application_command::{CommandDataOption, CommandOptionValue},
    },
};
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};

pub(super) const HELP: &str = "AGY 전용 채널입니다. 프로젝트 채널에 질문하면 새 대화가 생기고, 대화 안에서는 이어서 답합니다.\n!new 질문 · !task 질문 · !ask 질문 · !interview 질문 · !stop · !status · !list [개수] · !archived_list [개수] · !archive · !resume\n실행 중인 대화에 메시지(또는 !steer 지시)를 보내면 현재 단계를 중단하고 새 지시로 이어서 실행합니다.\n/model [model] [effort] · !model [모델ID|default] [none|low|medium|high|xhigh|max|default] · !thinking [none|low|medium|high|xhigh|max|default] (별칭 !effort · !thought)\n/usage [days] (!usage [일수]) · /context [all_threads] [limit] (!context [개수]) · /runners (!runners) · /doctor (!doctor)\n!project add 이름 [경로] · !project list (경로 생략 시 ~/.gemini/projects/이름 을 만듭니다)\n/new · /ask · /interview · /stop · /status · /where · /model · /usage · /context · /list · /archived_list · /runners · /doctor 도 사용할 수 있습니다.";
pub(super) const MODEL_USAGE: &str = "사용법: /model · !model [refresh] · !model 모델ID [none|low|medium|high|xhigh|max|default] · !model default";
pub(super) const THINKING_USAGE: &str = "사용법: !thinking none|low|medium|high|xhigh|max|default";
const INTERVIEW_PREFIX: &str = include_str!("../../action_executor/interview_prompt.txt");

#[derive(Debug, PartialEq, Eq)]
#[allow(
    clippy::option_option,
    reason = "outer Option indicates whether effort was specified; inner Option is Some(level) vs None (default)"
)]
pub(in crate::agy) enum Action {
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
    pub(in crate::agy) const fn is_control(&self) -> bool {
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

pub(super) fn parse(text: &str) -> Action {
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

pub(super) fn strip_bot_mention(text: &str, bot: Option<u64>) -> &str {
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

fn slash_model_action(options: &[CommandDataOption]) -> Action {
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

fn opt_int(options: &[CommandDataOption], name: &str, default: i64, min: i64, max: i64) -> u32 {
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

fn opt_bool(options: &[CommandDataOption], name: &str) -> bool {
    options
        .iter()
        .find_map(|o| match (&o.value, o.name == name) {
            (CommandOptionValue::Boolean(v), true) => Some(*v),
            _ => None,
        })
        .unwrap_or(false)
}

pub(in crate::agy) fn slash_action(event: &Interaction) -> Action {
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

pub(in crate::agy) fn autocomplete(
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
