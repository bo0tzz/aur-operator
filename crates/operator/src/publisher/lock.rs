//! Serializes publishing and auditing across all publisher replicas:
//! repo-add must not run twice on one database, and the audit must not see a
//! half-written publish.

use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;

use crate::lease::Elector;

pub const PUBLISHER_LEASE: &str = "aur-operator-publisher";

#[derive(Clone)]
pub struct RepoLock {
    // The Lease is held per replica, so tasks on one replica also need this.
    local: Arc<Mutex<()>>,
    lease: Option<Arc<Elector>>,
}

pub struct Guard {
    local: Option<OwnedMutexGuard<()>>,
    lease: Option<(Arc<Elector>, JoinHandle<()>)>,
}

impl RepoLock {
    #[cfg(test)]
    pub fn local() -> Self {
        RepoLock {
            local: Arc::default(),
            lease: None,
        }
    }

    pub fn with_lease(elector: Elector) -> Self {
        RepoLock {
            local: Arc::default(),
            lease: Some(Arc::new(elector)),
        }
    }

    /// Waits until this task holds the lock. If the Lease is lost while it is
    /// held, the process exits: whatever it was writing can't be stopped
    /// safely, and another replica may already be writing too.
    pub async fn lock(&self) -> Guard {
        let local = self.local.clone().lock_owned().await;
        let lease = match &self.lease {
            None => None,
            Some(elector) => {
                let renewed = elector.acquire().await;
                let e = elector.clone();
                let holding = tokio::spawn(async move {
                    let err = e.hold(renewed).await;
                    tracing::error!("{err:#}; exiting");
                    std::process::exit(1);
                });
                Some((elector.clone(), holding))
            }
        };
        Guard {
            local: Some(local),
            lease,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let local = self.local.take();
        if let Some((elector, holding)) = self.lease.take() {
            holding.abort();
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
