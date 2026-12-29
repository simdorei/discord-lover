//! One bounded worker, never a detached task per stop command.
use super::{ActionError, ActionExecutor};
use crate::{queue_runner::TurnBackend, settings_binding::SettingsBinding};
use cdr_store::ingress::stop::control;
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

const RETRY: Duration = Duration::from_millis(250);

#[cfg(test)]
mod tests;

struct Schedule<'a> {
    resident: Option<(&'a str, u64)>,
    cursor: control::StopCursor,
    delay: Duration,
    due: Instant,
}

impl<'a> Schedule<'a> {
    fn new() -> Self {
        Self {
            resident: None,
            cursor: control::StopCursor::default(),
            delay: RETRY,
            due: Instant::now(),
        }
    }

    fn refresh(&mut self, current: Option<(&'a str, u64)>) {
        if self.resident != current {
            *self = Self {
                resident: current,
                ..Self::new()
            };
        }
    }

    fn finish(&mut self, started: Instant, empty: bool) {
        self.delay = if empty {
            (self.delay * 2).min(Duration::from_secs(2))
        } else {
            RETRY
        };
        self.due = started + self.delay;
    }
}

async fn generation_changed(updates: &mut Option<watch::Receiver<u64>>) {
    if let Some(receiver) = updates
        && receiver.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

impl<B: TurnBackend> ActionExecutor<B> {
    pub async fn run_stop_worker(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let resident = || {
            self.server
                .as_ref()
                .map(|s| (s.instance_id(), s.generation()))
        };
        let mut updates = self.server.as_ref().map(|s| s.subscribe_generation());
        let mut schedule = Schedule::new();
        let mut recovery_cursor = 0;
        let mut recovery_tick = tokio::time::interval(Duration::from_secs(2));
        recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut recovered_last = false;
        while !*shutdown.borrow() {
            schedule.refresh(resident());
            let recovering = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                _=recovery_tick.tick(), if !recovered_last =>true,
                ()=self.queue.wait_for_stop_ready()=>false,
                ()=tokio::time::sleep_until(schedule.due)=>false,
                ()=generation_changed(&mut updates)=>continue,
            };
            // Consume only generation hints already visible before the snapshot.
            // A change during the query remains pending for the next pass.
            if let Some(receiver) = &mut updates {
                receiver.borrow_and_update();
            }
            schedule.refresh(resident());
            recovered_last = recovering;
            let started = Instant::now();
            let result = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                result=tokio::time::timeout(Duration::from_secs(2),async {
                    if recovering { self.process_stop_recoveries(&mut recovery_cursor).await }
                    else { self.visit_pending(&mut schedule).await }
                })=>result,
            };
            if !recovering {
                schedule.finish(started, matches!(result, Ok(Ok(0))));
            }
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("stop_control_worker: {error}"),
                Err(_) => eprintln!(
                    "stop_control_worker: cycle deadline; durable authority retained, no replay"
                ),
            }
        }
    }

    /// Count eligible rows, including busy targets and failed dispatches.
    async fn visit_pending(&self, schedule: &mut Schedule<'_>) -> Result<usize, ActionError> {
        let (resident, generation) = schedule.resident.ok_or(ActionError::MissingAppServer)?;
        let generation = i64::try_from(generation).map_err(|_| ActionError::IntegerRange)?;
        let owner = resident.to_owned();
        let path = self.mirror_db.clone();
        let position = schedule.cursor;
        let pending = tokio::task::spawn_blocking(move || {
            control::pending_for_resident(&path, &owner, generation, position)
        })
        .await
        .map_err(|e| ActionError::Invalid(format!("stop query failed: {e}")))??;
        let count = pending.len();
        for (position, original) in pending {
            schedule.cursor = position;
            let result = match original {
                Ok(original) => self.dispatch_stop(original).await,
                Err(error) => Err(error.into()),
            };
            if let Err(error) = result {
                eprintln!("stop_control_worker: {error}");
            }
        }
        Ok(count)
    }

    /// Keyset pagination advances even when an older target lock is busy.
    pub async fn process_stop_controls(&self, cursor: &mut i64) -> Result<usize, ActionError> {
        self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        let pending = control::pending_after(&self.mirror_db, *cursor)?;
        if pending.is_empty() {
            *cursor = 0;
            return Ok(0);
        }
        let mut dispatched = 0;
        for (sequence, original) in pending {
            *cursor = sequence;
            dispatched += usize::from(self.dispatch_stop(original).await?);
        }
        Ok(dispatched)
    }

    async fn dispatch_stop(&self, original: control::StopControl) -> Result<bool, ActionError> {
        let server = self.server.as_ref().ok_or(ActionError::MissingAppServer)?;
        if original.resident != server.instance_id()
            || u64::try_from(original.generation).ok() != Some(server.generation())
        {
            return Ok(false);
        }
        let Ok(_guard) = self.queue.target_lock(&original.target)?.try_lock_owned() else {
            return Ok(false);
        };
        let binding: SettingsBinding = serde_json::from_value(original.binding.clone())
            .map_err(|error| ActionError::Invalid(error.to_string()))?;
        let resolver = self.settings_resolver();
        resolver.validate_selected_snapshot(&binding)?;
        if self
            .verified_owned_turn(&original.target, Some(&original.turn))
            .await
            .is_err()
        {
            return Ok(false);
        }
        if original.resident != server.instance_id()
            || u64::try_from(original.generation).ok() != Some(server.generation())
        {
            return Ok(false);
        }
        let Some(claim) = control::claim(&self.mirror_db, &original, || {
            resolver
                .validate_selected_snapshot(&binding)
                .map_err(|error| cdr_store::StoreError::Integrity(error.to_string()))
        })?
        else {
            return Ok(false);
        };
        let generation =
            u64::try_from(original.generation).map_err(|_| ActionError::IntegerRange)?;
        let mut request =
            cdr_app_server::requests::interrupt_turn(&original.target, &original.turn);
        request.timeout = Duration::from_secs(2);
        let result = server
            .execute_stop_control(
                request,
                generation,
                serde_json::to_value(&claim)
                    .map_err(|error| ActionError::Invalid(error.to_string()))?,
                Arc::new(move || {
                    resolver
                        .validate_selected_snapshot(&binding)
                        .map_err(|error| cdr_app_server::AppServerError::MutationHeld {
                            message: error.to_string(),
                        })
                }),
            )
            .await;
        if let Err(error) = result {
            control::record_error(&self.mirror_db, &claim, &error.to_string())?;
            eprintln!(
                "stop_control_unknown operation={} error={error}",
                original.operation_id
            );
        }
        Ok(true)
    }
}
