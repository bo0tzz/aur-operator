//! The controller (`docs/design.md` § 2): derives Packages from PackageSets,
//! watches their sources, and runs PackageBuilds as Jobs.
//!
//! Two loops share watch caches of every resource:
//! - the planner ([`planner`]) runs when a PackageSet, PackageSource or
//!   BuildProfile's spec changes, and every poll interval for upstream changes;
//! - the reconciler ([`Reconciler`]) runs on any change and every few
//!   seconds: it writes the profiles' ConfigMaps, moves builds along with
//!   their Jobs, sets the Packages' conditions, and starts due builds.
//!
//! Every replica runs the watches and intake; only the holder of the Lease
//! ([`crate::lease`]) runs the loops.

pub mod archive;
pub mod aur;
pub mod builds;
pub mod cli;
pub mod deps;
pub mod git;
pub mod hosts;
pub mod job;
pub mod metrics;
pub mod observe;
pub mod plan;
pub mod planner;
pub mod resolve;
pub mod rpc;
pub mod schedule;
pub mod sources;
pub mod stale;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use aur_operator_api::crd::{
    BuildProfile, BuildReason, Host, LastBuild, Package, PackageBuild, PackageSet, PackageSource, Phase, Time,
    condition,
};
use aur_operator_telemetry::TRACEPARENT_ANNOTATION;
use futures_util::{Stream, StreamExt};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ConfigMap, Pod, ServiceAccount};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams, PropagationPolicy};
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::runtime::reflector::{self, Store};
use kube::runtime::{WatchStreamExt, watcher};
use kube::{Client, Resource, ResourceExt};
use tokio::sync::Notify;
use tracing::Instrument;

use self::job::{JobConfig, build_job, profile_config};
use self::metrics::Metrics;
use self::planner::Planner;
use self::schedule::{
    Decision, Retries, conditions, decide, is_terminal, new_build, next_build_number, phase, prune, superseded,
};
use crate::lease::Elector;

/// The field manager of the controller's server-side applies.
pub const FIELD_MANAGER: &str = "aur-operator-controller";
pub const CONTROLLER_LEASE: &str = "aur-operator-controller";

/// Everything the loops read, kept current by watches.
#[derive(Clone)]
pub struct Stores {
    pub sets: Store<PackageSet>,
    pub sources: Store<PackageSource>,
    pub profiles: Store<BuildProfile>,
    pub packages: Store<Package>,
    pub builds: Store<PackageBuild>,
    pub jobs: Store<Job>,
    pub pods: Store<Pod>,
    pub hosts: Store<Host>,
    /// The Hosts' ServiceAccounts.
    pub host_accounts: Store<ServiceAccount>,
}

/// Starts a watch that fills a store, pokes `on_change` on every change and
/// `on_spec` only when an object's generation changes, so status writes
/// (including the planner's own) don't wake the planner.
fn watch<K>(
    api: Api<K>,
    config: watcher::Config,
    on_change: Vec<Arc<Notify>>,
    on_spec: Vec<Arc<Notify>>,
) -> (Store<K>, impl Stream<Item = ()>)
where
    K: Resource + Clone + std::fmt::Debug + serde::de::DeserializeOwned + Send + Sync + 'static,
    K::DynamicType: Default + Eq + std::hash::Hash + Clone,
{
    let (store, writer) = reflector::store();
    let mut generations = (!on_spec.is_empty()).then(Generations::default);
    let stream = reflector::reflector(writer, watcher(api, config))
        .default_backoff()
        .map(move |event| match event {
            Ok(event) => {
                on_change.iter().for_each(|n| n.notify_one());
                if generations.as_mut().is_some_and(|g| g.spec_changed(&event)) {
                    on_spec.iter().for_each(|n| n.notify_one());
                }
            }
            Err(e) => tracing::warn!("watch error: {e}"),
        });
    (store, stream)
}

