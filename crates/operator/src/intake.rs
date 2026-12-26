//! Intake (`docs/design.md` § 1, Transport): hosts `PUT` their report, and
//! intake writes it into the host's PackageSet and the Host's status.
//!
//! Hosts authenticate with a token of their Host's ServiceAccount, for the
//! audience [`names::INTAKE_AUDIENCE`] (see [`crate::controller::hosts`]);
//! intake checks it with a `TokenReview`. The `200` body lists
//! this host's packages that are failing or building, for the pacman hook to
//! print.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::Context;
use aur_operator_api::crd::{
    BuildProfile, Condition, Host, HostStatus, Package, PackageSet, PackageSetSpec, Time, condition,
};
use aur_operator_api::report::Version;
use aur_operator_api::report::{Report, is_valid_host};
use aur_operator_api::{Arch, paths};
use aur_operator_telemetry::TRACEPARENT_ANNOTATION;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Router, body::Bytes};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use k8s_openapi::api::core::v1::ServiceAccount;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, Patch, PatchParams, PostParams};
use kube::{Client, Resource, ResourceExt};
use serde::Deserialize;

use crate::controller::Stores;
use crate::controller::metrics::Metrics;
use crate::controller::owned_by;
use crate::controller::schedule::condition_true;
use crate::names;

/// The field manager of intake's PackageSet applies and Host status patches.
pub const FIELD_MANAGER: &str = "aur-operator-intake";
/// The largest report body accepted.
const MAX_BODY: usize = 1 << 20;

