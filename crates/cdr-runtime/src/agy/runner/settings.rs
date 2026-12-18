//! Per-session ACP `model` and `thought_level` synchronization without clobbering tiered models.
use crate::agy::{
    Result,
    acp::{Acp, AppliedField, AppliedSettings, lock},
    config::{self, AgyConfig},
    models::ModelCatalog,
};
use serde_json::json;

#[allow(
    clippy::too_many_lines,
    reason = "per-field model and thought_level resolution, pre-RPC invalidation, and immediate confirmation stay atomic"
)]
pub(super) async fn apply_session_settings(
    acp: &Acp,
    config: &AgyConfig,
    session: &str,
    catalog: Option<&ModelCatalog>,
) -> Result<()> {
    let desired_model =
        AppliedField::from_desired(config.model.as_deref().filter(|m| !m.is_empty()));
    let desired_level = AppliedField::from_desired(config.thought_level.as_deref());
    let desired = AppliedSettings {
        model: desired_model.clone(),
        level: desired_level.clone(),
    };
    let previous = lock(&acp.applied)?.get(session).cloned();
    if previous.as_ref() == Some(&desired) {
        return Ok(());
    }
    // A new session starts at server defaults; a resumed one is recorded as `Unknown`.
    let prev = previous.unwrap_or(AppliedSettings {
        model: AppliedField::Default,
        level: AppliedField::Default,
    });
    let reset_model = prev.model.needs_default_reset(&desired.model);
    let reset_level = prev.level.needs_default_reset(&desired.level);
    // `set_model("…-xhigh")` already applies its own effort; resetting `thought_level` to
    // the CLI default afterwards would silently downgrade it (e.g. to `…-high`).
    let tier_default = match &desired.model {
        AppliedField::Explicit(m) if desired.level == AppliedField::Default => {
            config::embedded_tier(m)
        }
        _ => None,
    };
    let (mut default_model, mut default_level) = lock(&acp.default_settings)?.clone();
    let need_model = reset_model && default_model.is_none();
    let need_level = reset_level && default_level.is_none() && tier_default.is_none();
    if (need_model || need_level)
        && let Some(catalog) = catalog
    {
        let (cli_model, cli_level) = catalog
            .resolve_cli_default(&config.executable, need_model, need_level)
            .await;
        if default_model.is_none() {
            default_model = cli_model;
        }
        if default_level.is_none() {
            default_level = cli_level;
        }
        if let Ok(mut defaults) = acp.default_settings.lock() {
            if defaults.0.is_none() {
                defaults.0.clone_from(&default_model);
            }
            if defaults.1.is_none() {
                defaults.1.clone_from(&default_level);
            }
        }
    }
    let mut current = prev.clone();
    let mut model_changed = false;
    if desired.model != current.model {
        let model_to_send = match &desired.model {
            AppliedField::Explicit(m) => Some(m.as_str()),
            AppliedField::Default if reset_model => default_model.as_deref(),
            AppliedField::Default | AppliedField::Unknown => None,
        };
        match model_to_send {
            Some(model) => {
                // M15: mark session unconfirmed BEFORE RPC so mid-flight cancellation never
                // leaves stale `(old_model, old_level)` cached.
                lock(&acp.applied)?.insert(
                    session.to_owned(),
                    AppliedSettings {
                        model: AppliedField::Unknown,
                        level: AppliedField::Unknown,
                    },
                );
                match acp
                    .call(
                        "session/set_model",
                        json!({"sessionId":session,"modelId":model}),
                    )
                    .await
                {
                    Ok(_) => {
                        current.model = desired.model.clone();
                        model_changed = true;
                        // Persist confirmed new model with unconfirmed effort immediately so
                        // cancellation during set_config_option still remembers the new model.
                        let post_model_level = if matches!(desired.level, AppliedField::Default)
                            && (!reset_level || tier_default.is_some())
                        {
                            AppliedField::Default
                        } else {
                            AppliedField::Unknown
                        };
                        current.level = post_model_level.clone();
                        lock(&acp.applied)?.insert(
                            session.to_owned(),
                            AppliedSettings {
                                model: current.model.clone(),
                                level: post_model_level,
                            },
                        );
                    }
                    Err(error) => {
                        current.model = prev.model.clone();
                        lock(&acp.applied)?.insert(session.to_owned(), current.clone());
                        eprintln!("agy_set_model_failed model={model} error={error}");
                    }
                }
            }
            None if reset_model => {
                eprintln!("agy_reset_model_default_unknown session={session}");
            }
            None => {
                current.model = AppliedField::Default;
            }
        }
    }
    let level_dirty = desired.level != current.level
        || (model_changed && matches!(desired.level, AppliedField::Explicit(_)));
    if level_dirty {
        let level_to_send = match &desired.level {
            AppliedField::Explicit(level) => Some(level.as_str()),
            // Same tiered model with an explicit effort reset: restore its own tier.
            AppliedField::Default if tier_default.is_some() => tier_default,
            AppliedField::Default
                if reset_level || matches!(current.level, AppliedField::Unknown) =>
            {
                default_level.as_deref()
            }
            AppliedField::Default | AppliedField::Unknown => None,
        };
        match level_to_send {
            Some(level) => {
                // Mark effort unknown before RPC so cancellation mid-RPC forces a retry.
                lock(&acp.applied)?.insert(
                    session.to_owned(),
                    AppliedSettings {
                        model: current.model.clone(),
                        level: AppliedField::Unknown,
                    },
                );
                match acp
                    .call(
                        "session/set_config_option",
                        json!({"sessionId":session,"configId":"thought_level","value":level}),
                    )
                    .await
                {
                    Ok(_) => {
                        current.level = desired.level.clone();
                    }
                    Err(error) => {
                        current.level = if model_changed {
                            AppliedField::Unknown
                        } else {
                            prev.level.clone()
                        };
                        eprintln!("agy_set_thought_level_failed level={level} error={error}");
                    }
                }
            }
            None if reset_level => {
                eprintln!("agy_reset_thought_level_default_unknown session={session}");
            }
            None => {
                current.level = AppliedField::Default;
            }
        }
    }
    lock(&acp.applied)?.insert(session.to_owned(), current);
    Ok(())
}
