//! Report tokens: each `Host` gets a ServiceAccount with no permissions, owned
//! by the Host, and a token for it with the intake audience, kept in a Secret
//! for `kubectl` to read. The controller never reads that Secret: the Host's
//! status says which token it holds. Deleting the ServiceAccount (or the Host)
//! revokes the token; the controller then makes a new ServiceAccount and token.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::Context;
use aur_operator_api::crd::{Host, HostStatus, HostToken, Time};
use aur_operator_api::report::is_valid_host;
use k8s_openapi::ByteString;
use k8s_openapi::api::authentication::v1::{TokenRequest, TokenRequestSpec};
use k8s_openapi::api::core::v1::{Secret, ServiceAccount};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ObjectMeta, Patch, PatchParams, PostParams};
use kube::{Resource, ResourceExt};

use super::{Controller, FIELD_MANAGER, Stores, owned_by};
use crate::names;

/// What the controller asks for. A host can't refresh its own token, so make it last.
const TOKEN_LIFETIME: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// Whether the Host needs a new token: it has none for this ServiceAccount,
/// or less than a fifth of its lifetime is left.
pub fn needs_token(token: Option<&HostToken>, account_uid: &str, now: Timestamp) -> bool {
    let Some(t) = token else { return true };
    if t.service_account_uid != account_uid {
        return true;
    }
    let lifetime = t.expires_at.0.duration_since(t.issued_at.0);
    let left = t.expires_at.0.duration_since(now);
    left < lifetime / 5
}

fn labels(host: &Host) -> Option<BTreeMap<String, String>> {
    Some(BTreeMap::from([(names::HOST_LABEL.to_owned(), host.name_any())]))
}

pub fn service_account(host: &Host, namespace: &str) -> ServiceAccount {
    ServiceAccount {
        metadata: ObjectMeta {
            name: Some(names::host_service_account(&host.name_any())),
            namespace: Some(namespace.to_owned()),
            labels: labels(host),
            owner_references: host.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        automount_service_account_token: Some(false),
        ..Default::default()
    }
}

pub fn token_secret(host: &Host, namespace: &str, token: &str) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(names::host_service_account(&host.name_any())),
            namespace: Some(namespace.to_owned()),
            labels: labels(host),
            owner_references: host.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        data: Some(BTreeMap::from([(
            names::HOST_TOKEN_KEY.to_owned(),
            ByteString(token.as_bytes().to_vec()),
        )])),
        ..Default::default()
    }
}

impl Controller {
    /// Logs each Host's failure and goes on with the rest.
    pub(super) async fn host_tokens(&self, s: &Stores) {
        let accounts: HashMap<String, _> = s.host_accounts.state().into_iter().map(|a| (a.name_any(), a)).collect();
        for host in s.hosts.state() {
            let name = host.name_any();
            if !is_valid_host(&name) || host.meta().deletion_timestamp.is_some() {
                continue;
            }
            let account_name = names::host_service_account(&name);
            match accounts.get(&account_name) {
                None => {
                    if let Err(e) = self.create_account(&host).await {
                        tracing::warn!(host = name, "{e:#}");
                    }
                }
                Some(a) if !owned_by(a.as_ref(), host.as_ref()) => {
                    tracing::warn!(
                        host = name,
                        "ServiceAccount {account_name} exists and isn't this Host's"
                    );
                }
                Some(a) => {
                    let uid = a.uid().unwrap_or_default();
                    let token = host.status.as_ref().and_then(|s| s.token.as_ref());
                    if needs_token(token, &uid, Timestamp::now())
                        && let Err(e) = self.issue_token(&host, &uid).await
                    {
                        tracing::warn!(host = name, "issuing a token: {e:#}");
                    }
                }
            }
        }
    }

