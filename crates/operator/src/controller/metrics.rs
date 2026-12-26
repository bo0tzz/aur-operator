//! The controller's metrics, served at `/metrics` in Prometheus' text format.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;

pub type Labels = Vec<(String, String)>;
type FloatGauge = Gauge<f64, AtomicU64>;
type Histograms = Family<Labels, Histogram, fn() -> Histogram>;

pub fn labels<const N: usize>(pairs: [(&str, &str); N]) -> Labels {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

pub fn histograms(buckets: fn() -> Histogram) -> Histograms {
    Family::new_with_constructor(buckets)
}

fn request_buckets() -> Histogram {
    Histogram::new([0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0])
}

fn loop_buckets() -> Histogram {
    Histogram::new([0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0])
}

fn build_buckets() -> Histogram {
    Histogram::new([60.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 7200.0, 10800.0, 21600.0])
}

pub fn unix_seconds(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

/// The state the reconciler sees on a pass, per profile and host.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub profiles: BTreeMap<String, ProfileState>,
    pub hosts: BTreeMap<String, HostState>,
    /// `(package, profile)` and when it was last published, as Unix seconds.
    pub published_at: Vec<(String, String, f64)>,
    /// The newest `finishedAt` of any PackageBuild.
    pub last_build_finished: Option<f64>,
}

/// Times are Unix seconds.
#[derive(Debug, Default, PartialEq)]
pub struct HostState {
    pub created: Option<f64>,
    pub last_report: Option<f64>,
    pub packages: Option<u32>,
}

#[derive(Debug, Default)]
pub struct ProfileState {
    pub pending_builds: i64,
    pub running_builds: i64,
    pub packages: i64,
    pub published_packages: i64,
    pub published_bytes: i64,
}

#[derive(Clone)]
pub struct Metrics {
    registry: Arc<Mutex<Registry>>,
    failing: Family<Labels, Gauge>,
    rpc_requests: Family<Labels, Counter>,
    rpc_duration: Histograms,
    archive_fetches: Family<Labels, Counter>,
    archive_duration: Histograms,
    loop_runs: Family<Labels, Counter>,
    loop_duration: Histograms,
    loop_last_success: Family<Labels, FloatGauge>,
    loop_started: Family<Labels, FloatGauge>,
    builds_finished: Family<Labels, Counter>,
    build_duration: Histograms,
    last_build_finished: Family<Labels, FloatGauge>,
    builds: Family<Labels, Gauge>,
    builds_queued: Family<Labels, Gauge>,
    max_concurrent_builds: Gauge,
    packages: Family<Labels, Gauge>,
    published_packages: Family<Labels, Gauge>,
    published_bytes: Family<Labels, Gauge>,
    package_published: Family<Labels, FloatGauge>,
    reports: Family<Labels, Counter>,
    host_created: Family<Labels, FloatGauge>,
    host_last_report: Family<Labels, FloatGauge>,
    host_packages: Family<Labels, Gauge>,
}

impl Default for Metrics {
    fn default() -> Self {
        let mut r = Registry::with_prefix("aur_operator");
        let m = Metrics {
            registry: Arc::default(),
            failing: Family::default(),
            rpc_requests: Family::default(),
            rpc_duration: histograms(request_buckets),
            archive_fetches: Family::default(),
            archive_duration: histograms(request_buckets),
            loop_runs: Family::default(),
            loop_duration: histograms(loop_buckets),
            loop_last_success: Family::default(),
            loop_started: Family::default(),
            builds_finished: Family::default(),
            build_duration: histograms(build_buckets),
            last_build_finished: Family::default(),
            builds: Family::default(),
            builds_queued: Family::default(),
            max_concurrent_builds: Gauge::default(),
            packages: Family::default(),
            published_packages: Family::default(),
            published_bytes: Family::default(),
            package_published: Family::default(),
            reports: Family::default(),
            host_created: Family::default(),
            host_last_report: Family::default(),
            host_packages: Family::default(),
        };
        r.register(
            "package_failing",
            "1 while a Package's builds fail for its current upstream state",
            m.failing.clone(),
        );
        r.register(
            "aur_rpc_requests",
            "Requests sent to the AUR RPC",
            m.rpc_requests.clone(),
        );
        r.register(
            "aur_rpc_request_duration_seconds",
            "Time AUR RPC requests took",
            m.rpc_duration.clone(),
        );
        r.register(
            "aur_archive_fetches",
            "Fetches of the AUR metadata archive",
            m.archive_fetches.clone(),
        );
        r.register(
            "aur_archive_fetch_duration_seconds",
            "Time fetches of the AUR metadata archive took",
            m.archive_duration.clone(),
        );
        r.register(
            "loop_runs",
            "Runs of the planner and reconciler loops, by result",
            m.loop_runs.clone(),
        );
        r.register(
            "loop_duration_seconds",
            "Time a planner or reconciler run took",
            m.loop_duration.clone(),
        );
        r.register(
            "loop_last_success_timestamp_seconds",
            "When the planner or reconciler last ran without an error",
            m.loop_last_success.clone(),
        );
        r.register(
            "loop_started_timestamp_seconds",
            "When this replica took the Lease and started the loops",
            m.loop_started.clone(),
        );
        r.register(
            "builds_finished",
            "PackageBuilds that finished, by profile and result",
            m.builds_finished.clone(),
        );
        r.register(
            "build_duration_seconds",
            "Time from a PackageBuild's start to its end",
            m.build_duration.clone(),
        );
        r.register(
            "last_build_finished_timestamp_seconds",
            "When the newest finished PackageBuild finished",
            m.last_build_finished.clone(),
        );
        r.register(
            "builds",
            "Unfinished PackageBuilds, by profile and phase",
            m.builds.clone(),
        );
        r.register(
            "builds_queued",
            "Packages due for a build that wait for a free build slot",
            m.builds_queued.clone(),
        );
        r.register(
            "max_concurrent_builds",
            "How many builds may run at once",
            m.max_concurrent_builds.clone(),
        );
        r.register("packages", "Packages, by profile", m.packages.clone());
        r.register(
            "packages_published",
            "Packages with a published build, by profile",
            m.published_packages.clone(),
        );
        r.register(
            "published_bytes",
            "Size of the published package files, by profile",
            m.published_bytes.clone(),
        );
        r.register(
            "package_published_timestamp_seconds",
            "When a Package's current build was published",
            m.package_published.clone(),
        );
        r.register(
            "reports",
            "Reports intake received, by host and result",
            m.reports.clone(),
        );
        r.register(
            "host_created_timestamp_seconds",
            "When a Host was created",
            m.host_created.clone(),
        );
        r.register(
            "host_last_report_timestamp_seconds",
            "When intake last accepted a report from a host",
            m.host_last_report.clone(),
        );
        r.register(
            "host_packages",
            "How many packages a host's last report listed",
            m.host_packages.clone(),
        );
        *m.registry.lock().unwrap() = r;
        m
    }
}

impl Metrics {
    /// Replaces the set of failing packages: `(package, profile)`.
    pub fn set_failing(&self, failing: &[(String, String)]) {
        self.failing.clear();
        for (package, profile) in failing {
            self.failing
                .get_or_create(&labels([("package", package), ("profile", profile)]))
                .set(1);
        }
    }

    /// `kind` is `info` or `search`; `result` is `ok`, `rate_limited` or `error`.
    pub fn rpc_request(&self, kind: &str, result: &str, took: Duration) {
        self.rpc_requests
            .get_or_create(&labels([("kind", kind), ("result", result)]))
            .inc();
        self.rpc_duration
            .get_or_create(&labels([("kind", kind)]))
            .observe(took.as_secs_f64());
    }

    /// `result` is `downloaded`, `not_modified` or `error`.
    pub fn archive_fetch(&self, result: &str, took: Duration) {
        self.archive_fetches.get_or_create(&labels([("result", result)])).inc();
        self.archive_duration
            .get_or_create(&labels([("result", result)]))
            .observe(took.as_secs_f64());
    }

    pub fn loops_started(&self) {
        let now = unix_seconds(SystemTime::now());
        for name in ["planner", "reconciler"] {
            self.loop_started.get_or_create(&labels([("loop", name)])).set(now);
        }
    }

    /// `name` is `planner` or `reconciler`.
    pub fn loop_run(&self, name: &str, ok: bool, took: Duration) {
        let result = if ok { "ok" } else { "error" };
        self.loop_runs
            .get_or_create(&labels([("loop", name), ("result", result)]))
            .inc();
        self.loop_duration
            .get_or_create(&labels([("loop", name)]))
            .observe(took.as_secs_f64());
        if ok {
            self.loop_last_success
                .get_or_create(&labels([("loop", name)]))
                .set(unix_seconds(SystemTime::now()));
        }
    }

    /// `result` is `succeeded` or `failed`.
    pub fn build_finished(&self, profile: &str, result: &str, took: Option<Duration>) {
        let l = labels([("profile", profile), ("result", result)]);
        self.builds_finished.get_or_create(&l).inc();
        if let Some(took) = took {
            self.build_duration.get_or_create(&l).observe(took.as_secs_f64());
        }
    }

    pub fn set_max_concurrent_builds(&self, n: usize) {
        self.max_concurrent_builds.set(i64::try_from(n).unwrap_or(i64::MAX));
    }

    /// Replaces the queue depth by profile. Profiles not in `queued` read 0.
    pub fn set_queued<'a>(&self, profiles: impl IntoIterator<Item = &'a str>, queued: &BTreeMap<String, i64>) {
        self.builds_queued.clear();
        for profile in profiles {
            let n = queued.get(profile).copied().unwrap_or(0);
            self.builds_queued.get_or_create(&labels([("profile", profile)])).set(n);
        }
    }

    pub fn set_snapshot(&self, s: &Snapshot) {
        self.builds.clear();
        self.packages.clear();
        self.published_packages.clear();
        self.published_bytes.clear();
        for (profile, p) in &s.profiles {
            for (phase, n) in [("pending", p.pending_builds), ("running", p.running_builds)] {
                self.builds
                    .get_or_create(&labels([("profile", profile), ("phase", phase)]))
                    .set(n);
            }
            // Present at 0 before the first build, so that increase() counts it.
            for result in ["succeeded", "failed"] {
                self.builds_finished
                    .get_or_create(&labels([("profile", profile), ("result", result)]))
                    .inc_by(0);
            }
            let l = labels([("profile", profile)]);
            self.packages.get_or_create(&l).set(p.packages);
            self.published_packages.get_or_create(&l).set(p.published_packages);
            self.published_bytes.get_or_create(&l).set(p.published_bytes);
        }
        self.last_build_finished.clear();
        if let Some(at) = s.last_build_finished {
            self.last_build_finished.get_or_create(&Vec::new()).set(at);
        }
        self.package_published.clear();
        for (package, profile, at) in &s.published_at {
            self.package_published
                .get_or_create(&labels([("package", package), ("profile", profile)]))
                .set(*at);
        }
        self.host_created.clear();
        self.host_last_report.clear();
        self.host_packages.clear();
        for (host, h) in &s.hosts {
            let l = labels([("host", host)]);
            if let Some(at) = h.created {
                self.host_created.get_or_create(&l).set(at);
            }
            if let Some(at) = h.last_report {
                self.host_last_report.get_or_create(&l).set(at);
            }
            if let Some(n) = h.packages {
                self.host_packages.get_or_create(&l).set(i64::from(n));
            }
        }
    }

    /// `host` is empty unless the report's token was the host's own.
    pub fn report(&self, host: &str, result: &str) {
        self.reports
            .get_or_create(&labels([("host", host), ("result", result)]))
            .inc();
    }

    pub fn encode(&self) -> String {
        encode_registry(&self.registry)
    }
}

