//! The controller's metrics, served at `/metrics` in Prometheus' text format.

use std::sync::{Arc, Mutex};

use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

type Labels = Vec<(String, String)>;

#[derive(Clone)]
pub struct Metrics {
    registry: Arc<Mutex<Registry>>,
    failing: Family<Labels, Gauge>,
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
        Metrics {
            registry: Arc::new(Mutex::new(registry)),
            failing,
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
}
