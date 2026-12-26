//! The AUR RPC, behind an [`AurGate`]: requests are spaced out, and after a
//! 429 none are sent for hours.

use std::time::{Duration, Instant};

use anyhow::Context;

use super::aur::{AurGate, Outage};
use super::metrics::Metrics;

const INFO_CHUNK: usize = 500;

#[derive(Debug, thiserror::Error)]
#[error("the AUR RPC's rate limit is reached (429 Too Many Requests)")]
struct RateLimited {
    retry_after: Option<Duration>,
}

#[derive(serde::Deserialize)]
struct Response {
    #[serde(rename = "type")]
    kind: String,
    error: Option<String>,
    #[serde(default)]
    results: Vec<raur::Package>,
}

pub struct AurRpc {
    http: reqwest::Client,
    url: String,
    gate: AurGate,
    metrics: Metrics,
}

impl AurRpc {
    pub fn new(http: reqwest::Client, url: String, spacing: Duration, metrics: Metrics) -> Self {
        AurRpc {
            http,
            url,
            gate: AurGate::rpc(spacing),
            metrics,
        }
    }

    /// The packages with these names; names the AUR doesn't have are left out.
    pub async fn info(&self, names: &[&str]) -> anyhow::Result<Vec<raur::Package>> {
        let mut found = Vec::new();
        for chunk in names.chunks(INFO_CHUNK) {
            let mut params: Vec<(&str, &str)> = chunk.iter().map(|name| ("arg[]", *name)).collect();
            params.extend([("v", "5"), ("type", "info")]);
            found.extend(self.request("info", &params).await?);
        }
        Ok(found)
    }

    pub async fn search(&self, query: &str, by: raur::SearchBy) -> anyhow::Result<Vec<raur::Package>> {
        let by = by.to_string();
        self.request("search", &[("v", "5"), ("type", "search"), ("by", &by), ("arg", query)])
            .await
    }

    async fn request(&self, kind: &str, params: &[(&str, &str)]) -> anyhow::Result<Vec<raur::Package>> {
        let counted = async {
            let started = Instant::now();
            let result = self.send(params).await;
            let outcome = match &result {
                Ok(_) => "ok",
                Err(e) if e.is::<RateLimited>() => "rate_limited",
                Err(_) => "error",
            };
            self.metrics.rpc_request(kind, outcome, started.elapsed());
            result
        };
        self.gate
            .run_with(counted, |e| {
                e.downcast_ref::<RateLimited>().map(|limited| Outage {
                    retry_after: limited.retry_after,
                })
            })
            .await
    }

