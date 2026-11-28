//! Retain native process ownership until the complete owned tree is confirmed gone.
use super::{
    AgyError, Result,
    runner::{
        Acp,
        process::{Child, Reader, Writer},
    },
};
use std::time::Duration;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};

/// Custody key of the shared `agy acp --stdio` server. Job ids never collide
/// with it, so per-job `cleanup` leaves the server alive; `cleanup_all` reaps it.
pub(super) const ACP_KEY: &str = "acp:server";

#[derive(Clone, Default)]
pub(super) struct Processes {
    children: Arc<Mutex<HashMap<String, Child>>>,
    pub acp: Arc<tokio::sync::Mutex<Option<Arc<Acp>>>>,
}
impl Processes {
    fn children(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, Child>>> {
        self.children
            .lock()
            .map_err(|_| AgyError::Invalid("AGY process custody unavailable".into()))
    }
    pub fn launch_piped(
        &self,
        id: &str,
        exe: &Path,
        args: &[String],
        cwd: &Path,
    ) -> Result<(Writer, Reader, Reader)> {
        let mut processes = self.children()?;
        if processes.contains_key(id) {
            return Err(AgyError::Invalid("AGY process already exists".into()));
        }
        let (child, stdin, out, err) = super::runner::process::launch_piped(exe, args, cwd)?;
        processes.insert(id.into(), child);
        Ok((stdin, out, err))
    }
    pub fn count(&self) -> usize {
        self.children.lock().map_or(usize::MAX, |p| p.len())
    }
    /// Children excluding the shared ACP server.
    pub fn job_count(&self) -> usize {
        self.children
            .lock()
            .map_or(usize::MAX, |p| p.keys().filter(|k| *k != ACP_KEY).count())
    }
    pub fn acp_running(&self) -> bool {
        matches!(self.try_wait(ACP_KEY), Ok(None))
    }
    pub fn try_wait(&self, id: &str) -> Result<Option<i32>> {
        self.children()?
            .get_mut(id)
            .ok_or_else(|| AgyError::Invalid("AGY process custody missing".into()))?
            .try_wait()
    }
    pub fn kill(&self, id: &str) -> Result<()> {
        if let Some(child) = self.children()?.get_mut(id) {
            child.kill()?;
        }
        Ok(())
    }
    fn reap(&self, id: &str) -> Result<bool> {
        let mut all = self.children()?;
        let Some(child) = all.get_mut(id) else {
            return Ok(true);
        };
        if child.terminate_tree_now()? {
            all.remove(id);
            Ok(true)
        } else {
            Ok(false)
        }
    }
    pub async fn cleanup(&self, id: &str) -> Result<()> {
        self.kill(id)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.reap(id)? {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AgyError::CleanupUnconfirmed);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    pub async fn cleanup_all(&self) -> Result<()> {
        // Forget the shared ACP connection first so no turn reuses a server being reaped.
        *self.acp.lock().await = None;
        let ids: Vec<String> = self.children()?.keys().cloned().collect();
        let mut tasks = tokio::task::JoinSet::new();
        for id in ids {
            let owner = self.clone();
            tasks.spawn(async move { owner.cleanup(&id).await });
        }
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => failure = Some(e),
                Err(_) => failure = Some(AgyError::CleanupUnconfirmed),
            }
        }
        failure.map_or(Ok(()), Err)
    }
}
