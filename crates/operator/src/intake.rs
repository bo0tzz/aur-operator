//! Intake (`docs/design.md` § 1, Transport): hosts `PUT` their report, and
//! intake writes it into the host's PackageSet.
//!
//! Hosts authenticate with a bearer token per host. A Secret maps the
//! SHA-256 of each token (hex, as the key) to the host name (the value), so
//! the cluster never stores a token. The `200` body lists this host's
//! packages that are failing or building, for the pacman hook to print.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::Context;
use aur_operator_api::crd::{BuildProfile, Package, PackageSet, PackageSetSpec, Time, condition};
use aur_operator_api::report::Version;
use aur_operator_api::report::{Report, is_valid_host};
use aur_operator_api::{Arch, paths};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Router, body::Bytes};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::controller::Stores;
use crate::controller::schedule::condition_true;

/// The field manager of intake's PackageSet applies.
pub const FIELD_MANAGER: &str = "aur-operator-intake";
/// The largest report body accepted.
const MAX_BODY: usize = 1 << 20;

/// What intake needs from the cluster.
pub trait Backend: Send + Sync + 'static {
    /// The host a token hash (lowercase hex SHA-256) belongs to.
    fn host_for(&self, token_hash: &str) -> impl Future<Output = anyhow::Result<Option<String>>> + Send;
    fn profile(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<BuildProfile>>> + Send;
    fn package_set(&self, host: &str) -> impl Future<Output = anyhow::Result<Option<PackageSet>>> + Send;
    fn write_package_set(&self, set: &PackageSet) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn package(&self, name: &str) -> impl Future<Output = anyhow::Result<Option<Package>>> + Send;
}

/// The hex SHA-256 of a token, as the Secret's keys hold it.
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

pub fn router<B: Backend>(backend: Arc<B>) -> Router {
    Router::new()
        .route(&format!("{}/{{host}}", paths::REPORTS), put(report::<B>))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .with_state(backend)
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
    State(backend): State<Arc<B>>,
    Path(host): Path<String>,
    Query(query): Query<ReportQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match handle(backend.as_ref(), &host, &query, &headers, &body).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(host, "report: {e:#}");
            text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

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
    let Some(token_host) = backend.host_for(&token_hash(token)).await? else {
        return Ok(text(StatusCode::UNAUTHORIZED, "unknown token"));
    };
    if token_host != host {
        return Ok(text(
            StatusCode::FORBIDDEN,
            format!("this token is for host {token_host}"),
        ));
    }
    if !is_valid_host(host) {
        return Ok(text(StatusCode::BAD_REQUEST, "the host must be a DNS label"));
    }
    let arch: Arch = match query.arch.parse() {
        Ok(a) => a,
        Err(e) => return Ok(text(StatusCode::BAD_REQUEST, e.to_string())),
    };
    let Some(profile) = backend.profile(&query.profile).await? else {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            format!("unknown profile {}", query.profile),
        ));
    };
    if profile.spec.arch != arch {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            format!("profile {} builds {}, not {arch}", query.profile, profile.spec.arch),
        ));
    }
    let Ok(body) = std::str::from_utf8(body) else {
        return Ok(text(StatusCode::BAD_REQUEST, "the body is not UTF-8"));
    };
    let report = match Report::parse(body) {
        Ok(r) => r,
        Err(e) => return Ok(text(StatusCode::BAD_REQUEST, e.to_string())),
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
        s.spec.arch == spec.arch && s.spec.profile == spec.profile && s.spec.packages == spec.packages
    });
    if !unchanged {
        backend.write_package_set(&PackageSet::new(host, spec)).await?;
        tracing::info!(host, packages = report.len(), "stored a report");
    }

    let lines = attention(backend, existing.as_ref(), &query.profile, &report).await?;
    Ok(text(StatusCode::OK, lines.join("\n")))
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

/// The cluster backend: profiles and Packages from the controller's watch
/// caches, the token Secret and PackageSets from the API.
pub struct KubeBackend {
    pub client: Client,
    pub namespace: String,
    pub tokens_secret: String,
    pub stores: tokio::sync::watch::Receiver<Option<Stores>>,
}

impl KubeBackend {
    async fn stores(&self) -> anyhow::Result<Stores> {
        let mut rx = self.stores.clone();
        let stores = rx.wait_for(Option::is_some).await.context("the controller stopped")?;
        Ok(stores.clone().expect("checked by wait_for"))
    }
}

impl Backend for KubeBackend {
    async fn host_for(&self, token_hash: &str) -> anyhow::Result<Option<String>> {
        let api: Api<Secret> = Api::namespaced(self.client.clone(), &self.namespace);
        let Some(secret) = api.get_opt(&self.tokens_secret).await? else {
            return Ok(None);
        };
        Ok(secret
            .data
            .and_then(|d| d.get(token_hash).cloned())
            .and_then(|v| String::from_utf8(v.0).ok())
            .map(|h| h.trim().to_owned()))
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

/// Makes a new token for `host`, replacing its old ones, and returns it.
pub async fn add_host(client: Client, namespace: &str, secret_name: &str, host: &str) -> anyhow::Result<String> {
    anyhow::ensure!(is_valid_host(host), "{host:?} is not a DNS label");
    let mut bytes = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes).context("reading random bytes")?;
    let token = hex::encode(bytes);
    let api: Api<Secret> = Api::namespaced(client, namespace);
    for _ in 0..5 {
        let existing = api.get_opt(secret_name).await?;
        let mut secret = existing.clone().unwrap_or_else(|| Secret {
            metadata: kube::api::ObjectMeta {
                name: Some(secret_name.to_owned()),
                namespace: Some(namespace.to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let data = secret.data.get_or_insert_default();
        data.retain(|_, v| v.0 != host.as_bytes());
        data.insert(token_hash(&token), ByteString(host.as_bytes().to_vec()));
        let result = match existing {
            Some(_) => api.replace(secret_name, &PostParams::default(), &secret).await,
            None => api.create(&PostParams::default(), &secret).await,
        };
        match result {
            Ok(_) => return Ok(token),
            Err(kube::Error::Api(e)) if e.code == 409 => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("the Secret kept changing; try again")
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
        writes: Mutex<usize>,
        packages: Vec<Package>,
    }

    impl Backend for Fake {
        async fn host_for(&self, hash: &str) -> anyhow::Result<Option<String>> {
            Ok((hash == token_hash("shiva-token")).then(|| "shiva".to_owned()))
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
        async fn package(&self, name: &str) -> anyhow::Result<Option<Package>> {
            Ok(self.packages.iter().find(|p| p.name_any() == name).cloned())
        }
    }

    async fn put(fake: &Arc<Fake>, uri: &str, token: Option<&str>, body: &str) -> (StatusCode, String) {
        let mut req = Request::put(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = router(fake.clone())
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
    async fn stores_reports_and_skips_repeats() {
        let fake = Arc::new(Fake::default());
        let (status, body) = put(&fake, URI, Some("shiva-token"), BODY).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
        let set = fake.sets.lock().unwrap()["shiva"].clone();
        assert_eq!(set.spec.profile, "znver4");
        assert_eq!(set.spec.packages.len(), 2);
        assert_eq!(set.spec.packages[0].name, "foo");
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
    fn hashes_tokens_as_hex_sha256() {
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(token_hash("abc\n"), token_hash("abc"));
    }
}
