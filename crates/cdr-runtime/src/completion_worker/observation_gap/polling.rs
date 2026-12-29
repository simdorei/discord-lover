use super::{
    Arc, AtomicBool, CancelPage, CompletionWorker, CompletionWorkerError, Duration,
    ObservationWindow, Ordering, Scope, certify_event, check_scope, check_window, scope, sequence,
    store, watch,
};
use tokio::time::Instant;

const STEP: Duration = Duration::from_millis(250);
const MAX_IDLE: Duration = Duration::from_secs(2);
type Result<T> = std::result::Result<T, CompletionWorkerError>;

pub(super) fn head(worker: &CompletionWorker, target: &Scope) -> Result<ObservationWindow> {
    let generation = u64::try_from(target.generation)
        .map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange)?;
    let head = worker.server.observation_window(generation, 0, Some(0))?;
    check_window(worker, target, &head)?;
    Ok(head)
}

#[derive(Clone, Copy)]
pub(super) enum Progress {
    Active,
    Quiet(Option<u64>),
}

fn replay(
    worker: &CompletionWorker,
    target: &Scope,
    cancelled: &AtomicBool,
    claim: &store::RetainedPage,
    generation: u64,
) -> Result<Option<bool>> {
    let gap = claim.gap();
    let after = u64::try_from(claim.after())
        .map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange)?;
    let last =
        u64::try_from(gap.last).map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange)?;
    let page = worker
        .server
        .observation_window(generation, after, Some(last))?;
    check_window(worker, target, &page)?;
    let Some(end) = page.events.last() else {
        return Ok(None);
    };
    if page.first_available > last
        || page.upper != last
        || end.sequence <= after
        || end.sequence > last
    {
        return Ok(None);
    }
    for original in &page.events {
        if cancelled.load(Ordering::Acquire) {
            return Ok(Some(false));
        }
        if !gap.contains_verified(sequence(original.sequence)?)
            && let Some(n) = &original.notification
        {
            CompletionWorker::report(certify_event(worker, target, original.sequence, n, || {
                cancelled.load(Ordering::Acquire)
            }));
        }
    }
    let latest = head(worker, target)?;
    if latest.first_available > last {
        return Ok(None);
    }
    check_scope(worker, target)?;
    if cancelled.load(Ordering::Acquire) {
        return Ok(Some(false));
    }
    let verified = store::finish_retained(
        worker.queue.db_path(),
        claim,
        sequence(end.sequence)?,
        sequence(latest.source_upper)?,
    )?;
    Ok(Some(verified))
}

fn sync(
    worker: &CompletionWorker,
    target: &Scope,
    cancelled: &AtomicBool,
    upper: u64,
    prior: Option<u64>,
) -> Result<Progress> {
    let latest = head(worker, target)?;
    if latest.source_upper != upper || cancelled.load(Ordering::Acquire) {
        return Ok(Progress::Active);
    }
    let generation = latest.generation;
    if prior.is_some() && worker.server.current_observation_epoch(generation, upper)? == prior {
        return Ok(Progress::Quiet(prior));
    }
    check_scope(worker, target)?;
    if cancelled.load(Ordering::Acquire)
        || !worker
            .server
            .reconcile_idle_observation_prefix(generation, upper)?
    {
        return Ok(Progress::Active);
    }
    check_scope(worker, target)?;
    Ok(Progress::Quiet(
        worker.server.current_observation_epoch(generation, upper)?,
    ))
}

pub(super) fn poll(
    worker: &CompletionWorker,
    target: &Scope,
    cancelled: &AtomicBool,
    mut window: ObservationWindow,
    prior: Option<u64>,
) -> Result<Progress> {
    for attempt in 0..2 {
        check_window(worker, target, &window)?;
        if cancelled.load(Ordering::Acquire) {
            return Ok(Progress::Active);
        }
        let upper = window.source_upper;
        match store::poll_retained(
            worker.queue.db_path(),
            target,
            sequence(window.first_available)?,
            sequence(upper)?,
        )? {
            // Intake may win discovery while this pass is waiting for the blocking pool.
            // Share the single retry with a page lost to eviction.
            store::WindowPoll::Advanced if attempt == 0 => window = head(worker, target)?,
            store::WindowPoll::Advanced => return Ok(Progress::Active),
            store::WindowPoll::Quiet { verified: false } => return Ok(Progress::Quiet(None)),
            store::WindowPoll::Quiet { verified: true } => {
                let previous = if attempt == 0 { prior } else { None };
                return sync(worker, target, cancelled, upper, previous);
            }
            store::WindowPoll::Page(claim) => {
                match replay(worker, target, cancelled, &claim, window.generation)? {
                    Some(true) => return sync(worker, target, cancelled, upper, None),
                    None if attempt == 0 => window = head(worker, target)?,
                    Some(false) | None => return Ok(Progress::Active),
                }
            }
        }
    }
    Ok(Progress::Active)
}

