//! Live status card: folds a turn's ACP `session/update` events into one
//! Discord message that the worker edits in place (AGY and Codex).
use crate::redaction::{
    active_tail_has_sensitive_context, authority_terminator, find_unclosed_quote,
    quote_opens_secret, redact_sensitive_text, redact_streaming_text, unfinished_authority,
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    fmt::Write,
    time::{Duration, Instant},
};

const THOUGHT_TAIL: usize = 240;
const SHOWN_TOOLS: usize = 6;
const MAX_ACTIVE_TOOLS: usize = 24;
const MAX_COMPLETED_TOOLS: usize = 12;
const MAX_STORED_TOOL_ID: usize = 64;
const MAX_STORED_TOOL_NAME: usize = 48;
const MAX_STORED_TOOL_TITLE: usize = 128;
const MAX_CARD: usize = 1800;

pub(crate) fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

#[derive(Default)]
enum ThoughtMode {
    #[default]
    Normal,
    Pem,
    UrlUserinfo,
    SecretUntilWs,
    SecretUntilEol,
    SecretQuote {
        quote: u8,
        escaped: bool,
    },
}

#[derive(Default)]
struct ThoughtStream {
    buf: String,
    mode: ThoughtMode,
    pem_tail: String,
    #[cfg(test)]
    compactions: usize,
}

impl ThoughtStream {
    fn clear(&mut self) {
        self.buf.clear();
        self.mode = ThoughtMode::Normal;
        self.pem_tail.clear();
    }

