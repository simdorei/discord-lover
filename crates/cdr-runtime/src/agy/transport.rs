use super::{AgyError, Result};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use twilight_http::Client;
use twilight_model::{
    application::interaction::Interaction, http::interaction::InteractionResponse,
};
use twilight_model::{channel::message::AllowedMentions, id::Id};

pub(super) type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
pub(super) type ProgressFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<u64>>> + Send + 'a>>;
pub(super) trait Messenger: Send + Sync {
    fn send<'a>(&'a self, channel: u64, key: &'a str, text: &'a str) -> SendFuture<'a>;
    /// Best-effort live status message; `None` means it cannot be edited later.
    fn send_progress<'a>(&'a self, _channel: u64, _text: &'a str) -> ProgressFuture<'a> {
        Box::pin(async { Ok(None) })
    }
    /// Nonce-enforced live stream create so late/interrupted POSTs never duplicate on retry (NEW-M5).
    fn send_progress_idempotent<'a>(
        &'a self,
        channel: u64,
        _key: &'a str,
        _chunk_index: usize,
        text: &'a str,
    ) -> ProgressFuture<'a> {
        self.send_progress(channel, text)
    }
    fn edit_progress<'a>(&'a self, _channel: u64, _message: u64, _text: &'a str) -> SendFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn trigger_typing(&self, _channel: u64) -> SendFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn channel_id(channel: u64) -> Result<Id<twilight_model::id::marker::ChannelMarker>> {
    Id::new_checked(channel).ok_or_else(|| AgyError::Invalid("zero AGY channel id".into()))
}

fn discord<T, E: std::fmt::Display>(
    what: &str,
    outcome: std::result::Result<std::result::Result<T, E>, tokio::time::error::Elapsed>,
) -> Result<T> {
    outcome
        .map_err(|_| AgyError::Discord(format!("AGY {what} timed out")))?
        .map_err(|e| AgyError::Discord(format!("AGY {what} failed: {e}")))
}

// Initial acknowledgments have their own bounded lane. Final edits and message
// sends must never retain an acknowledgment slot.
pub(super) trait Interactions: Send + Sync {
    fn acknowledge<'a>(
        &'a self,
        event: &'a Interaction,
        response: &'a InteractionResponse,
    ) -> SendFuture<'a>;
    fn update<'a>(&'a self, event: &'a Interaction, text: &'a str) -> SendFuture<'a>;
}
pub(super) struct DiscordInteractions(pub Arc<Client>);
impl Interactions for DiscordInteractions {
    fn acknowledge<'a>(
        &'a self,
        event: &'a Interaction,
        response: &'a InteractionResponse,
    ) -> SendFuture<'a> {
        Box::pin(async move {
            cdr_discord::http::DiscordHttp::new(Arc::clone(&self.0), event.application_id)
                .acknowledge(event.id, &event.token, response)
                .await
                .map_err(|_| {
                    AgyError::Discord("AGY acknowledgment failed; command not executed".into())
                })
        })
    }
    fn update<'a>(&'a self, event: &'a Interaction, text: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            tokio::time::timeout(
                Duration::from_secs(15),
                cdr_discord::http::DiscordHttp::new(Arc::clone(&self.0), event.application_id)
                    .update_initial_response(&event.token, text),
            )
            .await
            .map_err(|_| AgyError::Discord("AGY receipt update timed out".into()))?
            .map_err(|_| AgyError::Discord("AGY receipt update failed".into()))?;
            Ok(())
        })
    }
}

/// Splits outbound AGY messages at newline boundaries without stripping leading
/// spaces or tabs so Python/YAML indentation survives final fallback delivery (L5).
fn split_preserving_indent(text: &str, limit: usize) -> Vec<String> {
    if text.trim().is_empty() {
        return vec!["(no output)".into()];
    }
    let mut remaining = text.trim_start_matches(['\r', '\n']).trim_end();
    let mut chunks = Vec::new();
    while remaining.chars().count() > limit {
        let prefix_end = remaining
            .char_indices()
            .nth(limit)
            .map_or(remaining.len(), |(index, _)| index);
        let prefix = &remaining[..prefix_end];
        let split_at = prefix
            .rfind('\n')
            .filter(|&index| index > 0 && !prefix[..index].trim().is_empty())
            .map_or(prefix_end, |nl| nl + 1);
        let head = remaining[..split_at].trim_end();
        if !head.trim().is_empty() {
            chunks.push(head.to_owned());
        }
        remaining = remaining[split_at..].trim_start_matches(['\r', '\n']);
    }
    let tail = remaining.trim_end();
    if !tail.trim().is_empty() {
        chunks.push(tail.to_owned());
    }
    if chunks.is_empty() {
        vec!["(no output)".into()]
    } else {
        chunks
    }
}

