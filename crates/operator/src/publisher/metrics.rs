//! The publisher's metrics, served at `/metrics` on their own port.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::Instrument;

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;

use crate::controller::metrics::{Labels, encode_registry, histograms, labels};

type Histograms = Family<Labels, Histogram, fn() -> Histogram>;

fn step_buckets() -> Histogram {
    Histogram::new([0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0])
}

fn request_buckets() -> Histogram {
    Histogram::new([0.01, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0])
}

#[derive(Clone)]
pub struct PublisherMetrics {
    registry: Arc<Mutex<Registry>>,
    finishes: Family<Labels, Counter>,
    step_duration: Histograms,
    step_failures: Family<Labels, Counter>,
    requests: Family<Labels, Counter>,
    request_duration: Histograms,
}

impl Default for PublisherMetrics {
    fn default() -> Self {
        let m = PublisherMetrics {
            registry: Arc::default(),
            finishes: Family::default(),
            step_duration: histograms(step_buckets),
            step_failures: Family::default(),
            requests: Family::default(),
            request_duration: histograms(request_buckets),
        };
        let mut r = Registry::with_prefix("aur_operator_publisher");
        r.register(
            "finishes",
            "Builds' finish calls, by profile and result",
            m.finishes.clone(),
        );
        r.register(
            "step_duration_seconds",
            "Time the steps of a publish took: check, sign and repo_add",
            m.step_duration.clone(),
        );
        r.register(
            "step_failures",
            "Steps of a publish that failed",
            m.step_failures.clone(),
        );
        r.register(
            "requests",
            "Requests to the builders' API, by route and status code",
            m.requests.clone(),
        );
        r.register(
            "request_duration_seconds",
            "Time requests to the builders' API took, uploads included",
            m.request_duration.clone(),
        );
        *m.registry.lock().unwrap() = r;
        m
    }
}

impl PublisherMetrics {
    /// `result` is `published`, `failed` (the build failed), `rejected`, `error` or `retry`.
    pub fn finish(&self, profile: &str, result: &str) {
        self.finishes
            .get_or_create(&labels([("profile", profile), ("result", result)]))
            .inc();
    }

    pub fn step(&self, step: &str, ok: bool, took: Duration) {
        let l = labels([("step", step)]);
        self.step_duration.get_or_create(&l).observe(took.as_secs_f64());
        if !ok {
            self.step_failures.get_or_create(&l).inc();
        }
    }

    /// Times `f` as `step`.
    pub async fn timed<T, E>(&self, step: &str, f: impl Future<Output = Result<T, E>>) -> Result<T, E> {
        let started = Instant::now();
        let span = tracing::info_span!(
            "publish step",
            otel.name = step,
            otel.status_code = tracing::field::Empty
        );
        let r = f.instrument(span.clone()).await;
        if r.is_err() {
            span.record("otel.status_code", "ERROR");
        }
        self.step(step, r.is_ok(), started.elapsed());
        r
    }

    pub fn encode(&self) -> String {
        encode_registry(&self.registry)
    }
}

/// The builders' API route a request matched, e.g. `file` or `finish`.
fn route_name(path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix("/api/v1/builds/{build}/")?;
    Some(match rest {
        "files/{file}" => "file",
        "log" => "log",
        "finish" => "finish",
        _ => return None,
    })
}

/// Middleware that counts and times the builders' API requests.
pub async fn track(State(m): State<PublisherMetrics>, req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .and_then(|p| route_name(p.as_str()))
        .map(|r| (r, req.method().as_str().to_owned()));
    let started = Instant::now();
    let resp = next.run(req).await;
    if let Some((route, method)) = route {
        let code = resp.status().as_u16().to_string();
        m.requests
            .get_or_create(&labels([("route", route), ("method", &method), ("code", &code)]))
            .inc();
        m.request_duration
            .get_or_create(&labels([("route", route), ("method", &method)]))
            .observe(started.elapsed().as_secs_f64());
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_only_the_builders_routes() {
        assert_eq!(route_name("/api/v1/builds/{build}/files/{file}"), Some("file"));
        assert_eq!(route_name("/api/v1/builds/{build}/finish"), Some("finish"));
        assert_eq!(route_name("/pacman/setup"), None);
    }

    #[tokio::test]
    async fn times_steps_and_counts_failures() {
        let m = PublisherMetrics::default();
        let _ = m.timed("sign", async { Ok::<_, ()>(()) }).await;
        let _ = m.timed("sign", async { Err::<(), _>(()) }).await;
        m.finish("znver4", "published");
        let text = m.encode();
        for line in [
            r#"aur_operator_publisher_step_duration_seconds_count{step="sign"} 2"#,
            r#"aur_operator_publisher_step_failures_total{step="sign"} 1"#,
            r#"aur_operator_publisher_finishes_total{profile="znver4",result="published"} 1"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
    }
}