    async fn create_account(&self, host: &Host) -> anyhow::Result<()> {
        let api: Api<ServiceAccount> = Api::namespaced(self.client.clone(), &self.namespace);
        let account = service_account(host, &self.namespace);
        match api.create(&PostParams::default(), &account).await {
            Ok(_) => {
                tracing::info!(host = host.name_any(), "created ServiceAccount {}", account.name_any());
                Ok(())
            }
            // The watch hasn't caught up yet.
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(()),
            Err(e) => Err(e).with_context(|| format!("creating ServiceAccount {}", account.name_any())),
        }
    }

    async fn issue_token(&self, host: &Host, account_uid: &str) -> anyhow::Result<()> {
        let name = host.name_any();
        let account_name = names::host_service_account(&name);
        let accounts: Api<ServiceAccount> = Api::namespaced(self.client.clone(), &self.namespace);
        let request = TokenRequest {
            spec: TokenRequestSpec {
                audiences: vec![names::INTAKE_AUDIENCE.to_owned()],
                expiration_seconds: Some(TOKEN_LIFETIME.as_secs() as i64),
                ..Default::default()
            },
            ..Default::default()
        };
        let issued_at = Time(Timestamp::now());
        let status = accounts
            .create_token_request(&account_name, &PostParams::default(), &request)
            .await?
            .status
            .context("the TokenRequest has no status")?;

        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let secret = token_secret(host, &self.namespace, &status.token);
        secrets
            .patch(
                &account_name,
                &PatchParams::apply(FIELD_MANAGER).force(),
                &Patch::Apply(&secret),
            )
            .await
            .context("writing the token Secret")?;

        let hosts: Api<Host> = Api::namespaced(self.client.clone(), &self.namespace);
        let token = HostStatus {
            token: Some(HostToken {
                service_account_uid: account_uid.to_owned(),
                issued_at,
                expires_at: status.expiration_timestamp,
            }),
            ..Default::default()
        };
        let params = PatchParams {
            field_manager: Some(FIELD_MANAGER.to_owned()),
            ..Default::default()
        };
        hosts
            .patch_status(&name, &params, &Patch::Merge(serde_json::json!({ "status": token })))
            .await
            .context("writing the Host's status")?;
        tracing::info!(host = name, "issued a token into Secret {account_name}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use aur_operator_api::crd::HostSpec;

    use super::*;
    use crate::controller::schedule::tests::ts;

    fn host(name: &str, uid: &str) -> Host {
        let mut h = Host::new(name, HostSpec {});
        h.metadata.uid = Some(uid.into());
        h
    }

    #[test]
    fn makes_owned_labelled_accounts_and_secrets() {
        let h = host("shiva", "uid-1");
        let account = service_account(&h, "aur");
        assert_eq!(account.name_any(), "aur-operator-host-shiva");
        assert_eq!(account.labels()[names::HOST_LABEL], "shiva");
        assert_eq!(account.automount_service_account_token, Some(false));
        assert!(owned_by(&account, &h));
        let secret = token_secret(&h, "aur", "t0k");
        assert_eq!(secret.name_any(), "aur-operator-host-shiva");
        assert!(owned_by(&secret, &h));
        assert_eq!(secret.data.unwrap()[names::HOST_TOKEN_KEY].0, b"t0k");
    }

    #[test]
    fn renews_tokens_for_new_accounts_and_near_expiry() {
        let token = HostToken {
            service_account_uid: "sa-1".into(),
            issued_at: Time(ts("2026-01-01T00:00:00Z")),
            expires_at: Time(ts("2036-01-01T00:00:00Z")),
        };
        let now = ts("2027-01-01T00:00:00Z");
        assert!(needs_token(None, "sa-1", now));
        assert!(!needs_token(Some(&token), "sa-1", now));
        assert!(needs_token(Some(&token), "sa-2", now));
        assert!(needs_token(Some(&token), "sa-1", ts("2034-06-01T00:00:00Z")));
        assert!(needs_token(Some(&token), "sa-1", ts("2037-01-01T00:00:00Z")));
    }
}
