//! Bounded inspection of local AGY CLI transcripts (`transcript.jsonl`) for
//! `/usage` (`!usage`) and `/context` (`!context`).
use super::{
    AgyError, Result, config::AgyConfig, ingress::settings::resolve_effective_settings,
    store::Session,
};
use chrono::{DateTime, Days, NaiveDate, Utc};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::sync::Semaphore;

static TELEMETRY_READER: Semaphore = Semaphore::const_new(1);
const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BRAIN_DIRS: usize = 80;

#[derive(Default)]
struct DayBucket {
    input: u128,
    cached: u128,
    output: u128,
    turns: u64,
}

#[derive(Default)]
struct ModelBucket {
    tokens: u128,
    turns: u64,
}

#[derive(Default)]
pub(super) struct ContextStats {
    pub turns: u64,
    pub last_input: u64,
    pub last_cached: u64,
    pub peak_input: u64,
    pub total_input: u128,
    pub total_output: u128,
    pub last_model: Option<String>,
    pub observed_at: Option<String>,
}

pub(super) fn brain_root() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".gemini").join("antigravity-cli").join("brain"))
}

fn transcript_path(root: &Path, conversation: &str) -> Option<PathBuf> {
    if conversation.is_empty()
        || conversation.len() > 128
        || !conversation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    Some(
        root.join(conversation)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

pub(super) async fn run_bounded(read: impl FnOnce() -> String + Send + 'static) -> Result<String> {
    let permit = TELEMETRY_READER
        .try_acquire()
        .map_err(|_| AgyError::Invalid("AGY 사용량/컨텍스트 조회가 이미 실행 중입니다.".into()))?;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read()
    });
    tokio::time::timeout(Duration::from_secs(6), worker)
        .await
        .map_err(|_| AgyError::Invalid("AGY 사용량/컨텍스트 조회 시간이 초과되었습니다.".into()))?
        .map_err(|e| AgyError::Invalid(format!("AGY telemetry reader failed: {e}")))
}

fn scan_transcript(path: &Path, mut on_row: impl FnMut(&Value)) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let reader = BufReader::new(file.take(MAX_TRANSCRIPT_BYTES));
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if !line.contains("\"input_tokens\"") && !line.contains("\"output_tokens\"") {
            continue;
        }
        if let Ok(row) = serde_json::from_str::<Value>(&line) {
            on_row(&row);
        }
    }
}

pub(super) fn read_session_context(
    root: Option<&Path>,
    conversation: &str,
) -> Option<ContextStats> {
    let path = transcript_path(root?, conversation)?;
    if !path.is_file() {
        return None;
    }
    let mut stats = ContextStats::default();
    scan_transcript(&path, |row| {
        let input = row["input_tokens"].as_u64().unwrap_or(0);
        let cached = row["cache_read_tokens"].as_u64().unwrap_or(0);
        let output = row["output_tokens"].as_u64().unwrap_or(0);
        if input == 0 && cached == 0 && output == 0 {
            return;
        }
        let context_in = input.saturating_add(cached);
        stats.turns = stats.turns.saturating_add(1);
        stats.last_input = context_in;
        stats.last_cached = cached;
        stats.peak_input = stats.peak_input.max(context_in);
        stats.total_input = stats.total_input.saturating_add(u128::from(context_in));
        stats.total_output = stats.total_output.saturating_add(u128::from(output));
        if let Some(model) = row["model"].as_str().filter(|s| !s.is_empty()) {
            stats.last_model = Some(model.to_owned());
        }
        if let Some(ts) = row["created_at"].as_str().filter(|s| !s.is_empty()) {
            stats.observed_at = Some(ts.to_owned());
        }
    });
    (stats.turns > 0).then_some(stats)
}

