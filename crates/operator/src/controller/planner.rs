//! The planner: PackageSets and PackageSources → Packages.
//!
//! Each round resolves every profile's reported packages, reads each
//! pkgbase's `.SRCINFO` at its newest commit, and writes the Packages' spec
//! and the planner's part of their status (`wantedBy`, `unwantedSince`,
//! `pkgnames`, `dependsOn`, `upstream`). Packages nobody wants any more are
//! deleted after a grace period. The PackageSets get `resolved` and
//! `unresolved`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use aur_operator_api::crd::{
    AurRead, BuildProfile, Condition, PUBLISHER_FINALIZER, Package, PackageSet, PackageSetStatus, PackageSource,
    PackageSourceKind, PackageSpec, ResolvedPackage, Time, UnresolvedPackage, UpstreamState, WantedBy, WantedByKind,
    condition,
};
use futures_util::{StreamExt, stream};
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams};
use kube::runtime::reflector::Store;
use kube::{Client, ResourceExt};
use srcinfo::Srcinfo;

use super::aur::{AurGate, BackingOff};
use super::plan::{BaseFacts, edges, source_ref, wanted_by};
use super::resolve::{FoundBase, Origin, Resolver};
use super::sources::{self, BUILTIN, FoundPkgbuild, ScannedSource, SourceSpec};
use super::stale::Providers;
use super::{FIELD_MANAGER, git};
use crate::names::package_name;
use crate::publisher::is_vcs;
use crate::telemetry;
use aur_operator_telemetry::TRACEPARENT_ANNOTATION;

/// The package the built-in source always builds into every profile's repo.
pub const REPORTER: &str = "aur-operator-reporter";

/// How many rounds of dependency resolution a plan may take.
const MAX_ROUNDS: usize = 4;
/// How many git operations run at once.
const GIT_CONCURRENCY: usize = 8;
/// How long an AUR base's HEAD is trusted while its `LastModified` stays the same.
const RECHECK: SignedDuration = SignedDuration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug)]
pub struct PlannerConfig {
    pub aur_url: String,
    pub builtin: Option<SourceSpec>,
    pub unwanted_grace: Duration,
    pub unpublished_unwanted_grace: Duration,
    pub scratch: PathBuf,
}

pub struct Planner {
    client: Client,
    namespace: String,
    resolver: Resolver,
    config: PlannerConfig,
    /// AUR `.SRCINFO`s, as text and parsed, by (url, commit); a commit's never changes.
    srcinfos: Mutex<HashMap<(String, String), (String, Srcinfo)>>,
    /// The last good scan of each source, used when a clone fails.
    scans: Mutex<HashMap<String, ScannedSource>>,
    aur: AurGate,
    /// By repo URL.
    aur_heads: Mutex<HashMap<String, AurHead>>,
    /// The PackageSet traceparents the last round linked to.
    linked_reports: Mutex<HashSet<String>>,
}

/// An AUR base's HEAD as last read, and its `LastModified` then.
#[derive(Clone)]
struct AurHead {
    last_modified: Option<i64>,
    commit: String,
    checked: Timestamp,
}

/// What the planner knows about one pkgbase in one profile.
struct Planned {
    found: FoundBase,
    facts: Option<BaseFacts>,
    aur: Option<AurRead>,
    vcs_ref: Option<String>,
    /// Not read because the AUR was unavailable.
    skipped: bool,
}

impl Planner {
    pub fn new(client: Client, namespace: String, resolver: Resolver, config: PlannerConfig) -> Planner {
        Planner {
            client,
            namespace,
            resolver,
            config,
            srcinfos: Mutex::default(),
            scans: Mutex::default(),
            aur: AurGate::git(),
            aur_heads: Mutex::default(),
            linked_reports: Mutex::default(),
        }
    }

    fn packages_api(&self) -> Api<Package> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    /// One planning round over everything.
    pub async fn plan(
        &self,
        sets: &Store<PackageSet>,
        sources: &Store<PackageSource>,
        profiles: &Store<BuildProfile>,
        packages: &Store<Package>,
    ) -> anyhow::Result<()> {
        let Some(scanned) = self.scan_sources(sources, packages).await else {
            anyhow::bail!("a PKGBUILD repo couldn't be read and has no earlier scan; not planning until it can");
        };
        self.resolver.begin_round(aur_names(&packages.state())).await?;
        let planned = self.plan_round(sets, profiles, packages, &scanned).await;
        self.resolver.end_round().await?;
        planned
    }

    fn link_new_reports(&self, origins: &BTreeMap<String, String>) {
        let mut linked = self.linked_reports.lock().unwrap();
        let span = tracing::Span::current();
        for t in origins.values().filter(|t| !linked.contains(*t)) {
            telemetry::link(&span, Some(t));
        }
        *linked = origins.values().cloned().collect();
    }

