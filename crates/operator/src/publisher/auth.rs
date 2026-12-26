//! Authenticating builder pods (`docs/design.md` § Auth).
//!
//! The builder sends its projected service account token. The publisher
//! reviews it with `TokenReview`, follows the pod to its Job and the Job to
//! its PackageBuild, and accepts the upload only from the Job's newest pod
//! while the build is `Running`.

use aur_operator_api::crd::{PackageBuild, Phase};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;

use super::cluster::{AUDIENCE, Cluster};

/// The service account builder pods run as.
pub const BUILDER_SERVICE_ACCOUNT: &str = "aur-operator-builder";

const POD_NAME_KEY: &str = "authentication.kubernetes.io/pod-name";
const POD_UID_KEY: &str = "authentication.kubernetes.io/pod-uid";

/// An authenticated upload: the pod that sent it and its build.
#[derive(Clone)]
pub struct Uploader {
    /// The token it authenticated with, to check it again when committing.
    pub token: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub build: PackageBuild,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing bearer token")]
    MissingToken,
    #[error("token rejected: {0}")]
    Unauthenticated(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

fn forbidden(msg: impl Into<String>) -> AuthError {
    AuthError::Forbidden(msg.into())
}

/// The controlling owner of `kind`, if any.
fn controller_of<'a>(owners: &'a Option<Vec<OwnerReference>>, kind: &str) -> Option<&'a OwnerReference> {
    owners
        .iter()
        .flatten()
        .find(|o| o.kind == kind && o.controller == Some(true))
}

/// Checks that `token` belongs to the newest pod of build `build_name`'s Job,
/// and that the build is `Running`.
pub async fn authorize<C: Cluster>(
    cluster: &C,
    namespace: &str,
    token: &str,
    build_name: &str,
) -> Result<Uploader, AuthError> {
    let review = cluster.review_token(token).await?;
    if review.authenticated != Some(true) {
        return Err(AuthError::Unauthenticated(
            review.error.unwrap_or_else(|| "not authenticated".into()),
        ));
    }
    if !review.audiences.iter().flatten().any(|a| a == AUDIENCE) {
        return Err(AuthError::Unauthenticated(format!(
            "token is not for audience {AUDIENCE}"
        )));
    }
    let user = review.user.unwrap_or_default();
    let want_user = format!("system:serviceaccount:{namespace}:{BUILDER_SERVICE_ACCOUNT}");
    if user.username.as_deref() != Some(want_user.as_str()) {
        return Err(forbidden(format!(
            "{} is not {want_user}",
            user.username.as_deref().unwrap_or("an unnamed user")
        )));
    }
    let extra = user.extra.unwrap_or_default();
    let one = |key: &str| extra.get(key).and_then(|v| v.first()).cloned();
    let (Some(pod_name), Some(pod_uid)) = (one(POD_NAME_KEY), one(POD_UID_KEY)) else {
        return Err(forbidden("the token is not bound to a pod"));
    };

    let pod = cluster
        .pod(&pod_name)
        .await?
        .filter(|p| p.metadata.uid.as_deref() == Some(pod_uid.as_str()))
        .ok_or_else(|| forbidden(format!("pod {pod_name} is gone")))?;
    let job_ref = controller_of(&pod.metadata.owner_references, "Job")
        .ok_or_else(|| forbidden(format!("pod {pod_name} is not owned by a Job")))?;
    let job = cluster
        .job(&job_ref.name)
        .await?
        .filter(|j| j.metadata.uid.as_deref() == Some(job_ref.uid.as_str()))
        .ok_or_else(|| forbidden(format!("job {} is gone", job_ref.name)))?;
    let build_ref = controller_of(&job.metadata.owner_references, "PackageBuild")
        .filter(|o| o.api_version.starts_with(&format!("{}/", aur_operator_api::GROUP)))
        .ok_or_else(|| forbidden(format!("job {} is not owned by a PackageBuild", job_ref.name)))?;
    if build_ref.name != build_name {
        return Err(forbidden(format!(
            "pod {pod_name} belongs to build {}, not {build_name}",
            build_ref.name
        )));
    }
    let build = cluster
        .build(build_name)
        .await?
        .filter(|b| b.metadata.uid.as_deref() == Some(build_ref.uid.as_str()))
        .ok_or_else(|| forbidden(format!("build {build_name} is gone")))?;

    let pods = cluster.job_pods(&job_ref.uid).await?;
    let newest = newest_pod(&pods).and_then(|p| p.metadata.uid.as_deref());
    if newest != Some(pod_uid.as_str()) {
        return Err(forbidden(format!(
            "pod {pod_name} is not the newest pod of job {}",
            job_ref.name
        )));
    }
    let phase = build.status.as_ref().map(|s| s.phase).unwrap_or_default();
    if phase != Phase::Running {
        return Err(forbidden(format!("build {build_name} is {phase:?}, not Running")));
    }
    Ok(Uploader {
        token: token.to_owned(),
        pod_name,
        pod_uid,
        build,
    })
}