    async fn send(&self, params: &[(&str, &str)]) -> anyhow::Result<Vec<raur::Package>> {
        let response = self.http.post(&self.url).form(params).send().await?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()?.trim().parse().ok())
                .map(Duration::from_secs);
            return Err(RateLimited { retry_after }.into());
        }
        let body = response.error_for_status()?.bytes().await?;
        let response: Response = serde_json::from_slice(&body).context("reading the AUR RPC's answer")?;
        if response.kind == "error" {
            anyhow::bail!(
                "the AUR RPC answered: {}",
                response.error.as_deref().unwrap_or("an error without a message")
            );
        }
        Ok(response.results)
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::extract::{Form, State};
    use axum::response::IntoResponse;

    use super::*;
    use crate::controller::aur::BackingOff;

    /// A fake AUR RPC: `info` answers from `pkgs` and `search` finds nothing.
    /// Like the real one, it answers a request without a User-Agent with HTML.
    #[derive(Default)]
    pub struct FakeRpc {
        pub pkgs: Vec<serde_json::Value>,
        pub searches_fail: bool,
        pub rate_limited: AtomicBool,
        /// Every request gets a 503.
        pub fails: AtomicBool,
        pub retry_after: Option<u64>,
        pub requests: AtomicUsize,
        /// The names of each `info` request.
        pub asked: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl FakeRpc {
        pub fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        pub fn asked(&self) -> Vec<Vec<String>> {
            self.asked.lock().unwrap().clone()
        }

        pub fn router(self: &Arc<Self>) -> axum::Router {
            axum::Router::new()
                .route("/rpc/", axum::routing::post(answer))
                .with_state(self.clone())
        }
    }

    async fn answer(
        State(fake): State<Arc<FakeRpc>>,
        headers: axum::http::HeaderMap,
        Form(form): Form<Vec<(String, String)>>,
    ) -> axum::response::Response {
        if headers.get("user-agent").is_none() {
            return axum::response::Html("<title>Oh noes!</title>").into_response();
        }
        fake.requests.fetch_add(1, Ordering::SeqCst);
        if fake.rate_limited.load(Ordering::SeqCst) {
            let body = axum::Json(serde_json::json!({
                "error": "Rate limit reached", "resultcount": 0, "results": [], "type": "error", "version": 5,
            }));
            let status = axum::http::StatusCode::TOO_MANY_REQUESTS;
            return match fake.retry_after {
                Some(secs) => (status, [("retry-after", secs.to_string())], body).into_response(),
                None => (status, body).into_response(),
            };
        }
        let is_info = form.iter().any(|(k, v)| k == "type" && v == "info");
        if fake.fails.load(Ordering::SeqCst) || (!is_info && fake.searches_fail) {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "try again later").into_response();
        }
        let wanted: Vec<String> = form
            .iter()
            .filter(|(k, _)| k == "arg[]")
            .map(|(_, v)| v.clone())
            .collect();
        let results: Vec<&serde_json::Value> = if is_info {
            fake.pkgs
                .iter()
                .filter(|p| wanted.iter().any(|w| p["Name"] == w.as_str()))
                .collect()
        } else {
            Vec::new()
        };
        if is_info {
            fake.asked.lock().unwrap().push(wanted);
        }
        axum::Json(serde_json::json!({
            "version": 5, "type": if is_info { "multiinfo" } else { "search" },
            "resultcount": results.len(), "results": results,
        }))
        .into_response()
    }

    pub async fn serve(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    pub fn aur_pkg(name: &str, version: &str, depends: &[&str], make_depends: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "ID": 1, "Name": name, "PackageBaseID": 1, "PackageBase": name, "Version": version,
            "NumVotes": 0, "Popularity": 0.0, "FirstSubmitted": 0, "LastModified": 1_700_000_000,
            "Depends": depends, "MakeDepends": make_depends,
        })
    }

    async fn client(fake: &Arc<FakeRpc>) -> (AurRpc, Metrics) {
        let metrics = Metrics::default();
        let http = reqwest::Client::builder().user_agent("test").build().unwrap();
        let url = format!("{}/rpc/", serve(fake.router()).await);
        (AurRpc::new(http, url, Duration::ZERO, metrics.clone()), metrics)
    }

    #[tokio::test]
    async fn answers_info_and_counts_the_request() {
        let fake = Arc::new(FakeRpc {
            pkgs: vec![aur_pkg("foo", "1-1", &["glibc"], &[])],
            ..Default::default()
        });
        let (rpc, metrics) = client(&fake).await;
        let found = rpc.info(&["foo", "nowhere"]).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "foo");
        assert_eq!(found[0].depends, ["glibc"]);
        assert!(rpc.search("foo", raur::SearchBy::Provides).await.unwrap().is_empty());
        let text = metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_rpc_requests_total{kind="info",result="ok"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"aur_operator_aur_rpc_requests_total{kind="search",result="ok"} 1"#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_429_pauses_every_request_without_asking_again() {
        let fake = Arc::new(FakeRpc {
            rate_limited: AtomicBool::new(true),
            ..Default::default()
        });
        let (rpc, metrics) = client(&fake).await;
        let limited = rpc.info(&["foo"]).await.unwrap_err();
        assert!(limited.is::<RateLimited>(), "{limited:#}");
        assert_eq!(
            limited.downcast_ref::<BackingOff>().unwrap().resume_in,
            Duration::from_secs(60 * 60)
        );

        let paused = rpc.search("foo", raur::SearchBy::Provides).await.unwrap_err();
        assert!(paused.is::<BackingOff>() && !paused.is::<RateLimited>(), "{paused:#}");
        rpc.info(&["foo"]).await.unwrap_err();
        assert_eq!(fake.requests(), 1);
        let text = metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_rpc_requests_total{kind="info",result="rate_limited"} 1"#),
            "{text}"
        );
        assert!(!text.contains(r#"kind="search""#), "{text}");
    }

    #[tokio::test]
    async fn a_429_with_retry_after_pauses_that_long() {
        let fake = Arc::new(FakeRpc {
            rate_limited: AtomicBool::new(true),
            retry_after: Some(7200),
            ..Default::default()
        });
        let (rpc, _) = client(&fake).await;
        let limited = rpc.info(&["foo"]).await.unwrap_err();
        assert_eq!(
            limited.downcast_ref::<BackingOff>().unwrap().resume_in,
            Duration::from_secs(7200)
        );
    }
}