    async fn plan_round(
        &self,
        sets: &Store<PackageSet>,
        profiles: &Store<BuildProfile>,
        packages: &Store<Package>,
        scanned: &[ScannedSource],
    ) -> anyhow::Result<()> {
        let profiles = super::usable_profiles(profiles);
        let sets = sets.state();
        let packages = packages.state();
        let origins: BTreeMap<String, String> = sets
            .iter()
            .filter_map(|s| Some((s.name_any(), telemetry::annotation(s.as_ref())?.to_owned())))
            .collect();
        self.link_new_reports(&origins);
        self.seed_aur(&packages);
        let now = Timestamp::now();

        let mut desired_names = BTreeSet::new();
        let mut set_status: BTreeMap<String, PackageSetStatus> = BTreeMap::new();
        let mut planned_profiles = BTreeSet::new();
        let mut failed_profiles = Vec::new();
        for profile in &profiles {
            let name = profile.name_any();
            let arch = profile.spec.arch;
            let members: Vec<_> = sets.iter().filter(|s| s.spec.profile == name).collect();
            let mut reported: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for set in &members {
                if set.spec.arch != arch {
                    set_status.insert(
                        set.name_any(),
                        set_failed(
                            set,
                            "ArchMismatch",
                            format!(
                                "the host reports arch {} but profile {name} builds {}",
                                set.spec.arch, arch
                            ),
                        ),
                    );
                    continue;
                }
                reported.insert(
                    set.name_any(),
                    set.spec.packages.iter().map(|p| p.name.clone()).collect(),
                );
            }
            match self
                .plan_profile(profile, &reported, &origins, scanned, &packages)
                .await
            {
                Ok(result) => {
                    planned_profiles.insert(name.clone());
                    desired_names.extend(result.packages);
                    for set in &members {
                        if let Some(names) = reported.get(&set.name_any()) {
                            set_status.insert(set.name_any(), set_resolved(set, names, &result.targets, &name));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(profile = name, "planning failed: {e:#}");
                    failed_profiles.push(name.clone());
                }
            }
        }
        for set in &sets {
            if !profiles.iter().any(|p| p.name_any() == set.spec.profile) {
                set_status.insert(
                    set.name_any(),
                    set_failed(
                        set,
                        "UnknownProfile",
                        format!("BuildProfile {} doesn't exist", set.spec.profile),
                    ),
                );
            }
        }

        // Packages of planned profiles that the plan didn't produce, and of
        // profiles that are gone, nobody wants.
        for package in &packages {
            let profile_gone = !profiles.iter().any(|p| p.name_any() == package.spec.profile);
            let planned = planned_profiles.contains(&package.spec.profile);
            if (planned || profile_gone)
                && !desired_names.contains(&package.name_any())
                && let Err(e) = self.unwant(package, now).await
            {
                tracing::warn!(package = package.name_any(), "marking unwanted: {e:#}");
            }
        }
        for set in &sets {
            if let Some(status) = set_status.remove(&set.name_any())
                && let Err(e) = self.write_set_status(set, status).await
            {
                tracing::warn!(set = set.name_any(), "writing status: {e:#}");
            }
        }
        if !failed_profiles.is_empty() {
            anyhow::bail!("planning failed for profiles {}", failed_profiles.join(", "));
        }
        Ok(())
    }

    fn seed_aur(&self, packages: &[Arc<Package>]) {
        seed_aur(
            &mut self.aur_heads.lock().unwrap(),
            &mut self.srcinfos.lock().unwrap(),
            packages,
        );
    }

    /// Scans every source. None when one fails and has no earlier scan.
    async fn scan_sources(
        &self,
        sources: &Store<PackageSource>,
        packages: &Store<Package>,
    ) -> Option<Vec<ScannedSource>> {
        let mut specs: Vec<SourceSpec> = sources.state().iter().map(|s| SourceSpec::from(s.as_ref())).collect();
        specs.retain(|s| s.name != BUILTIN);
        specs.extend(self.config.builtin.clone());
        let results: Vec<(SourceSpec, anyhow::Result<ScannedSource>)> = stream::iter(specs)
            .map(|spec| async move {
                let r = sources::scan(&spec, &self.config.scratch).await;
                (spec, r)
            })
            .buffer_unordered(GIT_CONCURRENCY)
            .collect()
            .await;
        let mut scans = self.scans.lock().unwrap();
        let mut out = Vec::new();
        let mut ok = true;
        for (spec, result) in results {
            match result {
                Ok(mut scan) => {
                    // Keep masking the AUR with a PKGBUILD whose .SRCINFO broke:
                    // from this process's last scan, or after a restart or
                    // failover from the Package that was planned from it.
                    let old = scans.get(&spec.name).filter(|s| s.spec == spec);
                    for path in &scan.broken {
                        let kept = old
                            .and_then(|o| o.pkgbuilds.iter().find(|p| &p.path == path))
                            .map(|p| p.srcinfo.clone())
                            .or_else(|| {
                                packages.state().iter().find_map(|p| {
                                    let s = &p.spec.source;
                                    (s.package_source.as_deref() == Some(spec.name.as_str()) && &s.path == path)
                                        .then(|| srcinfo_from_package(p))
                                        .flatten()
                                })
                            });
                        if let Some(srcinfo) = kept {
                            scan.pkgbuilds.push(FoundPkgbuild {
                                path: path.clone(),
                                srcinfo,
                                stale: true,
                            });
                        }
                    }
                    scan.pkgbuilds.sort_by(|a, b| a.path.cmp(&b.path));
                    scans.insert(spec.name.clone(), scan.clone());
                    out.push(scan);
                }
                Err(e) => {
                    tracing::warn!(source = spec.name, "scanning failed: {e:#}");
                    // A stale scan only helps while the spec is the same.
                    match scans.get(&spec.name).filter(|s| s.spec == spec) {
                        Some(old) => out.push(old.clone()),
                        None => ok = false,
                    }
                }
            }
        }
        scans.retain(|name, _| out.iter().any(|s| &s.spec.name == name));
        sources::by_priority(&mut out);
        ok.then_some(out)
    }

    async fn plan_profile(
        &self,
        profile: &BuildProfile,
        reported: &BTreeMap<String, Vec<String>>,
        origins: &BTreeMap<String, String>,
        scanned: &[ScannedSource],
        packages: &[std::sync::Arc<Package>],
    ) -> anyhow::Result<ProfileResult> {
        let profile_name = profile.name_any();
        let arch = profile.spec.arch;
        let mut targets: BTreeSet<String> = reported.values().flatten().cloned().collect();
        let builtin = self.config.builtin.is_some();
        if builtin {
            targets.insert(REPORTER.to_owned());
        }
        let existing: HashMap<String, &Package> = packages
            .iter()
            .filter(|p| p.spec.profile == profile_name)
            .map(|p| (p.spec.pkgbase.clone(), p.as_ref()))
            .collect();

        let preferred = wanted_aur_pkgnames(existing.values().copied());
        let resolved = self
            .resolver
            .resolve(
                arch,
                targets.into_iter().collect(),
                Vec::new(),
                scanned.to_vec(),
                preferred.clone(),
            )
            .await?;
        let target_map = resolved.targets.clone();
        let mut unchecked = resolved.unchecked.clone();
        let mut planned: BTreeMap<String, Planned> = BTreeMap::new();
        let mut new_bases = resolved.bases.clone();
        let mut official = BTreeSet::new();
        let mut asked = BTreeSet::new();
        let mut unmet = BTreeSet::new();
        for round in 0..MAX_ROUNDS {
            self.read_facts(&new_bases, scanned, arch, &existing, &mut planned)
                .await;
            let facts: BTreeMap<String, BaseFacts> = planned
                .iter()
                .filter_map(|(b, p)| Some((b.clone(), p.facts.clone()?)))
                .collect();
            let all_deps: Vec<String> = facts
                .values()
                .flat_map(|f| f.deps.iter().cloned())
                .filter(|d| !asked.contains(d))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let is_official = self.resolver.official(arch, all_deps.clone()).await?;
            for (dep, off) in all_deps.into_iter().zip(is_official) {
                asked.insert(dep.clone());
                if off {
                    official.insert(dep);
                }
            }
            let missing: BTreeSet<String> = edges(&profile_name, &facts, &official)
                .1
                .into_values()
                .flatten()
                .collect();
            let to_resolve: Vec<String> = missing.difference(&unmet).cloned().collect();
            if to_resolve.is_empty() || round + 1 == MAX_ROUNDS {
                break;
            }
            // Dependencies of split packages that aur-depends didn't need:
            // resolve them as dependencies, and remember what stays unmet.
            unmet.extend(to_resolve.iter().cloned());
            let more = self
                .resolver
                .resolve(arch, Vec::new(), to_resolve, scanned.to_vec(), preferred.clone())
                .await?;
            unchecked.extend(more.unchecked);
            new_bases = more
                .bases
                .into_iter()
                .filter(|b| !planned.contains_key(&b.pkgbase))
                .collect();
            if new_bases.is_empty() {
                break;
            }
        }
        // Planning without a skipped provider's facts would drop its consumers'
        // edges to it, and with them the provider itself.
        let skipped = planned.values().filter(|p| p.skipped).count();
        anyhow::ensure!(
            skipped == 0,
            "the AUR was unavailable for {skipped} bases; leaving the profile as it is"
        );

        let facts: BTreeMap<String, BaseFacts> = planned
            .iter()
            .filter_map(|(b, p)| Some((b.clone(), p.facts.clone()?)))
            .collect();
        let (mut edges, unmet) = edges(&profile_name, &facts, &official);
        for (pkgbase, missing) in unmet.iter().filter(|(_, m)| !m.is_empty()) {
            tracing::warn!(profile = profile_name, pkgbase, ?missing, "dependencies found nowhere");
        }
        // A base whose .SRCINFO couldn't be read keeps the dependencies it had,
        // so they stay wanted.
        let mut kept = BTreeSet::new();
        for pkgbase in planned.iter().filter(|(_, p)| p.facts.is_none()).map(|(b, _)| b) {
            let old = existing
                .get(pkgbase)
                .and_then(|e| e.status.as_ref())
                .map(|s| s.depends_on.clone())
                .unwrap_or_default();
            kept.extend(old.iter().map(|d| d.package.clone()));
            edges.insert(pkgbase.clone(), old);
        }
        let mut wanted = wanted_by(&profile_name, reported, &target_map, &edges);
        if builtin && let Some(pkgbase) = target_map.get(REPORTER) {
            wanted.entry(pkgbase.clone()).or_default().push(WantedBy {
                kind: WantedByKind::Operator,
                name: REPORTER.to_owned(),
            });
        }

        let held = held_for_unchecked(&existing, &unchecked, |pkgbase| {
            planned.contains_key(pkgbase) && wanted.get(pkgbase).is_some_and(|w| !w.is_empty())
        });
        if !held.is_empty() {
            tracing::info!(
                profile = profile_name,
                ?unchecked,
                ?held,
                "the AUR couldn't be asked about these names; keeping the Packages built from them"
            );
        }
        kept.extend(held);

        let providers = self.providers(arch, &existing).await?;
        let base_of: HashMap<String, &String> = wanted.keys().map(|b| (package_name(&profile_name, b), b)).collect();
        let mut names = BTreeSet::new();
        for (pkgbase, p) in &planned {
            let Some(wanted_by) = wanted.get(pkgbase).filter(|w| !w.is_empty()) else {
                continue;
            };
            let name = package_name(&profile_name, pkgbase);
            names.insert(name.clone());
            let source_url = |s: &str| scanned.iter().find(|x| x.spec.name == s).map(|x| x.spec.url.clone());
            let source = match (&p.facts, &p.found.origin) {
                (Some(f), _) => f.source.clone(),
                (None, origin @ Origin::Source { source, .. }) => {
                    source_ref(origin, pkgbase, &self.config.aur_url, source_url(source).as_deref())
                }
                (None, origin) => source_ref(origin, pkgbase, &self.config.aur_url, None),
            };
            let spec = PackageSpec {
                pkgbase: pkgbase.clone(),
                profile: profile_name.clone(),
                source,
                review: None,
            };
            let traceparent = package_traceparent(existing.get(pkgbase).copied(), p, &name, || {
                origin(pkgbase, &wanted, &base_of, origins)
            });
            let mut obj = Package::new(&name, spec);
            obj.metadata.annotations = traceparent.map(|t| [(TRACEPARENT_ANNOTATION.to_owned(), t)].into());
            let result = self
                .write_package(
                    obj,
                    wanted_by.clone(),
                    p,
                    edges.get(pkgbase).cloned().unwrap_or_default(),
                    unmet.get(pkgbase).cloned().unwrap_or_default(),
                    &providers,
                )
                .await;
            if let Err(e) = result {
                tracing::warn!(package = name, "writing: {e:#}");
            }
        }
        names.extend(kept);
        Ok(ProfileResult {
            packages: names,
            targets: target_map
                .into_iter()
                .filter(|(_, b)| wanted.contains_key(b))
                .map(|(n, b)| (n, package_name(&profile_name, &b)))
                .collect(),
        })
    }

    /// What meets the needs of the profile's published Packages.
    async fn providers(
        &self,
        arch: aur_operator_api::Arch,
        existing: &HashMap<String, &Package>,
    ) -> anyhow::Result<Providers> {
        let published = || existing.values().filter_map(|p| p.status.as_ref()?.published.as_ref());
        let names = published()
            .flat_map(|p| &p.needs)
            .filter_map(|n| n.split_once('=').map(|(name, _)| name.to_owned()))
            .collect();
        Ok(Providers {
            official: self.resolver.official_versions(arch, names).await?,
            ours: published().flat_map(|p| p.provides.iter().cloned()).collect(),
        })
    }

    /// Reads commit, `.SRCINFO` and vcsRef for each base not yet planned.
    async fn read_facts(
        &self,
        bases: &[FoundBase],
        scanned: &[ScannedSource],
        arch: aur_operator_api::Arch,
        existing: &HashMap<String, &Package>,
        planned: &mut BTreeMap<String, Planned>,
    ) {
        let todo: Vec<FoundBase> = bases
            .iter()
            .filter(|b| !planned.contains_key(&b.pkgbase))
            .cloned()
            .collect();
        let results: Vec<Planned> = stream::iter(todo)
            .map(|found| async move {
                let mut skipped = false;
                let (facts, aur) = match self.base_facts(&found, scanned, arch).await {
                    Ok((f, aur)) => (Some(f), aur),
                    Err(e) if e.downcast_ref::<BackingOff>().is_some() => {
                        tracing::debug!(pkgbase = found.pkgbase, "not read: {e}");
                        skipped = true;
                        (None, None)
                    }
                    Err(e) => {
                        tracing::warn!(pkgbase = found.pkgbase, "reading the source failed: {e:#}");
                        (None, None)
                    }
                };
                let old_ref = existing
                    .get(&found.pkgbase)
                    .and_then(|p| p.status.as_ref()?.upstream.as_ref())
                    .map(|u| u.vcs_ref.clone());
                let vcs_ref = match &facts {
                    Some(f) if !f.vcs_sources.is_empty() => match vcs_ref(f).await {
                        Ok(r) => Some(r),
                        Err(e) => {
                            tracing::warn!(pkgbase = found.pkgbase, "checking the upstream ref failed: {e:#}");
                            old_ref
                        }
                    },
                    Some(_) => Some(String::new()),
                    None => old_ref,
                };
                Planned {
                    found,
                    facts,
                    aur,
                    vcs_ref,
                    skipped,
                }
            })
            .buffer_unordered(GIT_CONCURRENCY)
            .collect()
            .await;
        for p in results {
            planned.insert(p.found.pkgbase.clone(), p);
        }
    }

    async fn base_facts(
        &self,
        found: &FoundBase,
        scanned: &[ScannedSource],
        arch: aur_operator_api::Arch,
    ) -> anyhow::Result<(BaseFacts, Option<AurRead>)> {
        let vcs = is_vcs(&found.pkgbase);
        match &found.origin {
            Origin::Aur => {
                let source = source_ref(&found.origin, &found.pkgbase, &self.config.aur_url, None);
                let head = self.aur_head(found, &source.url).await?;
                let key = (source.url.clone(), head.commit.clone());
                let cached = self.srcinfos.lock().unwrap().get(&key).cloned();
                let (text, srcinfo) = match cached {
                    Some(s) => s,
                    None => {
                        let dir = tempfile::tempdir_in(&self.config.scratch)?;
                        let text = self
                            .aur
                            .run(git::show_file(&source.url, &head.commit, ".SRCINFO", dir.path()))
                            .await?
                            .context("the AUR repo has no .SRCINFO")?;
                        let s: Srcinfo = text.parse().context("parsing .SRCINFO")?;
                        let mut cache = self.srcinfos.lock().unwrap();
                        if cache.len() > 10_000 {
                            cache.clear();
                        }
                        cache.insert(key, (text.clone(), s.clone()));
                        (text, s)
                    }
                };
                anyhow::ensure!(
                    srcinfo.base.pkgbase == found.pkgbase,
                    ".SRCINFO names pkgbase {}",
                    srcinfo.base.pkgbase
                );
                let read = head.last_modified.map(|last_modified| AurRead {
                    last_modified,
                    url: source.url.clone(),
                    commit: head.commit.clone(),
                    checked_at: Time(head.checked),
                    srcinfo: text,
                });
                Ok((BaseFacts::new(source, head.commit, &srcinfo, arch, vcs), read))
            }
            Origin::Source { source, path } => {
                let scan = scanned
                    .iter()
                    .find(|s| &s.spec.name == source)
                    .context("the source is gone")?;
                let found_pkgbuild = scan
                    .pkgbuilds
                    .iter()
                    .find(|p| &p.path == path && p.srcinfo.base.pkgbase == found.pkgbase)
                    .context("the PKGBUILD is gone")?;
                anyhow::ensure!(
                    !found_pkgbuild.stale,
                    "{path}/.SRCINFO in {source} is missing or unreadable; keeping the last state read"
                );
                let source_ref = source_ref(
                    &found.origin,
                    &found.pkgbase,
                    &self.config.aur_url,
                    Some(&scan.spec.url),
                );
                let facts = BaseFacts::new(source_ref, scan.commit.clone(), &found_pkgbuild.srcinfo, arch, vcs);
                Ok((facts, None))
            }
        }
    }

    /// The commit at an AUR base's HEAD. Asks the AUR only when the RPC's
    /// `LastModified` changed since the last read, or that read is old. A
    /// round in which the RPC didn't say goes by the read's age alone.
    async fn aur_head(&self, found: &FoundBase, url: &str) -> anyhow::Result<AurHead> {
        let known = known_head(
            &self.aur_heads.lock().unwrap(),
            url,
            found.last_modified,
            Timestamp::now(),
        );
        if let Some(head) = known {
            return Ok(head);
        }
        let commit = self.aur.run(git::ls_remote(url, "HEAD")).await?;
        let mut heads = self.aur_heads.lock().unwrap();
        // An unchanged commit still has the `LastModified` it was first read with.
        let last_modified = found.last_modified.or_else(|| {
            let before = heads.get(url).filter(|h| h.commit == commit)?;
            before.last_modified
        });
        let head = AurHead {
            last_modified,
            commit,
            checked: Timestamp::now(),
        };
        heads.insert(url.to_owned(), head.clone());
        Ok(head)
    }

    async fn write_package(
        &self,
        mut obj: Package,
        wanted_by: Vec<WantedBy>,
        planned: &Planned,
        depends_on: Vec<aur_operator_api::crd::Dependency>,
        unresolved: Vec<String>,
        providers: &Providers,
    ) -> anyhow::Result<()> {
        let api = self.packages_api();
        let name = &obj.name_any();
        obj.metadata.namespace = Some(self.namespace.clone());
        let applied = api
            .patch(name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&obj))
            .await
            .context("applying the spec")?;
        let mut next = applied.clone();
        let status = next.status.get_or_insert_default();
        status.wanted_by = wanted_by;
        status.unwanted_since = None;
        status.stale_needs = status
            .published
            .as_ref()
            .map(|p| providers.stale(&p.needs))
            .unwrap_or_default();
        if let Some(f) = &planned.facts {
            status.pkgnames = f.pkgnames.clone();
            status.upstream = Some(UpstreamState {
                commit: f.commit.clone(),
                version: f.version.clone(),
                vcs_ref: planned.vcs_ref.clone().unwrap_or_default(),
            });
            status.aur = planned.aur.clone();
            status.depends_on = depends_on;
            status.unresolved_depends = unresolved;
            status.observed_generation = applied.metadata.generation;
        }
        if next.status != applied.status {
            api.replace_status(name, &PostParams::default(), &next)
                .await
                .context("writing the status")?;
        }
        Ok(())
    }

    /// Clears `wantedBy`, starts the grace period, and deletes the Package once it is over.
    async fn unwant(&self, package: &Package, now: Timestamp) -> anyhow::Result<()> {
        let name = package.name_any();
        let api = self.packages_api();
        let since = package.status.as_ref().and_then(|s| s.unwanted_since.clone());
        if let Some(since) = &since {
            let published = package.status.as_ref().is_some_and(|s| s.published.is_some());
            let finalized = package.finalizers().iter().any(|f| f == PUBLISHER_FINALIZER);
            // Without the publisher's finalizer, deleting a published Package
            // would orphan its files and block a rebuild under the same names.
            if published && !finalized {
                tracing::debug!(
                    package = name,
                    "unwanted but published without the publisher's finalizer: kept"
                );
            } else if grace_over(&self.config, published, since.0, now) {
                tracing::info!(package = name, "deleting: unwanted since {}", since.0);
                api.delete(&name, &DeleteParams::default()).await?;
                return Ok(());
            }
        }
        let mut next = package.clone();
        let status = next.status.get_or_insert_default();
        status.wanted_by.clear();
        status.unwanted_since = since.or(Some(Time(now)));
        if next.status != package.status {
            api.replace_status(&name, &PostParams::default(), &next).await?;
        }
        Ok(())
    }

    async fn write_set_status(&self, set: &PackageSet, status: PackageSetStatus) -> anyhow::Result<()> {
        if set.status.as_ref().is_some_and(|old| same_set_status(old, &status)) {
            return Ok(());
        }
        let api: Api<PackageSet> = Api::namespaced(self.client.clone(), &self.namespace);
        let mut next = set.clone();
        next.status = Some(status);
        api.replace_status(&set.name_any(), &PostParams::default(), &next)
            .await?;
        Ok(())
    }
}

/// The trace context a Package carries: a new `package.update` span when
/// the planner sees a new upstream state, else the one it has. A new
/// Package's update is a child of the report that wants it; an update of an
/// existing one starts a trace, linked to the planning round that found it.
fn package_traceparent<'a>(
    old: Option<&Package>,
    planned: &Planned,
    name: &str,
    origin: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    let kept = || old.and_then(telemetry::annotation).map(str::to_owned);
    let Some(facts) = &planned.facts else {
        return kept();
    };
    let vcs_ref = planned.vcs_ref.as_deref().unwrap_or_default();
    let upstream = old.and_then(|p| p.status.as_ref()?.upstream.as_ref());
    if upstream.is_some_and(|u| u.commit == facts.commit && u.vcs_ref == vcs_ref) {
        return kept();
    }
    let span = tracing::info_span!(
        parent: None,
        "package.update",
        package = name,
        commit = facts.commit,
        version = facts.version,
    );
    if upstream.is_none() {
        telemetry::set_parent(&span, origin());
    }
    telemetry::link(&span, telemetry::traceparent(&tracing::Span::current()).as_deref());
    telemetry::traceparent(&span).or_else(kept)
}

