use crate::history_poll::{HistoryPollCycleOutcome, HistoryPollPhase};
use std::time::Duration;
use tokio::time::Instant;

const PERIOD: Duration = Duration::from_mins(5);

#[derive(Default)]
pub(super) struct IdlePolls {
    due: Option<Instant>,
    cycles: usize,
    fetched: usize,
    no_claim: usize,
    attempted: usize,
    won: usize,
    discarded: usize,
}

impl IdlePolls {
    pub(super) fn record(&mut self, item: HistoryPollCycleOutcome, now: Instant) -> bool {
        self.flush_due(now);
        if item.phase != HistoryPollPhase::Incremental || item.processed != 0 {
            return false;
        }
        self.due.get_or_insert(now + PERIOD);
        self.cycles = self.cycles.saturating_add(1);
        self.fetched = self.fetched.saturating_add(item.fetched);
        self.no_claim = self.no_claim.saturating_add(item.no_claim);
        self.attempted = self.attempted.saturating_add(item.claim_attempted);
        self.won = self.won.saturating_add(item.claim_won);
        self.discarded = self.discarded.saturating_add(item.discarded);
        true
    }

    pub(super) async fn wait(&self) {
        match self.due {
            Some(due) => tokio::time::sleep_until(due).await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn flush_due(&mut self, now: Instant) {
        if self.due.is_some_and(|due| due <= now) {
            self.flush();
        }
    }

    fn take_line(&mut self) -> Option<String> {
        self.due.take()?;
        let totals = std::mem::take(self);
        Some(format!(
            "discord_history_poll_summary phase=Incremental polls={} fetched={} no_claim={} claim_attempted={} claim_won={} discarded={} processed=0",
            totals.cycles,
            totals.fetched,
            totals.no_claim,
            totals.attempted,
            totals.won,
            totals.discarded
        ))
    }

    fn flush(&mut self) {
        if let Some(line) = self.take_line() {
            eprintln!("{line}");
        }
    }
}

impl Drop for IdlePolls {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn twelve_channels_keep_all_counters_in_one_summary_and_flush_once() {
        let mut summary = IdlePolls::default();
        let now = Instant::now();
        let mut item = HistoryPollCycleOutcome {
            phase: HistoryPollPhase::Prime,
            fetched: 3,
            no_claim: 1,
            claim_attempted: 2,
            claim_won: 1,
            discarded: 1,
            processed: 0,
        };
        assert!(!summary.record(item, now));
        item.phase = HistoryPollPhase::Reprime;
        assert!(!summary.record(item, now));
        item.phase = HistoryPollPhase::Incremental;
        item.processed = 1;
        assert!(!summary.record(item, now));
        assert!(summary.take_line().is_none());
        item.processed = 0;
        for second in 0..300 {
            for _ in 0..12 {
                assert!(summary.record(item, now + Duration::from_secs(second)));
            }
        }
        assert_eq!(summary.due, Some(now + PERIOD));
        let line = summary.take_line().unwrap();
        assert!(line.contains("polls=3600 fetched=10800 no_claim=3600 claim_attempted=7200 claim_won=3600 discarded=3600 processed=0"));
        assert!(line.len() * 10 < 3600 * "discord_history_poll".len());
        assert!(summary.take_line().is_none());
        assert!(summary.record(item, now));
        summary.flush_due(now + PERIOD);
        assert!(summary.take_line().is_none());
    }
}