pub(super) struct DiscordMessenger(pub Arc<Client>);
impl Messenger for DiscordMessenger {
    fn send<'a>(&'a self, channel: u64, key: &'a str, text: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            let channel = channel_id(channel)?;
            for (index, chunk) in split_preserving_indent(text, 1900).iter().enumerate() {
                let sent = tokio::time::timeout(
                    Duration::from_secs(15),
                    cdr_discord::idempotent_message::send_idempotent_message_receipt(
                        &self.0, channel, chunk, "agy", key, index,
                    ),
                )
                .await
                .map_err(|_| {
                    AgyError::DiscordUncertain(
                        "AGY response delivery timed out; result remains in the AGY store".into(),
                    )
                })?;
                if let Err(err) = sent {
                    let is_definite_client_failure = matches!(
                        err,
                        cdr_discord::idempotent_message::IdempotentMessageError::ContentEmpty
                            | cdr_discord::idempotent_message::IdempotentMessageError::ContentTooLong { .. }
                    ) || matches!(
                        err,
                        cdr_discord::idempotent_message::IdempotentMessageError::Request(ref http_err)
                            if matches!(
                                http_err.kind(),
                                twilight_http::error::ErrorType::Response { status, .. }
                                    if (400..500).contains(&status.get()) && status.get() != 408
                            )
                    );
                    return Err(if is_definite_client_failure {
                        AgyError::Discord(err.to_string())
                    } else {
                        AgyError::DiscordUncertain(err.to_string())
                    });
                }
            }
            Ok(())
        })
    }
    fn send_progress<'a>(&'a self, channel: u64, text: &'a str) -> ProgressFuture<'a> {
        Box::pin(async move {
            let channel = channel_id(channel)?;
            let no_mentions = AllowedMentions::default();
            let message = discord(
                "progress message",
                tokio::time::timeout(Duration::from_secs(10), async {
                    let response = self
                        .0
                        .create_message(channel)
                        .content(text)
                        .allowed_mentions(Some(&no_mentions))
                        .await
                        .map_err(|e| e.to_string())?;
                    response.model().await.map_err(|e| e.to_string())
                })
                .await,
            )?;
            Ok(Some(message.id.get()))
        })
    }
    fn send_progress_idempotent<'a>(
        &'a self,
        channel: u64,
        key: &'a str,
        chunk_index: usize,
        text: &'a str,
    ) -> ProgressFuture<'a> {
        Box::pin(async move {
            let channel = channel_id(channel)?;
            let message_id = discord(
                "live stream message",
                tokio::time::timeout(
                    Duration::from_secs(10),
                    cdr_discord::idempotent_message::send_idempotent_message_receipt(
                        &self.0,
                        channel,
                        text,
                        "agy-stream",
                        key,
                        chunk_index,
                    ),
                )
                .await,
            )?;
            let parsed = message_id.parse::<u64>().map_err(|error| {
                AgyError::Discord(format!(
                    "AGY live stream message returned invalid id `{message_id}`: {error}"
                ))
            })?;
            Ok(Some(parsed))
        })
    }
    fn edit_progress<'a>(&'a self, channel: u64, message: u64, text: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            let message = Id::new_checked(message)
                .ok_or_else(|| AgyError::Invalid("zero AGY message id".into()))?;
            let no_mentions = AllowedMentions::default();
            let request = self
                .0
                .update_message(channel_id(channel)?, message)
                .content(Some(text))
                .allowed_mentions(Some(&no_mentions));
            match tokio::time::timeout(Duration::from_secs(10), request).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => {
                    if matches!(
                        error.kind(),
                        twilight_http::error::ErrorType::Response { status, .. }
                            if status.get() == 404
                    ) {
                        Err(AgyError::MessageMissing(format!(
                            "AGY progress edit target deleted: {error}"
                        )))
                    } else {
                        Err(AgyError::Discord(format!(
                            "AGY progress edit failed: {error}"
                        )))
                    }
                }
                Err(_) => Err(AgyError::Discord("AGY progress edit timed out".into())),
            }
        })
    }
    fn trigger_typing(&self, channel: u64) -> SendFuture<'_> {
        Box::pin(async move {
            let request = self.0.create_typing_trigger(channel_id(channel)?);
            discord(
                "typing indicator",
                tokio::time::timeout(Duration::from_secs(5), request).await,
            )?;
            Ok(())
        })
    }
}