/// What intake needs from the cluster.
pub trait Backend: Send + Sync + 'static {
    /// The Host a token belongs to.
    fn authenticate(&self, token: &str) -> impl Future<Output = anyhow::Result<Option<Host>>> + Send;
    fn profile(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<BuildProfile>>> + Send;
    fn package_set(&self, host: &str) -> impl Future<Output = anyhow::Result<Option<PackageSet>>> + Send;
    fn write_package_set(&self, set: &PackageSet) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn write_host_status(&self, host: &str, status: &HostStatus) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn package(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<Package>>> + Send;
}

pub fn router<B: Backend>(backend: Arc<B>, metrics: Metrics) -> Router {
    Router::new()
        .route(&format!("{}/{{host}}", paths::REPORTS), put(report::<B>))
        .route_layer(axum::middleware::from_fn(crate::telemetry::http_server))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .with_state((backend, metrics))
}

#[derive(Deserialize)]
struct ReportQuery {
    arch: String,
    profile: String,
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    let mut body = body.into();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

async fn report<B: Backend>(
    State((backend, metrics)): State<(Arc<B>, Metrics)>,
    Path(host): Path<String>,
    Query(query): Query<ReportQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let response = match handle(backend.as_ref(), &host, &query, &headers, &body).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(host, "report: {e:#}");
            text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    };
    let (authenticated, result) = match response.status() {
        StatusCode::OK => (true, "accepted"),
        StatusCode::BAD_REQUEST => (true, "rejected"),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => (false, "unauthorized"),
        _ => (false, "error"),
    };
    metrics.report(if authenticated { &host } else { "" }, result);
    response
}

/// Why a report from an authenticated host was refused: a `ReportRejected` reason and the message.
struct Rejection(&'static str, String);

async fn handle<B: Backend>(
    backend: &B,
    host: &str,
    query: &ReportQuery,
    headers: &HeaderMap,
    body: &[u8],
) -> anyhow::Result<Response> {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.trim().is_empty())
    else {
        return Ok(text(StatusCode::UNAUTHORIZED, "missing bearer token"));
    };
    let Some(host_obj) = backend.authenticate(token.trim()).await? else {
        return Ok(text(StatusCode::UNAUTHORIZED, "unknown token"));
    };
    let token_host = host_obj.name_any();
    if token_host != host {
        return Ok(text(
            StatusCode::FORBIDDEN,
            format!("this token is for host {token_host}"),
        ));
    }
    if !is_valid_host(host) {
        return Ok(text(StatusCode::BAD_REQUEST, "the host must be a DNS label"));
    }
    let (arch, report) = match check(backend, query, body).await? {
        Ok(r) => r,
        Err(Rejection(reason, message)) => {
            let mut status = HostStatus {
                conditions: host_obj
                    .status
                    .as_ref()
                    .map(|s| s.conditions.clone())
                    .unwrap_or_default(),
                ..Default::default()
            };
            set_rejected(&mut status, &host_obj, "True", reason, &message);
            write_host_status(backend, host, &status).await;
            return Ok(text(StatusCode::BAD_REQUEST, message));
        }
    };

    let spec = PackageSetSpec {
        host: host.to_owned(),
        arch,
        profile: query.profile.clone(),
        reported_at: Time(Timestamp::now()),
        packages: report.to_packages(),
    };
    let existing = backend.package_set(host).await?;
    // The same report twice is a no-op: `reportedAt` is when it last changed.
    let unchanged = existing.as_ref().is_some_and(|s| {
        s.spec.arch == spec.arch
            && s.spec.profile == spec.profile
            && s.spec.packages == spec.packages
            && owned_by(s, &host_obj)
    });
    if !unchanged {
        let mut set = PackageSet::new(host, spec);
        set.metadata.owner_references = host_obj.controller_owner_ref(&()).map(|o| vec![o]);
        if let Some(t) = crate::telemetry::traceparent(&tracing::Span::current()) {
            set.metadata.annotations = Some([(TRACEPARENT_ANNOTATION.to_owned(), t)].into());
        }
        backend.write_package_set(&set).await?;
        tracing::info!(host, packages = report.len(), "stored a report");
    }

    let mut status = HostStatus {
        last_report_at: Some(Time(Timestamp::now())),
        profile: Some(query.profile.clone()),
        arch: Some(arch),
        packages: Some(u32::try_from(report.len()).unwrap_or(u32::MAX)),
        conditions: host_obj
            .status
            .as_ref()
            .map(|s| s.conditions.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    set_rejected(&mut status, &host_obj, "False", "Accepted", "");
    write_host_status(backend, host, &status).await;

    let lines = attention(backend, existing.as_ref(), &query.profile, &report).await?;
    Ok(text(StatusCode::OK, lines.join("\n")))
}

async fn check<B: Backend>(
    backend: &B,
    query: &ReportQuery,
    body: &[u8],
) -> anyhow::Result<Result<(Arch, Report), Rejection>> {
    let arch: Arch = match query.arch.parse() {
        Ok(a) => a,
        Err(e) => return Ok(Err(Rejection("UnknownArch", format!("{e}")))),
    };
    let Some(profile) = backend.profile(&query.profile).await? else {
        return Ok(Err(Rejection(
            "UnknownProfile",
            format!("unknown profile {}", query.profile),
        )));
    };
    if profile.spec.arch != arch {
        return Ok(Err(Rejection(
            "ArchMismatch",
            format!("profile {} builds {}, not {arch}", query.profile, profile.spec.arch),
        )));
    }
    let Ok(body) = std::str::from_utf8(body) else {
        return Ok(Err(Rejection("InvalidReport", "the body is not UTF-8".into())));
    };
    match Report::parse(body) {
        Ok(r) => Ok(Ok((arch, r))),
        Err(e) => Ok(Err(Rejection("InvalidReport", e.to_string()))),
    }
}

fn set_rejected(status: &mut HostStatus, host: &Host, value: &str, reason: &str, message: &str) {
    condition::set(
        &mut status.conditions,
        Condition {
            type_: condition::REPORT_REJECTED.to_owned(),
            status: value.to_owned(),
            reason: reason.to_owned(),
            message: message.to_owned(),
            last_transition_time: Time(Timestamp::now()),
            observed_generation: host.metadata.generation,
        },
    );
}

/// The report's outcome doesn't depend on the Host's status, so a failed write is only logged.
async fn write_host_status<B: Backend>(backend: &B, host: &str, status: &HostStatus) {
    if let Err(e) = backend.write_host_status(host, status).await {
        tracing::warn!(host, "writing the Host's status: {e:#}");
    }
}

/// One line per reported package that is failing or building in `profile`.
/// The PackageSet's mapping can still be from an earlier report for another
/// profile, until the planner catches up.
async fn attention<B: Backend>(
    backend: &B,
    set: Option<&PackageSet>,
    profile: &str,
    report: &Report,
) -> anyhow::Result<Vec<String>> {
    let Some(status) = set.and_then(|s| s.status.as_ref()) else {
        return Ok(Vec::new());
    };
    let mut seen = BTreeMap::new();
    let mut lines = Vec::new();
    for resolved in &status.resolved {
        let Some(installed) = report.get(&resolved.name) else {
            continue;
        };
        let package = match seen.get(&resolved.package) {
            Some(p) => p,
            None => {
                let p = backend.package(&resolved.package).await?;
                seen.entry(resolved.package.clone()).or_insert(p)
            }
        };
        let Some(package) = package.as_ref().filter(|p| p.spec.profile == profile) else {
            continue;
        };
        if let Some(line) = attention_line(&resolved.name, installed, package) {
            lines.push(line);
        }
    }
    Ok(lines)
}

fn attention_line(name: &str, installed: &Version, package: &Package) -> Option<String> {
    let status = package.status.as_ref()?;
    if condition_true(&status.conditions, condition::BUILD_FAILED) {
        let message = status
            .conditions
            .iter()
            .find(|c| c.type_ == condition::BUILD_FAILED)
            .map(|c| c.message.clone())
            .unwrap_or_default();
        return Some(format!("{name} failed: {message}"));
    }
    if condition_true(&status.conditions, condition::BUILDING) {
        let to = status.upstream.as_ref().map(|u| u.version.as_str()).unwrap_or("?");
        return Some(format!("{name} building: {} -> {to}", installed.as_str()));
    }
    None
}

/// The cluster backend: Hosts, their ServiceAccounts, profiles and Packages
/// from the controller's watch caches; tokens and PackageSets from the API.
pub struct KubeBackend {
    pub client: Client,
    pub namespace: String,
    pub stores: tokio::sync::watch::Receiver<Option<Stores>>,
}

impl KubeBackend {
    async fn stores(&self) -> anyhow::Result<Stores> {
        let mut rx = self.stores.clone();
        let stores = rx.wait_for(Option::is_some).await.context("the controller stopped")?;
        Ok(stores.clone().expect("checked by wait_for"))
    }
}

/// The Host a reviewed token belongs to: an authenticated token for the intake
/// audience, of the ServiceAccount that the Host of that name currently owns.
pub fn reviewed_host(
    review: &TokenReviewStatus,
    namespace: &str,
    accounts: &[Arc<ServiceAccount>],
    hosts: &[Arc<Host>],
) -> Option<Arc<Host>> {
    if review.authenticated != Some(true) || !review.audiences.iter().flatten().any(|a| a == names::INTAKE_AUDIENCE) {
        return None;
    }
    let user = review.user.as_ref()?;
    let account_name = user
        .username
        .as_deref()?
        .strip_prefix(&format!("system:serviceaccount:{namespace}:"))?;
    let account = accounts.iter().find(|a| a.name_any() == account_name)?;
    if account.uid() != user.uid {
        return None;
    }
    let host = hosts
        .iter()
        .find(|h| names::host_service_account(&h.name_any()) == account_name)?;
    (host.metadata.deletion_timestamp.is_none() && owned_by(account.as_ref(), host.as_ref())).then(|| host.clone())
}
impl Backend for KubeBackend {
    async fn authenticate(&self, token: &str) -> anyhow::Result<Option<Host>> {
        let review = TokenReview {
            spec: TokenReviewSpec {
                token: Some(token.to_owned()),
                audiences: Some(vec![names::INTAKE_AUDIENCE.to_owned()]),
            },
            ..Default::default()
        };
        let api: Api<TokenReview> = Api::all(self.client.clone());
        let review = api
            .create(&PostParams::default(), &review)
            .await?
            .status
            .unwrap_or_default();
        let stores = self.stores().await?;
        let host = reviewed_host(
            &review,
            &self.namespace,
            &stores.host_accounts.state(),
            &stores.hosts.state(),
        );
        Ok(host.map(|h| h.as_ref().clone()))
    }

    async fn profile(&self, name: &str) -> anyhow::Result<Option<BuildProfile>> {
        let stores = self.stores().await?;
        Ok(crate::controller::usable_profiles(&stores.profiles)
            .into_iter()
            .find(|p| p.name_any() == name)
            .map(|p| p.as_ref().clone()))
    }

    async fn package_set(&self, host: &str) -> anyhow::Result<Option<PackageSet>> {
        let api: Api<PackageSet> = Api::namespaced(self.client.clone(), &self.namespace);
        Ok(api.get_opt(host).await?)
    }

    async fn write_package_set(&self, set: &PackageSet) -> anyhow::Result<()> {
        let api: Api<PackageSet> = Api::namespaced(self.client.clone(), &self.namespace);
        let mut set = set.clone();
        set.metadata.namespace = Some(self.namespace.clone());
        api.patch(
            &set.name_any(),
            &PatchParams::apply(FIELD_MANAGER).force(),
            &Patch::Apply(&set),
        )
        .await?;
        Ok(())
    }

    async fn write_host_status(&self, host: &str, status: &HostStatus) -> anyhow::Result<()> {
        let api: Api<Host> = Api::namespaced(self.client.clone(), &self.namespace);
        let patch = serde_json::json!({ "status": status });
        api.patch_status(
            host,
            &PatchParams {
                field_manager: Some(FIELD_MANAGER.to_owned()),
                ..Default::default()
            },
            &Patch::Merge(&patch),
        )
        .await?;
        Ok(())
    }

    async fn package(&self, name: &str) -> anyhow::Result<Option<Package>> {
        let stores = self.stores().await?;
        Ok(stores
            .packages
            .state()
            .into_iter()
            .find(|p| p.name_any() == name)
            .map(|p| p.as_ref().clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aur_operator_api::crd::{BuildProfileSpec, PackageSetStatus, ResolvedPackage, UpstreamState};
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::controller::schedule::tests::{package, state};

    #[derive(Default)]
    struct Fake {
        sets: Mutex<BTreeMap<String, PackageSet>>,
        host_statuses: Mutex<BTreeMap<String, HostStatus>>,
        writes: Mutex<usize>,
        packages: Vec<Package>,
    }

    impl Backend for Fake {
        async fn authenticate(&self, token: &str) -> anyhow::Result<Option<Host>> {
            Ok((token == "shiva-token").then(|| {
                let mut h = Host::new("shiva", Default::default());
                h.metadata.uid = Some("uid-shiva".into());
                h.status = self.host_statuses.lock().unwrap().get("shiva").cloned();
                h
            }))
        }
        async fn profile(&self, name: &str) -> anyhow::Result<Option<BuildProfile>> {
            let spec: BuildProfileSpec = serde_json::from_value(serde_json::json!({"arch": "x86_64"}))?;
            Ok((name == "znver4").then(|| BuildProfile::new("znver4", spec)))
        }
        async fn package_set(&self, host: &str) -> anyhow::Result<Option<PackageSet>> {
            Ok(self.sets.lock().unwrap().get(host).cloned())
        }
        async fn write_package_set(&self, set: &PackageSet) -> anyhow::Result<()> {
            *self.writes.lock().unwrap() += 1;
            let mut sets = self.sets.lock().unwrap();
            let status = sets.get(&set.name_any()).and_then(|s| s.status.clone());
            let mut set = set.clone();
            set.status = status;
            sets.insert(set.name_any(), set);
            Ok(())
        }
        async fn write_host_status(&self, host: &str, status: &HostStatus) -> anyhow::Result<()> {
            self.host_statuses
                .lock()
                .unwrap()
                .insert(host.to_owned(), status.clone());
            Ok(())
        }
        async fn package(&self, name: &str) -> anyhow::Result<Option<Package>> {
            Ok(self.packages.iter().find(|p| p.name_any() == name).cloned())
        }
    }

    async fn put(fake: &Arc<Fake>, uri: &str, token: Option<&str>, body: &str) -> (StatusCode, String) {
        put_counted(fake, &Metrics::default(), uri, token, body).await
    }

    async fn put_counted(
        fake: &Arc<Fake>,
        metrics: &Metrics,
        uri: &str,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, String) {
        let mut req = Request::put(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = router(fake.clone(), metrics.clone())
            .oneshot(req.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    const URI: &str = "/pacman/reports/shiva?arch=x86_64&profile=znver4";
    const BODY: &str = "paru 2.0.4-1\nfoo 1.2-1\n";

    #[tokio::test]
    async fn counts_reports_by_host_only_once_authenticated() {
        let fake = Arc::new(Fake::default());
        let metrics = Metrics::default();
        put_counted(&fake, &metrics, URI, Some("shiva-token"), BODY).await;
        put_counted(&fake, &metrics, URI, Some("nope"), BODY).await;
        put_counted(
            &fake,
            &metrics,
            "/pacman/reports/shiva?arch=x86_64&profile=nope",
            Some("shiva-token"),
            BODY,
        )
        .await;
        let text = metrics.encode();
        for line in [
            r#"aur_operator_reports_total{host="shiva",result="accepted"} 1"#,
            r#"aur_operator_reports_total{host="",result="unauthorized"} 1"#,
            r#"aur_operator_reports_total{host="shiva",result="rejected"} 1"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
    }

    #[tokio::test]
    async fn stores_reports_and_skips_repeats() {
        let fake = Arc::new(Fake::default());
        let (status, body) = put(&fake, URI, Some("shiva-token"), BODY).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
        let set = fake.sets.lock().unwrap()["shiva"].clone();
        assert_eq!(set.spec.profile, "znver4");
        assert_eq!(set.spec.packages.len(), 2);
        assert_eq!(set.spec.packages[0].name, "foo");
        assert_eq!(set.owner_references()[0].uid, "uid-shiva");
        let status = fake.host_statuses.lock().unwrap()["shiva"].clone();
        assert_eq!(status.profile.as_deref(), Some("znver4"));
        assert_eq!(status.packages, Some(2));
        assert!(status.last_report_at.is_some());
        assert!(!condition_true(&status.conditions, condition::REPORT_REJECTED));
        put(&fake, URI, Some("shiva-token"), "foo 1.2-1\nparu 2.0.4-1\n").await;
        assert_eq!(*fake.writes.lock().unwrap(), 1);
        put(&fake, URI, Some("shiva-token"), "paru 2.0.4-1\n").await;
        assert_eq!(*fake.writes.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn refuses_bad_tokens_hosts_and_bodies() {
        let fake = Arc::new(Fake::default());
        assert_eq!(put(&fake, URI, None, BODY).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(put(&fake, URI, Some("nope"), BODY).await.0, StatusCode::UNAUTHORIZED);
        let other = "/pacman/reports/vishnu?arch=x86_64&profile=znver4";
        assert_eq!(
            put(&fake, other, Some("shiva-token"), BODY).await.0,
            StatusCode::FORBIDDEN
        );
        let bad_profile = "/pacman/reports/shiva?arch=x86_64&profile=nope";
        let (status, body) = put(&fake, bad_profile, Some("shiva-token"), BODY).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::BAD_REQUEST, "unknown profile nope\n")
        );
        let rejected = fake.host_statuses.lock().unwrap()["shiva"].conditions[0].clone();
        assert_eq!(
            (
                rejected.status.as_str(),
                rejected.reason.as_str(),
                rejected.message.as_str()
            ),
            ("True", "UnknownProfile", "unknown profile nope")
        );
        let bad_arch = "/pacman/reports/shiva?arch=aarch64&profile=znver4";
        assert_eq!(
            put(&fake, bad_arch, Some("shiva-token"), BODY).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put(&fake, URI, Some("shiva-token"), "paru\n").await.0,
            StatusCode::BAD_REQUEST
        );
        assert!(fake.sets.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lists_failing_and_building_packages() {
        let mut failing = package("paru", Some(state("a", "2.0.4-1")), None);
        failing.metadata.name = Some("znver4.paru".into());
        failing.spec.profile = "znver4".into();
        failing.status.as_mut().unwrap().conditions = vec![aur_operator_api::crd::Condition {
            type_: condition::BUILD_FAILED.into(),
            status: "True".into(),
            reason: "RetriesExhausted".into(),
            message: "build znver4.paru.7 failed 3 times, waiting for a new commit".into(),
            last_transition_time: Time(Timestamp::now()),
            observed_generation: None,
        }];
        let mut building = package(
            "foo",
            Some(UpstreamState {
                version: "1.3-1".into(),
                ..state("b", "1.3-1")
            }),
            None,
        );
        building.metadata.name = Some("znver4.foo".into());
        building.spec.profile = "znver4".into();
        building.status.as_mut().unwrap().conditions = vec![aur_operator_api::crd::Condition {
            type_: condition::BUILDING.into(),
            status: "True".into(),
            reason: "Building".into(),
            message: String::new(),
            last_transition_time: Time(Timestamp::now()),
            observed_generation: None,
        }];
        let mut fake = Arc::new(Fake {
            packages: vec![failing, building],
            ..Default::default()
        });
        put(&fake, URI, Some("shiva-token"), BODY).await;
        fake.sets.lock().unwrap().get_mut("shiva").unwrap().status = Some(PackageSetStatus {
            resolved: vec![
                ResolvedPackage {
                    name: "foo".into(),
                    package: "znver4.foo".into(),
                },
                ResolvedPackage {
                    name: "paru".into(),
                    package: "znver4.paru".into(),
                },
            ],
            ..Default::default()
        });
        let (status, body) = put(&fake, URI, Some("shiva-token"), BODY).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            "foo building: 1.2-1 -> 1.3-1\nparu failed: build znver4.paru.7 failed 3 times, waiting for a new commit\n"
        );

        // A mapping left from a report for another profile shows nothing.
        for p in Arc::get_mut(&mut fake).unwrap().packages.iter_mut() {
            p.spec.profile = "other".into();
        }
        let (_, body) = put(&fake, URI, Some("shiva-token"), BODY).await;
        assert_eq!(body, "");
    }

    #[test]
    fn only_the_hosts_current_account_authenticates() {
        use k8s_openapi::api::authentication::v1::UserInfo;

        let mut h = Host::new("shiva", Default::default());
        h.metadata.uid = Some("uid-1".into());
        let mut account = crate::controller::hosts::service_account(&h, "aur");
        account.metadata.uid = Some("sa-1".into());
        let review = TokenReviewStatus {
            authenticated: Some(true),
            audiences: Some(vec![names::INTAKE_AUDIENCE.into()]),
            user: Some(UserInfo {
                username: Some("system:serviceaccount:aur:aur-operator-host-shiva".into()),
                uid: Some("sa-1".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let hosts = vec![Arc::new(h.clone())];
        let accounts = vec![Arc::new(account.clone())];
        assert!(reviewed_host(&review, "aur", &accounts, &hosts).is_some());
        assert!(reviewed_host(&review, "other", &accounts, &hosts).is_none());

        let mut api_server = review.clone();
        api_server.audiences = Some(vec!["https://kubernetes.default.svc".into()]);
        assert!(reviewed_host(&api_server, "aur", &accounts, &hosts).is_none());

        let mut refused = review.clone();
        refused.authenticated = Some(false);
        assert!(reviewed_host(&refused, "aur", &accounts, &hosts).is_none());

        let mut old_account = review.clone();
        old_account.user.as_mut().unwrap().uid = Some("sa-0".into());
        assert!(reviewed_host(&old_account, "aur", &accounts, &hosts).is_none());

        let mut recreated = h.clone();
        recreated.metadata.uid = Some("uid-2".into());
        assert!(reviewed_host(&review, "aur", &accounts, &[Arc::new(recreated)]).is_none());
        assert!(reviewed_host(&review, "aur", &accounts, &[]).is_none());

        let mut terminating = h.clone();
        terminating.metadata.deletion_timestamp = Some(Time(Timestamp::now()));
        assert!(reviewed_host(&review, "aur", &accounts, &[Arc::new(terminating)]).is_none());
    }
}
