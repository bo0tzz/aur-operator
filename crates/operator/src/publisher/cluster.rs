//! What the publisher reads from and writes to the Kubernetes API, behind a
//! trait so the logic can be tested without a cluster.

use std::collections::BTreeMap;
use std::future::Future;

use aur_operator_api::crd::{BuildProfile, Package, PackageBuild};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use kube::api::{ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};

/// The audience of the builder pod's projected token.
pub const AUDIENCE: &str = "aur-operator-publisher";
/// The publisher's server-side-apply field manager.
pub const FIELD_MANAGER: &str = "aur-operator-publisher";

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// The object changed since it was read (HTTP 409).
    #[error("conflict: the object was modified")]
    Conflict,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub trait Cluster: Send + Sync + 'static {
    /// Sends a `TokenReview` for the publisher's audience.
    fn review_token(&self, token: &str) -> impl Future<Output = anyhow::Result<TokenReviewStatus>> + Send;
    fn pod(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<Pod>>> + Send;
    fn job(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<Job>>> + Send;
    /// The pods the Job with this UID created.
    fn job_pods(&self, job_uid: &str) -> impl Future<Output = anyhow::Result<Vec<Pod>>> + Send;
    fn build(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<PackageBuild>>> + Send;
    fn package(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<Package>>> + Send;
    fn packages(&self) -> impl Future<Output = anyhow::Result<Vec<Package>>> + Send;
    fn profiles(&self) -> impl Future<Output = anyhow::Result<Vec<BuildProfile>>> + Send;
    /// Writes `build.status`, guarded by its `resourceVersion`.
    fn replace_build_status(&self, build: &PackageBuild) -> impl Future<Output = Result<(), WriteError>> + Send;
    /// Writes `package.status`, guarded by its `resourceVersion`.
    fn replace_package_status(&self, package: &Package) -> impl Future<Output = Result<(), WriteError>> + Send;
    /// Writes `package.metadata.finalizers`, guarded by its `resourceVersion`.
    fn replace_package_finalizers(&self, package: &Package) -> impl Future<Output = Result<(), WriteError>> + Send;
    /// Creates or updates ConfigMap `name` with `data`, as the publisher's field manager.
    fn apply_config_map(
        &self,
        name: &str,
        data: BTreeMap<String, String>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// The real cluster, in the operator's namespace.
#[derive(Clone)]
pub struct KubeCluster {
    client: Client,
    namespace: String,
}

impl KubeCluster {
    pub fn new(client: Client, namespace: String) -> Self {
        KubeCluster { client, namespace }
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.namespace)
    }
}

fn write_error(e: kube::Error) -> WriteError {
    match e {
        kube::Error::Api(s) if s.code == 409 => WriteError::Conflict,
        e => WriteError::Other(e.into()),
    }
}

impl Cluster for KubeCluster {
    async fn review_token(&self, token: &str) -> anyhow::Result<TokenReviewStatus> {
        let review = TokenReview {
            spec: TokenReviewSpec {
                token: Some(token.to_owned()),
                // Without this the API server checks for its own audience.
                audiences: Some(vec![AUDIENCE.to_owned()]),
            },
            ..Default::default()
        };
        let api: Api<TokenReview> = Api::all(self.client.clone());
        let res = api.create(&PostParams::default(), &review).await?;
        Ok(res.status.unwrap_or_default())
    }

    async fn pod(&self, name: &str) -> anyhow::Result<Option<Pod>> {
        Ok(self.api::<Pod>().get_opt(name).await?)
    }

    async fn job(&self, name: &str) -> anyhow::Result<Option<Job>> {
        Ok(self.api::<Job>().get_opt(name).await?)
    }

    async fn job_pods(&self, job_uid: &str) -> anyhow::Result<Vec<Pod>> {
        // The Job controller labels its pods with the Job's UID.
        let lp = ListParams::default().labels(&format!("batch.kubernetes.io/controller-uid={job_uid}"));
        Ok(self.api::<Pod>().list(&lp).await?.items)
    }

    async fn build(&self, name: &str) -> anyhow::Result<Option<PackageBuild>> {
        Ok(self.api::<PackageBuild>().get_opt(name).await?)
    }

    async fn package(&self, name: &str) -> anyhow::Result<Option<Package>> {
        Ok(self.api::<Package>().get_opt(name).await?)
    }

    async fn packages(&self) -> anyhow::Result<Vec<Package>> {
        Ok(self.api::<Package>().list(&ListParams::default()).await?.items)
    }

    async fn profiles(&self) -> anyhow::Result<Vec<BuildProfile>> {
        let api: Api<BuildProfile> = Api::all(self.client.clone());
        Ok(api.list(&ListParams::default()).await?.items)
    }

    async fn replace_build_status(&self, build: &PackageBuild) -> Result<(), WriteError> {
        let name = build.metadata.name.as_deref().unwrap_or_default();
        self.api::<PackageBuild>()
            .replace_status(name, &PostParams::default(), build)
            .await
            .map(drop)
            .map_err(write_error)
    }

    async fn replace_package_status(&self, package: &Package) -> Result<(), WriteError> {
        let name = package.metadata.name.as_deref().unwrap_or_default();
        self.api::<Package>()
            .replace_status(name, &PostParams::default(), package)
            .await
            .map(drop)
            .map_err(write_error)
    }

    async fn replace_package_finalizers(&self, package: &Package) -> Result<(), WriteError> {
        let name = package.metadata.name.as_deref().unwrap_or_default();
        let patch = serde_json::json!({
            "metadata": {
                "resourceVersion": package.metadata.resource_version,
                "finalizers": package.metadata.finalizers.clone().unwrap_or_default(),
            }
        });
        self.api::<Package>()
            .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map(drop)
            .map_err(write_error)
    }

    async fn apply_config_map(&self, name: &str, data: BTreeMap<String, String>) -> anyhow::Result<()> {
        let cm = ConfigMap {
            metadata: kube::api::ObjectMeta {
                name: Some(name.to_owned()),
                ..Default::default()
            },
            data: Some(data),
            ..Default::default()
        };
        self.api::<ConfigMap>()
            .patch(name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&cm))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
pub mod fake {
    //! An in-memory [`Cluster`] for tests.

    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub struct FakeCluster {
        pub tokens: Mutex<HashMap<String, TokenReviewStatus>>,
        pub pods: Mutex<Vec<Pod>>,
        pub jobs: Mutex<Vec<Job>>,
        pub builds: Mutex<Vec<PackageBuild>>,
        pub packages: Mutex<Vec<Package>>,
        pub profiles: Mutex<Vec<BuildProfile>>,
        /// Fail the next this many status writes with a conflict.
        pub conflicts: Mutex<u32>,
        /// Fail the next this many Package status writes.
        pub package_write_failures: Mutex<u32>,
        /// When set, this many more token reviews succeed; later ones fail.
        pub review_budget: Mutex<Option<u32>>,
        pub config_maps: Mutex<HashMap<String, BTreeMap<String, String>>>,
    }

    fn find<K: kube::Resource + Clone>(list: &Mutex<Vec<K>>, name: &str) -> Option<K> {
        list.lock()
            .unwrap()
            .iter()
            .find(|o| o.meta().name.as_deref() == Some(name))
            .cloned()
    }

    impl FakeCluster {
        /// Deletes a Package as the API server does: with finalizers it only
        /// gets a `deletionTimestamp`.
        pub fn delete_package(&self, name: &str) {
            let mut packages = self.packages.lock().unwrap();
            let Some(i) = packages.iter().position(|p| p.metadata.name.as_deref() == Some(name)) else {
                return;
            };
            let p = &mut packages[i];
            if p.metadata.finalizers.as_ref().is_some_and(|f| !f.is_empty()) {
                p.metadata.deletion_timestamp = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::now(),
                ));
            } else {
                packages.remove(i);
            }
        }
    }

    fn replace<K: kube::Resource + Clone>(
        list: &Mutex<Vec<K>>,
        conflicts: &Mutex<u32>,
        obj: &K,
    ) -> Result<(), WriteError> {
        {
            let mut c = conflicts.lock().unwrap();
            if *c > 0 {
                *c -= 1;
                return Err(WriteError::Conflict);
            }
        }
        let mut list = list.lock().unwrap();
        let slot = list
            .iter_mut()
            .find(|o| o.meta().name == obj.meta().name)
            .ok_or_else(|| WriteError::Other(anyhow::anyhow!("not found")))?;
        if slot.meta().resource_version != obj.meta().resource_version {
            return Err(WriteError::Conflict);
        }
        let next: u64 = slot
            .meta()
            .resource_version
            .as_deref()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0)
            + 1;
        *slot = obj.clone();
        slot.meta_mut().resource_version = Some(next.to_string());
        Ok(())
    }

    impl Cluster for FakeCluster {
        async fn review_token(&self, token: &str) -> anyhow::Result<TokenReviewStatus> {
            if let Some(n) = self.review_budget.lock().unwrap().as_mut() {
                if *n == 0 {
                    anyhow::bail!("API unavailable");
                }
                *n -= 1;
            }
            Ok(self.tokens.lock().unwrap().get(token).cloned().unwrap_or_default())
        }
        async fn pod(&self, name: &str) -> anyhow::Result<Option<Pod>> {
            Ok(find(&self.pods, name))
        }
        async fn job(&self, name: &str) -> anyhow::Result<Option<Job>> {
            Ok(find(&self.jobs, name))
        }
        async fn job_pods(&self, job_uid: &str) -> anyhow::Result<Vec<Pod>> {
            Ok(self
                .pods
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.metadata.owner_references.iter().flatten().any(|o| o.uid == job_uid))
                .cloned()
                .collect())
        }
        async fn build(&self, name: &str) -> anyhow::Result<Option<PackageBuild>> {
            Ok(find(&self.builds, name))
        }
        async fn package(&self, name: &str) -> anyhow::Result<Option<Package>> {
            Ok(find(&self.packages, name))
        }
        async fn packages(&self) -> anyhow::Result<Vec<Package>> {
            Ok(self.packages.lock().unwrap().clone())
        }
        async fn profiles(&self) -> anyhow::Result<Vec<BuildProfile>> {
            Ok(self.profiles.lock().unwrap().clone())
        }
        async fn replace_build_status(&self, build: &PackageBuild) -> Result<(), WriteError> {
            replace(&self.builds, &self.conflicts, build)
        }
        async fn replace_package_status(&self, package: &Package) -> Result<(), WriteError> {
            {
                let mut f = self.package_write_failures.lock().unwrap();
                if *f > 0 {
                    *f -= 1;
                    return Err(WriteError::Other(anyhow::anyhow!("API unavailable")));
                }
            }
            replace(&self.packages, &self.conflicts, package)
        }
        async fn replace_package_finalizers(&self, package: &Package) -> Result<(), WriteError> {
            let mut next = find(&self.packages, package.metadata.name.as_deref().unwrap_or_default())
                .ok_or_else(|| WriteError::Other(anyhow::anyhow!("not found")))?;
            next.metadata.resource_version = package.metadata.resource_version.clone();
            next.metadata.finalizers = package.metadata.finalizers.clone();
            replace(&self.packages, &self.conflicts, &next)?;
            self.packages.lock().unwrap().retain(|p| {
                p.metadata.deletion_timestamp.is_none() || p.metadata.finalizers.as_ref().is_some_and(|f| !f.is_empty())
            });
            Ok(())
        }
        async fn apply_config_map(&self, name: &str, data: BTreeMap<String, String>) -> anyhow::Result<()> {
            self.config_maps.lock().unwrap().insert(name.to_owned(), data);
            Ok(())
        }
    }
}
