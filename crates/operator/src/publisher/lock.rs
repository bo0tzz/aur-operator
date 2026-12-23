//! Serializes publishing and auditing across all publisher replicas:
//! repo-add must not run twice on one database, and the audit must not see a
//! half-written publish.

use std::sync::{Arc, Mutex as SyncMutex};

use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::lease::{Elector, held_until};

pub const PUBLISHER_LEASE: &str = "aur-operator-publisher";

#[derive(Clone)]
pub struct RepoLock {
    // The Lease is held per replica, so tasks on one replica also need this.
    local: Arc<Mutex<()>>,
    lease: Option<Arc<Elector>>,
    held_until: Arc<SyncMutex<Option<Instant>>>,
}

pub struct Guard {
    local: Option<OwnedMutexGuard<()>>,
    lease: Option<(Arc<Elector>, JoinHandle<()>)>,
    held_until: Arc<SyncMutex<Option<Instant>>>,
}

#[derive(Debug, thiserror::Error)]
#[error("this replica no longer holds the Lease {PUBLISHER_LEASE}")]
pub struct LeaseLost;

impl RepoLock {
    #[cfg(test)]
    pub fn local() -> Self {
        RepoLock {
            local: Arc::default(),
            lease: None,
            held_until: Arc::default(),
        }
    }

    pub fn with_lease(elector: Elector) -> Self {
        RepoLock {
            local: Arc::default(),
            lease: Some(Arc::new(elector)),
            held_until: Arc::default(),
        }
    }

    /// Waits until this task holds the lock. If the Lease can't be renewed,
    /// the process exits: whatever it was writing can't be stopped safely,
    /// and another replica may take over.
    pub async fn lock(&self) -> Guard {
        let local = self.local.clone().lock_owned().await;
        let lease = match &self.lease {
            None => None,
            Some(elector) => {
                let renewed = elector.acquire().await;
                *self.held_until.lock().unwrap() = Some(held_until(renewed));
                let e = elector.clone();
                let until = self.held_until.clone();
                let holding = tokio::spawn(async move {
                    let err = e.hold(renewed, |r| *until.lock().unwrap() = Some(held_until(r))).await;
                    tracing::error!("{err:#}; exiting");
                    std::process::exit(1);
                });
                Some((elector.clone(), holding))
            }
        };
        Guard {
            local: Some(local),
            lease,
            held_until: self.held_until.clone(),
        }
    }

    /// Fails unless the Lease is still surely ours. Called right before each
    /// write to the repo, so a replica that stalled past the Lease's expiry
    /// doesn't write once it resumes, before its renewal task notices.
    pub fn check(&self) -> Result<(), LeaseLost> {
        if self.lease.is_none() {
            return Ok(());
        }
        match *self.held_until.lock().unwrap() {
            Some(until) if Instant::now() < until => Ok(()),
            _ => Err(LeaseLost),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let local = self.local.take();
        if let Some((elector, holding)) = self.lease.take() {
            holding.abort();
            *self.held_until.lock().unwrap() = None;
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            // The local lock goes only after the release, or a task that
            // takes it in between would find its Lease released under it.
            runtime.spawn(async move {
                let _ = holding.await;
                if let Err(e) = elector.release().await {
                    tracing::warn!("{e:#}");
                }
                drop(local);
            });
        }
    }
}