pub(super) fn format_context(
    root: Option<&Path>,
    sessions: &[Session],
    config: &AgyConfig,
    now: DateTime<Utc>,
) -> String {
    let mut lines = vec![format!(
        "AGY context · 마지막 기록 조회 (전역 모델: {} · 추론: {})",
        config.model.as_deref().unwrap_or("AGY CLI 기본"),
        config.thought_level.as_deref().unwrap_or("기본")
    )];
    if sessions.is_empty() {
        lines.push("등록된 AGY 대화가 없습니다.".into());
        return lines.join("\n");
    }
    for session in sessions {
        let conv = session.conversation.as_deref().unwrap_or("시작 전");
        let (model, level) = resolve_effective_settings(session, config);
        lines.push(format!(
            "\n<#{} > | project={} | conversation={conv} | 설정 model={} · 추론={}",
            session.channel,
            session.project,
            model.as_deref().unwrap_or("AGY CLI 기본"),
            level.as_deref().unwrap_or("기본")
        ));
        let Some(conversation) = session.conversation.as_deref() else {
            lines.push("아직 실행된 턴이 없습니다.".into());
            continue;
        };
        let Some(stats) = read_session_context(root, conversation) else {
            lines.push("transcript 기록을 찾지 못했습니다 (로컬 brain 로그 없음).".into());
            continue;
        };
        let total = stats.total_input.saturating_add(stats.total_output);
        lines.push(format!(
            "turns: {} · 관측 model: {}",
            stats.turns,
            stats.last_model.as_deref().unwrap_or("미확인")
        ));
        lines.push(format!(
            "last_input: {} (cached: {}) · peak_input: {}",
            stats.last_input, stats.last_cached, stats.peak_input
        ));
        lines.push(format!(
            "used_tokens: {total} (누적 입력 {} + 출력 {})",
            stats.total_input, stats.total_output
        ));
        if let Some(ts) = stats.observed_at.as_deref() {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(ts) {
                let secs = now
                    .signed_duration_since(parsed.with_timezone(&Utc))
                    .num_seconds();
                lines.push(format!("관측: {ts} · {}초 전", secs.max(0)));
            } else {
                lines.push(format!("관측: {ts}"));
            }
        }
    }
    lines.join("\n")
}