    fn append(&mut self, mut chunk: &str) {
        while !chunk.is_empty() {
            if matches!(self.mode, ThoughtMode::Pem) {
                self.pem_tail.push_str(chunk);
                if let Some(end_pos) = self.pem_tail.find("-----END ")
                    && let Some(close_rel) = self.pem_tail[end_pos + 9..].find("-----")
                {
                    let after_end = end_pos + 9 + close_rel + 5;
                    let remainder = self.pem_tail[after_end..].to_owned();
                    self.mode = ThoughtMode::Normal;
                    self.pem_tail.clear();
                    if !remainder.is_empty() {
                        self.append(&remainder);
                    }
                    return;
                }
                if self.pem_tail.len() > 128 {
                    let mut cut = self.pem_tail.len() - 64;
                    while !self.pem_tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    self.pem_tail.drain(..cut);
                }
                return;
            }
            if matches!(self.mode, ThoughtMode::UrlUserinfo) {
                if let Some(pos) = chunk.find(authority_terminator) {
                    let ch = chunk[pos..].chars().next().expect("boundary char");
                    self.mode = ThoughtMode::Normal;
                    if ch == '@' {
                        if let Some(stripped) = self.buf.strip_suffix("[…]") {
                            self.buf = format!("{stripped}[REDACTED]@");
                        } else {
                            self.buf.push_str("[REDACTED]@");
                        }
                        chunk = &chunk[pos + 1..];
                    } else {
                        chunk = &chunk[pos..];
                    }
                    continue;
                }
                return;
            }
            if matches!(self.mode, ThoughtMode::SecretUntilEol) {
                if let Some(nl) = chunk.find(['\n', '\r']) {
                    self.mode = ThoughtMode::Normal;
                    chunk = &chunk[nl..];
                    continue;
                }
                return;
            }
            if let ThoughtMode::SecretQuote {
                quote,
                ref mut escaped,
            } = self.mode
            {
                let closed = chunk.bytes().position(|b| {
                    if *escaped {
                        *escaped = false;
                        return false;
                    }
                    *escaped = b == b'\\';
                    b == quote
                });
                let Some(end) = closed else { return };
                self.mode = ThoughtMode::Normal;
                chunk = &chunk[end + 1..];
                continue;
            }
            if matches!(self.mode, ThoughtMode::SecretUntilWs) {
                if let Some(end) = chunk.find(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '}' | '&')
                }) {
                    self.mode = ThoughtMode::Normal;
                    chunk = &chunk[end..];
                    continue;
                }
                return;
            }
            self.buf.push_str(chunk);
            self.compact_if_oversized();
            return;
        }
    }

    /// Redacts BEFORE truncating using explicit syntactic state (PEM, URL userinfo,
    /// Cookie/Auth line, quoted secret, unquoted secret) so arbitrarily long credentials
    /// (>20KiB) never lose their sensitive context when the prefix trims (H5).
    fn compact_if_oversized(&mut self) {
        const MAX_RAW_BUF: usize = 4 * THOUGHT_TAIL * 4;
        const KEEP_BUF: usize = 2 * THOUGHT_TAIL * 4;
        if self.buf.len() <= MAX_RAW_BUF {
            return;
        }
        #[cfg(test)]
        {
            self.compactions = self.compactions.saturating_add(1);
        }
        // 1. Unclosed PEM block.
        if let Some(begin_pos) = self.buf.rfind("-----BEGIN ")
            && !self.buf[begin_pos..].contains("-----END ")
        {
            let prefix = redact_sensitive_text(&self.buf[..begin_pos]);
            self.buf = format!("{prefix}[REDACTED_KEY]");
            self.mode = ThoughtMode::Pem;
            self.pem_tail.clear();
            self.trim_redacted_prefix(KEEP_BUF);
            return;
        }
        let split_at = self
            .buf
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let tail_tok = &self.buf[split_at..];
        // 2. Even colonless userinfo is sensitive until the authority ends.
        if unfinished_authority(tail_tok).is_some() {
            self.buf = redact_streaming_text(&self.buf);
            self.mode = ThoughtMode::UrlUserinfo;
            self.trim_redacted_prefix(KEEP_BUF);
            return;
        }
        let tail_line = self.buf.rsplit(['\n', '\r']).next().unwrap_or(&self.buf);
        let tail_line_lower = tail_line.to_ascii_lowercase();
        let ends_clean = self.buf.ends_with(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '}' | '&')
        });
        // 3. Unclosed Cookie / Authorization header line.
        if !self.buf.ends_with(['\n', '\r'])
            && (tail_line_lower.contains("cookie:")
                || tail_line_lower.contains("authorization:")
                || tail_line_lower.contains("proxy-authorization:"))
        {
            self.buf = redact_streaming_text(&self.buf);
            self.mode = ThoughtMode::SecretUntilEol;
            self.trim_redacted_prefix(KEEP_BUF);
            return;
        }
        // 4. Unclosed quoted secret value (even if chunk ends on whitespace/comma inside quotes).
        if let Some((quote, escaped, open_pos)) = find_unclosed_quote(tail_line)
            && (active_tail_has_sensitive_context(&self.buf)
                || quote_opens_secret(&tail_line[..open_pos])
                || tail_line_lower.contains("password")
                || tail_line_lower.contains("secret")
                || tail_line_lower.contains("token"))
        {
            self.buf = redact_streaming_text(&self.buf);
            self.mode = ThoughtMode::SecretQuote { quote, escaped };
            self.trim_redacted_prefix(KEEP_BUF);
            return;
        }
        // 5. Active unquoted secret token.
        if !ends_clean && active_tail_has_sensitive_context(&self.buf) {
            self.buf = redact_streaming_text(&self.buf);
            self.mode = ThoughtMode::SecretUntilWs;
            self.trim_redacted_prefix(KEEP_BUF);
            return;
        }
        // 5. Ordinary text: redact complete prefix before the trailing token, then trim.
        if split_at > 0 {
            let mut next = redact_sensitive_text(&self.buf[..split_at]);
            next.push_str(&self.buf[split_at..]);
            self.buf = next;
        }
        self.trim_redacted_prefix(KEEP_BUF);
    }

    fn trim_redacted_prefix(&mut self, keep_bytes: usize) {
        if self.buf.len() <= keep_bytes {
            return;
        }
        let mut cut = self.buf.len() - keep_bytes;
        while !self.buf.is_char_boundary(cut) {
            cut += 1;
        }
        if let Some(ws_rel) = self.buf[cut..].find(char::is_whitespace)
            && ws_rel < keep_bytes / 2
        {
            let ch = self.buf[cut + ws_rel..].chars().next().expect("ws char");
            cut += ws_rel + ch.len_utf8();
        }
        self.buf.drain(..cut);
    }

    fn render_streaming(&self) -> String {
        redact_streaming_text(&self.buf)
    }

    #[cfg(test)]
    const fn len(&self) -> usize {
        self.buf.len()
    }
}

