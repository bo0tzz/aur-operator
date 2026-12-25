//! The controller's metrics, served at `/metrics` in Prometheus' text format.

use std::sync::{Arc, Mutex};

use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

type Labels = Vec<(String, String)>;

#[derive(Clone)]
pub struct Metrics {
    registry: Arc<Mutex<Registry>>,
    failing: Family<Labels, Gauge>,
    rpc_requests: Family<Labels, Counter>,
    archive_fetches: Family<Labels, Counter>,
}

impl Default for Metrics {
    fn default() -> Self {
        let mut registry = Registry::with_prefix("aur_operator");
        let failing = Family::<Labels, Gauge>::default();
        registry.register(
            "package_failing",
            "1 while a Package's builds fail for its current upstream state",
            failing.clone(),
        );
        let rpc_requests = Family::<Labels, Counter>::default();
        registry.register("aur_rpc_requests", "Requests sent to the AUR RPC", rpc_requests.clone());
        let archive_fetches = Family::<Labels, Counter>::default();
        registry.register(
            "aur_archive_fetches",
            "Fetches of the AUR metadata archive",
            archive_fetches.clone(),
        );
        Metrics {
            registry: Arc::new(Mutex::new(registry)),
            failing,
            rpc_requests,
            archive_fetches,
        }
    }
}

impl Metrics {
    /// Replaces the set of failing packages: `(package, profile)`.
    pub fn set_failing(&self, failing: &[(String, String)]) {
        self.failing.clear();
        for (package, profile) in failing {
            self.failing
                .get_or_create(&vec![
                    ("package".to_owned(), package.clone()),
                    ("profile".to_owned(), profile.clone()),
                ])
                .set(1);
        }
    }

    /// `kind` is `info` or `search`; `result` is `ok`, `rate_limited` or `error`.
    pub fn rpc_request(&self, kind: &str, result: &str) {
        self.rpc_requests
            .get_or_create(&vec![
                ("kind".to_owned(), kind.to_owned()),
                ("result".to_owned(), result.to_owned()),
            ])
            .inc();
    }

    /// `result` is `downloaded`, `not_modified` or `error`.
    pub fn archive_fetch(&self, result: &str) {
        self.archive_fetches
            .get_or_create(&vec![("result".to_owned(), result.to_owned())])
            .inc();
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        encode(&mut out, &self.registry.lock().unwrap()).expect("encoding to a String can't fail");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_failing_packages() {
        let m = Metrics::default();
        m.set_failing(&[("znver4.paru".into(), "znver4".into())]);
        let text = m.encode();
        assert!(
            text.contains(r#"aur_operator_package_failing{package="znver4.paru",profile="znver4"} 1"#),
            "{text}"
        );
        m.set_failing(&[]);
        assert!(!m.encode().contains("znver4.paru"));
    }

    #[test]
    fn exports_the_aur_counters() {
        let m = Metrics::default();
        m.rpc_request("info", "ok");
        m.rpc_request("info", "ok");
        m.rpc_request("search", "rate_limited");
        m.archive_fetch("not_modified");
        let text = m.encode();
        for line in [
            r#"aur_operator_aur_rpc_requests_total{kind="info",result="ok"} 2"#,
            r#"aur_operator_aur_rpc_requests_total{kind="search",result="rate_limited"} 1"#,
            r#"aur_operator_aur_archive_fetches_total{result="not_modified"} 1"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
    }
}
