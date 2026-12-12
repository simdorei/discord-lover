//! Live AGY status card (Mode A): folds a turn's ACP `session/update` events
//! into one Discord message that the worker edits in place.
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    fmt::Write,
    time::{Duration, Instant},
};

const THOUGHT_TAIL: usize = 240;
const SHOWN_TOOLS: usize = 6;
const MAX_COMPLETED_TOOLS: usize = 12;
const MAX_STORED_TOOL_NAME: usize = 48;
const MAX_STORED_TOOL_TITLE: usize = 128;
const MAX_CARD: usize = 1800;
pub(super) const STREAM_LIMIT: usize = 1850;
pub(super) const STREAM_START_DELAY: Duration = Duration::from_millis(1500);

pub(crate) fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

struct Tool {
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
    thought: String,
    active_tools: HashMap<String, Tool>,
    completed_tools: VecDeque<Tool>,
    total_tools: usize,
    thought_tokens: Option<u64>,
    steer: Option<String>,
}

pub(super) fn label(model: Option<&str>, thought_level: Option<&str>) -> String {
    let model = model.unwrap_or("기본 모델");
    thought_level.map_or_else(
        || model.to_owned(),
        |level| format!("{model} · 추론 {level}"),
    )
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
            thought: String::new(),
            active_tools: HashMap::new(),
            completed_tools: VecDeque::new(),
            total_tools: 0,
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
        self.thought.push_str(chunk);
        // Only the tail is ever shown; keep the buffer bounded.
        if self.thought.len() > 8 * THOUGHT_TAIL * 4 {
            let mut cut = self.thought.len() - 2 * THOUGHT_TAIL * 4;
            while !self.thought.is_char_boundary(cut) {
                cut += 1;
            }
            self.thought.drain(..cut);
        }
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
        let bounded_name = name.map(|v| head(&v, MAX_STORED_TOOL_NAME));
        let bounded_title = title.map(|v| head(&v, MAX_STORED_TOOL_TITLE));
        if let Some(tool) = self.active_tools.get_mut(id) {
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
                if let Some(done_tool) = self.active_tools.remove(id) {
                    self.push_completed_tool(done_tool);
                }
            }
            return;
        }
        if let Some(tool) = self.completed_tools.iter_mut().rev().find(|t| t.id == id) {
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
            seq,
            id: id.to_owned(),
            name: bounded_name.unwrap_or_default(),
            title: bounded_title.unwrap_or_default(),
            status,
            started: now,
            finished,
        };
        if is_done {
            self.push_completed_tool(tool);
        } else {
            self.active_tools.insert(id.to_owned(), tool);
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

    /// A steered follow-up turn starts; its new thinking replaces the old.
    pub fn steer(&mut self, prompt: &str) {
        self.steer = Some(head(prompt, 80));
        self.thought.clear();
        self.last_activity = Instant::now();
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
                _ => "⏳",
            };
            let what = match (tool.name.is_empty(), tool.title.is_empty()) {
                (false, false) => format!("{} · {}", tool.name, tool.title),
                (false, true) => tool.name.clone(),
                (true, false) => tool.title.clone(),
                (true, true) => "도구".into(),
            };
            let elapsed = format_elapsed(tool.finished.unwrap_or_else(|| tool.started.elapsed()));
            let _ = write!(text, "\n- {icon} {} ({elapsed})", head(&what, 96));
        }
    }

    fn fit(text: String) -> String {
        if text.chars().count() <= MAX_CARD {
            return text;
        }
        text.chars().take(MAX_CARD).collect()
    }

    pub fn running(&self) -> String {
        let mut text = if self.label.is_empty() {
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
                self.label,
                format_elapsed(self.started.elapsed()),
                format_elapsed(self.last_activity.elapsed()),
            )
        };
        if let Some(steer) = &self.steer {
            let _ = write!(text, "\n🔄 방향 전환 반영 중: \"{steer}\"");
        }
        let thought = tail(&self.thought, THOUGHT_TAIL);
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
        let mut text = if self.label.is_empty() {
            format!(
                "{headline} ({} · 도구 {}회",
                format_elapsed(self.started.elapsed()),
                self.total_tools
            )
        } else {
            format!(
                "{headline} ({} · {} · 도구 {}회",
                self.label,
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

#[derive(Debug, Eq, PartialEq)]
pub(super) enum StreamOp {
    Create {
        text: String,
        seal: bool,
        next_byte: usize,
    },
    Edit {
        message: u64,
        text: String,
        seal: bool,
        next_byte: usize,
    },
}

/// Pure state machine for real-time Discord answer streaming with 1,850-char
/// rollover, interim-speech sealing on tool/thought boundaries, and lossless
/// fallback when live edits fail or are unavailable.
pub(super) struct LiveStream {
    all_received: String,
    sealed_end: usize,
    committed_end: usize,
    active_message: Option<u64>,
    active_text: String,
    active_end: usize,
    segment_started: Option<Instant>,
    disabled: bool,
}

fn split_prefix_end(slice: &str, limit: usize) -> usize {
    let prefix_end = slice
        .char_indices()
        .nth(limit)
        .map_or(slice.len(), |(index, _)| index);
    slice[..prefix_end]
        .rfind('\n')
        .filter(|&index| index >= prefix_end / 2 && !slice[..index].trim().is_empty())
        .map_or(prefix_end, |nl| nl + 1)
}

impl LiveStream {
    pub fn new() -> Self {
        Self {
            all_received: String::new(),
            sealed_end: 0,
            committed_end: 0,
            active_message: None,
            active_text: String::new(),
            active_end: 0,
            segment_started: None,
            disabled: false,
        }
    }

    /// Records one ACP update; returns `true` when the streamer may have work.
    pub fn apply(&mut self, update: &Value, now: Instant) -> bool {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let Some(chunk) = update["content"]["text"].as_str() else {
                    return false;
                };
                if chunk.is_empty() {
                    return false;
                }
                self.all_received.push_str(chunk);
                if self.segment_started.is_none()
                    && !self.all_received[self.committed_end..].trim().is_empty()
                {
                    self.segment_started = Some(now);
                }
                !self.disabled
            }
            Some("tool_call" | "tool_call_update" | "agent_thought_chunk") => {
                let start = self.sealed_end.max(self.committed_end);
                if self.all_received.len() > start && !self.all_received[start..].trim().is_empty()
                {
                    if self.active_message.is_some()
                        && self.all_received[self.committed_end..].trim_end() == self.active_text
                    {
                        self.seal_to(self.all_received.len(), now);
                        return false;
                    }
                    self.sealed_end = self.all_received.len();
                    return !self.disabled;
                }
                false
            }
            _ => false,
        }
    }

    /// Returns the next Discord create/edit operation to run, if ready.
    /// When `final_flush` is true, only updates an already-open live message;
    /// any unstarted remainder is left for idempotent delivery in `perform()`.
    pub fn next_op(&mut self, now: Instant, final_flush: bool) -> Option<StreamOp> {
        if self.disabled {
            return None;
        }
        loop {
            if final_flush && self.active_message.is_none() {
                return None;
            }
            if self.committed_end >= self.all_received.len() {
                return None;
            }
            let target_end = if self.sealed_end > self.committed_end {
                self.sealed_end
            } else {
                self.all_received.len()
            };
            let segment_sealed = self.sealed_end > self.committed_end || final_flush;
            if self.active_message.is_none() {
                let raw = &self.all_received[self.committed_end..target_end];
                // Strip only blank separator newlines between rolled-over messages so
                // leading spaces/tabs (e.g. Python/YAML indentation) are preserved (L5).
                let lead = raw.len() - raw.trim_start_matches(['\r', '\n']).len();
                if lead > 0 {
                    self.committed_end += lead;
                    self.sealed_end = self.sealed_end.max(self.committed_end);
                    self.active_end = self.active_end.max(self.committed_end);
                    continue;
                }
            }
            let slice = &self.all_received[self.committed_end..target_end];
            if slice.trim().is_empty() {
                if segment_sealed {
                    self.seal_to(target_end, now);
                    continue;
                }
                return None;
            }
            let over_limit = slice.chars().count() > STREAM_LIMIT;
            let ready = segment_sealed
                || over_limit
                || self.active_message.is_some()
                || self.segment_started.is_some_and(|start| {
                    now.saturating_duration_since(start) >= STREAM_START_DELAY
                });
            if !ready {
                return None;
            }
            let (text, seal, next_byte) = if over_limit {
                let split_at = split_prefix_end(slice, STREAM_LIMIT);
                let head = slice[..split_at].trim_end();
                if head.trim().is_empty() {
                    debug_assert!(self.active_message.is_none());
                    self.seal_to(self.committed_end + split_at, now);
                    continue;
                }
                (head.to_owned(), true, self.committed_end + split_at)
            } else {
                let trimmed = slice.trim_end();
                let next_byte = if segment_sealed {
                    target_end
                } else {
                    self.committed_end + trimmed.len()
                };
                (trimmed.to_owned(), segment_sealed, next_byte)
            };
            if let Some(message) = self.active_message {
                if text == self.active_text {
                    if seal {
                        self.seal_to(next_byte, now);
                        continue;
                    }
                    self.active_end = next_byte;
                    return None;
                }
                return Some(StreamOp::Edit {
                    message,
                    text,
                    seal,
                    next_byte,
                });
            }
            return Some(StreamOp::Create {
                text,
                seal,
                next_byte,
            });
        }
    }

    pub fn record_success(&mut self, op: &StreamOp, created_id: Option<u64>, now: Instant) {
        let (text, seal, next_byte) = match op {
            StreamOp::Create {
                text,
                seal,
                next_byte,
            }
            | StreamOp::Edit {
                text,
                seal,
                next_byte,
                ..
            } => (text, *seal, *next_byte),
        };
        if let Some(id) = created_id {
            self.active_message = Some(id);
        }
        self.active_text.clone_from(text);
        self.active_end = next_byte;
        if seal {
            self.seal_to(next_byte, now);
        }
    }

    pub fn record_failure(&mut self) {
        self.disabled = true;
    }

    /// Earliest instant at which `next_op(..., false)` may have work.
    pub fn next_wake(
        &self,
        last_stream_edit: Option<Instant>,
        edit_interval: Duration,
    ) -> Option<Instant> {
        if self.disabled || self.committed_end >= self.all_received.len() {
            return None;
        }
        let target_end = if self.sealed_end > self.committed_end {
            self.sealed_end
        } else {
            self.all_received.len()
        };
        let segment_sealed = self.sealed_end > self.committed_end;
        let slice = &self.all_received[self.committed_end..target_end];
        if slice.trim().is_empty() && !segment_sealed {
            return None;
        }
        if self.active_message.is_some()
            && !segment_sealed
            && slice.chars().count() <= STREAM_LIMIT
            && (self.active_end == target_end || slice.trim_end() == self.active_text)
        {
            return None;
        }
        let throttle = last_stream_edit.map_or_else(Instant::now, |at| at + edit_interval);
        if segment_sealed || slice.chars().count() > STREAM_LIMIT || self.active_message.is_some() {
            Some(throttle)
        } else {
            self.segment_started
                .map(|start| (start + STREAM_START_DELAY).max(throttle))
        }
    }

    /// Suffix of `full_text` still needing idempotent delivery at turn end.
    pub fn remaining_unsent<'a>(&self, full_text: &'a str) -> Option<&'a str> {
        if !full_text.starts_with(&self.all_received) {
            return Some(full_text);
        }
        // Always advance from the highest confirmed byte offset (active_end covers an
        // already-created live message whose subsequent edit failed — M9).
        let confirmed_end = self.active_end.max(self.committed_end);
        if confirmed_end >= full_text.len() {
            return None;
        }
        let rest = full_text[confirmed_end..]
            .trim_start_matches(['\r', '\n'])
            .trim_end();
        (!rest.trim().is_empty()).then_some(rest)
    }

    fn seal_to(&mut self, next_byte: usize, now: Instant) {
        self.committed_end = next_byte;
        self.sealed_end = self.sealed_end.max(next_byte);
        self.active_message = None;
        self.active_text.clear();
        self.active_end = next_byte;
        self.segment_started =
            (!self.all_received[self.committed_end..].trim().is_empty()).then_some(now);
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
        let mut card = Card::new(label(Some("gemini-4-neon-high"), Some("xhigh")));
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
        let mut card = Card::new(label(None, None));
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
    fn live_stream_waits_for_start_delay_unless_sealed_by_tool_or_thought() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        assert!(stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"중간 보고"}}),
            t0
        ));
        // Before STREAM_START_DELAY, an unsealed short reply waits (fast-turn compatibility).
        assert_eq!(stream.next_op(t0 + Duration::from_millis(500), false), None);
        // Once STREAM_START_DELAY passes (e.g. background task wait), it emits live.
        let op = stream
            .next_op(t0 + STREAM_START_DELAY, false)
            .expect("should create live stream message after start delay");
        assert_eq!(
            op,
            StreamOp::Create {
                text: "중간 보고".into(),
                seal: false,
                next_byte: "중간 보고".len(),
            }
        );
        stream.record_success(&op, Some(9002), t0 + STREAM_START_DELAY);

        // A tool call seals the already-displayed interim speech immediately in memory.
        assert!(!stream.apply(
            &tool("tool_call", "t1", Some("run_command"), "in_progress"),
            t0 + Duration::from_secs(2)
        ));
        assert_eq!(stream.next_op(t0 + Duration::from_secs(2), false), None);

        // Final speech after tools arrives and streams in a fresh message if unsealed/unsent.
        assert!(stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"최종 완료"}}),
            t0 + Duration::from_secs(3)
        ));
        assert_eq!(
            stream.remaining_unsent("중간 보고최종 완료"),
            Some("최종 완료")
        );
    }

    #[test]
    fn live_stream_rolls_over_at_newline_and_falls_back_on_edit_failure() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        let line1 = "가".repeat(1200);
        let line2 = "나".repeat(1200);
        let full = format!("{line1}\n{line2}");
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": full}}),
            t0,
        );
        let op1 = stream
            .next_op(t0, false)
            .expect("over-limit text must roll over immediately");
        assert_eq!(
            op1,
            StreamOp::Create {
                text: line1.clone(),
                seal: true,
                next_byte: line1.len() + 1,
            }
        );
        stream.record_success(&op1, Some(9002), t0);

        // Second chunk fails on live send: fallback returns ONLY the unsent second chunk.
        let op2 = stream
            .next_op(t0 + STREAM_START_DELAY, false)
            .expect("second chunk ready after delay");
        assert_eq!(
            op2,
            StreamOp::Create {
                text: line2.clone(),
                seal: false,
                next_byte: full.len(),
            }
        );
        stream.record_failure();
        assert_eq!(stream.next_op(t0 + Duration::from_secs(10), true), None);
        assert_eq!(stream.remaining_unsent(&full), Some(line2.as_str()));
    }

    #[test]
    fn live_stream_trailing_whitespace_does_not_busy_spin_and_final_flush_clears_remainder() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        let edit_interval = Duration::from_millis(1500);
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"hello"}}),
            t0,
        );
        let t1 = t0 + STREAM_START_DELAY;
        let op = stream.next_op(t1, false).unwrap();
        stream.record_success(&op, Some(9002), t1);

        // Trailing whitespace must not schedule a wake or spin next_op.
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":" \n\n"}}),
            t1 + Duration::from_millis(100),
        );
        assert_eq!(stream.next_wake(Some(t1), edit_interval), None);
        assert_eq!(stream.next_op(t1 + Duration::from_secs(5), false), None);
        assert_eq!(stream.remaining_unsent("hello \n\n"), None);

        // More text arrives right before turn end: final_flush updates 9002 cleanly.
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"world"}}),
            t1 + Duration::from_secs(6),
        );
        let final_op = stream.next_op(t1 + Duration::from_secs(6), true).unwrap();
        assert_eq!(
            final_op,
            StreamOp::Edit {
                message: 9002,
                text: "hello \n\nworld".into(),
                seal: true,
                next_byte: "hello \n\nworld".len(),
            }
        );
        stream.record_success(&final_op, None, t1 + Duration::from_secs(6));
        assert_eq!(stream.next_op(t1 + Duration::from_secs(6), true), None);
        assert_eq!(stream.remaining_unsent("hello \n\nworld"), None);
    }

    #[test]
    fn live_stream_leading_newlines_and_short_heading_do_not_orphan_or_collapse_active_message() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        // Starts with CRLF/blank lines + short heading + paragraph.
        let initial = "\r\n\nSummary:\n첫 문단";
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": initial}}),
            t0,
        );
        let t1 = t0 + STREAM_START_DELAY;
        let op1 = stream.next_op(t1, false).unwrap();
        assert_eq!(
            op1,
            StreamOp::Create {
                text: "Summary:\n첫 문단".into(),
                seal: false,
                next_byte: initial.len(),
            }
        );
        stream.record_success(&op1, Some(9002), t1);

        // Long continuation without internal newlines overflows STREAM_LIMIT:
        // must edit existing 9002 up to STREAM_LIMIT (not orphan 9002 or collapse to "Summary:").
        let extra = "가".repeat(1900);
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": extra}}),
            t1 + Duration::from_secs(2),
        );
        let op2 = stream.next_op(t1 + Duration::from_secs(2), false).unwrap();
        match &op2 {
            StreamOp::Edit {
                message,
                text,
                seal,
                ..
            } => {
                assert_eq!(*message, 9002);
                assert!(*seal);
                assert_eq!(text.chars().count(), STREAM_LIMIT);
                assert!(text.starts_with("Summary:\n첫 문단"));
            }
            other @ StreamOp::Create { .. } => panic!("expected Edit on 9002, got {other:?}"),
        }
        stream.record_success(&op2, None, t1 + Duration::from_secs(2));
        let full = format!("{initial}{extra}");
        let rem = stream.remaining_unsent(&full).expect("tail remains unsent");
        assert_eq!(
            rem.chars().count(),
            "Summary:\n첫 문단".chars().count() + 1900 - STREAM_LIMIT
        );
    }

    #[test]
    fn live_stream_edit_failure_after_create_returns_only_unsent_suffix() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"첫 문장\n    "}}),
            t0,
        );
        let t1 = t0 + STREAM_START_DELAY;
        let op1 = stream.next_op(t1, false).expect("create first live msg");
        assert!(matches!(op1, StreamOp::Create { ref text, .. } if text == "첫 문장"));
        stream.record_success(&op1, Some(9002), t1);

        // Second chunk triggers an Edit on 9002, which fails on Discord.
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"second_line()"}}),
            t1 + Duration::from_secs(2),
        );
        let op2 = stream
            .next_op(t1 + Duration::from_secs(2), false)
            .expect("edit existing msg");
        assert!(matches!(op2, StreamOp::Edit { message: 9002, .. }));
        stream.record_failure();

        let full = "첫 문장\n    second_line()";
        assert_eq!(stream.remaining_unsent(full), Some("    second_line()"));
    }

    #[test]
    fn live_stream_rollover_preserves_code_indentation() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        let line1 = "a".repeat(1840);
        let line2 = "    return True";
        let full = format!("{line1}\n{line2}");
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": full}}),
            t0,
        );
        let op1 = stream.next_op(t0, false).expect("first sealed chunk");
        assert!(matches!(op1, StreamOp::Create { ref text, seal: true, .. } if text == &line1));
        stream.record_success(&op1, Some(9002), t0);

        let op2 = stream
            .next_op(t0 + STREAM_START_DELAY, false)
            .expect("second chunk keeps leading spaces");
        assert_eq!(
            op2,
            StreamOp::Create {
                text: "    return True".into(),
                seal: false,
                next_byte: full.len(),
            }
        );
        assert_eq!(stream.remaining_unsent(&full), Some("    return True"));
    }
}
