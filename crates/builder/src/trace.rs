//! The build's spans: `build`, under the `TRACEPARENT` the controller passes,
//! with a span for each stage.

use opentelemetry::trace::{Status, TraceContextExt, Tracer};
use opentelemetry::{Context, global};

pub struct Trace {
    build: Context,
    stage: Option<Context>,
}

impl Trace {
    pub fn start(traceparent: Option<&str>) -> Self {
        let parent = traceparent.map(aur_operator_telemetry::context).unwrap_or_default();
        let span = global::tracer("aur-operator-build").start_with_context("build", &parent);
        Self {
            build: parent.with_span(span),
            stage: None,
        }
    }

    /// Ends the running stage's span and starts one for `name`.
    pub fn stage(&mut self, name: &'static str) {
        self.end_stage();
        let span = global::tracer("aur-operator-build").start_with_context(name, &self.build);
        self.stage = Some(self.build.with_span(span));
    }

    /// Marks the running stage and the build as failed.
    pub fn fail(&self, message: &str) {
        for cx in self.stage.iter().chain([&self.build]) {
            cx.span().set_status(Status::error(message.to_owned()));
        }
    }

    /// The `traceparent` of the running stage, for requests made in it.
    pub fn traceparent(&self) -> Option<String> {
        aur_operator_telemetry::traceparent(self.stage.as_ref().unwrap_or(&self.build))
    }

    fn end_stage(&mut self) {
        if let Some(cx) = self.stage.take() {
            cx.span().end();
        }
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        self.end_stage();
        self.build.span().end();
    }
}