struct Schedule {
    current: Option<Scope>,
    quiet: Option<(u64, Option<u64>)>,
    delay: Duration,
    due: Instant,
}

impl Schedule {
    fn new() -> Self {
        Self {
            current: None,
            quiet: None,
            delay: STEP,
            due: Instant::now(),
        }
    }
    fn reset(&mut self) {
        self.quiet = None;
        self.delay = STEP;
    }
    fn due(&mut self, target: &Scope, upper: u64, changed: bool, now: Instant) -> bool {
        if changed
            || self.current.as_ref() != Some(target)
            || self.quiet.map(|q| q.0) != Some(upper)
        {
            self.reset();
        }
        self.quiet.is_none() || now >= self.due
    }
    fn finish(&mut self, target: Scope, upper: u64, progress: Progress, start: Instant) {
        self.current = Some(target);
        match progress {
            Progress::Active => self.reset(),
            Progress::Quiet(epoch) => {
                self.quiet = Some((upper, epoch));
                self.delay = (self.delay * 2).min(MAX_IDLE);
                self.due = start + self.delay;
            }
        }
    }
}

async fn pass(
    worker: &Arc<CompletionWorker>,
    schedule: &mut Schedule,
    changed: bool,
    shutdown: &mut watch::Receiver<bool>,
    start: Instant,
) -> Result<()> {
    let target = scope(worker)?;
    let window = head(worker, &target)?;
    let upper = window.source_upper;
    if !schedule.due(&target, upper, changed, start) {
        return Ok(());
    }
    let activate = schedule.current.as_ref() != Some(&target);
    let prior = schedule.quiet.and_then(|q| q.1);
    let owned = Arc::clone(worker);
    let copy = target.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let guard = CancelPage(Arc::clone(&cancelled));
    let mut task = tokio::task::spawn_blocking(move || {
        check_scope(&owned, &copy)?;
        if activate && !cancelled.load(Ordering::Acquire) {
            store::activate(owned.queue.db_path(), &copy)?;
        }
        poll(&owned, &copy, &cancelled, window, prior)
    });
    let progress = tokio::select! {
        biased;
        () = async { let _ = shutdown.wait_for(|stopped| *stopped).await; } => {
            drop(guard);
            let _ = task.await;
            return Ok(());
        }
        result = &mut task => result.map_err(|e|CompletionWorkerError::Held(format!("observation reconcile worker failed: {e}")))??,
    };
    check_scope(worker, &target)?;
    schedule.finish(target, upper, progress, start);
    Ok(())
}

pub(in crate::completion_worker) async fn run(
    worker: Arc<CompletionWorker>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !worker.server.observation_tracking_enabled() {
        return;
    }
    let mut signals = worker.server.observation_changes();
    let mut schedule = Schedule::new();
    let mut revision = *signals.borrow_and_update();
    let mut next = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => return,
            () = tokio::time::sleep_until(next) => {}
        }
        let start = Instant::now();
        next = start + STEP;
        let seen = *signals.borrow_and_update();
        let changed = revision != seen;
        revision = seen;
        if let Err(error) = pass(&worker, &mut schedule, changed, &mut shutdown, start).await {
            schedule.reset();
            CompletionWorker::report(Err(error));
            let owned = Arc::clone(&worker);
            if let Err(error) =
                tokio::task::spawn_blocking(move || owned.server.mark_reconciliation_failure())
                    .await
            {
                eprintln!("observation_reconcile_join_error error={error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_rechecks_are_bounded_and_changes_reactivate_the_next_tick() {
        let start = Instant::now();
        let target = Scope {
            owner_id: "A".into(),
            generation: 1,
        };
        let mut s = Schedule::new();
        let mut hits = Vec::new();
        for tick in 0..40 {
            let now = start + STEP * tick;
            if s.due(&target, 7, false, now) {
                hits.push(tick);
                s.finish(target.clone(), 7, Progress::Quiet(Some(2)), now);
            }
        }
        assert_eq!(hits, vec![0, 2, 6, 14, 22, 30, 38]);
        let now = start + STEP * 39;
        assert!(s.due(&target, 7, true, now));
        assert!(s.quiet.is_none());
        s.finish(target.clone(), 7, Progress::Quiet(Some(2)), now);
        assert!(s.due(&target, 8, false, now));
        s.finish(target.clone(), 8, Progress::Quiet(None), now);
        let mut other = target.clone();
        other.owner_id = "B".into();
        assert!(s.due(&other, 8, false, now));
        s.finish(other.clone(), 8, Progress::Active, now);
        assert!(s.due(&other, 8, false, now));
    }
}
