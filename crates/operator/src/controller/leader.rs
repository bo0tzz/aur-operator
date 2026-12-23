//! Leader election with a `coordination.k8s.io` Lease. Every replica runs the
//! watches and intake; only the Lease holder runs the planner and reconciler.

use std::time::Duration;

use tokio::time::Instant;

use anyhow::Context;
use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::api::{Api, ObjectMeta, PostParams};
use kube::{Client, ResourceExt};

pub const LEASE_NAME: &str = "aur-operator-controller";
/// How long a holder that stops renewing keeps the Lease.
const LEASE_DURATION: Duration = Duration::from_secs(15);
const RENEW_EVERY: Duration = Duration::from_secs(5);
/// The holder gives up this long before the Lease could expire, so it has
/// stopped before another replica can take over.
const MARGIN: Duration = Duration::from_secs(2);

pub struct Elector {
    api: Api<Lease>,
    identity: String,
}

impl Elector {
    pub fn new(client: Client, namespace: &str, identity: String) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
            identity,
        }
    }

    /// Returns once this replica holds the Lease, with when the renewal that
    /// got it started.
    pub async fn acquire(&self) -> Instant {
        let mut waiting_logged = false;
        loop {
            let start = Instant::now();
            match self.try_hold(Timestamp::now()).await {
                Ok(true) => {
                    tracing::info!(identity = self.identity, "holding the Lease {LEASE_NAME}");
                    return start;
                }
                Ok(false) if !waiting_logged => {
                    tracing::info!(identity = self.identity, "another replica holds the Lease; waiting");
                    waiting_logged = true;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("acquiring the Lease: {e:#}"),
            }
            tokio::time::sleep(RENEW_EVERY).await;
        }
    }

    /// Renews the Lease, held since the renewal that started at `renewed`.
    /// Returns before it could pass to another replica: when another replica
    /// took it, or when no renewal has succeeded by the deadline, even one
    /// still waiting on the API server.
    pub async fn hold(&self, mut renewed: Instant) -> anyhow::Error {
        loop {
            let deadline = renewed + LEASE_DURATION - MARGIN;
            tokio::time::sleep_until((Instant::now() + RENEW_EVERY).min(deadline)).await;
            let start = Instant::now();
            match tokio::time::timeout_at(deadline, self.try_hold(Timestamp::now())).await {
                Ok(Ok(true)) => renewed = start,
                Ok(Ok(false)) => return anyhow::anyhow!("another replica took the Lease {LEASE_NAME}"),
                Ok(Err(e)) => tracing::warn!("renewing the Lease: {e:#}"),
                Err(_) => return anyhow::anyhow!("couldn't renew the Lease {LEASE_NAME} in time"),
            }
        }
    }

    /// Takes or renews the Lease if it is free, expired or already ours.
    /// `Ok(false)` when another replica holds it.
    async fn try_hold(&self, now: Timestamp) -> anyhow::Result<bool> {
        let duration = i32::try_from(LEASE_DURATION.as_secs()).unwrap();
        let Some(mut lease) = self.api.get_opt(LEASE_NAME).await.context("reading the Lease")? else {
            let lease = Lease {
                metadata: ObjectMeta {
                    name: Some(LEASE_NAME.into()),
                    ..Default::default()
                },
                spec: Some(LeaseSpec {
                    holder_identity: Some(self.identity.clone()),
                    lease_duration_seconds: Some(duration),
                    acquire_time: Some(MicroTime(now)),
                    renew_time: Some(MicroTime(now)),
                    lease_transitions: Some(0),
                    ..Default::default()
                }),
            };
            return match self.api.create(&PostParams::default(), &lease).await {
                Ok(_) => Ok(true),
                Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
                Err(e) => Err(e).context("creating the Lease"),
            };
        };
        let spec = lease.spec.get_or_insert_default();
        let ours = spec.holder_identity.as_deref() == Some(self.identity.as_str());
        if !ours && !expired(spec, now) {
            return Ok(false);
        }
        if !ours {
            spec.holder_identity = Some(self.identity.clone());
            spec.acquire_time = Some(MicroTime(now));
            spec.lease_transitions = Some(spec.lease_transitions.unwrap_or(0) + 1);
        }
        spec.lease_duration_seconds = Some(duration);
        spec.renew_time = Some(MicroTime(now));
        match self
            .api
            .replace(&lease.name_any(), &PostParams::default(), &lease)
            .await
        {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
            Err(e) => Err(e).context("updating the Lease"),
        }
    }
}

fn expired(spec: &LeaseSpec, now: Timestamp) -> bool {
    if spec.holder_identity.as_deref().is_none_or(str::is_empty) {
        return true;
    }
    let Some(MicroTime(renewed)) = spec.renew_time else {
        return true;
    };
    let duration = SignedDuration::from_secs(spec.lease_duration_seconds.unwrap_or(0).into());
    renewed.checked_add(duration).is_ok_and(|end| end <= now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(holder: Option<&str>, renewed: &str, secs: i32) -> LeaseSpec {
        LeaseSpec {
            holder_identity: holder.map(Into::into),
            renew_time: Some(MicroTime(renewed.parse().unwrap())),
            lease_duration_seconds: Some(secs),
            ..Default::default()
        }
    }

    #[test]
    fn a_lease_expires_after_its_duration_or_without_a_holder() {
        let now: Timestamp = "2026-12-23T12:00:20Z".parse().unwrap();
        assert!(!expired(&spec(Some("a"), "2026-12-23T12:00:10Z", 15), now));
        assert!(expired(&spec(Some("a"), "2026-12-23T12:00:05Z", 15), now));
        assert!(expired(&spec(None, "2026-12-23T12:00:19Z", 15), now));
        assert!(expired(&spec(Some(""), "2026-12-23T12:00:19Z", 15), now));
    }
}