pub(super) fn fetch_cli_quota(executable: &Path) -> Option<String> {
    if !executable.is_absolute() || !executable.is_file() {
        return None;
    }
    if cfg!(test)
        && executable
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ps1"))
    {
        return None;
    }
    let output = std::process::Command::new(executable)
        .args(["-p", "/usage", "--output-format", "json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let raw = String::from_utf8_lossy(&output.stdout);
    format_quota_json(&raw)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "percentage clamped to 0.0..=100.0"
)]
pub(super) fn format_quota_json(raw: &str) -> Option<String> {
    let json_start = raw.find('{')?;
    let val: Value = serde_json::from_str(&raw[json_start..]).ok()?;
    if let Some(groups) = val
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .filter(|g| !g.is_empty())
    {
        let mut out = String::from("Live CLI quota (/usage)");
        for group in groups {
            let group_name = group["name"].as_str().unwrap_or("Models");
            let _ = write!(out, "\n[{group_name}]");
            if let Some(buckets) = group["buckets"].as_array() {
                for bucket in buckets {
                    let name = bucket["name"].as_str().unwrap_or("Limit");
                    if bucket["disabled"].as_bool() == Some(true) {
                        let desc = bucket["description"].as_str().unwrap_or("disabled");
                        let _ = write!(out, "\n- {name}: disabled ({desc})");
                        continue;
                    }
                    let frac = bucket["remaining_fraction"]
                        .as_f64()
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                    let tenths = (frac * 1000.0).round() as u32;
                    let reset = bucket["reset_time"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("미확인");
                    let _ = write!(
                        out,
                        "\n- {name}: {}.{}% remaining (reset: {reset})",
                        tenths / 10,
                        tenths % 10
                    );
                    if let Some(desc) = bucket["description"].as_str().filter(|s| !s.is_empty()) {
                        let _ = write!(out, "\n  ({desc})");
                    }
                }
            }
        }
        return Some(out);
    }
    let response = val["response"].as_str()?.trim();
    (!response.is_empty()).then(|| format!("Live CLI quota (/usage)\n{response}"))
}

#[allow(clippy::too_many_lines)]
pub(super) fn format_usage(
    root: Option<&Path>,
    executable: Option<&Path>,
    days: u32,
    session_count: usize,
    global_model: Option<&str>,
    thought_level: Option<&str>,
    today: NaiveDate,
) -> String {
    let days = days.clamp(1, 30);
    let first = today
        .checked_sub_days(Days::new(u64::from(days - 1)))
        .unwrap_or(today);
    let mut daily: BTreeMap<NaiveDate, DayBucket> = BTreeMap::new();
    let mut models: BTreeMap<String, ModelBucket> = BTreeMap::new();
    let mut brain_conversations = 0usize;

    if let Some(root) = root
        && let Ok(entries) = std::fs::read_dir(root)
    {
        let cutoff = SystemTime::now().checked_sub(Duration::from_secs(
            u64::from(days).saturating_add(2) * 86_400,
        ));
        let mut candidates: Vec<(SystemTime, PathBuf)> = entries
            .filter_map(std::result::Result::ok)
            .filter_map(|e| {
                let path = e
                    .path()
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                let meta = std::fs::metadata(&path).ok()?;
                if !meta.is_file() {
                    return None;
                }
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if let Some(cutoff) = cutoff
                    && modified < cutoff
                {
                    return None;
                }
                Some((modified, path))
            })
            .collect();
        candidates.sort_by_key(|b| std::cmp::Reverse(b.0));
        candidates.truncate(MAX_BRAIN_DIRS);
        for (_, path) in candidates {
            brain_conversations += 1;
            scan_transcript(&path, |row| {
                let Some(date_str) = row["created_at"].as_str().and_then(|s| s.get(..10)) else {
                    return;
                };
                let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
                    return;
                };
                if date < first || date > today {
                    return;
                }
                let input = u128::from(row["input_tokens"].as_u64().unwrap_or(0));
                let cached = u128::from(row["cache_read_tokens"].as_u64().unwrap_or(0));
                let output = u128::from(row["output_tokens"].as_u64().unwrap_or(0));
                let total = input.saturating_add(cached).saturating_add(output);
                if total == 0 {
                    return;
                }
                let day = daily.entry(date).or_default();
                day.input = day.input.saturating_add(input);
                day.cached = day.cached.saturating_add(cached);
                day.output = day.output.saturating_add(output);
                day.turns = day.turns.saturating_add(1);

                let model = row["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                let mb = models.entry(model).or_default();
                mb.tokens = mb.tokens.saturating_add(total);
                mb.turns = mb.turns.saturating_add(1);
            });
        }
    }

    let mut out = format!(
        "AGY usage ({days}d local transcript)\nperiod: {first} to {today} UTC\ndefault_model: {} · thought_level: {}\ndiscord_sessions: {session_count} · local_brain_conversations: {brain_conversations}",
        global_model.unwrap_or("AGY CLI 기본"),
        thought_level.unwrap_or("기본")
    );
    if let Some(quota) = executable.and_then(fetch_cli_quota) {
        let _ = write!(out, "\n\n{quota}");
    }
    out.push_str("\n\nDaily token usage");
    if daily.is_empty() {
        out.push_str("\n해당 기간에 기록된 AGY 토큰 사용량이 없습니다.");
    } else {
        let mut grand_total = 0u128;
        let mut grand_turns = 0u64;
        for (date, b) in &daily {
            let total = b.input.saturating_add(b.cached).saturating_add(b.output);
            grand_total = grand_total.saturating_add(total);
            grand_turns = grand_turns.saturating_add(b.turns);
            let _ = write!(
                out,
                "\n{date}: {total} tokens ({} turns · in={} cached={} out={})",
                b.turns, b.input, b.cached, b.output
            );
        }
        let _ = write!(out, "\ntotal_tokens: {grand_total} ({grand_turns} turns)");
    }
    if !models.is_empty() {
        out.push_str("\n\nBy model");
        let mut sorted: Vec<_> = models.into_iter().collect();
        sorted.sort_by(|a, b| b.1.tokens.cmp(&a.1.tokens).then_with(|| a.0.cmp(&b.0)));
        for (model, b) in sorted {
            let _ = write!(out, "\n- {model}: {} tokens ({} turns)", b.tokens, b.turns);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn usage_and_context_aggregate_local_brain_transcripts() {
        let temp = tempfile::tempdir().unwrap();
        let conv = "conv-test-1";
        let log_dir = temp
            .path()
            .join(conv)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(
            log_dir.join("transcript.jsonl"),
            concat!(
                r#"{"step_index":1,"created_at":"2026-11-28T04:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300}"#,
                "\n",
                r#"{"step_index":2,"created_at":"2026-11-28T04:05:00Z","model":"claude-opus-5-5-high","input_tokens":1500,"cache_read_tokens":2500,"output_tokens":500}"#,
                "\n"
            ),
        )
        .unwrap();

        let today = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        let usage = format_usage(
            Some(temp.path()),
            None,
            7,
            1,
            Some("gemini-4-neon-xhigh"),
            Some("xhigh"),
            today,
        );
        assert!(
            usage.contains("2026-11-28: 7800 tokens (2 turns"),
            "{usage}"
        );
        assert!(usage.contains("total_tokens: 7800 (2 turns)"), "{usage}");
        assert!(
            usage.contains("- claude-opus-5-5-high: 4500 tokens (1 turns)"),
            "{usage}"
        );
        assert!(
            usage.contains("- gemini-4-neon-xhigh: 3300 tokens (1 turns)"),
            "{usage}"
        );
        let sample_quota = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","description":"Refreshes in 5d","remaining_fraction":0.56,"reset_time":"2026-12-03T08:54:45Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-5h","name":"Five Hour Limit Remaining","disabled":true,"description":"Weekly limit reached"}]}]}}}"#;
        let formatted_quota = format_quota_json(sample_quota).unwrap();
        assert!(
            formatted_quota.contains("Weekly Limit Remaining: 56.0% remaining"),
            "{formatted_quota}"
        );
        assert!(
            formatted_quota.contains("Five Hour Limit Remaining: disabled"),
            "{formatted_quota}"
        );

        let sessions = vec![Session {
            channel: 42,
            project: "gemini".into(),
            cwd: PathBuf::from("C:/utube"),
            conversation: Some(conv.into()),
            blocked: false,
            model: Some("gemini-4-neon-xhigh".into()),
            thought_level: None,
            archived: false,
        }];
        let config = AgyConfig {
            executable: PathBuf::new(),
            projects: Vec::new(),
            category_id: None,
            model: Some("claude-opus-5-5-high".into()),
            thought_level: Some("low".into()),
            auto_approve: false,
        };
        let now = "2026-11-28T04:06:00Z".parse::<DateTime<Utc>>().unwrap();
        let ctx = format_context(Some(temp.path()), &sessions, &config, now);
        assert!(
            ctx.contains("설정 model=gemini-4-neon-xhigh · 추론=xhigh"),
            "{ctx}"
        );
        assert!(
            ctx.contains("turns: 2 · 관측 model: claude-opus-5-5-high"),
            "{ctx}"
        );
        assert!(
            ctx.contains("last_input: 4000 (cached: 2500) · peak_input: 4000"),
            "{ctx}"
        );
        assert!(
            ctx.contains("used_tokens: 7800 (누적 입력 7000 + 출력 800)"),
            "{ctx}"
        );
    }
}
