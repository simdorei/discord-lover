use std::{path::PathBuf, sync::Arc};
use tokio::sync::Mutex;

mod archived_retirement;
mod channels;
mod cleanup;
mod container_creation;
mod creation;
mod deadline;
mod delete_guard;
mod exact_cleanup;
mod inspection;
mod inspection_snapshot;
mod names;
mod new_thread;
mod orphan_cleanup;
mod rollout;
mod scope;
mod sync;
pub use crate::mirror_transport::{
    DiscordMirrorTransport, MirrorChannel, MirrorFuture, MirrorInventoryThread, MirrorSyncError,
    MirrorTransport,
};
tokio::task_local! { static SYNC_ORIGIN: serde_json::Value; }

pub struct MirrorSynchronizer {
    state_db: PathBuf,
    mirror_db: PathBuf,
    remote: Arc<dyn MirrorTransport>,
    guild_id: Option<u64>,
    lock: Mutex<()>,
    ownership: Arc<crate::agy::ownership::AgyOwnership>,
    #[cfg(test)]
    before_retirement: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

impl MirrorSynchronizer {
    #[must_use]
    pub fn new(
        state_db: PathBuf,
        mirror_db: PathBuf,
        remote: Arc<dyn MirrorTransport>,
        guild_id: Option<u64>,
    ) -> Self {
        let root = mirror_db
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let ownership = crate::agy::ownership::AgyOwnership::for_root(root, guild_id.unwrap_or(0));
        Self {
            state_db,
            mirror_db,
            remote,
            guild_id,
            lock: Mutex::new(()),
            ownership,
            #[cfg(test)]
            before_retirement: None,
        }
    }

    #[must_use]
    pub fn with_ownership(mut self, ownership: Arc<crate::agy::ownership::AgyOwnership>) -> Self {
        self.ownership = ownership;
        self
    }

    async fn custody(
        &self,
        channel: u64,
    ) -> Result<crate::agy::ownership::CleanupPermit, MirrorSyncError> {
        self.ownership
            .ensure_loaded(&self.mirror_db)
            .await
            .map_err(|_| MirrorSyncError::CleanupProtected {
                channel,
                reason: "unavailable AGY ownership",
            })?;
        self.ownership
            .cleanup(channel, &self.remote)
            .await
            .map_err(|_| MirrorSyncError::CleanupProtected {
                channel,
                reason: "AGY/uncertain/conflicting ownership",
            })
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct MirrorSyncResult {
    pub skipped: Vec<String>,
    pub records_preserved: std::collections::BTreeMap<String, i64>,
    pub projects: usize,
    pub threads: usize,
    pub archived: usize,
    pub unavailable: usize,
    pub limited: bool,
    pub orphan_deleted: usize,
    pub projects_deleted: usize,
}

impl std::fmt::Display for MirrorSyncResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Mirror sync {}.\nprojects: {}\nthreads: {}\nstale_threads_deleted: {}\nunavailable: {}\norphan_threads_deleted: {}\nprojects_deleted: {}\ncleanup: {}",
            if self.skipped.is_empty() {
                "complete"
            } else {
                "partial"
            },
            self.projects,
            self.threads,
            self.archived,
            self.unavailable,
            self.orphan_deleted,
            self.projects_deleted,
            if self.limited {
                "limited sync; existing mappings retained"
            } else {
                "full sync; skipped rooms preserved"
            }
        )?;
        if !self.records_preserved.is_empty() {
            write!(
                f,
                "\nrecords preserved (no automatic replay): {}",
                self.records_preserved.values().sum::<i64>()
            )?;
        }
        for skipped in &self.skipped {
            write!(f, "\nskipped: {skipped}")?;
        }
        Ok(())
    }
}

fn now() -> Result<f64, MirrorSyncError> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64())
}

fn db_id(id: u64) -> Result<i64, MirrorSyncError> {
    i64::try_from(id)
        .map_err(|_| MirrorSyncError::Invalid("Discord id exceeds database range".into()))
}

fn discord_id(id: i64) -> Result<u64, MirrorSyncError> {
    u64::try_from(id)
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| MirrorSyncError::Invalid("invalid stored Discord id".into()))
}