/// The last generation seen of each object, by uid.
#[derive(Default)]
struct Generations(HashMap<String, Option<i64>>);

impl Generations {
    fn spec_changed<K: Resource>(&mut self, event: &watcher::Event<K>) -> bool {
        let key = |o: &K| o.meta().uid.clone().unwrap_or_else(|| o.name_any());
        match event {
            watcher::Event::Apply(o) => {
                let generation = o.meta().generation;
                self.0.insert(key(o), generation) != Some(generation)
            }
            watcher::Event::InitApply(o) => {
                self.0.insert(key(o), o.meta().generation);
                false
            }
            watcher::Event::Delete(o) => {
                self.0.remove(&key(o));
                true
            }
            watcher::Event::Init => {
                self.0.clear();
                false
            }
            // A relist can hide deletions made while the watch was down.
            watcher::Event::InitDone => true,
        }
    }
}

/// Settings for the loops.
#[derive(Clone, Debug)]
pub struct Settings {
    pub job: JobConfig,
    pub retries: Retries,
    pub max_concurrent_builds: usize,
    pub poll_interval: Duration,
}

pub struct Controller {
    client: Client,
    namespace: String,
    settings: Settings,
    recorder: Recorder,
    metrics: Metrics,
    /// The uids of the finished builds already counted in the metrics; unset before the first pass.
    finished: Mutex<Option<HashSet<String>>>,
    /// API calls on single objects that failed in this pass; the pass carries on past them.
    failures: AtomicUsize,
}

