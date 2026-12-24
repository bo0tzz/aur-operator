//! Report tokens: each `Host` gets a Secret holding its token, owned by the
//! Host so that deleting the Host revokes the token. Deleting the Secret
//! makes a new token.

use std::collections::{BTreeMap, HashMap};

use anyhow::Context;
use aur_operator_api::crd::Host;
use aur_operator_api::report::is_valid_host;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, ObjectMeta, PostParams};
use kube::{Resource, ResourceExt};

use super::{Controller, Stores, owned_by};
use crate::intake::{new_token, secret_token};
use crate::names;

/// What to do about one Host's token Secret.
#[derive(Debug, PartialEq, Eq)]
pub enum TokenAction {
    None,
    Create,
    /// The Secret is the Host's but holds no token.
    Refill,
    /// A Secret of that name isn't the Host's: one left by a deleted Host of
    /// the same name waits for garbage collection, or someone else made it.
    Blocked,
}

pub fn token_action(host: &Host, secret: Option<&Secret>) -> TokenAction {
    match secret {
        None => TokenAction::Create,
        Some(s) if !owned_by(s, host) => TokenAction::Blocked,
        Some(s) if secret_token(s).is_none() => TokenAction::Refill,
        Some(_) => TokenAction::None,
    }
}

pub fn token_secret(host: &Host, namespace: &str) -> Secret {
    let name = host.name_any();
    Secret {
        metadata: ObjectMeta {
            name: Some(names::host_token_secret(&name)),
            namespace: Some(namespace.to_owned()),
            labels: Some(BTreeMap::from([(names::HOST_LABEL.to_owned(), name)])),
            owner_references: host.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        data: Some(BTreeMap::from([(
            names::HOST_TOKEN_KEY.to_owned(),
            ByteString(new_token().into_bytes()),
        )])),
        ..Default::default()
    }
}

impl Controller {
    pub(super) async fn host_tokens(&self, s: &Stores) -> anyhow::Result<()> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let secrets: HashMap<String, _> = s.host_tokens.state().into_iter().map(|s| (s.name_any(), s)).collect();
        for host in s.hosts.state() {
            let name = host.name_any();
            if !is_valid_host(&name) || host.meta().deletion_timestamp.is_some() {
                continue;
            }
            let secret_name = names::host_token_secret(&name);
            let existing = secrets.get(&secret_name).map(|s| s.as_ref());
            match token_action(&host, existing) {
                TokenAction::None => {}
                TokenAction::Blocked => {
                    tracing::warn!(host = name, "Secret {secret_name} exists and isn't this Host's");
                }
                TokenAction::Create => match api
                    .create(&PostParams::default(), &token_secret(&host, &self.namespace))
                    .await
                {
                    Ok(_) => tracing::info!(host = name, "created a token in Secret {secret_name}"),
                    // The watch hasn't caught up yet.
                    Err(kube::Error::Api(e)) if e.code == 409 => {}
                    Err(e) => return Err(e).with_context(|| format!("creating Secret {secret_name}")),
                },
                TokenAction::Refill => {
                    let mut secret = existing.expect("Refill has a Secret").clone();
                    secret.data = token_secret(&host, &self.namespace).data;
                    match api.replace(&secret_name, &PostParams::default(), &secret).await {
                        Ok(_) => tracing::info!(host = name, "put a new token in Secret {secret_name}"),
                        Err(kube::Error::Api(e)) if e.code == 409 => {}
                        Err(e) => return Err(e).with_context(|| format!("updating Secret {secret_name}")),
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use aur_operator_api::crd::HostSpec;

    use super::*;

    fn host(name: &str, uid: &str) -> Host {
        let mut h = Host::new(name, HostSpec {});
        h.metadata.uid = Some(uid.into());
        h
    }

    #[test]
    fn creates_owned_labelled_tokens() {
        let h = host("shiva", "uid-1");
        let secret = token_secret(&h, "aur");
        assert_eq!(secret.name_any(), "aur-operator-host-shiva");
        assert_eq!(secret.labels()[names::HOST_LABEL], "shiva");
        assert!(owned_by(&secret, &h));
        assert_eq!(secret_token(&secret).unwrap().len(), 64);
        assert_ne!(secret_token(&secret), secret_token(&token_secret(&h, "aur")));
    }

    #[test]
    fn acts_on_missing_empty_and_foreign_secrets() {
        let h = host("shiva", "uid-1");
        assert_eq!(token_action(&h, None), TokenAction::Create);
        let mut secret = token_secret(&h, "aur");
        assert_eq!(token_action(&h, Some(&secret)), TokenAction::None);
        let recreated = host("shiva", "uid-2");
        assert_eq!(token_action(&recreated, Some(&secret)), TokenAction::Blocked);
        secret.data = None;
        assert_eq!(token_action(&h, Some(&secret)), TokenAction::Refill);
    }
}
