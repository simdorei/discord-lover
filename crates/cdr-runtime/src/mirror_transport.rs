//! Shared Discord channel/thread transport contract and HTTP adapter used by both
//! Codex `mirror_sync` and `agy` without coupling the two domains.
use std::{future::Future, pin::Pin};
use thiserror::Error;
use twilight_model::channel::ChannelType;

mod http;
pub use http::DiscordMirrorTransport;

pub type MirrorFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, MirrorSyncError>> + Send + 'a>>;

#[derive(Clone, Debug, PartialEq)]
pub struct MirrorChannel {
    pub id: u64,
    pub guild_id: Option<u64>,
    pub parent_id: Option<u64>,
    pub kind: ChannelType,
    pub name: String,
    pub topic: Option<String>,
    pub archived: bool,
}

#[derive(Clone, Debug)]
pub struct MirrorInventoryThread {
    pub channel: MirrorChannel,
    pub owned_by_bot: bool,
}

pub trait MirrorTransport: Send + Sync {
    fn thread_inventory(
        &self,
        guild: u64,
        parent: u64,
    ) -> MirrorFuture<'_, Vec<MirrorInventoryThread>>;
    fn delete(&self, id: u64) -> MirrorFuture<'_, ()>;
    fn channels(&self, guild: u64) -> MirrorFuture<'_, Vec<MirrorChannel>>;
    fn channel(&self, id: u64) -> MirrorFuture<'_, Option<MirrorChannel>>;
    fn create<'a>(
        &'a self,
        guild: u64,
        parent: Option<u64>,
        kind: ChannelType,
        name: &'a str,
        topic: Option<&'a str>,
    ) -> MirrorFuture<'a, MirrorChannel>;
    fn update<'a>(
        &'a self,
        channel: &'a MirrorChannel,
        name: &'a str,
        topic: Option<&'a str>,
        archived: bool,
    ) -> MirrorFuture<'a, ()>;
}

#[derive(Debug, Error)]
pub enum MirrorSyncError {
    #[error(
        "mirror sync stopped: room {channel} is protected by {reason}; no deletion was dispatched for this room; earlier sync changes may have completed"
    )]
    CleanupProtected { channel: u64, reason: &'static str },
    #[error("Discord rejected room deletion without deleting the room: {0}")]
    DeleteRejected(String),
    #[error(transparent)]
    State(#[from] cdr_codex_state::CodexStateError),
    #[error(transparent)]
    Store(#[from] cdr_store::StoreError),
    #[error("mirror sync Discord request failed: {0}")]
    Discord(String),
    #[error("mirror sync cannot continue: {0}")]
    Invalid(String),
    #[error(transparent)]
    Time(#[from] std::time::SystemTimeError),
}