/// Starts the watches, waits for the Lease, then runs both loops. Returns
/// when one of them fails or the Lease is lost; the pod then restarts.
pub async fn run(
    client: Client,
    namespace: String,
    settings: Settings,
    planner: Planner,
    metrics: Metrics,
    stores_tx: tokio::sync::watch::Sender<Option<Stores>>,
) -> anyhow::Result<()> {
    let plan_now = Arc::new(Notify::new());
    let reconcile_now = Arc::new(Notify::new());
    let reconcile = vec![reconcile_now.clone()];
    let plan = vec![plan_now.clone()];
    let labelled = watcher::Config::default().labels("app.kubernetes.io/name=aur-operator-builder");

    let (sets, w1) = watch(
        Api::<PackageSet>::namespaced(client.clone(), &namespace),
        Default::default(),
        reconcile.clone(),
        plan.clone(),
    );
    let (sources, w2) = watch(
        Api::<PackageSource>::namespaced(client.clone(), &namespace),
        Default::default(),
        reconcile.clone(),
        plan.clone(),
    );
    let (profiles, w3) = watch(
        Api::<BuildProfile>::all(client.clone()),
        Default::default(),
        reconcile.clone(),
        plan.clone(),
    );
    let (packages, w4) = watch(
        Api::<Package>::namespaced(client.clone(), &namespace),
        Default::default(),
        reconcile.clone(),
        Vec::new(),
    );
    let (builds, w5) = watch(
        Api::<PackageBuild>::namespaced(client.clone(), &namespace),
        Default::default(),
        reconcile.clone(),
        Vec::new(),
    );
    let (jobs, w6) = watch(
        Api::<Job>::namespaced(client.clone(), &namespace),
        labelled.clone(),
        reconcile.clone(),
        Vec::new(),
    );
    let (pods, w7) = watch(
        Api::<Pod>::namespaced(client.clone(), &namespace),
        labelled,
        reconcile.clone(),
        Vec::new(),
    );
    let (hosts, w8) = watch(
        Api::<Host>::namespaced(client.clone(), &namespace),
        Default::default(),
        reconcile.clone(),
        Vec::new(),
    );
    let (host_accounts, w9) = watch(
        Api::<ServiceAccount>::namespaced(client.clone(), &namespace),
        watcher::Config::default().labels(crate::names::HOST_LABEL),
        reconcile.clone(),
        Vec::new(),
    );
    let watches = futures_util::stream::select_all(vec![
        w1.boxed(),
        w2.boxed(),
        w3.boxed(),
        w4.boxed(),
        w5.boxed(),
        w6.boxed(),
        w7.boxed(),
        w8.boxed(),
        w9.boxed(),
    ]);
    let mut watches = tokio::spawn(watches.for_each(|_| async {}));

    let stores = Stores {
        sets,
        sources,
        profiles,
        packages,
        builds,
        jobs,
        pods,
        hosts,
        host_accounts,
    };
    let ready = "a watch stopped before its first list";
    stores.sets.wait_until_ready().await.context(ready)?;
    stores.sources.wait_until_ready().await.context(ready)?;
    stores.profiles.wait_until_ready().await.context(ready)?;
    stores.packages.wait_until_ready().await.context(ready)?;
    stores.builds.wait_until_ready().await.context(ready)?;
    stores.jobs.wait_until_ready().await.context(ready)?;
    stores.pods.wait_until_ready().await.context(ready)?;
    stores.hosts.wait_until_ready().await.context(ready)?;
    stores.host_accounts.wait_until_ready().await.context(ready)?;
    tracing::info!("watches ready");
    let _ = stores_tx.send(Some(stores.clone()));

    metrics.set_max_concurrent_builds(settings.max_concurrent_builds);
    let identity = crate::lease::identity("aur-operator");
    let elector = Elector::new(client.clone(), &namespace, CONTROLLER_LEASE, identity);
    let renewed = tokio::select! {
        r = &mut watches => {
            r.context("the watches stopped")?;
            anyhow::bail!("the watches stopped");
        }
        renewed = elector.acquire() => renewed,
    };

    let controller = Arc::new(Controller {
        recorder: Recorder::new(
            client.clone(),
            Reporter {
                controller: "aur-operator".into(),
                instance: std::env::var("POD_NAME").ok(),
            },
        ),
        client,
        namespace,
        settings: settings.clone(),
        metrics: metrics.clone(),
        finished: Mutex::new(None),
        failures: AtomicUsize::new(0),
    });

    metrics.loops_started();
    let s = stores.clone();
    let planning = tokio::spawn(async move {
        let mut reports = HashSet::new();
        loop {
            let started = Instant::now();
            let span = tracing::info_span!("plan", otel.status_code = tracing::field::Empty);
            let mut seen = HashSet::new();
            for set in s.sets.state() {
                if let Some(t) = crate::telemetry::annotation(set.as_ref()) {
                    if !reports.contains(t) {
                        crate::telemetry::link(&span, Some(t));
                    }
                    seen.insert(t.to_owned());
                }
            }
            reports = seen;
            let planned = planner
                .plan(&s.sets, &s.sources, &s.profiles, &s.packages)
                .instrument(span.clone())
                .await;
            if let Err(e) = &planned {
                span.record("otel.status_code", "ERROR");
                span.in_scope(|| tracing::error!("planning: {e:#}"));
            }
            metrics.loop_run("planner", planned.is_ok(), started.elapsed());
            tokio::select! {
                _ = plan_now.notified() => {}
                _ = tokio::time::sleep(settings.poll_interval) => {}
            }
            // Let a burst of changes settle into one round.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    let c = controller.clone();
    let s = stores.clone();
    let reconciling = tokio::spawn(async move {
        loop {
            let next = c.reconcile(&s).await;
            tokio::select! {
                _ = reconcile_now.notified() => {}
                _ = tokio::time::sleep(next) => {}
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    let (planning_abort, reconciling_abort) = (planning.abort_handle(), reconciling.abort_handle());
    let err = tokio::select! {
        r = watches => r.err().map_or(anyhow::anyhow!("the watches stopped"), Into::into),
        e = elector.hold(renewed, |_| {}) => e,
        r = planning => r.err().map_or(anyhow::anyhow!("the planner stopped"), Into::into),
        r = reconciling => r.err().map_or(anyhow::anyhow!("the reconciler stopped"), Into::into),
    };
    planning_abort.abort();
    reconciling_abort.abort();
    Err(err)
}

/// The most often the reconciler runs without a change.
const RESYNC: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);
const QUOTA_RETRY: Duration = Duration::from_secs(60);

impl Controller {
    /// One reconciler pass. Returns when to run again at the latest.
    async fn reconcile(&self, s: &Stores) -> Duration {
        let started = Instant::now();
        self.failures.store(0, Ordering::Relaxed);
        let mut ok = true;
        let mut next = RESYNC;
        if let Err(e) = self.profile_configs(s).await {
            ok = false;
            tracing::warn!("writing profile ConfigMaps: {e:#}");
        }
        self.host_tokens(s).await;
        match self.sync_builds(s).await {
            Ok(Some(d)) => next = next.min(d),
            Ok(None) => {}
            Err(e) => {
                ok = false;
                tracing::warn!("syncing builds: {e:#}");
            }
        }
        match self.sync_packages(s).await {
            Ok(Some(d)) => next = next.min(d),
            Ok(None) => {}
            Err(e) => {
                ok = false;
                tracing::warn!("syncing packages: {e:#}");
            }
        }
        self.observe(s);
        let ok = ok && self.failures.load(Ordering::Relaxed) == 0;
        self.metrics.loop_run("reconciler", ok, started.elapsed());
        next
    }

    async fn profile_configs(&self, s: &Stores) -> anyhow::Result<()> {
        let api: Api<ConfigMap> = Api::namespaced(self.client.clone(), &self.namespace);
        for profile in usable_profiles(&s.profiles) {
            let cm = profile_config(&profile, &self.namespace, &self.settings.job.publisher_url);
            let name = cm.name_any();
            if let Ok(Some(old)) = api.get_opt(&name).await
                && old.data == cm.data
            {
                continue;
            }
            api.patch(&name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&cm))
                .await
                .with_context(|| format!("applying ConfigMap {name}"))?;
        }
        Ok(())
    }

    /// Moves each build along with its Job: creates missing Jobs, mirrors
    /// scheduling, and fails builds whose Job failed.
    async fn sync_builds(&self, s: &Stores) -> anyhow::Result<Option<Duration>> {
        let builds_api: Api<PackageBuild> = Api::namespaced(self.client.clone(), &self.namespace);
        let packages_api: Api<Package> = Api::namespaced(self.client.clone(), &self.namespace);
        let jobs_api: Api<Job> = Api::namespaced(self.client.clone(), &self.namespace);
        let jobs: HashMap<String, Arc<Job>> = s.jobs.state().into_iter().map(|j| (j.name_any(), j)).collect();
        let pods = s.pods.state();
        let mut requeue = None;
        for build in s.builds.state() {
            if is_terminal(phase(&build)) {
                continue;
            }
            let job_name = crate::names::job_name(&build.name_any());
            let cached = jobs.get(&job_name).filter(|j| owned_by(j.as_ref(), build.as_ref()));
            // The Job watch can lag behind the build's status.job.
            let mut fetched = None;
            if cached.is_none() && build.status.as_ref().is_some_and(|s| s.job.is_some()) {
                match jobs_api.get_opt(&job_name).await {
                    Ok(j) => fetched = j.filter(|j| owned_by(j, build.as_ref())),
                    Err(e) => {
                        self.failed();
                        tracing::warn!(build = build.name_any(), "getting Job {job_name}: {e:#}");
                        requeue = Some(requeue.map_or(RETRY, |r: Duration| r.min(RETRY)));
                        continue;
                    }
                }
            }
            let job = cached.map(|j| j.as_ref()).or(fetched.as_ref());
            let pods: Vec<&Pod> = pods
                .iter()
                .filter(|p| job.is_some_and(|j| owned_by(p.as_ref(), j)))
                .map(|p| p.as_ref())
                .collect();
            let observed = builds::observe(&build, job, &pods, Timestamp::now());
            if let Some(d) = observed.requeue {
                requeue = Some(requeue.map_or(d, |r: Duration| r.min(d)));
            }
            let mut status = observed.status;
            if observed.create_job {
                // A build can wait for its Job (quota) while its Package
                // moves on; one that no longer matches never starts, and as it
                // never ran it isn't counted as a try.
                let current = match packages_api.get_opt(&build.spec.package).await {
                    Ok(p) => p,
                    Err(e) => {
                        self.failed();
                        tracing::warn!(build = build.name_any(), "reading its Package: {e:#}");
                        continue;
                    }
                };
                let stale = match &current {
                    Some(p) => superseded(&build, p),
                    None => Some("its Package is gone".into()),
                };
                if let Some(why) = stale {
                    // A created Job whose create response was lost would make
                    // the build look unstarted; the watch picks it up later.
                    match jobs_api.get_opt(&job_name).await {
                        Ok(None) => {}
                        Ok(Some(j)) if !owned_by(&j, build.as_ref()) => {}
                        Ok(Some(_)) => continue,
                        Err(e) => {
                            self.failed();
                            tracing::warn!(build = build.name_any(), "getting Job {job_name}: {e:#}");
                            continue;
                        }
                    }
                    tracing::info!(build = build.name_any(), "dropping a build that never started: {why}");
                    match builds_api.delete(&build.name_any(), &DeleteParams::default()).await {
                        Ok(_) => {}
                        Err(kube::Error::Api(e)) if e.code == 404 => {}
                        Err(e) => {
                            self.failed();
                            tracing::warn!(build = build.name_any(), "deleting: {e}");
                        }
                    }
                    continue;
                }
                let Some(profile) = s
                    .profiles
                    .state()
                    .into_iter()
                    .find(|p| p.name_any() == build.spec.profile)
                else {
                    tracing::warn!(build = build.name_any(), "no BuildProfile {}", build.spec.profile);
                    continue;
                };
                let fail = |message: String| {
                    let mut st = build.status.clone().unwrap_or_default();
                    st.phase = Phase::Failed;
                    st.finished_at = Some(Time(Timestamp::now()));
                    st.message = message;
                    st
                };
                let span = tracing::info_span!(parent: None, "build.job", build = build.name_any(), job = job_name);
                crate::telemetry::set_parent(&span, crate::telemetry::annotation(build.as_ref()));
                let traceparent = crate::telemetry::traceparent(&span);
                let job = match build_job(&build, &profile, &self.settings.job, traceparent.as_deref()) {
                    Ok(j) => j,
                    Err(e) => {
                        let st = fail(format!("can't create the Job: {e:#}"));
                        self.write_build_status(&builds_api, &build, st).await;
                        continue;
                    }
                };
                match jobs_api.create(&PostParams::default(), &job).instrument(span).await {
                    Ok(_) => {}
                    Err(kube::Error::Api(e)) if e.code == 409 => match jobs_api.get_opt(&job_name).await {
                        Ok(Some(j)) if owned_by(&j, build.as_ref()) => {}
                        Ok(Some(_)) => {
                            let st = fail(format!("Job {job_name} already exists and isn't this build's"));
                            self.write_build_status(&builds_api, &build, st).await;
                            continue;
                        }
                        Ok(None) => continue,
                        Err(e) => {
                            self.failed();
                            tracing::warn!(build = build.name_any(), "getting Job {job_name}: {e:#}");
                            continue;
                        }
                    },
                    // A full quota frees up as finished Jobs expire: wait without spending a try.
                    Err(kube::Error::Api(e)) if e.code == 403 && e.message.contains("exceeded quota") => {
                        tracing::info!(
                            build = build.name_any(),
                            "creating the Job waits for quota: {}",
                            e.message
                        );
                        requeue = Some(requeue.map_or(QUOTA_RETRY, |r: Duration| r.min(QUOTA_RETRY)));
                        continue;
                    }
                    // A refusal that a retry won't change, such as admission or validation.
                    Err(kube::Error::Api(e)) if (400..500).contains(&e.code) && e.code != 429 => {
                        let st = fail(format!("the API server refused the Job: {}", e.message));
                        self.write_build_status(&builds_api, &build, st).await;
                        continue;
                    }
                    Err(e) => {
                        self.failed();
                        tracing::warn!(build = build.name_any(), "creating the Job: {e}");
                        requeue = Some(requeue.map_or(RETRY, |r: Duration| r.min(RETRY)));
                        continue;
                    }
                }
                tracing::info!(build = build.name_any(), "created Job {job_name}");
                let mut st = status
                    .take()
                    .unwrap_or_else(|| build.status.clone().unwrap_or_default());
                st.job = Some(job_name);
                status = Some(st);
            }
            if let Some(st) = status {
                if st.phase == Phase::Failed {
                    tracing::info!(build = build.name_any(), "failed: {}", st.message);
                }
                self.write_build_status(&builds_api, &build, st).await;
            }
        }
        Ok(requeue)
    }

    async fn write_build_status(
        &self,
        api: &Api<PackageBuild>,
        build: &PackageBuild,
        status: aur_operator_api::crd::PackageBuildStatus,
    ) {
        let mut next = build.clone();
        next.status = Some(status);
        match api
            .replace_status(&build.name_any(), &PostParams::default(), &next)
            .await
        {
            Ok(_) => {}
            // Someone else (the publisher) wrote first; the next pass sees it.
            Err(kube::Error::Api(e)) if e.code == 409 => {}
            Err(e) => {
                self.failed();
                tracing::warn!(build = build.name_any(), "writing status: {e}");
            }
        }
    }

    /// Sets each Package's conditions and `lastBuild`, prunes old builds,
    /// and starts due builds up to the concurrency limit.
    async fn sync_packages(&self, s: &Stores) -> anyhow::Result<Option<Duration>> {
        let packages_api: Api<Package> = Api::namespaced(self.client.clone(), &self.namespace);
        let builds_api: Api<PackageBuild> = Api::namespaced(self.client.clone(), &self.namespace);
        let packages = s.packages.state();
        let by_name: HashMap<String, &Package> = packages.iter().map(|p| (p.name_any(), p.as_ref())).collect();
        let all_builds = s.builds.state();
        let mut builds_of: HashMap<&str, Vec<&PackageBuild>> = HashMap::new();
        for b in &all_builds {
            builds_of.entry(b.spec.package.as_str()).or_default().push(b.as_ref());
        }
        let profiles = usable_profiles(&s.profiles);
        let now = Timestamp::now();
        let now_t = Time(now);
        let retries = self.settings.retries;
        let mut running = all_builds.iter().filter(|b| !is_terminal(phase(b))).count();
        let mut due = Vec::new();
        let mut next: Option<Duration> = None;
        let mut failing = Vec::new();

        for package in &packages {
            let name = package.name_any();
            let builds = builds_of.get(name.as_str()).cloned().unwrap_or_default();
            let profile = profiles.iter().find(|p| p.name_any() == package.spec.profile);
            let decision = decide(
                package,
                &builds,
                |n| by_name.get(n).copied(),
                profile.map(|p| p.as_ref()),
                retries,
                now,
            );
            if let Decision::Backoff { at, .. } = &decision {
                let wait = Duration::try_from(at.duration_since(now)).unwrap_or_default();
                next = Some(next.map_or(wait, |n| n.min(wait)));
            }
            if let Decision::Due { .. } = &decision {
                due.push(package.clone());
            }

            let old = package.status.clone().unwrap_or_default();
            let mut status = old.clone();
            status.conditions = conditions(&old.conditions, &decision, package, &builds, retries, &now_t);
            status.last_build = schedule::newest(&name, &builds).map(|b| LastBuild {
                name: b.name_any(),
                phase: phase(b),
            });
            let is_failing = schedule::condition_true(&status.conditions, condition::BUILD_FAILED);
            if is_failing {
                failing.push((name.clone(), package.spec.profile.clone()));
            }
            if status != old {
                self.announce(package, &old.conditions, &status.conditions).await;
                let mut obj = package.as_ref().clone();
                obj.status = Some(status);
                match packages_api.replace_status(&name, &PostParams::default(), &obj).await {
                    Ok(_) => {}
                    Err(kube::Error::Api(e)) if e.code == 409 => {}
                    Err(e) => {
                        self.failed();
                        tracing::warn!(package = name, "writing status: {e}");
                    }
                }
            }

            for gone in prune(&name, &builds) {
                let dp = DeleteParams {
                    propagation_policy: Some(PropagationPolicy::Background),
                    ..Default::default()
                };
                match builds_api.delete(&gone, &dp).await {
                    Ok(_) => tracing::info!(build = gone, "deleted an old build"),
                    Err(kube::Error::Api(e)) if e.code == 404 => {}
                    Err(e) => {
                        self.failed();
                        tracing::warn!(build = gone, "deleting: {e}");
                    }
                }
            }
        }
        self.metrics.set_failing(&failing);

        // Oldest first. A Package whose dependencies aren't published isn't
        // due, so dependencies always go before what needs them.
        due.sort_by_key(|p| (p.metadata.creation_timestamp.as_ref().map(|t| t.0), p.name_any()));
        let mut queued: BTreeMap<String, i64> = BTreeMap::new();
        for package in due {
            if running >= self.settings.max_concurrent_builds {
                *queued.entry(package.spec.profile.clone()).or_default() += 1;
                continue;
            }
            let Some(profile) = profiles.iter().find(|p| p.name_any() == package.spec.profile) else {
                continue;
            };
            let builds = builds_of.get(package.name_any().as_str()).cloned().unwrap_or_default();
            // The snapshot can be behind: the planner or a reviewer may have
            // changed the Package since, during this pass's other writes.
            let package = match packages_api.get_opt(&package.name_any()).await {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => {
                    self.failed();
                    tracing::warn!(package = package.name_any(), "rereading before a build: {e}");
                    continue;
                }
            };
            let (reason, attempt) = match decide(
                &package,
                &builds,
                |n| by_name.get(n).copied(),
                Some(profile.as_ref()),
                retries,
                Timestamp::now(),
            ) {
                Decision::Due { reason, attempt } => (reason, attempt),
                _ => continue,
            };
            let n = next_build_number(&package, &builds);
            let Some(mut build) = new_build(&package, n, profile, reason, attempt) else {
                continue;
            };
            let span = tracing::info_span!(
                parent: None,
                "build.schedule",
                build = build.name_any(),
                package = package.name_any(),
                ?reason,
                attempt,
            );
            let package_trace = crate::telemetry::annotation(&package);
            // A retry is another try at the same update; a rebuild is its own.
            match reason {
                BuildReason::New | BuildReason::Update | BuildReason::Vcs | BuildReason::Retry => {
                    crate::telemetry::set_parent(&span, package_trace)
                }
                BuildReason::Rebuild | BuildReason::Manual => crate::telemetry::link(&span, package_trace),
            }
            if let Some(t) = crate::telemetry::traceparent(&span) {
                build
                    .metadata
                    .annotations
                    .get_or_insert_default()
                    .insert(TRACEPARENT_ANNOTATION.to_owned(), t);
            }
            let created = builds_api
                .create(&PostParams::default(), &build)
                .instrument(span.clone())
                .await;
            let _entered = span.enter();
            match created {
                Ok(_) => {
                    running += 1;
                    tracing::info!(build = build.name_any(), ?reason, attempt, "started a build");
                }
                Err(e) => {
                    self.failed();
                    tracing::warn!(build = build.name_any(), "creating: {e}");
                }
            }
        }
        self.metrics.set_queued(
            profiles.iter().map(|p| p.metadata.name.as_deref().unwrap_or_default()),
            &queued,
        );
        Ok(next)
    }

    fn failed(&self) {
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    fn observe(&self, s: &Stores) {
        let builds = s.builds.state();
        let finished = observe::newly_finished(&mut self.finished.lock().unwrap(), &builds);
        for f in finished {
            self.metrics.build_finished(&f.profile, f.result, f.took);
        }
        let snapshot = observe::snapshot(
            &usable_profiles(&s.profiles),
            &s.packages.state(),
            &builds,
            &s.hosts.state(),
        );
        self.metrics.set_snapshot(&snapshot);
    }

    /// A Kubernetes Event when a Package starts failing or fails anew.
    async fn announce(
        &self,
        package: &Package,
        old: &[aur_operator_api::crd::Condition],
        new: &[aur_operator_api::crd::Condition],
    ) {
        let get = |c: &[aur_operator_api::crd::Condition]| {
            c.iter()
                .find(|c| c.type_ == condition::BUILD_FAILED && c.status == "True")
                .map(|c| c.message.clone())
        };
        let Some(message) = get(new) else { return };
        if get(old).as_deref() == Some(message.as_str()) {
            return;
        }
        let event = Event {
            type_: EventType::Warning,
            reason: "BuildFailed".into(),
            note: Some(message.chars().take(1000).collect()),
            action: "Build".into(),
            secondary: None,
        };
        if let Err(e) = self.recorder.publish(&event, &package.object_ref(&())).await {
            tracing::warn!(package = package.name_any(), "publishing an event: {e}");
        }
    }
}

/// Is `owner` the controller owner of `obj`?
pub(crate) fn owned_by<A: Resource, B: Resource>(obj: &A, owner: &B) -> bool {
    let uid = owner.meta().uid.as_deref();
    obj.owner_references()
        .iter()
        .any(|r| r.controller == Some(true) && Some(r.uid.as_str()) == uid)
}

/// The BuildProfiles the controller plans for: those named with a DNS label
/// (`names::is_profile_name`).
pub(crate) fn usable_profiles(store: &Store<BuildProfile>) -> Vec<Arc<BuildProfile>> {
    store
        .state()
        .into_iter()
        .filter(|p| {
            let ok = crate::names::is_profile_name(&p.name_any());
            if !ok {
                tracing::warn!(
                    profile = p.name_any(),
                    "ignoring a BuildProfile whose name isn't a DNS label (no dots, at most 63 characters)"
                );
            }
            ok
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use k8s_openapi::api::core::v1::ConfigMap;
    use kube::runtime::watcher::Event;

    use super::Generations;

    fn object(generation: i64, data: &str) -> ConfigMap {
        let mut o = ConfigMap::default();
        o.metadata.uid = Some("uid-1".into());
        o.metadata.generation = Some(generation);
        o.data = Some([("status".to_owned(), data.to_owned())].into());
        o
    }

    #[test]
    fn only_generation_changes_wake_the_planner() {
        let mut g = Generations::default();
        assert!(!g.spec_changed(&Event::<ConfigMap>::Init));
        assert!(!g.spec_changed(&Event::InitApply(object(1, "a"))));
        assert!(g.spec_changed(&Event::<ConfigMap>::InitDone));
        assert!(!g.spec_changed(&Event::Apply(object(1, "b"))), "a status write");
        assert!(g.spec_changed(&Event::Apply(object(2, "b"))));
        assert!(!g.spec_changed(&Event::Apply(object(2, "c"))));
        assert!(g.spec_changed(&Event::Delete(object(2, "c"))));
        assert!(g.spec_changed(&Event::Apply(object(2, "c"))), "recreated");

        assert!(!g.spec_changed(&Event::<ConfigMap>::Init));
        assert!(g.spec_changed(&Event::<ConfigMap>::InitDone));
        assert!(g.0.is_empty(), "a relist forgets objects it didn't list");
    }
}
