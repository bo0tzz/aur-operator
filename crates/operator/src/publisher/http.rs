//! The publisher's HTTP API: the builder uploads (`docs/design.md` § 3
//! Outputs) and logs, and for hosts the static repo, the key and the setup page.

use std::sync::Arc;

use aur_operator_api::paths;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::Deserialize;
use tower_http::services::ServeDir;

use super::auth::{AuthError, Uploader, authorize};
use super::cluster::Cluster;
use super::tools::RepoTools;
use super::{FinishRequest, PublishError, Publisher, UploadError};

pub fn router<C: Cluster, T: RepoTools>(publisher: Arc<Publisher<C, T>>) -> Router {
    let repo = ServeDir::new(publisher.store.repo_root());
    Router::new()
        .route("/api/v1/builds/{build}/files/{file}", put(put_file::<C, T>))
        .route("/api/v1/builds/{build}/log", put(put_log::<C, T>).get(get_log::<C, T>))
        .route("/api/v1/builds/{build}/finish", post(finish::<C, T>))
        .route_layer(axum::middleware::from_fn_with_state(
            publisher.metrics.clone(),
            super::metrics::track,
        ))
        .route_layer(axum::middleware::from_fn(crate::telemetry::http_server))
        .route(paths::SETUP, get(setup::<C, T>))
        .route("/healthz", get(|| async { "ok" }))
        .nest_service(paths::REPO, repo)
        .with_state(publisher)
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    let mut body = body.into();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let status = match &self {
            AuthError::MissingToken | AuthError::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            AuthError::Forbidden(_) => StatusCode::FORBIDDEN,
            AuthError::Internal(e) => {
                tracing::error!("authorizing an upload: {e:#}");
                return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        };
        text(status, self.to_string())
    }
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        let status = match &self {
            UploadError::BadName(_) => StatusCode::BAD_REQUEST,
            UploadError::Internal(e) => {
                tracing::error!("storing an upload: {e:#}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        text(status, format!("{self:#}"))
    }
}

impl IntoResponse for PublishError {
    fn into_response(self) -> Response {
        match self {
            PublishError::Rejected(m) => text(StatusCode::UNPROCESSABLE_ENTITY, format!("rejected: {m}")),
            PublishError::Forbidden(m) => text(StatusCode::FORBIDDEN, format!("forbidden: {m}")),
            PublishError::Unavailable(e) => {
                tracing::error!("authorizing finish: {e:#}");
                text(StatusCode::SERVICE_UNAVAILABLE, "authorization check failed, retry")
            }
            PublishError::LeaseLost(e) => {
                tracing::error!("publishing: {e}");
                text(StatusCode::SERVICE_UNAVAILABLE, "the publisher lost its Lease, retry")
            }
            PublishError::Internal(e) => {
                tracing::error!("publishing: {e:#}");
                text(StatusCode::INTERNAL_SERVER_ERROR, format!("publishing failed: {e:#}"))
            }
        }
    }
}

async fn uploader<C: Cluster, T: RepoTools>(
    p: &Publisher<C, T>,
    headers: &HeaderMap,
    build: &str,
) -> Result<Uploader, AuthError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or(AuthError::MissingToken)?;
    authorize(&p.cluster, &p.config.namespace, token, build).await
}

async fn put_file<C: Cluster, T: RepoTools>(
    State(p): State<Arc<Publisher<C, T>>>,
    Path((build, file)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let up = match uploader(&p, &headers, &build).await {
        Ok(up) => up,
        Err(e) => return e.into_response(),
    };
    match p.put_file(&up, &file, body.into_data_stream()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn put_log<C: Cluster, T: RepoTools>(
    State(p): State<Arc<Publisher<C, T>>>,
    Path(build): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let up = match uploader(&p, &headers, &build).await {
        Ok(up) => up,
        Err(e) => return e.into_response(),
    };
    match p.put_log(&up, body.into_data_stream()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn finish<C: Cluster, T: RepoTools>(
    State(p): State<Arc<Publisher<C, T>>>,
    Path(build): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let up = match uploader(&p, &headers, &build).await {
        Ok(up) => up,
        Err(e) => return e.into_response(),
    };
    let req: FinishRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("invalid finish body: {e}")),
    };
    match p.finish(&up, req).await {
        Ok(artifacts) => axum::Json(artifacts).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn get_log<C: Cluster, T: RepoTools>(
    State(p): State<Arc<Publisher<C, T>>>,
    Path(build): Path<String>,
) -> Response {
    let Some(path) = p.log_path(&build) else {
        return text(StatusCode::NOT_FOUND, "no such build");
    };
    match tokio::fs::File::open(&path).await {
        Ok(file) => (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            Body::from_stream(tokio_util::io::ReaderStream::new(file)),
        )
            .into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => text(StatusCode::NOT_FOUND, "no log for this build"),
        Err(e) => {
            tracing::error!("reading {}: {e}", path.display());
            text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

#[derive(Deserialize)]
struct SetupQuery {
    profile: Option<String>,
}

/// The host setup steps (`docs/design.md` § Installing the reporter), with
/// this publisher's URL and key filled in.
async fn setup<C: Cluster, T: RepoTools>(
    State(p): State<Arc<Publisher<C, T>>>,
    Query(q): Query<SetupQuery>,
    headers: HeaderMap,
) -> Response {
    let base = match &p.config.base_url {
        Some(b) => b.trim_end_matches('/').to_owned(),
        None => {
            let host = headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("localhost");
            format!("https://{host}")
        }
    };
    let profile = q
        .profile
        .filter(|p| super::store::safe_segment(p))
        .unwrap_or_else(|| "<profile>".to_owned());
    text(
        StatusCode::OK,
        setup_text(&base, &profile, &p.config.fingerprint, &p.config.namespace),
    )
}

pub fn setup_text(base: &str, profile: &str, fingerprint: &str, namespace: &str) -> String {
    format!(
        r#"# Setting up a host for aur-operator
#
# 1. Add the repo to /etc/pacman.conf, after the official repos:

[aur-operator]
Server = {base}{repo}/{profile}/$arch

# 2. Import and locally sign the repo key:

curl -fsSL {base}{key} | sudo pacman-key --add -
sudo pacman-key --lsign-key {fingerprint}

# 3. Install the reporter:

sudo pacman -Syu aur-operator-reporter

# 4. Create a Host for this machine in the cluster:
#
#    kubectl -n {namespace} apply -f - <<EOF
#    apiVersion: aur-operator.bo0tzz.me/v1alpha1
#    kind: Host
#    metadata:
#      name: <host>
#    spec: {{}}
#    EOF
#
#    and read its token:
#
#    kubectl -n {namespace} get secret aur-operator-host-<host> -o jsonpath='{{.data.token}}' | base64 -d

# 5. Configure the reporter. It reads the server and profile from pacman.conf,
#    asks for the host name and the token, and sends the first report. After
#    this, pacman sends one after every transaction.

sudo aur-operator-report setup
"#,
        repo = paths::REPO,
        key = paths::KEY,
    )
}