impl std::fmt::Debug for Uploader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uploader")
            .field("pod_name", &self.pod_name)
            .field("pod_uid", &self.pod_uid)
            .field("build", &self.build.metadata.name)
            .finish_non_exhaustive()
    }
}

/// The most recently created pod; ties go to the later name.
fn newest_pod(pods: &[Pod]) -> Option<&Pod> {
    pods.iter().max_by_key(|p| {
        (
            p.metadata.creation_timestamp.as_ref().map(|t| t.0),
            p.metadata.name.as_deref(),
        )
    })
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;

    use aur_operator_api::Arch;
    use aur_operator_api::crd::{BuildReason, BuildSource, PackageBuildSpec, PackageBuildStatus};
    use k8s_openapi::api::authentication::v1::{TokenReviewStatus, UserInfo};
    use k8s_openapi::api::batch::v1::Job;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};

    use super::super::cluster::fake::FakeCluster;
    use super::*;

    pub const NS: &str = "aur-operator";

    fn owner(api_version: &str, kind: &str, name: &str, uid: &str) -> OwnerReference {
        OwnerReference {
            api_version: api_version.into(),
            kind: kind.into(),
            name: name.into(),
            uid: uid.into(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        }
    }

    pub fn build(name: &str, pkgbase: &str, version: &str, pkgnames: &[&str]) -> PackageBuild {
        let package = name.rsplit_once('.').unwrap().0;
        let mut b = PackageBuild::new(
            name,
            PackageBuildSpec {
                package: package.into(),
                pkgbase: pkgbase.into(),
                profile: "znver4".into(),
                arch: Arch::X86_64,
                source: BuildSource {
                    url: format!("https://aur.archlinux.org/{pkgbase}.git"),
                    commit: "0123abcd".into(),
                    path: String::new(),
                },
                version: version.into(),
                vcs_ref: String::new(),
                pkgnames: pkgnames.iter().map(|s| s.to_string()).collect(),
                reason: BuildReason::New,
                pkgrel: None,
                stale_needs: Vec::new(),
                rebuild_request: String::new(),
                resources: None,
            },
        );
        b.metadata.uid = Some(format!("uid-{name}"));
        b.metadata.resource_version = Some("1".into());
        b.status = Some(PackageBuildStatus {
            phase: Phase::Running,
            ..Default::default()
        });
        b
    }

    fn pod(name: &str, job: &str, created: &str) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some(name.into()),
                uid: Some(format!("uid-{name}")),
                creation_timestamp: Some(Time(created.parse().unwrap())),
                owner_references: Some(vec![owner("batch/v1", "Job", job, &format!("uid-job-{job}"))]),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Adds a Job for `build` with one pod `{build}-a`, and a valid token
    /// `token-{pod}` for that pod.
    pub fn add_build(cluster: &FakeCluster, build: PackageBuild) {
        let name = build.metadata.name.clone().unwrap();
        let uid = build.metadata.uid.clone().unwrap();
        cluster.jobs.lock().unwrap().push(Job {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                uid: Some(format!("uid-job-{name}")),
                owner_references: Some(vec![owner(
                    "aur-operator.bo0tzz.me/v1alpha1",
                    "PackageBuild",
                    &name,
                    &uid,
                )]),
                ..Default::default()
            },
            ..Default::default()
        });
        cluster.builds.lock().unwrap().push(build);
        add_pod(cluster, &name, &format!("{name}-a"), "2026-12-23T12:00:00Z");
    }

    pub fn add_pod(cluster: &FakeCluster, job: &str, pod_name: &str, created: &str) {
        cluster.pods.lock().unwrap().push(pod(pod_name, job, created));
        cluster
            .tokens
            .lock()
            .unwrap()
            .insert(format!("token-{pod_name}"), review(pod_name));
    }

    fn review(pod_name: &str) -> TokenReviewStatus {
        TokenReviewStatus {
            authenticated: Some(true),
            audiences: Some(vec![AUDIENCE.into()]),
            user: Some(UserInfo {
                username: Some(format!("system:serviceaccount:{NS}:{BUILDER_SERVICE_ACCOUNT}")),
                uid: Some("sa-uid".into()),
                groups: None,
                extra: Some(BTreeMap::from([
                    (POD_NAME_KEY.to_owned(), vec![pod_name.to_owned()]),
                    (POD_UID_KEY.to_owned(), vec![format!("uid-{pod_name}")]),
                ])),
            }),
            error: None,
        }
    }

    fn setup() -> FakeCluster {
        let cluster = FakeCluster::default();
        add_build(&cluster, build("znver4.paru.7", "paru", "2.0.4-1", &["paru"]));
        add_build(&cluster, build("znver4.foo.1", "foo", "1-1", &["foo"]));
        cluster
    }

    #[tokio::test]
    async fn accepts_the_builds_own_pod() {
        let cluster = setup();
        let up = authorize(&cluster, NS, "token-znver4.paru.7-a", "znver4.paru.7")
            .await
            .unwrap();
        assert_eq!(up.pod_uid, "uid-znver4.paru.7-a");
        assert_eq!(up.build.spec.pkgbase, "paru");
    }

    #[tokio::test]
    async fn rejects_another_builds_pod() {
        let cluster = setup();
        let err = authorize(&cluster, NS, "token-znver4.foo.1-a", "znver4.paru.7")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Forbidden(ref m) if m.contains("belongs to build znver4.foo.1")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn rejects_unknown_tokens_and_wrong_audience() {
        let cluster = setup();
        let err = authorize(&cluster, NS, "nope", "znver4.paru.7").await.unwrap_err();
        assert!(matches!(err, AuthError::Unauthenticated(_)), "{err}");

        let mut r = review("znver4.paru.7-a");
        r.audiences = Some(vec!["https://kubernetes.default.svc".into()]);
        cluster.tokens.lock().unwrap().insert("wrong-aud".into(), r);
        let err = authorize(&cluster, NS, "wrong-aud", "znver4.paru.7").await.unwrap_err();
        assert!(matches!(err, AuthError::Unauthenticated(_)), "{err}");
    }

    #[tokio::test]
    async fn rejects_other_service_accounts() {
        let cluster = setup();
        let mut r = review("znver4.paru.7-a");
        r.user.as_mut().unwrap().username = Some(format!("system:serviceaccount:{NS}:default"));
        cluster.tokens.lock().unwrap().insert("other-sa".into(), r);
        let err = authorize(&cluster, NS, "other-sa", "znver4.paru.7").await.unwrap_err();
        assert!(matches!(err, AuthError::Forbidden(_)), "{err}");
    }

    #[tokio::test]
    async fn only_the_newest_pod_may_upload() {
        let cluster = setup();
        add_pod(&cluster, "znver4.paru.7", "znver4.paru.7-b", "2026-12-23T12:30:00Z");
        let err = authorize(&cluster, NS, "token-znver4.paru.7-a", "znver4.paru.7")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Forbidden(ref m) if m.contains("not the newest")),
            "{err}"
        );
        authorize(&cluster, NS, "token-znver4.paru.7-b", "znver4.paru.7")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn only_while_running() {
        let cluster = setup();
        cluster.builds.lock().unwrap()[0].status.as_mut().unwrap().phase = Phase::Succeeded;
        let err = authorize(&cluster, NS, "token-znver4.paru.7-a", "znver4.paru.7")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Forbidden(ref m) if m.contains("not Running")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn rejects_a_recreated_pod_with_the_same_name() {
        let cluster = setup();
        cluster.pods.lock().unwrap()[0].metadata.uid = Some("someone-else".into());
        let err = authorize(&cluster, NS, "token-znver4.paru.7-a", "znver4.paru.7")
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::Forbidden(ref m) if m.contains("is gone")),
            "{err}"
        );
    }
}
