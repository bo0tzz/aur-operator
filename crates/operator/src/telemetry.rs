//! Logs and traces (`docs/design.md` § Observability): the subscriber, the
//! HTTP server span, and the trace context carried in annotations.

use aur_operator_telemetry::SdkTracerProvider;
use aur_operator_telemetry::TRACEPARENT_ANNOTATION;
use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::trace::{TraceContextExt, TracerProvider};
use tracing::{Instrument, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum LogFormat {
    #[default]
    Text,
    /// One JSON object per line, with the trace and span IDs.
    Json,
}

/// Installs the global subscriber: logs on stderr in `format`, and spans
/// exported over OTLP when the `OTEL_*` env vars ask for it. Returns the
/// provider to shut down on exit, which flushes the last spans.
pub fn init(format: LogFormat, service: &str) -> Option<SdkTracerProvider> {
    let (provider, warning) = match aur_operator_telemetry::init(service) {
        Ok(p) => (p, None),
        Err(e) => (None, Some(e)),
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let otel = provider
        .as_ref()
        .map(|p| tracing_opentelemetry::layer().with_tracer(p.tracer("aur-operator")));
    tracing_subscriber::registry()
        .with(filter)
        .with(otel)
        .with(logs(format, std::io::stderr))
        .init();
    if let Some(e) = warning {
        tracing::warn!("not exporting traces: {e}");
    }
    provider
}

fn logs<S, W>(format: LogFormat, writer: W) -> Box<dyn Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    match format {
        LogFormat::Text => tracing_subscriber::fmt::layer().with_writer(writer).boxed(),
        LogFormat::Json => json_subscriber::layer()
            .with_writer(writer)
            .with_current_span(false)
            .with_span_list(false)
            .flatten_event(true)
            .flatten_current_span_on_top_level(true)
            .with_opentelemetry_ids(true)
            .boxed(),
    }
}

/// The `traceparent` annotation of an object.
pub fn annotation<K: kube::Resource>(object: &K) -> Option<&str> {
    object
        .meta()
        .annotations
        .as_ref()?
        .get(TRACEPARENT_ANNOTATION)
        .map(String::as_str)
}

/// Makes the not yet started `span` a child of `traceparent`.
pub fn set_parent(span: &Span, traceparent: Option<&str>) {
    if let Some(t) = traceparent {
        let _ = span.set_parent(aur_operator_telemetry::context(t));
    }
}

/// Links `span` to the span of `traceparent`.
pub fn link(span: &Span, traceparent: Option<&str>) {
    if let Some(t) = traceparent {
        span.add_link(aur_operator_telemetry::context(t).span().span_context().clone());
    }
}

/// The `traceparent` of `span`, to hand on; None when nothing is traced.
pub fn traceparent(span: &Span) -> Option<String> {
    aur_operator_telemetry::traceparent(&span.context())
}

/// A server span for each request, under the caller's `traceparent`. For
/// `route_layer`, so the route is known.
pub async fn http_server(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| request.uri().path().to_owned(), |p| p.as_str().to_owned());
    let method = request.method().to_string();
    let span = tracing::info_span!(
        "HTTP request",
        otel.name = format!("{method} {route}"),
        otel.kind = "server",
        http.request.method = method,
        http.route = route,
        url.path = request.uri().path(),
        http.response.status_code = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let parent = request.headers().get("traceparent").and_then(|v| v.to_str().ok());
    set_parent(&span, parent);
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    response
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn json_logs_carry_the_trace_of_their_span() {
        let buffer = Buffer::default();
        let out = buffer.clone();
        let provider = SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")))
            .with(logs(LogFormat::Json, move || out.clone()));
        let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("build.job", build = "p.paru.7");
            set_parent(&span, Some(parent));
            span.in_scope(|| tracing::info!("created Job"));
        });
        let line: serde_json::Value = serde_json::from_slice(&buffer.0.lock().unwrap()).unwrap();
        assert_eq!(line["openTelemetry"]["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(line["build"], "p.paru.7");
        assert_eq!(line["message"], "created Job");
    }
}
