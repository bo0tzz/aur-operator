//! Trace export and W3C trace context, shared by the operator and the builder
//! (`docs/design.md` § Observability).

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::TraceContextExt;
use opentelemetry::{Context, SpanId};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{SpanExporter, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
pub use opentelemetry_sdk::trace::SdkTracerProvider;

/// The annotation that carries a W3C `traceparent` on PackageSets, Packages
/// and PackageBuilds.
pub const TRACEPARENT_ANNOTATION: &str = "aur-operator.bo0tzz.me/traceparent";

/// The exporter settings the controller passes on to build Jobs. Headers
/// aren't among them: they can hold credentials, and a build pod runs
/// untrusted code.
pub const EXPORTER_ENV: &[&str] = &[
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TIMEOUT",
    "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
];

/// Whether the environment asks for traces: an OTLP endpoint is set and
/// neither `OTEL_SDK_DISABLED` nor `OTEL_TRACES_EXPORTER=none` turns them off.
pub fn enabled() -> bool {
    enabled_by(|k| std::env::var(k).ok())
}

fn enabled_by(var: impl Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| var(k).is_some_and(|v| !v.trim().is_empty());
    let is = |k: &str, value: &str| var(k).is_some_and(|v| v.trim().eq_ignore_ascii_case(value));
    (set("OTEL_EXPORTER_OTLP_ENDPOINT") || set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"))
        && !is("OTEL_SDK_DISABLED", "true")
        && !is("OTEL_TRACES_EXPORTER", "none")
}

/// A tracer provider that exports over OTLP/HTTP, configured by the `OTEL_*`
/// env vars, and installed as the global one. None when [`enabled`] is false.
/// `service` is the `service.name` unless `OTEL_SERVICE_NAME` sets one.
pub fn init(service: &str) -> Result<Option<SdkTracerProvider>, String> {
    if !enabled() {
        return Ok(None);
    }
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(export_timeout(|k| std::env::var(k).ok())))
        .build()
        .new_agent();
    let exporter = SpanExporter::builder()
        .with_http()
        .with_http_client(Ureq(agent))
        .build()
        .map_err(|e| format!("configuring the OTLP exporter: {e}"))?;
    let mut resource = Resource::builder();
    if std::env::var("OTEL_SERVICE_NAME").is_err() {
        resource = resource.with_service_name(service.to_owned());
    }
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource.build())
        .build();
    opentelemetry::global::set_tracer_provider(provider.clone());
    Ok(Some(provider))
}

/// The exporter's timeout per request, in milliseconds as OTLP says.
fn export_timeout(var: impl Fn(&str) -> Option<String>) -> Duration {
    ["OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "OTEL_EXPORTER_OTLP_TIMEOUT"]
        .iter()
        .find_map(|k| var(k)?.trim().parse().ok())
        .map_or(Duration::from_secs(10), Duration::from_millis)
}

/// The `traceparent` of the span in `cx`; None when it has no valid span.
pub fn traceparent(cx: &Context) -> Option<String> {
    if !cx.span().span_context().is_valid() {
        return None;
    }
    let mut carrier = HashMap::new();
    TraceContextPropagator::new().inject_context(cx, &mut carrier);
    carrier.remove("traceparent")
}

/// A context whose remote parent is `traceparent`. Empty when the value isn't
/// a valid `traceparent`.
pub fn context(traceparent: &str) -> Context {
    let carrier = HashMap::from([("traceparent".to_owned(), traceparent.trim().to_owned())]);
    let cx = TraceContextPropagator::new().extract(&carrier);
    if cx.span().span_context().span_id() == SpanId::INVALID {
        Context::new()
    } else {
        cx
    }
}

#[derive(Debug)]
struct Ureq(ureq::Agent);

#[async_trait]
impl HttpClient for Ureq {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let (parts, body) = request.into_parts();
        let mut response = self.0.run(Request::from_parts(parts, body.to_vec()))?;
        let body = response.body_mut().read_to_vec()?;
        let (parts, _) = response.into_parts();
        Ok(Response::from_parts(parts, Bytes::from(body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn a_traceparent_goes_through_a_context_unchanged() {
        assert_eq!(traceparent(&context(PARENT)).as_deref(), Some(PARENT));
    }

    #[test]
    fn a_bad_traceparent_gives_no_parent() {
        for bad in ["", "garbage", "00-00000000000000000000000000000000-00f067aa0ba902b7-01"] {
            assert_eq!(traceparent(&context(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn the_timeout_comes_from_the_traces_setting_then_the_general_one() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
        };
        assert_eq!(export_timeout(env(&[])), Duration::from_secs(10));
        assert_eq!(
            export_timeout(env(&[("OTEL_EXPORTER_OTLP_TIMEOUT", "2500")])),
            Duration::from_millis(2500)
        );
        assert_eq!(
            export_timeout(env(&[
                ("OTEL_EXPORTER_OTLP_TIMEOUT", "2500"),
                ("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "30000"),
            ])),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn traces_need_an_endpoint_and_are_off_when_disabled() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
        };
        assert!(!enabled_by(env(&[])));
        assert!(!enabled_by(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")])));
        assert!(enabled_by(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318")])));
        assert!(enabled_by(env(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://otel:4318/v1/traces"
        )])));
        assert!(!enabled_by(env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318"),
            ("OTEL_SDK_DISABLED", "true"),
        ])));
        assert!(!enabled_by(env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318"),
            ("OTEL_TRACES_EXPORTER", "none"),
        ])));
    }
}