struct Tool {
    generation: u64,
    seq: usize,
    id: String,
    name: String,
    title: String,
    status: String,
    started: Instant,
    finished: Option<Duration>,
}

pub(crate) struct Card {
    pub label: String,
    subject: &'static str,
    footer: &'static str,
    started: Instant,
    last_activity: Instant,
    thought: ThoughtStream,
    active_tools: HashMap<(u64, String), Tool>,
    completed_tools: VecDeque<Tool>,
    total_tools: usize,
    steer_generation: u64,
    thought_tokens: Option<u64>,
    steer: Option<String>,
}

/// Whitespace-collapsed last `max` characters, `…`-prefixed when cut.
fn tail(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= max {
        return flat;
    }
    let kept: String = flat.chars().skip(count - max).collect();
    format!("…{kept}")
}

fn bound_tool_id(id: &str) -> String {
    if id.chars().count() <= MAX_STORED_TOOL_ID {
        return id.to_owned();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let prefix: String = id.chars().take(MAX_STORED_TOOL_ID - 17).collect();
    format!("{prefix}#{hash:016x}")
}

fn head(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let kept: String = flat.chars().take(max).collect();
    format!("{kept}…")
}

const AGY_FOOTER: &str = "\n(중단: !stop · 추가 지시/방향 전환: 메시지 입력)";

impl Card {
    pub fn new(label: String) -> Self {
        Self::with_chrome(label, "AGY", AGY_FOOTER)
    }

    pub(crate) fn with_chrome(label: String, subject: &'static str, footer: &'static str) -> Self {
        let now = Instant::now();
        Self {
            label,
            subject,
            footer,
            started: now,
            last_activity: now,
            thought: ThoughtStream::default(),
            active_tools: HashMap::new(),
            completed_tools: VecDeque::new(),
            total_tools: 0,
            steer_generation: 0,
            thought_tokens: None,
            steer: None,
        }
    }

    pub(crate) fn touch_activity(&mut self) {
        self.last_activity = Instant::now();
    }

    pub(crate) fn append_thought(&mut self, chunk: &str) -> bool {
        self.last_activity = Instant::now();
        if chunk.is_empty() {
            return false;
        }
        self.thought.append(chunk);
        true
    }

    pub(crate) fn upsert_tool(
        &mut self,
        id: &str,
        name: Option<String>,
        title: Option<String>,
        status: Option<String>,
        duration_override: Option<Duration>,
    ) {
        let now = Instant::now();
        self.last_activity = now;
        let generation = self.steer_generation;
        let bounded_id = bound_tool_id(id);
        let key = (generation, bounded_id.clone());
        let bounded_name = name.map(|v| head(&redact_sensitive_text(&v), MAX_STORED_TOOL_NAME));
        let bounded_title = title.map(|v| head(&redact_sensitive_text(&v), MAX_STORED_TOOL_TITLE));
        if let Some(tool) = self.active_tools.get_mut(&key) {
            if let Some(value) = bounded_name {
                tool.name = value;
            }
            if let Some(value) = bounded_title {
                tool.title = value;
            }
            if let Some(value) = status {
                tool.status = value;
            }
            if matches!(tool.status.as_str(), "completed" | "failed") {
                if let Some(duration) = duration_override {
                    tool.finished = Some(duration);
                } else if tool.finished.is_none() {
                    tool.finished = Some(now.saturating_duration_since(tool.started));
                }
                if let Some(done_tool) = self.active_tools.remove(&key) {
                    self.push_completed_tool(done_tool);
                }
            }
            return;
        }
        if let Some(tool) = self
            .completed_tools
            .iter_mut()
            .rev()
            .find(|t| t.generation == generation && t.id == bounded_id)
        {
            if let Some(value) = bounded_name {
                tool.name = value;
            }
            if let Some(value) = bounded_title {
                tool.title = value;
            }
            if let Some(value) = status {
                tool.status = value;
            }
            if let Some(duration) = duration_override {
                tool.finished = Some(duration);
            }
            return;
        }
        let seq = self.total_tools;
        self.total_tools = self.total_tools.saturating_add(1);
        let status = status.unwrap_or_else(|| "in_progress".into());
        let is_done = matches!(status.as_str(), "completed" | "failed");
        let finished = is_done.then(|| duration_override.unwrap_or(Duration::ZERO));
        let tool = Tool {
            generation,
            seq,
            id: bounded_id,
            name: bounded_name.unwrap_or_default(),
            title: bounded_title.unwrap_or_default(),
            status,
            started: now,
            finished,
        };
        if is_done {
            self.push_completed_tool(tool);
        } else {
            // L6: bound active_tools so missed completion updates cannot grow unboundedly.
            while self.active_tools.len() >= MAX_ACTIVE_TOOLS {
                let Some(oldest_key) = self
                    .active_tools
                    .iter()
                    .min_by_key(|(_, entry)| entry.seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(mut evicted) = self.active_tools.remove(&oldest_key) {
                    evicted
                        .finished
                        .get_or_insert_with(|| now.saturating_duration_since(evicted.started));
                    self.push_completed_tool(evicted);
                }
            }
            self.active_tools.insert(key, tool);
        }
    }

    fn push_completed_tool(&mut self, tool: Tool) {
        while self.completed_tools.len() >= MAX_COMPLETED_TOOLS {
            self.completed_tools.pop_front();
        }
        self.completed_tools.push_back(tool);
    }

    /// Folds one update in; `true` when the visible card changed.
    pub fn apply(&mut self, update: &Value) -> bool {
        match update["sessionUpdate"].as_str() {
            Some("agent_thought_chunk") => {
                self.touch_activity();
                let Some(chunk) = update["content"]["text"].as_str() else {
                    return false;
                };
                self.append_thought(chunk);
                true
            }
            Some("tool_call" | "tool_call_update") => {
                self.touch_activity();
                let Some(id) = update["toolCallId"].as_str() else {
                    return false;
                };
                let field = |key: &str| {
                    update[key]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let (name, title, status) = (
                    field("name").or_else(|| field("kind")),
                    field("title"),
                    field("status"),
                );
                self.upsert_tool(id, name, title, status, None);
                true
            }
            Some("agent_message_chunk") => {
                self.touch_activity();
                false
            }
            Some("usage_update") => {
                self.touch_activity();
                if let Some(tokens) = update["usage"]["thoughtTokens"].as_u64() {
                    self.thought_tokens = Some(tokens);
                }
                false
            }
            _ => false,
        }
    }

    /// A steered follow-up turn starts; its new thinking replaces the old and
    /// any unfinished active tools from the interrupted turn are retired with
    /// explicit `interrupted` status and isolated steer-generation keys (L6).
    pub fn steer(&mut self, prompt: &str) {
        let now = Instant::now();
        let mut stale: Vec<Tool> = self.active_tools.drain().map(|(_, tool)| tool).collect();
        stale.sort_by_key(|tool| tool.seq);
        for mut tool in stale {
            tool.status = "interrupted".into();
            tool.finished
                .get_or_insert_with(|| now.saturating_duration_since(tool.started));
            self.push_completed_tool(tool);
        }
        self.steer_generation = self.steer_generation.saturating_add(1);
        self.steer = Some(head(&redact_sensitive_text(prompt), 80));
        self.thought.clear();
        self.last_activity = now;
    }

    fn tool_lines(&self, text: &mut String) {
        let mut recent: Vec<&Tool> = self
            .completed_tools
            .iter()
            .chain(self.active_tools.values())
            .collect();
        recent.sort_by_key(|tool| tool.seq);
        let skip = recent.len().saturating_sub(SHOWN_TOOLS);
        for tool in &recent[skip..] {
            let icon = match tool.status.as_str() {
                "completed" => "✅",
                "failed" => "❌",
                "interrupted" => "⏹️",
                _ => "⏳",
            };
            let what = match (tool.name.is_empty(), tool.title.is_empty()) {
                (false, false) => format!("{} · {}", tool.name, tool.title),
                (false, true) => tool.name.clone(),
                (true, false) => tool.title.clone(),
                (true, true) => "도구".into(),
            };
            let redacted = redact_sensitive_text(&what);
            let elapsed = format_elapsed(tool.finished.unwrap_or_else(|| tool.started.elapsed()));
            let _ = write!(text, "\n- {icon} {} ({elapsed})", head(&redacted, 96));
        }
    }

    fn fit(text: String) -> String {
        if text.chars().count() <= MAX_CARD {
            return text;
        }
        text.chars().take(MAX_CARD).collect()
    }

    pub fn running(&self) -> String {
        let safe_label = redact_sensitive_text(&self.label);
        let mut text = if safe_label.is_empty() {
            format!(
                "🧠 {} 추론 및 작업 중… ({} · 활동 {} 전)",
                self.subject,
                format_elapsed(self.started.elapsed()),
                format_elapsed(self.last_activity.elapsed()),
            )
        } else {
            format!(
                "🧠 {} 추론 및 작업 중… ({} · {} · 활동 {} 전)",
                self.subject,
                safe_label,
                format_elapsed(self.started.elapsed()),
                format_elapsed(self.last_activity.elapsed()),
            )
        };
        if let Some(steer) = &self.steer {
            let _ = write!(text, "\n🔄 방향 전환 반영 중: \"{steer}\"");
        }
        let redacted_thought = self.thought.render_streaming();
        let thought = tail(&redacted_thought, THOUGHT_TAIL);
        if thought.is_empty() {
            text.push_str("\n💭 생각 중…");
        } else {
            let _ = write!(text, "\n💭 생각 중: {thought}");
        }
        if self.total_tools > 0 {
            text.push_str("\n🔧 도구 실행:");
            self.tool_lines(&mut text);
        }
        text.push_str(self.footer);
        Self::fit(text)
    }

    /// The final card, e.g. `finished("✅ AGY 작업 완료")`.
    pub fn finished(&self, headline: &str) -> String {
        let safe_label = redact_sensitive_text(&self.label);
        let mut text = if safe_label.is_empty() {
            format!(
                "{headline} ({} · 도구 {}회",
                format_elapsed(self.started.elapsed()),
                self.total_tools
            )
        } else {
            format!(
                "{headline} ({} · {} · 도구 {}회",
                safe_label,
                format_elapsed(self.started.elapsed()),
                self.total_tools
            )
        };
        if let Some(tokens) = self.thought_tokens {
            let _ = write!(text, " · 생각 {tokens} 토큰");
        }
        text.push(')');
        self.tool_lines(&mut text);
        Self::fit(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(kind: &str, id: &str, name: Option<&str>, status: &str) -> Value {
        let mut update = json!({"sessionUpdate":kind,"toolCallId":id,"status":status});
        if let Some(name) = name {
            update["name"] = json!(name);
            update["title"] = json!(format!("{name} target"));
        }
        update
    }

    #[test]
    fn card_shows_thought_tail_tool_states_and_final_summary() {
        let mut card = Card::new("gemini-4-neon-high · 추론 xhigh".into());
        let initial = card.running();
        assert!(
            initial.starts_with(
                "🧠 AGY 추론 및 작업 중… (gemini-4-neon-high · 추론 xhigh · 0s · 활동 0s 전)"
            ),
            "{initial}"
        );
        assert!(initial.contains("\n💭 생각 중…\n"), "{initial}");
        assert!(!initial.contains("🔧"), "no tool section before tools");
        assert!(initial.ends_with("(중단: !stop · 추가 지시/방향 전환: 메시지 입력)"));

        assert!(card.apply(&json!({"sessionUpdate":"agent_thought_chunk",
            "content":{"type":"text","text":"Reading\nthe   README "}})));
        assert!(card.apply(&tool("tool_call", "a", Some("read_file"), "in_progress")));
        assert!(card.apply(&tool("tool_call", "b", Some("run"), "in_progress")));
        // A partial update keeps name/title and only flips the status.
        assert!(card.apply(&tool("tool_call_update", "a", None, "completed")));
        assert!(card.apply(&tool("tool_call_update", "b", None, "failed")));
        assert!(!card.apply(&json!({"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":"answer"}})));
        assert!(!card.apply(&json!({"sessionUpdate":"usage_update",
            "usage":{"thoughtTokens":42}})));
        let live = card.running();
        assert!(
            live.contains("\n💭 생각 중: Reading the README\n"),
            "{live}"
        );
        assert!(
            live.contains(
                "\n🔧 도구 실행:\n- ✅ read_file · read_file target (0s)\n- ❌ run · run target (0s)"
            ),
            "{live}"
        );

        let done = card.finished("✅ AGY 작업 완료");
        assert!(
            done.starts_with(
                "✅ AGY 작업 완료 (gemini-4-neon-high · 추론 xhigh · 0s · 도구 2회 · 생각 42 토큰)"
            ),
            "{done}"
        );
        assert!(done.contains("- ✅ read_file"), "{done}");
    }

    #[test]
    fn card_stays_bounded_with_long_thoughts_and_many_tools() {
        let mut card = Card::new("기본 모델".into());
        for index in 0..20 {
            card.apply(&tool(
                "tool_call",
                &index.to_string(),
                Some("t"),
                "completed",
            ));
            card.apply(&json!({"sessionUpdate":"agent_thought_chunk",
                "content":{"text":"생각".repeat(500)}}));
        }
        let live = card.running();
        assert!(live.starts_with("🧠 AGY 추론 및 작업 중… (기본 모델 · "));
        assert_eq!(live.matches("\n- ✅ ").count(), SHOWN_TOOLS);
        let thought = live.lines().find(|l| l.starts_with("💭")).unwrap();
        assert_eq!(
            thought.chars().count(),
            "💭 생각 중: …".chars().count() + THOUGHT_TAIL
        );
        assert!(card.thought.len() <= 8 * THOUGHT_TAIL * 4);
        assert!(live.chars().count() <= MAX_CARD);
        assert!(card.finished("⚠️ AGY 작업 실패").contains("도구 20회"));
        card.steer("새 방향으로\n바꿔 줘");
        let steered = card.running();
        assert!(steered.contains("\n🔄 방향 전환 반영 중: \"새 방향으로 바꿔 줘\"\n💭 생각 중…"));
    }

    #[test]
    fn format_elapsed_formats_seconds_and_minutes() {
        assert_eq!(format_elapsed(Duration::from_secs(0)), "0s");
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(format_elapsed(Duration::from_mins(1)), "1m 00s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn compacted_secret_preserves_escape_across_chunks() {
        let mut card = Card::new("model".into());
        card.append_thought(&format!("PASSWORD=\"{}\\", "s".repeat(25 * 1024)));
        assert!(card.thought.compactions > 0);
        card.append_thought("\"STILL_SECRET_AFTER_ESCAPE\" VISIBLE_AFTER_CLOSE");
        let text = card.running();
        assert!(!text.contains("STILL_SECRET_AFTER_ESCAPE"));
        assert!(text.contains("VISIBLE_AFTER_CLOSE"));
    }

    #[test]
    fn compacted_spaced_quoted_and_attached_credentials_never_leak() {
        for (input, expected) in [
            (
                r#"curl -u"alice:FAKEVALUE ABC" -L && echo ok"#,
                "curl -u[REDACTED] -L && echo ok",
            ),
            ("curl -ualice:'FAKEVALUE ABC';ls", "curl -u[REDACTED];ls"),
        ] {
            assert_eq!(redact_sensitive_text(input), expected);
        }
        for prefix in ["API_KEY = \"", "curl -u\"", "curl -ualice:\""] {
            let mut t = ThoughtStream::default();
            t.append(&format!("{prefix}{}DUMMYONE", "a ".repeat(13000)));
            assert!(t.compactions > 0, "{prefix}");
            t.append(" DUMMYTWO\" VISIBLE_AFTER_CLOSE");
            let view = t.render_streaming();
            assert!(
                !view.contains("DUMMYONE") && !view.contains("DUMMYTWO"),
                "{prefix}: {view}"
            );
            assert!(view.contains("VISIBLE_AFTER_CLOSE"), "{prefix}: {view}");
        }
        for prefix in ["PASSWORD = ", "curl -ualice:"] {
            let mut t = ThoughtStream::default();
            t.append(&format!("{prefix}{}", "x".repeat(25 * 1024)));
            assert!(t.compactions > 0, "{prefix}");
            t.append("xxCONTINUED VISIBLE_AFTER_SPACE");
            let view = t.render_streaming();
            assert!(
                !view.contains("xxxx") && !view.contains("CONTINUED"),
                "{prefix}: {view}"
            );
            assert!(view.contains("VISIBLE_AFTER_SPACE"), "{prefix}: {view}");
        }
    }

    #[test]
    fn card_redacts_split_thought_secrets_and_caps_active_tools() {
        let mut card = Card::new("기본 모델".into());
        card.append_thought("checking header Authorization: Bearer ");
        card.append_thought("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature12345");
        card.append_thought(" and sk-proj-");
        card.append_thought("abcdefghijklmnop123456");
        let rendered = card.running();
        assert!(!rendered.contains("signature12345"), "{rendered}");
        assert!(!rendered.contains("abcdefghijklmnop"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");

        // L6: missing completion notifications must not grow active_tools beyond MAX_ACTIVE_TOOLS.
        for i in 0..40 {
            card.upsert_tool(
                &format!("long-id-{i}-{}", "x".repeat(120)),
                Some("cmd".into()),
                Some("echo ok".into()),
                Some("in_progress".into()),
                None,
            );
        }
        assert!(card.active_tools.len() <= MAX_ACTIVE_TOOLS);
        assert!(
            card.active_tools
                .keys()
                .all(|(_, k)| k.chars().count() <= MAX_STORED_TOOL_ID)
        );
        card.steer("new turn with --password=\"top secret\"");
        assert!(card.active_tools.is_empty());
        let after_steer = card.running();
        assert!(!after_steer.contains("top secret"));
        assert!(
            after_steer.contains("⏹️"),
            "retired tools must show interrupted status: {after_steer}"
        );

        // L6: tuple `(generation, id)` key prevents both same-ID reuse AND `"g1:x"` vs `"x"` collisions.
        let mut l6_card = Card::new("model".into());
        l6_card.upsert_tool(
            "g1:x",
            Some("cmd".into()),
            Some("gen0-literal-prefix".into()),
            Some("completed".into()),
            None,
        );
        l6_card.steer("steer to gen 1");
        l6_card.upsert_tool(
            "x",
            Some("cmd".into()),
            Some("gen1-plain-x".into()),
            Some("completed".into()),
            None,
        );
        let done = l6_card.finished("✅ 완료");
        assert!(done.contains("gen0-literal-prefix"), "{done}");
        assert!(done.contains("gen1-plain-x"), "{done}");
    }

    #[test]
    fn thought_stream_over_24kib_compacts_password_pem_and_url_without_leaks() {
        // Real >24KiB streaming inputs (explicitly asserting `compactions > 0`, Round 5 H5 3.3).
        let mut long_pwd = Card::new("model".into());
        long_pwd.append_thought("prefix PASSWORD=");
        let mut pushed_bytes = 0;
        for _ in 0..420 {
            let chunk = "SECRETCHUNK1234567890SECRETCHUNK1234567890SECRETCHUNK1234567890";
            pushed_bytes += chunk.len();
            long_pwd.append_thought(chunk);
            let live = long_pwd.running();
            assert!(!live.contains("SECRETCHUNK"), "long pwd leaked: {live}");
        }
        assert!(pushed_bytes > 24 * 1024);
        assert!(
            long_pwd.thought.compactions > 0,
            "PASSWORD test MUST trigger ThoughtStream compaction"
        );
        long_pwd.append_thought(" tail_ok");
        let after_pwd = long_pwd.running();
        assert!(after_pwd.contains("tail_ok"), "{after_pwd}");
        assert!(!after_pwd.contains("SECRETCHUNK"), "{after_pwd}");

        let mut long_pem = Card::new("model".into());
        long_pem.append_thought("key -----BEGIN PRIVATE KEY-----\n");
        let mut pushed_bytes = 0;
        for _ in 0..520 {
            let chunk = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQ\n";
            pushed_bytes += chunk.len();
            long_pem.append_thought(chunk);
            let live = long_pem.running();
            assert!(!live.contains("MIIEvQIBADAN"), "long PEM leaked: {live}");
        }
        assert!(pushed_bytes > 24 * 1024);
        assert!(
            long_pem.thought.compactions > 0,
            "PEM test MUST trigger ThoughtStream compaction"
        );
        long_pem.append_thought("-----END PRIVATE KEY-----\nafter_pem");
        let after_pem = long_pem.running();
        assert!(after_pem.contains("after_pem"), "{after_pem}");
        assert!(!after_pem.contains("MIIEvQIBADAN"), "{after_pem}");

        let mut long_url = Card::new("model".into());
        long_url.append_thought("visit https://user:");
        let mut pushed_bytes = 0;
        for _ in 0..420 {
            let chunk = "URLSECRET1234567890URLSECRET1234567890URLSECRET1234567890123";
            pushed_bytes += chunk.len();
            long_url.append_thought(chunk);
            let live = long_url.running();
            assert!(
                !live.contains("URLSECRET"),
                "long URL userinfo leaked: {live}"
            );
        }
        assert!(pushed_bytes > 24 * 1024);
        assert!(
            long_url.thought.compactions > 0,
            "URL test MUST trigger ThoughtStream compaction"
        );
        long_url.append_thought("FAKEVALUE");
        assert!(!long_url.running().contains("FAKEVALUE"));
        long_url.append_thought("@example.invalid/v1 done");
        let after_url = long_url.running();
        assert!(!after_url.contains("URLSECRET"), "{after_url}");
        assert!(!after_url.contains("FAKEVALUE"), "{after_url}");
        assert!(
            after_url.contains("[REDACTED]@example.invalid/v1 done"),
            "{after_url}"
        );
    }

    #[test]
    fn thought_stream_over_24kib_compacts_quoted_password_and_cookie_without_leaks() {
        let mut long_quoted = Card::new("model".into());
        long_quoted.append_thought("export PASSWORD=\"");
        let mut pushed_bytes = 0;
        for _ in 0..560 {
            let chunk = "QUOTEDSECRET1234567890, QUOTEDSECRET1234567890 ";
            pushed_bytes += chunk.len();
            long_quoted.append_thought(chunk);
            let live = long_quoted.running();
            assert!(
                !live.contains("QUOTEDSECRET"),
                "long quoted secret leaked: {live}"
            );
        }
        assert!(pushed_bytes > 24 * 1024);
        assert!(
            long_quoted.thought.compactions > 0,
            "quoted secret test MUST trigger ThoughtStream compaction"
        );
        long_quoted.append_thought("\" after_quote");
        let after_quoted = long_quoted.running();
        assert!(after_quoted.contains("after_quote"), "{after_quoted}");
        assert!(!after_quoted.contains("QUOTEDSECRET"), "{after_quoted}");

        let mut long_cookie = Card::new("model".into());
        long_cookie.append_thought("Cookie: a=1; sid=");
        let mut pushed_bytes = 0;
        for _ in 0..500 {
            let chunk = "COOKIESECRET1234567890; extra=COOKIESECRET1234567890 ";
            pushed_bytes += chunk.len();
            long_cookie.append_thought(chunk);
            let live = long_cookie.running();
            assert!(!live.contains("COOKIESECRET"), "long Cookie leaked: {live}");
        }
        assert!(pushed_bytes > 24 * 1024);
        assert!(
            long_cookie.thought.compactions > 0,
            "Cookie test MUST trigger ThoughtStream compaction"
        );
        long_cookie.append_thought("\nafter_cookie");
        let after_cookie = long_cookie.running();
        assert!(after_cookie.contains("after_cookie"), "{after_cookie}");
        assert!(!after_cookie.contains("COOKIESECRET"), "{after_cookie}");
    }
}