/// The `traceparent` of a report that wants `pkgbase`, directly or through
/// the Packages that depend on it.
fn origin<'a>(
    pkgbase: &str,
    wanted: &BTreeMap<String, Vec<WantedBy>>,
    base_of: &HashMap<String, &String>,
    reports: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    let mut queue = VecDeque::from([pkgbase]);
    let mut seen = HashSet::new();
    while let Some(base) = queue.pop_front() {
        if !seen.insert(base) {
            continue;
        }
        for w in wanted.get(base).into_iter().flatten() {
            match w.kind {
                WantedByKind::PackageSet => {
                    if let Some(t) = reports.get(&w.name) {
                        return Some(t);
                    }
                }
                WantedByKind::Package => queue.extend(base_of.get(&w.name).map(|b| b.as_str())),
                WantedByKind::Operator => {}
            }
        }
    }
    None
}

/// Whether the grace period of a Package unwanted since `since` is over.
fn grace_over(config: &PlannerConfig, published: bool, since: Timestamp, now: Timestamp) -> bool {
    // With nothing published there is no build to keep; the short grace only
    // keeps the build logs and attempts through a plan that flaps briefly.
    let grace = if published {
        config.unwanted_grace
    } else {
        config.unpublished_unwanted_grace
    };
    let grace = SignedDuration::try_from(grace).unwrap_or(SignedDuration::MAX);
    since.checked_add(grace).is_ok_and(|end| end <= now)
}