pub fn encode_registry(registry: &Mutex<Registry>) -> String {
    let mut out = String::new();
    encode(&mut out, &registry.lock().unwrap()).expect("encoding to a String can't fail");
    out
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
        m.rpc_request("info", "ok", Duration::from_millis(200));
        m.rpc_request("info", "ok", Duration::from_millis(200));
        m.rpc_request("search", "rate_limited", Duration::from_millis(200));
        m.archive_fetch("not_modified", Duration::from_secs(1));
        let text = m.encode();
        for line in [
            r#"aur_operator_aur_rpc_requests_total{kind="info",result="ok"} 2"#,
            r#"aur_operator_aur_rpc_requests_total{kind="search",result="rate_limited"} 1"#,
            r#"aur_operator_aur_archive_fetches_total{result="not_modified"} 1"#,
            r#"aur_operator_aur_rpc_request_duration_seconds_count{kind="info"} 2"#,
            r#"aur_operator_aur_archive_fetch_duration_seconds_count{result="not_modified"} 1"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
    }

    #[test]
    fn exports_loops_and_builds() {
        let m = Metrics::default();
        m.loops_started();
        m.loop_run("planner", true, Duration::from_secs(3));
        m.loop_run("reconciler", false, Duration::from_secs(1));
        m.build_finished("znver4", "succeeded", Some(Duration::from_secs(400)));
        m.set_max_concurrent_builds(2);
        m.set_queued(["znver4", "x86-64"], &BTreeMap::from([("znver4".to_owned(), 3)]));
        let text = m.encode();
        for line in [
            r#"aur_operator_loop_runs_total{loop="planner",result="ok"} 1"#,
            r#"aur_operator_loop_runs_total{loop="reconciler",result="error"} 1"#,
            r#"aur_operator_builds_finished_total{profile="znver4",result="succeeded"} 1"#,
            r#"aur_operator_build_duration_seconds_bucket{le="600.0",profile="znver4",result="succeeded"} 1"#,
            r#"aur_operator_max_concurrent_builds 2"#,
            r#"aur_operator_builds_queued{profile="znver4"} 3"#,
            r#"aur_operator_builds_queued{profile="x86-64"} 0"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
        assert!(text.contains(r#"aur_operator_loop_last_success_timestamp_seconds{loop="planner"}"#));
        assert!(text.contains(r#"aur_operator_loop_started_timestamp_seconds{loop="reconciler"}"#));
        assert!(!text.contains(r#"aur_operator_loop_last_success_timestamp_seconds{loop="reconciler"}"#));
    }

    #[test]
    fn a_snapshot_replaces_the_last() {
        let m = Metrics::default();
        let mut s = Snapshot::default();
        s.profiles.insert(
            "znver4".into(),
            ProfileState {
                running_builds: 1,
                packages: 5,
                published_packages: 4,
                published_bytes: 1000,
                ..Default::default()
            },
        );
        s.hosts.insert(
            "shiva".into(),
            HostState {
                created: Some(1_700_000_000.0),
                last_report: Some(1_800_000_000.0),
                packages: Some(12),
            },
        );
        s.last_build_finished = Some(1_800_000_000.0);
        s.published_at
            .push(("znver4.paru".into(), "znver4".into(), 1_800_000_000.0));
        m.set_snapshot(&s);
        let text = m.encode();
        for line in [
            r#"aur_operator_builds{profile="znver4",phase="running"} 1"#,
            r#"aur_operator_builds{profile="znver4",phase="pending"} 0"#,
            r#"aur_operator_packages{profile="znver4"} 5"#,
            r#"aur_operator_builds_finished_total{profile="znver4",result="failed"} 0"#,
            r#"aur_operator_packages_published{profile="znver4"} 4"#,
            r#"aur_operator_published_bytes{profile="znver4"} 1000"#,
            r#"aur_operator_host_packages{host="shiva"} 12"#,
            "aur_operator_last_build_finished_timestamp_seconds 1800000000.0",
            r#"aur_operator_host_created_timestamp_seconds{host="shiva"} 1700000000.0"#,
            r#"aur_operator_host_last_report_timestamp_seconds{host="shiva"} 1800000000.0"#,
            r#"aur_operator_package_published_timestamp_seconds{package="znver4.paru",profile="znver4"} 1800000000.0"#,
        ] {
            assert!(text.contains(line), "{text}");
        }
        m.set_snapshot(&Snapshot::default());
        assert!(!m.encode().contains("shiva"));
    }
}
