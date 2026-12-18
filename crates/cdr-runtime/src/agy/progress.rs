//! Live AGY answer streaming (`LiveStream`) and the AGY card label; the card
//! and redaction themselves live in crate-level `progress_card` / `redaction`.
use crate::redaction::{
    active_tail_has_sensitive_context, find_unclosed_quote, redact_streaming_text,
};
pub(crate) use crate::{progress_card::Card, redaction::redact_sensitive_text};
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) const STREAM_LIMIT: usize = 1850;
pub(super) const STREAM_START_DELAY: Duration = Duration::from_millis(1500);
pub(super) const UNCERTAIN_RETRY_WINDOW: Duration = Duration::from_mins(2);

pub(super) fn label(model: Option<&str>, thought_level: Option<&str>) -> String {
    let model = model.unwrap_or("기본 모델");
    thought_level.map_or_else(
        || model.to_owned(),
        |level| format!("{model} · 추론 {level}"),
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum StreamOp {
    Create {
        segment_index: usize,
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
    committed: String,
    active_message: Option<u64>,
    active_text: String,
    next_segment_index: usize,
    uncertain_create: Option<(StreamOp, Instant)>,
    uncertain_edit: Option<(StreamOp, Instant)>,
    segment_started: Option<Instant>,
    disabled: bool,
}

fn split_prefix_end(slice: &str, limit: usize) -> usize {
    let prefix_end = slice
        .char_indices()
        .nth(limit)
        .map_or(slice.len(), |(index, _)| index);
    if let Some(nl) = slice[..prefix_end]
        .rfind('\n')
        .filter(|&index| index >= prefix_end / 2 && !slice[..index].trim().is_empty())
    {
        return nl + 1;
    }
    if let Some((ws_idx, ws_ch)) = slice[..prefix_end]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .filter(|&(index, _)| index >= prefix_end / 2 && !slice[..index].trim().is_empty())
    {
        return ws_idx + ws_ch.len_utf8();
    }
    prefix_end
}

/// Computes the full-document masked display string and the byte offset of its
/// immutable stable prefix (strictly before any trailing mid-stream holdback `[…]`,
/// unclosed PEM block, unclosed URL authority, or open secret token).
/// Running redaction over the unbroken raw stream BEFORE paginating eliminates BOTH
/// 1,850-char secret-context loss (H5) AND masked-expansion silent truncation (R3-M3).
fn masked_stream_view(raw: &str, final_flush: bool) -> (String, usize, bool) {
    if final_flush {
        let masked = redact_sensitive_text(raw);
        let len = masked.len();
        return (masked, len, false);
    }
    let masked = redact_streaming_text(raw);
    let has_holdback = masked.ends_with("[…]");
    let raw_ends_ws = raw.is_empty() || raw.ends_with(char::is_whitespace);
    let unclosed_pem = raw
        .rfind("-----BEGIN ")
        .is_some_and(|pos| !raw[pos..].contains("-----END "));
    let stable_end = if unclosed_pem {
        let begin_pos = raw.rfind("-----BEGIN ").unwrap_or(0);
        redact_sensitive_text(&raw[..begin_pos])
            .len()
            .min(masked.len())
    } else if has_holdback || !raw_ends_ws {
        let last_ws = masked
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        if has_holdback || active_tail_has_sensitive_context(raw) {
            last_ws
        } else if masked.len().saturating_sub(last_ws) > 128 {
            // Long whitespace-free non-secret token: keep a 64-byte lookback window so
            // over-limit messages paginate at STREAM_LIMIT instead of collapsing to an earlier heading.
            let mut cut = masked.len() - 64;
            while !masked.is_char_boundary(cut) {
                cut -= 1;
            }
            cut
        } else {
            last_ws
        }
    } else {
        // Ends with whitespace: check if previous line still holds an unclosed Cookie/Auth/quote.
        let tail_line = raw.rsplit(['\n', '\r']).next().unwrap_or(raw);
        let lower = tail_line.to_ascii_lowercase();
        if !raw.ends_with(['\n', '\r'])
            && (lower.contains("cookie:")
                || lower.contains("authorization:")
                || lower.contains("proxy-authorization:")
                || find_unclosed_quote(tail_line).is_some())
        {
            masked
                .rfind(['\n', '\r'])
                .map_or(0, |nl| nl + 1)
                .min(masked.len())
        } else {
            masked.len()
        }
    };
    let stable_end = masked.floor_char_boundary(stable_end);
    (masked, stable_end, has_holdback)
}

impl LiveStream {
    pub fn new() -> Self {
        Self {
            all_received: String::new(),
            sealed_end: 0,
            committed: String::new(),
            active_message: None,
            active_text: String::new(),
            next_segment_index: 0,
            uncertain_create: None,
            uncertain_edit: None,
            segment_started: None,
            disabled: false,
        }
    }

    pub fn mark_create_inflight(&mut self, op: &StreamOp, now: Instant) {
        if matches!(op, StreamOp::Create { .. }) {
            let started = self
                .uncertain_create
                .as_ref()
                .filter(|(existing, _)| existing == op)
                .map_or(now, |(_, started)| *started);
            self.uncertain_create = Some((op.clone(), started));
        }
    }

    /// Non-destructively peeks an uncertain create so cancellation during retry never
    /// loses the uncertain-delivery record (R4-M2).
    pub fn peek_uncertain_create(&self, now: Instant) -> Option<StreamOp> {
        let (op, started) = self.uncertain_create.as_ref()?;
        (now.saturating_duration_since(*started) < UNCERTAIN_RETRY_WINDOW).then(|| op.clone())
    }

    pub fn clear_uncertain_create(&mut self) {
        self.uncertain_create = None;
    }

    pub fn mark_edit_inflight(&mut self, op: &StreamOp, now: Instant) {
        if matches!(op, StreamOp::Edit { .. }) {
            let started = self
                .uncertain_edit
                .as_ref()
                .filter(|(existing, _)| existing == op)
                .map_or(now, |(_, started)| *started);
            self.uncertain_edit = Some((op.clone(), started));
        }
    }

    /// Non-destructively peeks an uncertain edit so cancellation during retry never
    /// loses the uncertain-delivery record (R4-M2).
    pub fn peek_uncertain_edit(&self, now: Instant) -> Option<StreamOp> {
        let (op, started) = self.uncertain_edit.as_ref()?;
        (now.saturating_duration_since(*started) < UNCERTAIN_RETRY_WINDOW).then(|| op.clone())
    }

    pub fn has_uncertain_delivery(&self) -> bool {
        self.uncertain_create.is_some() || self.uncertain_edit.is_some()
    }

    pub fn has_retryable_uncertain_delivery(&self, now: Instant) -> bool {
        self.peek_uncertain_create(now).is_some() || self.peek_uncertain_edit(now).is_some()
    }

    /// The ACP response can complete or replace the streamed chunks.
    pub fn apply_final_text(&mut self, full_text: &str) {
        full_text.clone_into(&mut self.all_received);
        self.sealed_end = self.committed.len();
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
                if self.segment_started.is_none() {
                    let (masked, _, _) = masked_stream_view(&self.all_received, false);
                    if masked
                        .strip_prefix(&self.committed)
                        .is_some_and(|tail| !tail.trim().is_empty())
                    {
                        self.segment_started = Some(now);
                    }
                }
                !self.disabled
            }
            Some("tool_call" | "tool_call_update" | "agent_thought_chunk") => {
                // H5: NEVER force-seal across an active credential holdback (`[…]`) or
                // unclosed secret context when a tool/thought event arrives mid-stream.
                let (masked, stable_end, has_holdback) =
                    masked_stream_view(&self.all_received, false);
                if has_holdback
                    || !masked.starts_with(&self.committed)
                    || stable_end <= self.committed.len()
                {
                    return false;
                }
                let start = masked.floor_char_boundary(self.sealed_end.max(self.committed.len()));
                if masked.len() > start && !masked[start..].trim().is_empty() {
                    let seal_target = if stable_end == masked.len()
                        || (!active_tail_has_sensitive_context(&self.all_received)
                            && self
                                .all_received
                                .rfind("-----BEGIN ")
                                .is_none_or(|p| self.all_received[p..].contains("-----END ")))
                    {
                        masked.len()
                    } else {
                        stable_end
                    };
                    if seal_target <= self.committed.len() {
                        return false;
                    }
                    if self.active_message.is_some()
                        && masked[self.committed.len()..seal_target].trim_end() == self.active_text
                    {
                        self.seal_to(&masked, seal_target, now);
                        return false;
                    }
                    self.sealed_end = seal_target;
                    return !self.disabled;
                }
                false
            }
            _ => false,
        }
    }

    /// Returns the next Discord create/edit operation to run, if ready.
    /// Paginates over the full-document masked stream so secrets never split across
    /// 1,850-char boundaries (H5) and masked expansion never drops trailing text (R3-M3).
    pub fn next_op(&mut self, now: Instant, final_flush: bool) -> Option<StreamOp> {
        if self.disabled {
            return None;
        }
        let (masked, stable_end, has_holdback) =
            masked_stream_view(&self.all_received, final_flush);
        loop {
            if self.disabled || (final_flush && self.active_message.is_none()) {
                return None;
            }
            if !masked.starts_with(&self.committed) || self.committed.len() >= masked.len() {
                return None;
            }
            let target_end = if self.sealed_end > self.committed.len() {
                masked.floor_char_boundary(self.sealed_end)
            } else {
                masked.len()
            };
            let segment_sealed =
                (self.sealed_end > self.committed.len() && !has_holdback) || final_flush;
            if self.active_message.is_none() {
                let raw_slice = &masked[self.committed.len()..target_end];
                // Strip only blank separator newlines between rolled-over messages so
                // leading spaces/tabs (e.g. Python/YAML indentation) are preserved (L5).
                let lead = raw_slice.len() - raw_slice.trim_start_matches(['\r', '\n']).len();
                if lead > 0 {
                    self.committed.push_str(&raw_slice[..lead]);
                    self.sealed_end = self.sealed_end.max(self.committed.len());
                    continue;
                }
            }
            let slice = &masked[self.committed.len()..target_end];
            if slice.trim().is_empty() {
                if segment_sealed {
                    self.seal_to(&masked, target_end, now);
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
                // Split strictly within the immutable stable masked prefix so rollover
                // NEVER truncates or splits an active secret token (H5 + R3-M3).
                let safe_end = if final_flush {
                    target_end
                } else {
                    target_end.min(stable_end.max(self.committed.len()))
                };
                let split_source = masked.get(self.committed.len()..safe_end)?;
                if split_source.is_empty() {
                    return None;
                }
                let split_at = split_prefix_end(split_source, STREAM_LIMIT);
                let head = split_source[..split_at].trim_end();
                if head.trim().is_empty() {
                    if self.active_message.is_some() {
                        // A changed final response can leave a blank page under the active
                        // message; Discord cannot edit to empty text, so stop live delivery and
                        // let `remaining_unsent` resend the rest (seal_to would disable anyway).
                        self.disabled = true;
                        return None;
                    }
                    self.seal_to(&masked, self.committed.len() + split_at, now);
                    continue;
                }
                (head.to_owned(), true, self.committed.len() + split_at)
            } else {
                let trimmed = slice.trim_end();
                let next_byte = if segment_sealed {
                    target_end
                } else if has_holdback {
                    // Never advance confirmed offset past an unresolved `[…]` holdback.
                    (self.committed.len() + trimmed.len()).min(stable_end.max(self.committed.len()))
                } else {
                    self.committed.len() + trimmed.len()
                };
                (trimmed.to_owned(), segment_sealed, next_byte)
            };
            if let Some(message) = self.active_message {
                if text == self.active_text {
                    if seal {
                        self.seal_to(&masked, next_byte, now);
                        continue;
                    }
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
                segment_index: self.next_segment_index,
                text,
                seal,
                next_byte,
            });
        }
    }

    pub fn record_success(&mut self, op: &StreamOp, created_id: Option<u64>, now: Instant) {
        match op {
            StreamOp::Create { .. } => self.uncertain_create = None,
            StreamOp::Edit { .. } => self.uncertain_edit = None,
        }
        let (text, seal, next_byte) = match op {
            StreamOp::Create {
                segment_index,
                text,
                seal,
                next_byte,
            } => {
                self.next_segment_index =
                    self.next_segment_index.max(segment_index.saturating_add(1));
                (text, *seal, *next_byte)
            }
            StreamOp::Edit {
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
        if seal {
            let masked = redact_sensitive_text(&self.all_received);
            self.seal_to(&masked, next_byte, now);
        }
    }

    pub fn record_failure(&mut self) {
        self.disabled = true;
    }

    /// The active live Discord message was deleted (404): roll confirmed byte
    /// offset back to `committed_end` so final delivery resends the lost prefix (M9).
    pub fn record_active_deleted(&mut self) {
        self.uncertain_edit = None;
        self.active_message = None;
        self.active_text.clear();
        self.disabled = true;
    }

    /// Earliest instant at which `next_op(..., false)` or retryable uncertain-delivery
    /// reconciliation may have work (NEW-M5, R3-M4, R4-M2).
    pub fn next_wake(
        &self,
        last_stream_edit: Option<Instant>,
        edit_interval: Duration,
    ) -> Option<Instant> {
        let now = Instant::now();
        let throttle = last_stream_edit.map_or(now, |at| at + edit_interval);
        if self.has_retryable_uncertain_delivery(now) {
            return Some(throttle);
        }
        let (masked, _, has_holdback) = masked_stream_view(&self.all_received, false);
        if self.disabled
            || !masked.starts_with(&self.committed)
            || self.committed.len() >= masked.len()
        {
            return None;
        }
        let target_end = if self.sealed_end > self.committed.len() {
            masked.floor_char_boundary(self.sealed_end)
        } else {
            masked.len()
        };
        let segment_sealed = self.sealed_end > self.committed.len() && !has_holdback;
        let slice = &masked[self.committed.len()..target_end];
        if slice.trim().is_empty() && !segment_sealed {
            return None;
        }
        if self.active_message.is_some()
            && !segment_sealed
            && slice.chars().count() <= STREAM_LIMIT
            && slice.trim_end() == self.active_text
        {
            return None;
        }
        if segment_sealed || slice.chars().count() > STREAM_LIMIT || self.active_message.is_some() {
            Some(throttle)
        } else {
            self.segment_started
                .map(|start| (start + STREAM_START_DELAY).max(throttle))
        }
    }

    /// Redacted suffix of `full_text` still needing idempotent delivery at turn end.
    /// Runs `redact_sensitive_text(full_text)` over the entire unbroken answer so
    /// credential context across message boundaries is always preserved (H5 + R3-M3).
    pub fn remaining_unsent(&self, full_text: &str) -> Option<String> {
        let final_masked = redact_sensitive_text(full_text);
        // Only skip text confirmed by Discord. A changed prefix invalidates old offsets.
        let rest = final_masked
            .strip_prefix(&self.committed)
            .map_or(final_masked.as_str(), |tail| {
                tail.strip_prefix(&self.active_text).unwrap_or(tail)
            });
        let rest = rest.trim_start_matches(['\r', '\n']).trim_end();
        (!rest.trim().is_empty()).then(|| rest.to_owned())
    }

    fn seal_to(&mut self, masked: &str, next_byte: usize, now: Instant) {
        // An in-flight page may finish after the document was remasked.
        let Some(page) = masked
            .strip_prefix(&self.committed)
            .and_then(|tail| tail.get(..next_byte.checked_sub(self.committed.len())?))
            .filter(|page| page.trim_end() == self.active_text)
        else {
            self.disabled = true;
            return;
        };
        self.committed.push_str(page);
        self.sealed_end = self.sealed_end.max(next_byte);
        self.active_message = None;
        self.active_text.clear();
        let tail = &masked[next_byte..];
        self.segment_started = (!tail.trim().is_empty()).then_some(now);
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
    fn changed_final_blank_page_under_active_message_falls_back_without_panic() {
        let now = Instant::now();
        let mut stream = LiveStream::new();
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"initial"}}),
            now,
        );
        let create = stream.next_op(now + STREAM_START_DELAY, false).unwrap();
        stream.record_success(&create, Some(1), now);
        let full = format!("{}TAIL_OK", " ".repeat(1975));
        stream.apply_final_text(&full);
        assert_eq!(stream.next_op(now, true), None);
        assert_eq!(stream.next_op(now, true), None);
        assert!(
            stream
                .remaining_unsent(&full)
                .is_some_and(|rest| rest.ends_with("TAIL_OK"))
        );
    }

    #[test]
    fn unfinished_authority_survives_tool_and_final_response_remasking() {
        let now = Instant::now();
        for (user, secret, tail) in [
            ("", "A".repeat(22), "@x.invalid/한글"),
            ("user:", "P".repeat(24), "@x.invalid/TAIL_OK"),
        ] {
            let mut stream = LiveStream::new();
            let initial = format!("go https://{user}{secret}");
            let full = format!("{initial}{tail}");
            stream.apply(
                &json!({"sessionUpdate":"agent_message_chunk","content":{"text":initial}}),
                now,
            );
            if user.is_empty() {
                assert!(!stream.apply(&tool("tool_call", "t", Some("run"), "in_progress"), now));
            }
            let create = stream.next_op(now + STREAM_START_DELAY, false).unwrap();
            assert!(
                matches!(&create, StreamOp::Create {text, seal:false, ..} if !text.contains(&secret))
            );
            stream.record_success(&create, Some(1), now);
            if user.is_empty() {
                stream.apply(
                    &json!({"sessionUpdate":"agent_message_chunk","content":{"text":tail}}),
                    now,
                );
            }
            let expected = format!("go https://[REDACTED]{tail}");
            assert_eq!(
                stream.remaining_unsent(&full).as_deref(),
                Some(expected.as_str())
            );
            stream.apply_final_text(&full);
            let edit = stream.next_op(now, true).unwrap();
            assert!(
                matches!(&edit, StreamOp::Edit {text, ..} if text == &expected && !text.contains(&secret))
            );
            stream.record_success(&edit, None, now);
            assert_eq!(stream.remaining_unsent(&full), None);
            assert_eq!(
                stream.remaining_unsent("한글 TAIL_OK").as_deref(),
                Some("한글 TAIL_OK")
            );
        }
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
                segment_index: 0,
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
            stream.remaining_unsent("중간 보고최종 완료").as_deref(),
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
                segment_index: 0,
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
                segment_index: 1,
                text: line2.clone(),
                seal: false,
                next_byte: full.len(),
            }
        );
        stream.record_failure();
        assert_eq!(stream.next_op(t0 + Duration::from_secs(10), true), None);
        assert_eq!(
            stream.remaining_unsent(&full).as_deref(),
            Some(line2.as_str())
        );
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
                segment_index: 0,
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
        assert_eq!(
            stream.remaining_unsent(full).as_deref(),
            Some("    second_line()")
        );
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
                segment_index: 1,
                text: "    return True".into(),
                seal: false,
                next_byte: full.len(),
            }
        );
        assert_eq!(
            stream.remaining_unsent(&full).as_deref(),
            Some("    return True")
        );
    }

    #[test]
    fn live_stream_deleted_message_rolls_back_confirmed_offset() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"앞부분"}}),
            t0,
        );
        let op1 = stream.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        stream.record_success(&op1, Some(9002), t0 + STREAM_START_DELAY);
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":" 뒷부분"}}),
            t0 + Duration::from_secs(2),
        );
        // Active message 9002 was deleted on Discord (404): resend full text from committed_end (M9).
        stream.record_active_deleted();
        assert_eq!(
            stream.remaining_unsent("앞부분 뒷부분").as_deref(),
            Some("앞부분 뒷부분")
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "tests 1850-char rollover, mid-URL tool holdback, and masked expansion pagination"
    )]
    fn live_stream_preserves_secret_context_across_1850_rollover_tool_seal_and_masked_expansion() {
        let t0 = Instant::now();

        // 1. H5 3.2: 1,850-char rollover boundary splitting `PASSWORD=` from `FAKEVALUE`.
        let mut s1 = LiveStream::new();
        let prefix = format!("{} PASSWORD=", "x".repeat(1840));
        let full1 = format!("{prefix}FAKEVALUE");
        s1.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": prefix}}),
            t0,
        );
        let op1 = s1.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        s1.record_success(&op1, Some(101), t0 + STREAM_START_DELAY);
        s1.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"FAKEVALUE"}}),
            t0 + Duration::from_secs(2),
        );
        let mut delivered1 = String::new();
        while let Some(op) = s1.next_op(t0 + Duration::from_secs(3), false) {
            let text = match &op {
                StreamOp::Create { text, .. } | StreamOp::Edit { text, .. } => text.clone(),
            };
            assert!(
                !text.contains("FAKEVALUE"),
                "rollover leaked FAKEVALUE in {op:?}"
            );
            delivered1.push_str(&text);
            let created = matches!(op, StreamOp::Create { .. }).then_some(102);
            s1.record_success(&op, created, t0 + Duration::from_secs(3));
        }
        if let Some(op) = s1.next_op(t0 + Duration::from_secs(4), true) {
            let text = match &op {
                StreamOp::Create { text, .. } | StreamOp::Edit { text, .. } => text.clone(),
            };
            assert!(!text.contains("FAKEVALUE"), "final flush leaked: {text}");
            delivered1.push_str(&text);
            s1.record_success(&op, None, t0 + Duration::from_secs(4));
        }
        if let Some(rem) = s1.remaining_unsent(&full1) {
            assert!(!rem.contains("FAKEVALUE"), "fallback leaked: {rem}");
            delivered1.push_str(&rem);
        }
        assert!(delivered1.contains("[REDACTED]"), "{delivered1}");
        assert!(!delivered1.contains("FAKEVALUE"), "{delivered1}");

        // 2. H5 3.2: tool_call arriving during mid-URL holdback MUST NOT release unredacted secret.
        let mut s2 = LiveStream::new();
        let raw_url = "결과: https://user:FAKEVALUE@example.invalid/v1 완료";
        s2.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"결과: https://user:FAKEVALUE"}}),
            t0,
        );
        // Tool call mid-URL must NOT seal away holdback context.
        assert!(!s2.apply(
            &tool("tool_call", "t1", Some("run"), "in_progress"),
            t0 + Duration::from_millis(200)
        ));
        let u1 = s2.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        let StreamOp::Create { text: ref ut1, .. } = u1 else {
            panic!("expected create");
        };
        assert!(!ut1.contains("FAKEVALUE"), "live stream leaked: {ut1}");
        assert!(ut1.contains("https://[…]"), "{ut1}");
        s2.record_success(&u1, Some(201), t0 + STREAM_START_DELAY);
        s2.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"@example.invalid/v1 완료"}}),
            t0 + Duration::from_secs(2),
        );
        let u2 = s2.next_op(t0 + Duration::from_secs(3), true).unwrap();
        let StreamOp::Edit { text: ref ut2, .. } = u2 else {
            panic!("expected edit");
        };
        assert!(
            !ut2.contains("FAKEVALUE"),
            "sealed live stream leaked: {ut2}"
        );
        assert!(ut2.contains("[REDACTED]@example.invalid/v1 완료"), "{ut2}");
        s2.record_success(&u2, None, t0 + Duration::from_secs(3));
        assert_eq!(s2.remaining_unsent(raw_url), None);

        // 3. R3-M3: masked expansion (`"token=x " * 130 + "TAIL_OK"`, 1047 raw -> 2217 masked)
        // MUST paginate losslessly so `"TAIL_OK"` is never silently dropped!
        let mut s3 = LiveStream::new();
        let expanded_raw = format!("{}TAIL_OK", "token=x ".repeat(130));
        s3.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text": expanded_raw}}),
            t0,
        );
        let p1 = s3
            .next_op(t0, false)
            .expect("expanded masked stream > STREAM_LIMIT must paginate immediately");
        let StreamOp::Create {
            text: ref p1_text,
            seal: p1_seal,
            ..
        } = p1
        else {
            panic!("expected page 1 create");
        };
        assert!(p1_seal, "page 1 must seal at STREAM_LIMIT");
        assert!(p1_text.chars().count() <= STREAM_LIMIT);
        assert!(!p1_text.contains("token=x"), "{p1_text}");
        s3.record_success(&p1, Some(301), t0);
        // Before page 2 is delivered, remaining_unsent MUST still contain `"TAIL_OK"`!
        let rem_before_p2 = s3
            .remaining_unsent(&expanded_raw)
            .expect("TAIL_OK must remain unsent after page 1");
        assert!(rem_before_p2.contains("TAIL_OK"), "{rem_before_p2}");
        let p2 = s3
            .next_op(t0 + STREAM_START_DELAY, false)
            .expect("page 2 must emit the remaining redacted tokens + TAIL_OK");
        let StreamOp::Create {
            text: ref p2_text, ..
        } = p2
        else {
            panic!("expected page 2 create");
        };
        assert!(p2_text.ends_with("TAIL_OK"), "{p2_text}");
        assert!(p2_text.chars().count() <= STREAM_LIMIT);
        s3.record_success(&p2, Some(302), t0 + STREAM_START_DELAY);
        assert_eq!(s3.remaining_unsent(&expanded_raw), None);
    }

    #[test]
    fn uncertain_edit_and_create_persist_across_peek_and_expire_at_retry_window() {
        let mut stream = LiveStream::new();
        let t0 = Instant::now();
        stream.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"첫 문단"}}),
            t0,
        );
        let create = stream.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        stream.mark_create_inflight(&create, t0);
        stream.record_failure();
        assert!(stream.has_uncertain_delivery());
        // Peek MUST NOT clear uncertain record (R4-M2: cancellation safety).
        let peeked = stream
            .peek_uncertain_create(t0 + Duration::from_secs(1))
            .unwrap();
        assert_eq!(peeked, create);
        assert!(stream.has_uncertain_delivery());
        // After UNCERTAIN_RETRY_WINDOW, peek returns None while has_uncertain_delivery stays true!
        assert!(
            stream
                .peek_uncertain_create(t0 + UNCERTAIN_RETRY_WINDOW + Duration::from_secs(1))
                .is_none()
        );
        assert!(stream.has_uncertain_delivery());
        stream.record_success(&peeked, Some(9010), t0 + Duration::from_secs(2));
        assert!(!stream.has_uncertain_delivery());

        // Simulate uncertain Edit preserved across peek until record_success (R3-M4, R4-M2).
        let mut stream2 = LiveStream::new();
        stream2.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"초안"}}),
            t0,
        );
        let op_c = stream2.next_op(t0 + STREAM_START_DELAY, false).unwrap();
        stream2.record_success(&op_c, Some(9011), t0 + STREAM_START_DELAY);
        stream2.apply(
            &json!({"sessionUpdate":"agent_message_chunk","content":{"text":" 추가본"}}),
            t0 + Duration::from_secs(2),
        );
        let op_e = stream2.next_op(t0 + Duration::from_secs(4), false).unwrap();
        assert!(matches!(op_e, StreamOp::Edit { message: 9011, .. }));
        stream2.mark_edit_inflight(&op_e, t0 + Duration::from_secs(4));
        stream2.record_failure();
        let peeked_edit = stream2
            .peek_uncertain_edit(t0 + Duration::from_secs(5))
            .unwrap();
        assert_eq!(peeked_edit, op_e);
        assert!(stream2.has_uncertain_delivery());
        stream2.record_success(&peeked_edit, None, t0 + Duration::from_secs(6));
        assert!(!stream2.has_uncertain_delivery());
        assert_eq!(stream2.remaining_unsent("초안 추가본"), None);
    }
}