struct ProfileResult {
    /// The Packages the plan wants.
    packages: BTreeSet<String>,
    /// Reported name → Package name.
    targets: BTreeMap<String, String>,
}

/// The upstream refs of a VCS package's http(s) git sources, joined by `,`.
/// Sources over other protocols aren't followed (`git::ls_remote_untrusted`).
async fn vcs_ref(facts: &BaseFacts) -> anyhow::Result<String> {
    let mut refs = Vec::new();
    let followed = facts.vcs_sources.iter().filter(|s| git::is_followed_url(&s.url));
    for s in followed {
        refs.push(git::ls_remote_untrusted(&s.url, &s.git_ref).await?);
    }
    Ok(refs.join(","))
}

/// Fills the AUR caches from the Packages' `status.aur`, keeping the newest
/// read of each base, so a new process doesn't read the AUR all over again.
fn seed_aur(
    heads: &mut HashMap<String, AurHead>,
    srcinfos: &mut HashMap<(String, String), (String, Srcinfo)>,
    packages: &[Arc<Package>],
) {
    for package in packages {
        let Some(read) = package.status.as_ref().and_then(|s| s.aur.as_ref()) else {
            continue;
        };
        if package.spec.source.kind != PackageSourceKind::Aur {
            continue;
        }
        let newer = heads.get(&read.url).is_none_or(|h| h.checked < read.checked_at.0);
        if newer {
            heads.insert(
                read.url.clone(),
                AurHead {
                    last_modified: Some(read.last_modified),
                    commit: read.commit.clone(),
                    checked: read.checked_at.0,
                },
            );
        }
        let key = (read.url.clone(), read.commit.clone());
        if !srcinfos.contains_key(&key)
            && let Ok(parsed) = read.srcinfo.parse::<Srcinfo>()
        {
            srcinfos.insert(key, (read.srcinfo.clone(), parsed));
        }
    }
}

