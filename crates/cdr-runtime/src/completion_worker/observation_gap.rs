//! Bounded source reconciliation: local journals only, never generic handler replay.
use super::{Arc, CompletionWorker, CompletionWorkerError, Duration, watch};
use cdr_app_server::{Notification, ResidentNotificationEvent, observation::ObservationWindow};
use cdr_store::async_question::QuestionBody;
use cdr_store::observation_gap::{self as store, Effect, Scope};
#[cfg(test)]
mod tests;
use std::sync::atomic::{AtomicBool, Ordering};

struct CancelPage(Arc<AtomicBool>);
impl Drop for CancelPage {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) fn scope(worker: &CompletionWorker) -> Result<Scope, CompletionWorkerError> {
    Ok(Scope {
        owner_id: worker.server.instance_id().to_owned(),
        generation: i64::try_from(worker.server.generation())
            .map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange)?,
    })
}
fn sequence(value: u64) -> Result<i64, CompletionWorkerError> {
    i64::try_from(value).map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange.into())
}
pub(super) fn journal_effects(
    worker: &CompletionWorker,
    scope: &Scope,
    n: &Notification,
) -> Result<Vec<Effect>, CompletionWorkerError> {
    let generation = u64::try_from(scope.generation)
        .map_err(|_| crate::queue_runner::QueueRunnerError::IntegerRange)?;
    let event = ResidentNotificationEvent::Notification {
        generation,
        notification: n.clone(),
    };
    worker.observe_terminal(&event)?;
    match n.method.as_str() {
        "turn/completed" => {
            let c = cdr_app_server::outcomes::parse_turn_completion(&n.params, false)?;
            Ok(vec![Effect::Terminal {
                thread: c.thread_id.clone(),
                turn: c.turn_id.clone(),
                payload: cdr_app_server::outcomes::completion_journal_payload(&c).to_string(),
            }])
        }
        "turn/started" => Ok(
            match (
                cdr_app_server::extract_thread_id(&n.params),
                cdr_app_server::extract_turn_id(&n.params),
            ) {
                (Some(thread), Some(turn)) => vec![Effect::Started { thread, turn }],
                _ => vec![Effect::Unconfirmed],
            },
        ),
        "item/completed" => {
            if n.params
                .get("item")
                .is_some_and(cdr_app_server::async_questions::is_async_message)
            {
                crate::async_question_ui::observe(
                    worker.queue.db_path(),
                    &scope.owner_id,
                    generation,
                    &n.params,
                )?;
                return question_effects(&n.params);
            }
            if let Some(answer) =
                cdr_app_server::outcomes::extract_completed_final_answer(&n.params)
            {
                return Ok(vec![Effect::Final {
                    thread: answer.thread_id,
                    turn: answer.turn_id,
                    content: answer.text,
                }]);
            }
            Ok(vec![if worker.commentary_enabled {
                Effect::Unconfirmed
            } else {
                Effect::NoRequiredStore
            }])
        }
        // A non-active Goal update may have a missing ownership effect. Do not
        // guess its turn from current history or manufacture a successor.
        "thread/goal/updated" => Ok(vec![Effect::Unconfirmed]),
        _ => Ok(vec![
            if worker.commentary_enabled && n.method.starts_with("item/") {
                Effect::Unconfirmed
            } else {
                Effect::NoRequiredStore
            },
        ]),
    }
}
fn question_effects(params: &serde_json::Value) -> Result<Vec<Effect>, CompletionWorkerError> {
    let Some(mut parsed) =
        cdr_app_server::async_questions::parse(params).map_err(CompletionWorkerError::Delivery)?
    else {
        return Ok(vec![Effect::Unconfirmed]);
    };
    let structured = !parsed.questions.is_empty();
    let source_text = if structured {
        parsed.text.clone()
    } else {
        parsed
            .questions
            .push(cdr_app_server::async_questions::AsyncQuestion {
                title: parsed.text.clone(),
                options: vec![],
            });
        String::new()
    };
    if parsed.questions.len() > store::PAGE_SIZE {
        return Ok(vec![Effect::Unconfirmed]);
    }
    parsed
        .questions
        .into_iter()
        .enumerate()
        .map(|(index, q)| {
            let body = QuestionBody {
                free_text_only: structured && q.options.is_empty(),
                index,
                source_text: source_text.clone(),
                title: q.title,
                options: q.options,
            };
            Ok(Effect::Question {
                id: cdr_store::async_question::occurrence_id(
                    &parsed.thread_id,
                    &parsed.turn_id,
                    &parsed.item_id,
                    index,
                )?,
                thread: parsed.thread_id.clone(),
                turn: parsed.turn_id.clone(),
                item: parsed.item_id.clone(),
                body: serde_json::to_string(&body)
                    .map_err(|e| CompletionWorkerError::Delivery(e.to_string()))?,
            })
        })
        .collect()
}
pub(super) fn check_scope(
    worker: &CompletionWorker,
    target: &Scope,
) -> Result<(), CompletionWorkerError> {
    if worker.server.instance_id() != target.owner_id
        || sequence(worker.server.generation())? != target.generation
    {
        return Err(CompletionWorkerError::Held(
            "original observation scope changed".into(),
        ));
    }
    Ok(())
}

pub(super) fn check_window(
    worker: &CompletionWorker,
    target: &Scope,
    page: &ObservationWindow,
) -> Result<(), CompletionWorkerError> {
    check_scope(worker, target)?;
    let upper = sequence(page.source_upper)?;
    if page.owner_id != target.owner_id
        || sequence(page.generation)? != target.generation
        || upper == i64::MAX
        || !(1..=upper + 1).contains(&sequence(page.first_available)?)
        || page.upper > page.source_upper
    {
        return Err(CompletionWorkerError::Held(
            "different or invalid original observation stream".into(),
        ));
    }
    Ok(())
}

pub(super) fn certify_event(
    worker: &CompletionWorker,
    target: &Scope,
    seq: u64,
    n: &Notification,
    cancelled: impl Fn() -> bool,
) -> Result<(), CompletionWorkerError> {
    check_scope(worker, target)?;
    if cancelled() {
        return Ok(());
    }
    let effects = journal_effects(worker, target, n)?;
    check_scope(worker, target)?;
    if cancelled() {
        return Ok(());
    }
    let _ = store::certify(worker.queue.db_path(), target, sequence(seq)?, &effects)?;
    Ok(())
}

#[cfg(test)]
pub(super) fn discover(
    worker: &CompletionWorker,
    target: &Scope,
    page: &ObservationWindow,
) -> Result<(), CompletionWorkerError> {
    check_window(worker, target, page)?;
    store::discover(worker.queue.db_path(), target, sequence(page.source_upper)?)?;
    Ok(())
}

mod polling;
pub(super) use polling::run;

#[cfg(test)]
fn reconcile(
    worker: &CompletionWorker,
    target: &Scope,
    cancelled: &AtomicBool,
) -> Result<(), CompletionWorkerError> {
    if !cancelled.load(Ordering::Acquire) {
        let head = polling::head(worker, target)?;
        polling::poll(worker, target, cancelled, head, None)?;
    }
    Ok(())
}