fn known_head(
    heads: &HashMap<String, AurHead>,
    url: &str,
    last_modified: Option<i64>,
    now: Timestamp,
) -> Option<AurHead> {
    let head = heads.get(url)?;
    let age = now.duration_since(head.checked);
    let unchanged = last_modified.is_none() || last_modified == head.last_modified;
    (unchanged && age >= SignedDuration::ZERO && age < RECHECK).then(|| head.clone())
}

/// The pkgnames of the wanted AUR packages among `packages`, which the
/// resolver picks over other providers of a dependency.
fn wanted_aur_pkgnames<'a>(packages: impl IntoIterator<Item = &'a Package>) -> BTreeSet<String> {
    packages
        .into_iter()
        .filter(|p| p.spec.source.kind == PackageSourceKind::Aur)
        .filter_map(|p| p.status.as_ref())
        .filter(|s| s.unwanted_since.is_none())
        .flat_map(|s| s.pkgnames.iter().cloned())
        .collect()
}

/// A name of each planned AUR base, for asking the RPC about them in one request.
fn aur_names(packages: &[Arc<Package>]) -> Vec<String> {
    let mut names = BTreeSet::new();
    for package in packages {
        if package.spec.source.kind != PackageSourceKind::Aur {
            continue;
        }
        let pkgbase = &package.spec.pkgbase;
        let debug = format!("{pkgbase}-debug");
        let pkgnames = package.status.iter().flat_map(|s| &s.pkgnames);
        // A base needn't have a package of its own name.
        let name = pkgnames.filter(|n| **n != debug).min_by_key(|n| *n != pkgbase);
        names.insert(name.unwrap_or(pkgbase).clone());
    }
    names.into_iter().collect()
}

fn ready(set: &PackageSet, ok: bool, reason: &str, message: String) -> Condition {
    let status = if ok { "True" } else { "False" };
    let old = set.status.as_ref().and_then(|s| {
        s.conditions
            .iter()
            .find(|c| c.type_ == condition::READY && c.status == status)
    });
    Condition {
        type_: condition::READY.to_owned(),
        status: status.to_owned(),
        reason: reason.to_owned(),
        message,
        last_transition_time: old.map_or_else(|| Time(Timestamp::now()), |c| c.last_transition_time.clone()),
        observed_generation: set.metadata.generation,
    }
}

fn set_failed(set: &PackageSet, reason: &str, message: String) -> PackageSetStatus {
    PackageSetStatus {
        observed_generation: set.metadata.generation,
        resolved: Vec::new(),
        unresolved: set
            .spec
            .packages
            .iter()
            .map(|p| UnresolvedPackage { name: p.name.clone() })
            .collect(),
        conditions: vec![ready(set, false, reason, message)],
    }
}

fn set_resolved(
    set: &PackageSet,
    names: &[String],
    targets: &BTreeMap<String, String>,
    profile: &str,
) -> PackageSetStatus {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    for name in names {
        match targets.get(name) {
            Some(package) => resolved.push(ResolvedPackage {
                name: name.clone(),
                package: package.clone(),
            }),
            None => unresolved.push(UnresolvedPackage { name: name.clone() }),
        }
    }
    let message = format!(
        "{} of {} packages resolved in profile {profile}",
        resolved.len(),
        names.len()
    );
    PackageSetStatus {
        observed_generation: set.metadata.generation,
        resolved,
        unresolved,
        conditions: vec![ready(set, true, "Resolved", message)],
    }
}

/// Equal apart from condition times.
fn same_set_status(a: &PackageSetStatus, b: &PackageSetStatus) -> bool {
    let strip = |s: &PackageSetStatus| {
        let mut s = s.clone();
        for c in &mut s.conditions {
            c.last_transition_time = Time(Timestamp::UNIX_EPOCH);
        }
        s
    };
    strip(a) == strip(b)
}

/// The wanted Packages this plan leaves out that build a name the AUR couldn't
/// be asked about: the name may exist, so they stay as they are, and so do the
/// Packages they depend on.
fn held_for_unchecked(
    existing: &HashMap<String, &Package>,
    unchecked: &BTreeSet<String>,
    planned: impl Fn(&str) -> bool,
) -> BTreeSet<String> {
    if unchecked.is_empty() {
        return BTreeSet::new();
    }
    let mut todo: Vec<String> = existing
        .iter()
        .filter(|(pkgbase, _)| !planned(pkgbase))
        .filter(|(pkgbase, p)| {
            let Some(status) = p.status.as_ref().filter(|s| !s.wanted_by.is_empty()) else {
                return false;
            };
            unchecked.contains(*pkgbase) || status.pkgnames.iter().any(|n| unchecked.contains(n))
        })
        .map(|(_, p)| p.name_any())
        .collect();
    let by_name: HashMap<String, &Package> = existing.values().map(|p| (p.name_any(), *p)).collect();
    let mut held = BTreeSet::new();
    while let Some(name) = todo.pop() {
        if !held.insert(name.clone()) {
            continue;
        }
        let deps = by_name
            .get(&name)
            .and_then(|p| p.status.as_ref())
            .map(|s| &s.depends_on);
        todo.extend(deps.into_iter().flatten().map(|d| d.package.clone()));
    }
    held
}

/// A stand-in `.SRCINFO` for a Package planned from a PKGBUILD whose
/// `.SRCINFO` can't be read now: its pkgbase, version and pkgnames, enough
/// for the resolver to keep it in place of the AUR package.
fn srcinfo_from_package(package: &Package) -> Option<Srcinfo> {
    let status = package.status.as_ref()?;
    let version = &status.upstream.as_ref()?.version;
    let (epoch, rest) = version.split_once(':').unwrap_or(("", version));
    let (pkgver, pkgrel) = rest.rsplit_once('-')?;
    let pkgbase = &package.spec.pkgbase;
    let debug = format!("{pkgbase}-debug");
    let mut text = format!("pkgbase = {pkgbase}\n\tpkgver = {pkgver}\n\tpkgrel = {pkgrel}\n");
    if !epoch.is_empty() {
        text.push_str(&format!("\tepoch = {epoch}\n"));
    }
    text.push_str("\tarch = any\n");
    let names: Vec<&String> = status.pkgnames.iter().filter(|n| **n != debug).collect();
    if names.is_empty() {
        return None;
    }
    for name in names {
        text.push_str(&format!("\npkgname = {name}\n"));
    }
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::schedule::tests::{package, state};

    const REPORT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn planned(p: &Package, commit: &str) -> Planned {
        let up = state(commit, "1-1");
        Planned {
            found: FoundBase {
                pkgbase: p.spec.pkgbase.clone(),
                origin: Origin::Aur,
                last_modified: None,
            },
            facts: Some(BaseFacts {
                pkgbase: p.spec.pkgbase.clone(),
                source: p.spec.source.clone(),
                commit: up.commit,
                version: up.version,
                pkgnames: Vec::new(),
                provides: Vec::new(),
                deps: Vec::new(),
                vcs_sources: Vec::new(),
            }),
            aur: None,
            vcs_ref: None,
            skipped: false,
        }
    }

    fn traced<T>(f: impl FnOnce() -> T) -> T {
        use opentelemetry::trace::TracerProvider as _;
        use tracing_subscriber::layer::SubscriberExt;
        let provider = aur_operator_telemetry::SdkTracerProvider::builder().build();
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        tracing::subscriber::with_default(subscriber, f)
    }

    fn trace_id(traceparent: &str) -> &str {
        traceparent.split('-').nth(1).unwrap()
    }

    #[test]
    fn a_new_package_continues_the_report_that_wants_it() {
        let p = package("foo", None, None);
        let t = traced(|| package_traceparent(None, &planned(&p, "a"), "p.foo", || Some(REPORT))).unwrap();
        assert_eq!(trace_id(&t), trace_id(REPORT));
        assert_ne!(t, REPORT);
    }

    #[test]
    fn an_upstream_change_starts_a_trace_and_no_change_keeps_the_old_one() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        p.metadata.annotations = Some([(TRACEPARENT_ANNOTATION.to_owned(), REPORT.to_owned())].into());
        let same = traced(|| package_traceparent(Some(&p), &planned(&p, "a"), "p.foo", || unreachable!()));
        assert_eq!(same.as_deref(), Some(REPORT));
        let new = traced(|| package_traceparent(Some(&p), &planned(&p, "b"), "p.foo", || unreachable!())).unwrap();
        assert_ne!(trace_id(&new), trace_id(REPORT));
    }

    #[test]
    fn untraced_planning_keeps_what_the_package_had() {
        let mut p = package("foo", Some(state("a", "1-1")), None);
        p.metadata.annotations = Some([(TRACEPARENT_ANNOTATION.to_owned(), REPORT.to_owned())].into());
        let kept = package_traceparent(Some(&p), &planned(&p, "b"), "p.foo", || None);
        assert_eq!(kept.as_deref(), Some(REPORT));
    }

    #[test]
    fn a_dependency_traces_back_to_the_report_through_what_needs_it() {
        let wanted: BTreeMap<String, Vec<WantedBy>> = [
            (
                "app".to_owned(),
                vec![WantedBy {
                    kind: WantedByKind::PackageSet,
                    name: "shiva".into(),
                }],
            ),
            (
                "lib".to_owned(),
                vec![WantedBy {
                    kind: WantedByKind::Package,
                    name: package_name("p", "app"),
                }],
            ),
            (
                "loner".to_owned(),
                vec![WantedBy {
                    kind: WantedByKind::Operator,
                    name: "aur-operator-reporter".into(),
                }],
            ),
        ]
        .into();
        let reports = BTreeMap::from([("shiva".to_owned(), REPORT.to_owned())]);
        let base_of = wanted.keys().map(|b| (package_name("p", b), b)).collect();
        assert_eq!(origin("lib", &wanted, &base_of, &reports), Some(REPORT));
        assert_eq!(origin("loner", &wanted, &base_of, &reports), None);
    }

    #[test]
    fn stands_in_for_an_unreadable_srcinfo_from_the_package() {
        let mut p = package("foo", Some(state("a", "1:2.0-3")), None);
        p.status.as_mut().unwrap().pkgnames = vec!["foo".into(), "foo-extra".into(), "foo-debug".into()];
        let s = srcinfo_from_package(&p).unwrap();
        assert_eq!(s.base.pkgbase, "foo");
        assert_eq!(s.base.pkgver, "2.0");
        assert_eq!(s.base.pkgrel, "3");
        assert_eq!(s.base.epoch.as_deref(), Some("1"));
        let names: Vec<&str> = s.pkgs.iter().map(|p| p.pkgname.as_str()).collect();
        assert_eq!(names, ["foo", "foo-extra"]);
        p.status.as_mut().unwrap().upstream = None;
        assert!(srcinfo_from_package(&p).is_none());
    }

    #[test]
    fn deletes_an_unpublished_package_after_the_short_grace() {
        let config = PlannerConfig {
            aur_url: String::new(),
            builtin: None,
            unwanted_grace: Duration::from_secs(14 * 86400),
            unpublished_unwanted_grace: Duration::from_secs(86400),
            scratch: PathBuf::new(),
        };
        let since = Timestamp::now();
        let after = |days: i64| since + SignedDuration::from_hours(24 * days);
        assert!(!grace_over(&config, false, since, since));
        assert!(grace_over(&config, false, since, after(1)));
        assert!(!grace_over(&config, true, since, after(1)));
        assert!(!grace_over(&config, true, since, after(13)));
        assert!(grace_over(&config, true, since, after(14)));
    }

    #[test]
    fn trusts_a_known_head_while_last_modified_holds() {
        let now = Timestamp::now();
        let url = "https://aur.archlinux.org/foo.git";
        let commit = |h: Option<AurHead>| h.map(|h| h.commit);
        let mut heads = HashMap::new();
        assert_eq!(commit(known_head(&heads, url, Some(5), now)), None);
        heads.insert(
            url.to_owned(),
            AurHead {
                last_modified: Some(5),
                commit: "a".repeat(40),
                checked: now,
            },
        );
        assert_eq!(commit(known_head(&heads, url, Some(5), now)), Some("a".repeat(40)));
        assert_eq!(commit(known_head(&heads, url, Some(6), now)), None);
        assert_eq!(
            commit(known_head(&heads, url, None, now)),
            Some("a".repeat(40)),
            "without the RPC's LastModified the read's age decides"
        );
        assert_eq!(commit(known_head(&heads, url, None, now + RECHECK)), None);
        assert_eq!(commit(known_head(&heads, url, Some(5), now + RECHECK)), None);
        assert_eq!(
            commit(known_head(&heads, url, Some(5), now - SignedDuration::from_secs(60))),
            None,
            "a read from the future isn't trusted"
        );
        let mirror = "https://mirror.example/foo.git";
        assert_eq!(commit(known_head(&heads, mirror, Some(5), now)), None);
    }

    #[test]
    fn unchecked_names_hold_only_the_packages_that_build_them() {
        let mut split = package("split", Some(state("a", "1-1")), None);
        split.status.as_mut().unwrap().pkgnames = vec!["split-qt".into(), "split-gtk".into()];
        let mut unwanted = package("riff-bin", Some(state("a", "1-1")), None);
        unwanted.status.as_mut().unwrap().wanted_by.clear();
        let depending = |pkgbase: &str, deps: &[&str]| {
            let mut p = package(pkgbase, Some(state("a", "1-1")), None);
            p.status.as_mut().unwrap().depends_on = deps
                .iter()
                .map(|d| aur_operator_api::crd::Dependency {
                    package: format!("p.{d}"),
                    requirement: (*d).to_owned(),
                })
                .collect();
            p
        };
        let packages = [
            depending("electron45", &["libnode"]),
            depending("libnode", &["libuv-git"]),
            package("libuv-git", Some(state("a", "1-1")), None),
            split,
            unwanted,
            package("lib32-ncurses-git", Some(state("a", "1-1")), None),
            package("mesa-git", Some(state("a", "1-1")), None),
        ];
        let existing: HashMap<String, &Package> = packages.iter().map(|p| (p.spec.pkgbase.clone(), p)).collect();
        let unchecked: BTreeSet<String> = [
            "electron45",
            "split-gtk",
            "riff-bin",
            "mesa-git",
            "X-ABI-XINPUT_VERSION",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let held = held_for_unchecked(&existing, &unchecked, |b| b == "mesa-git");
        let expected = ["p.electron45", "p.libnode", "p.libuv-git", "p.split"];
        assert_eq!(held, expected.into_iter().map(String::from).collect());
        assert!(held_for_unchecked(&existing, &BTreeSet::new(), |_| false).is_empty());
    }

    #[test]
    fn asks_the_rpc_for_one_name_of_each_aur_base() {
        let with_names = |pkgbase: &str, names: &[&str]| {
            let mut p = package(pkgbase, Some(state("a", "1-1")), None);
            p.status.as_mut().unwrap().pkgnames = names.iter().map(|n| (*n).to_owned()).collect();
            p
        };
        let mut local = with_names("local", &["local"]);
        local.spec.source.kind = PackageSourceKind::PackageSource;
        let mut other_profile = with_names("foo", &["foo-extra", "foo", "foo-debug"]);
        other_profile.spec.profile = "other".into();
        let packages: Vec<Arc<Package>> = [
            with_names("foo", &["foo-extra", "foo", "foo-debug"]),
            other_profile,
            with_names("split", &["split-debug", "split-qt", "split-gtk"]),
            with_names("unread", &[]),
            local,
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        assert_eq!(aur_names(&packages), ["foo", "split-qt", "unread"]);

        let mut unwanted = with_names("old", &["old"]);
        unwanted.status.as_mut().unwrap().unwanted_since = Some(Time(Timestamp::UNIX_EPOCH));
        let preferred = wanted_aur_pkgnames(packages.iter().map(|p| p.as_ref()).chain([&unwanted]));
        let expected = ["foo", "foo-debug", "foo-extra", "split-debug", "split-gtk", "split-qt"];
        assert_eq!(preferred, expected.into_iter().map(String::from).collect());
    }

    #[test]
    fn seeds_the_aur_caches_from_the_newest_read() {
        let srcinfo = "pkgbase = foo\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\n\npkgname = foo\n";
        let url = "https://aur.archlinux.org/foo.git";
        let with_read = |profile: &str, read_url: &str, commit: &str, at: &str| {
            let mut p = package("foo", Some(state(commit, "1-1")), None);
            p.spec.profile = profile.into();
            p.status.as_mut().unwrap().aur = Some(AurRead {
                last_modified: 5,
                url: read_url.into(),
                commit: commit.into(),
                checked_at: Time(at.parse().unwrap()),
                srcinfo: srcinfo.into(),
            });
            Arc::new(p)
        };
        let packages = [
            with_read("a", url, &"a".repeat(40), "2026-12-24T10:00:00Z"),
            with_read("b", url, &"b".repeat(40), "2026-12-24T12:00:00Z"),
            with_read("c", url, &"c".repeat(40), "2026-12-24T11:00:00Z"),
            with_read(
                "d",
                "https://old.example/foo.git",
                &"d".repeat(40),
                "2026-12-24T12:30:00Z",
            ),
            Arc::new(package("bar", Some(state("e", "1-1")), None)),
        ];
        let mut heads = HashMap::new();
        let mut srcinfos = HashMap::new();
        seed_aur(&mut heads, &mut srcinfos, &packages);

        let now: Timestamp = "2026-12-24T13:00:00Z".parse().unwrap();
        let head = known_head(&heads, url, Some(5), now).unwrap();
        assert_eq!(head.commit, "b".repeat(40));
        assert!(!heads.contains_key("https://aur.archlinux.org/bar.git"));
        let (text, parsed) = &srcinfos[&(url.to_owned(), "b".repeat(40))];
        assert_eq!(text, srcinfo);
        assert_eq!(parsed.base.pkgbase, "foo");
    }
}
