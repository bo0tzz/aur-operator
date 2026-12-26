//! Dependency resolution with paru's crates: `aur-depends` on top of `alpm`
//! (the official repos' sync databases) and `raur`'s interface to the AUR,
//! answered from the AUR's metadata archive and, for what it lacks, the RPC.
//!
//! An `alpm::Alpm` handle isn't `Send`, so one thread owns the handles (one
//! per arch, each with its own sync databases) and runs requests on a
//! current-thread runtime. Callers talk to it through [`Resolver`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use alpm::{Alpm, SigLevel};
use anyhow::{Context, anyhow};
use aur_depends::{Base, Flags, PkgbuildRepo};
use aur_operator_api::Arch;
use tokio::sync::oneshot;

use super::archive::{self, Archive, Fetched, dep_name};
use super::aur::BackingOff;
use super::metrics::Metrics;
use super::rpc::AurRpc;
use super::sources::ScannedSource;

/// The official repos the controller and the builders use for `arch`.
pub fn official_repos(arch: Arch) -> &'static [&'static str] {
    match arch {
        Arch::X86_64 => &["core", "extra", "multilib"],
        Arch::Aarch64 => &["core", "extra"],
    }
}

/// How old the sync databases may get before a request refreshes them.
const DB_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Where a resolved pkgbase comes from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Aur,
    /// A PKGBUILD repo: the source's name and the pkgbase's directory in it.
    Source {
        source: String,
        path: String,
    },
}

/// A pkgbase the resolution needs built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundBase {
    pub pkgbase: String,
    pub origin: Origin,
    /// For an AUR base: its `LastModified` in the AUR RPC, which every push
    /// bumps. None when the RPC didn't say in this round: the archive's value
    /// can be a day old.
    pub last_modified: Option<i64>,
}

/// The result of one resolution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    /// Every pkgbase to build, targets and dependencies, in aur-depends' build order.
    pub bases: Vec<FoundBase>,
    /// Target pkgname → the pkgbase that builds it.
    pub targets: BTreeMap<String, String>,
    /// Targets found in the official repos: not ours to build.
    pub official: BTreeSet<String>,
    /// Targets and dependencies found nowhere.
    pub missing: BTreeSet<String>,
    /// Names the archive lacks that the RPC couldn't be asked about in this
    /// resolution: they count as not found, but may exist.
    pub unchecked: BTreeSet<String>,
}

type Job = Box<dyn FnOnce(&mut State) + Send>;

/// A handle to the resolver thread.
#[derive(Clone)]
pub struct Resolver {
    tx: mpsc::Sender<Job>,
}

/// The AUR answers requests without a User-Agent with a bot challenge page.
const USER_AGENT: &str = concat!(
    "aur-operator/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bo0tzz/aur-operator)"
);

/// How long the copy of the archive serves before the AUR is asked for a newer one.
const ARCHIVE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// A name the archive lacked and the RPC had or couldn't be asked about may be
/// in a newer copy: then it is refreshed sooner, but not more often than this.
const ARCHIVE_MIN_AGE: Duration = Duration::from_secs(60 * 60);
/// How long a name the RPC didn't have isn't asked about again.
const NOT_FOUND_FOR: Duration = Duration::from_secs(6 * 60 * 60);

pub struct ResolverConfig {
    /// Holds one sync database directory per arch.
    pub db_root: PathBuf,
    /// A pacman `Server` URL with `$repo` and `$arch`.
    pub mirror: String,
    pub aur_rpc_url: String,
    /// None: every question goes to the RPC.
    pub aur_archive_url: Option<String>,
    /// Where the copy of the AUR's metadata archive is kept.
    pub archive_dir: PathBuf,
    /// The least time between two RPC requests.
    pub rpc_spacing: Duration,
}

struct State {
    db_root: PathBuf,
    mirror: String,
    aur_archive_url: Option<String>,
    archive_dir: PathBuf,
    /// When the AUR last served the archive or said the copy is current.
    archive_checked: Option<Instant>,
    http: reqwest::Client,
    metrics: Metrics,
    handles: HashMap<Arch, (Alpm, Instant)>,
    aur: Aur,
    in_round: bool,
    rt: tokio::runtime::Runtime,
}

#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
struct AurError(anyhow::Error);

/// The AUR as aur-depends sees it: the metadata archive, and the RPC for the
/// names the archive lacks. Without an archive every question goes to the RPC.
struct Aur {
    rpc: AurRpc,
    /// Parsed for a round, and dropped after it.
    archive: Option<Arc<Archive>>,
    memo: Arc<Mutex<Memo>>,
}

#[derive(Default)]
struct Memo {
    /// pkgbase → `LastModified`, from this round's RPC answers.
    fresh: HashMap<String, i64>,
    /// This round's RPC answers, by name. They are newer than the archive.
    answers: HashMap<String, raur::Package>,
    /// The RPC failed a request this round: it isn't asked again until the next.
    rpc_failed: bool,
    /// aur-depends treats a failed provides search as finding nothing, so a
    /// dependency only an AUR package provides would come back missing.
    search_error: Option<String>,
    /// Names the RPC didn't have, and when it said so.
    not_found: HashMap<String, Instant>,
    /// The RPC had a name the archive lacks, or couldn't say: a newer copy
    /// may have it.
    archive_behind: bool,
    /// Names the archive lacks that the RPC gave no answer about, in the
    /// resolution that is running.
    unchecked: BTreeSet<String>,
}

impl Aur {
    fn begin_round(&self) {
        let mut memo = self.memo.lock().unwrap();
        memo.fresh.clear();
        memo.answers.clear();
        memo.rpc_failed = false;
        memo.search_error = None;
        memo.not_found.retain(|_, at| at.elapsed() < NOT_FOUND_FOR);
    }

    fn check(&self) -> anyhow::Result<()> {
        match self.memo.lock().unwrap().search_error.take() {
            Some(e) => Err(anyhow!(e)),
            None => Ok(()),
        }
    }

    fn last_modified(&self, pkgbase: &str) -> Option<i64> {
        self.memo.lock().unwrap().fresh.get(pkgbase).copied()
    }

    /// aur-depends' choice between AUR packages that provide a dependency.
    /// Without one it takes whichever its hash set yields first, which can
    /// differ from round to round.
    fn provider_choice(&self, preferred: BTreeSet<String>) -> impl Fn(&str, &[&str]) -> usize + 'static {
        let archive = self.archive.clone();
        let memo = self.memo.clone();
        move |_, pkgs| {
            let memo = memo.lock().unwrap();
            let votes = |name: &str| match memo.answers.get(name) {
                Some(pkg) => pkg.num_votes,
                None => archive.as_ref().and_then(|a| a.info(name)).map_or(0, |p| p.num_votes),
            };
            pick_provider(pkgs, &preferred, votes)
        }
    }

    /// Asks the RPC about `names` and keeps what it says for the round.
    async fn ask(&self, names: &[&str]) -> anyhow::Result<Vec<raur::Package>> {
        if self.memo.lock().unwrap().rpc_failed {
            anyhow::bail!("the AUR RPC failed earlier in this round");
        }
        let result = self.rpc.info(names).await;
        let mut memo = self.memo.lock().unwrap();
        match result {
            Ok(found) => {
                let now = Instant::now();
                for name in names {
                    if !found.iter().any(|p| p.name == *name) {
                        memo.not_found.insert((*name).to_owned(), now);
                    }
                }
                for pkg in &found {
                    memo.not_found.remove(&pkg.name);
                    memo.fresh.insert(pkg.package_base.clone(), pkg.last_modified);
                    memo.answers.insert(pkg.name.clone(), pkg.clone());
                }
                Ok(found)
            }
            Err(e) => {
                memo.rpc_failed = true;
                Err(e)
            }
        }
    }
}

#[async_trait::async_trait]
impl raur::Raur for Aur {
    type Err = AurError;

    async fn raw_info<S: AsRef<str> + Send + Sync>(&self, pkg_names: &[S]) -> Result<Vec<raur::Package>, AurError> {
        let mut found = Vec::new();
        let mut unknown = Vec::new();
        {
            let memo = self.memo.lock().unwrap();
            // aur-depends also asks about unmet dependencies as they are
            // written, such as `foo>=2`: no package has such a name.
            let names = pkg_names.iter().map(AsRef::as_ref).filter(|n| dep_name(n) == *n);
            for name in names {
                if let Some(pkg) = memo.answers.get(name) {
                    found.push(pkg.clone());
                } else if let Some(pkg) = self.archive.as_ref().and_then(|a| a.info(name)) {
                    found.push(pkg);
                } else if !memo.not_found.contains_key(name) {
                    unknown.push(name);
                }
            }
        }
        if unknown.is_empty() {
            return Ok(found);
        }
        match self.ask(&unknown).await {
            Ok(answers) => {
                if self.archive.is_some() && !answers.is_empty() {
                    self.memo.lock().unwrap().archive_behind = true;
                }
                found.extend(answers);
            }
            // With an archive, what it lacks counts as not found for this round.
            Err(e) if self.archive.is_some() => {
                tracing::debug!(names = ?unknown, "not in the archive, and the RPC gave no answer: {e:#}");
                let mut memo = self.memo.lock().unwrap();
                memo.unchecked.extend(unknown.iter().map(|n| (*n).to_owned()));
                memo.archive_behind = true;
            }
            Err(e) => {
                return Err(AurError(
                    e.context("there is no copy of the AUR's metadata archive, and its RPC failed"),
                ));
            }
        }
        Ok(found)
    }

    async fn search_by<S: AsRef<str> + Send + Sync>(
        &self,
        query: S,
        strategy: raur::SearchBy,
    ) -> Result<Vec<raur::Package>, AurError> {
        let query = query.as_ref();
        if let (Some(archive), raur::SearchBy::Provides) = (&self.archive, strategy) {
            let memo = self.memo.lock().unwrap();
            let mut found = archive.providers(query);
            found.retain(|pkg| !memo.answers.contains_key(&pkg.name));
            let provides =
                |pkg: &&raur::Package| pkg.name == query || pkg.provides.iter().any(|p| dep_name(p) == query);
            found.extend(memo.answers.values().filter(provides).cloned());
            return Ok(found);
        }
        let failed = self.memo.lock().unwrap().rpc_failed;
        let result = match failed {
            true => Err(anyhow!("the AUR RPC failed earlier in this round")),
            false => self.rpc.search(query, strategy).await,
        };
        result.map_err(|e| {
            let mut memo = self.memo.lock().unwrap();
            memo.rpc_failed = true;
            memo.search_error
                .get_or_insert_with(|| format!("searching the AUR by {strategy} for {query}: {e:#}"));
            AurError(e)
        })
    }
}

/// The first of `pkgs` that is `preferred`, else the one with the most votes,
/// else the first.
fn pick_provider(pkgs: &[&str], preferred: &BTreeSet<String>, votes: impl Fn(&str) -> u32) -> usize {
    if let Some(i) = pkgs.iter().position(|p| preferred.contains(*p)) {
        return i;
    }
    pkgs.iter()
        .enumerate()
        .min_by_key(|(_, p)| std::cmp::Reverse(votes(p)))
        .map_or(0, |(i, _)| i)
}

fn archive_refresh_due(age: Option<Duration>, behind: bool) -> bool {
    match age {
        None => true,
        Some(age) => age >= ARCHIVE_MAX_AGE || (behind && age >= ARCHIVE_MIN_AGE),
    }
}

impl Resolver {
    pub fn start(config: ResolverConfig, metrics: Metrics) -> anyhow::Result<Resolver> {
        let (tx, rx) = mpsc::channel::<Job>();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        // A request without a timeout would hang the resolver thread, and planning with it.
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(120))
            .build()?;
        std::thread::Builder::new().name("resolver".into()).spawn(move || {
            let rpc = AurRpc::new(http.clone(), config.aur_rpc_url, config.rpc_spacing, metrics.clone());
            let mut state = State {
                db_root: config.db_root,
                mirror: config.mirror,
                aur_archive_url: config.aur_archive_url,
                archive_dir: config.archive_dir,
                archive_checked: None,
                http,
                metrics,
                handles: HashMap::new(),
                aur: Aur {
                    rpc,
                    archive: None,
                    memo: Default::default(),
                },
                in_round: false,
                rt,
            };
            for job in rx {
                job(&mut state);
            }
        })?;
        Ok(Resolver { tx })
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Box::new(move |state| {
                let _ = reply.send(f(state));
            }))
            .map_err(|_| anyhow!("the resolver thread is gone"))?;
        rx.await.map_err(|_| anyhow!("the resolver thread dropped a request"))?
    }

    /// Starts a planning round: brings the AUR's metadata archive up to date
    /// and into memory, and asks the RPC once about `own`, the names of the
    /// AUR packages already planned, for their bases' current `LastModified`.
    /// Neither failing stops the round.
    pub async fn begin_round(&self, own: Vec<String>) -> anyhow::Result<()> {
        self.run(move |state| {
            state.begin_round(&own);
            Ok(())
        })
        .await
    }

    /// Ends the round: the archive leaves memory until the next one.
    pub async fn end_round(&self) -> anyhow::Result<()> {
        self.run(|state| {
            state.end_round();
            Ok(())
        })
        .await
    }

    /// Resolves `targets` (reported pkgnames) and `deps` (dependency
    /// strings), with the PKGBUILD repos taking priority over the AUR in
    /// the order given. Where several AUR packages provide a dependency, one
    /// in `preferred` or `targets` is picked over the others.
    pub async fn resolve(
        &self,
        arch: Arch,
        targets: Vec<String>,
        deps: Vec<String>,
        sources: Vec<ScannedSource>,
        preferred: BTreeSet<String>,
    ) -> anyhow::Result<Resolved> {
        self.run(move |state| state.resolve(arch, &targets, &deps, &sources, &preferred))
            .await
    }

    /// For each dependency string: is it satisfied by an official repo package?
    pub async fn official(&self, arch: Arch, deps: Vec<String>) -> anyhow::Result<Vec<bool>> {
        self.run(move |state| {
            let alpm = state.alpm(arch)?;
            let dbs = alpm.syncdbs();
            Ok(deps.iter().map(|d| dbs.find_satisfier(d.as_str()).is_some()).collect())
        })
        .await
    }

    /// For each need name: the versions of the official `provides` entries
    /// and the official package with that name.
    pub async fn official_versions(
        &self,
        arch: Arch,
        names: BTreeSet<String>,
    ) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
        self.run(move |state| {
            let alpm = state.alpm(arch)?;
            let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
            if names.is_empty() {
                return Ok(out);
            }
            for db in alpm.syncdbs() {
                for pkg in db.pkgs() {
                    if names.contains(pkg.name()) {
                        out.entry(pkg.name().to_owned())
                            .or_default()
                            .push(pkg.version().to_string());
                    }
                    for provide in pkg.provides() {
                        if let Some(version) = provide.version()
                            && names.contains(provide.name())
                        {
                            out.entry(provide.name().to_owned())
                                .or_default()
                                .push(version.to_string());
                        }
                    }
                }
            }
            Ok(out)
        })
        .await
    }
}

impl State {
    fn begin_round(&mut self, own: &[String]) {
        self.aur.archive = None;
        self.aur.archive = match self.refresh_archive() {
            Some(downloaded) => Some(downloaded),
            None if self.aur_archive_url.is_none() => None,
            None => Archive::open(&self.archive_dir).unwrap_or_else(|e| {
                tracing::warn!("the copy of the AUR's metadata archive is unusable, dropping it: {e:#}");
                archive::discard(&self.archive_dir);
                self.archive_checked = None;
                None
            }),
        }
        .map(Arc::new);
        let packages = self.aur.archive.as_deref().map(Archive::len);
        tracing::debug!(packages, "read the AUR's metadata archive");
        self.aur.begin_round();
        self.in_round = true;
        if own.is_empty() {
            return;
        }
        let names: Vec<&str> = own.iter().map(String::as_str).collect();
        if let Err(e) = self.rt.block_on(self.aur.ask(&names)) {
            let planning = match self.aur.archive {
                Some(_) => "planning from the archive, without the bases' LastModified",
                None => "and there is no copy of the archive",
            };
            // The gate warned when the pause began.
            if e.is::<BackingOff>() {
                tracing::debug!("the AUR RPC is paused, {planning}: {e:#}");
            } else {
                tracing::warn!("the AUR RPC failed, {planning}: {e:#}");
            }
        }
    }

    fn end_round(&mut self) {
        self.aur.archive = None;
        self.in_round = false;
    }

    /// Asks the AUR for a newer archive when the copy is due for it. The
    /// archive when one was downloaded: the copy on disk is then the same.
    fn refresh_archive(&mut self) -> Option<Archive> {
        let url = self.aur_archive_url.as_ref()?;
        let behind = self.aur.memo.lock().unwrap().archive_behind;
        if !archive_refresh_due(self.archive_checked.map(|at| at.elapsed()), behind) {
            return None;
        }
        let started = Instant::now();
        let fetched = self.rt.block_on(archive::fetch(&self.http, url, &self.archive_dir));
        let fetched = match fetched {
            Ok(fetched) => fetched,
            Err(e) => {
                self.metrics.archive_fetch("error", started.elapsed());
                tracing::warn!("fetching the AUR's metadata archive failed: {e:#}");
                return None;
            }
        };
        self.archive_checked = Some(Instant::now());
        self.aur.memo.lock().unwrap().archive_behind = false;
        match fetched {
            Fetched::Downloaded(archive) => {
                self.metrics.archive_fetch("downloaded", started.elapsed());
                Some(archive)
            }
            Fetched::NotModified => {
                self.metrics.archive_fetch("not_modified", started.elapsed());
                None
            }
        }
    }

    /// The handle for `arch`, with sync databases no older than [`DB_MAX_AGE`].
    fn alpm(&mut self, arch: Arch) -> anyhow::Result<&Alpm> {
        let stale = self
            .handles
            .get(&arch)
            .is_none_or(|(_, refreshed)| refreshed.elapsed() > DB_MAX_AGE);
        if stale {
            match self.open(arch) {
                Ok(alpm) => {
                    self.handles.insert(arch, (alpm, Instant::now()));
                }
                // Stale databases beat none: keep resolving with the old ones.
                Err(e) if self.handles.contains_key(&arch) => {
                    tracing::warn!(%arch, "refreshing the sync databases failed, using the old ones: {e:#}");
                    if let Some(h) = self.handles.get_mut(&arch) {
                        h.1 = Instant::now();
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(&self.handles[&arch].0)
    }

    fn open(&self, arch: Arch) -> anyhow::Result<Alpm> {
        let db_path = self.db_root.join(arch.pacman());
        std::fs::create_dir_all(db_path.join("local")).with_context(|| format!("creating {}", db_path.display()))?;
        let db_path = db_path.to_str().context("db path is not UTF-8")?;
        let mut alpm = Alpm::new("/", db_path).context("creating an alpm handle")?;
        alpm.set_log_cb((), |level, msg, _| {
            let msg = msg.trim_end();
            if level.contains(alpm::LogLevel::ERROR) {
                tracing::error!(target: "alpm", "{msg}");
            } else if level.contains(alpm::LogLevel::WARNING) {
                tracing::warn!(target: "alpm", "{msg}");
            } else {
                tracing::debug!(target: "alpm", "{msg}");
            }
        });
        alpm.add_architecture(arch.pacman())?;
        // The databases only steer resolution; the builder checks every package it installs.
        for repo in official_repos(arch) {
            let db = alpm.register_syncdb_mut(*repo, SigLevel::NONE)?;
            let server = self.mirror.replace("$repo", repo).replace("$arch", arch.pacman());
            db.add_server(server)?;
        }
        alpm.syncdbs_mut()
            .update(false)
            .context("downloading the sync databases")?;
        Ok(alpm)
    }

    fn resolve(
        &mut self,
        arch: Arch,
        targets: &[String],
        deps: &[String],
        sources: &[ScannedSource],
        preferred: &BTreeSet<String>,
    ) -> anyhow::Result<Resolved> {
        if !self.in_round {
            self.begin_round(&[]);
        }
        // Borrow the handle, the AUR and the runtime separately.
        self.alpm(arch)?;
        let alpm = &self.handles[&arch].0;
        let raur = &self.aur;
        let rt = &self.rt;
        raur.memo.lock().unwrap().unchecked.clear();

        let repos = || -> Vec<PkgbuildRepo<'_>> {
            sources
                .iter()
                .map(|s| PkgbuildRepo {
                    name: &s.spec.name,
                    pkgs: s.pkgbuilds.iter().map(|p| &p.srcinfo).collect(),
                })
                .collect()
        };
        let paths: HashMap<(&str, &str), &str> = sources
            .iter()
            .flat_map(|s| {
                s.pkgbuilds
                    .iter()
                    .map(move |p| ((s.spec.name.as_str(), p.srcinfo.base.pkgbase.as_str()), p.path.as_str()))
            })
            .collect();
        // Reported names are exact pkgnames: don't swap one for a provider.
        let flags = Flags::new() & !Flags::TARGET_PROVIDES;
        let preferred: BTreeSet<String> = preferred.iter().chain(targets).cloned().collect();
        let requested: BTreeSet<&str> = targets.iter().map(String::as_str).collect();

        let mut out = Resolved::default();
        let mut seen = BTreeSet::new();
        let mut add = |actions: aur_depends::Actions<'_>, targets_round: bool, out: &mut Resolved| {
            for m in &actions.missing {
                out.missing.insert(m.dep.clone());
            }
            if targets_round {
                for pkg in actions.install.iter().filter(|p| requested.contains(p.pkg.name())) {
                    out.official.insert(pkg.pkg.name().to_owned());
                }
            }
            for base in &actions.build {
                let pkgbase = base.package_base().to_owned();
                if targets_round {
                    let names: Vec<&str> = match base {
                        Base::Aur(b) => b.pkgs.iter().map(|p| p.pkg.name.as_str()).collect(),
                        Base::Pkgbuild(b) => b.pkgs.iter().map(|p| p.pkg.pkgname.as_str()).collect(),
                    };
                    // aur-depends leaves `target` unset on a target that an
                    // earlier target already pulled in as a provider.
                    for name in names.into_iter().filter(|n| requested.contains(n)) {
                        out.targets.insert(name.to_owned(), pkgbase.clone());
                    }
                }
                if !seen.insert(pkgbase.clone()) {
                    continue;
                }
                let last_modified = match base {
                    Base::Aur(_) => raur.last_modified(&pkgbase),
                    Base::Pkgbuild(_) => None,
                };
                let origin = match base {
                    Base::Aur(_) => Origin::Aur,
                    Base::Pkgbuild(b) => Origin::Source {
                        source: b.repo.clone(),
                        path: paths
                            .get(&(b.repo.as_str(), pkgbase.as_str()))
                            .map(|p| (*p).to_owned())
                            .unwrap_or_default(),
                    },
                };
                out.bases.push(FoundBase {
                    pkgbase,
                    origin,
                    last_modified,
                });
            }
        };

        if !targets.is_empty() {
            let mut cache = raur::Cache::new();
            let resolver = aur_depends::Resolver::new(alpm, &mut cache, raur, flags)
                .pkgbuild_repos(repos())
                .provider_callback(raur.provider_choice(preferred.clone()));
            let actions = rt
                .block_on(resolver.resolve_targets(targets))
                .context("resolving the reported packages")?;
            raur.check().context("resolving the reported packages")?;
            add(actions, true, &mut out);
        }
        if !deps.is_empty() {
            let mut cache = raur::Cache::new();
            let resolver = aur_depends::Resolver::new(alpm, &mut cache, raur, flags)
                .pkgbuild_repos(repos())
                .provider_callback(raur.provider_choice(preferred.clone()));
            let none: &[String] = &[];
            let actions = rt
                .block_on(resolver.resolve_depends(deps, none))
                .context("resolving dependencies")?;
            raur.check().context("resolving dependencies")?;
            add(actions, false, &mut out);
        }
        // A missing target is reported by name; drop the ones found after all.
        out.missing.retain(|m| !out.targets.contains_key(m));
        out.unchecked = std::mem::take(&mut raur.memo.lock().unwrap().unchecked);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::controller::archive::tests::FakeArchive;
    use crate::controller::rpc::tests::{FakeRpc, aur_pkg, serve};
    use crate::controller::sources::{FoundPkgbuild, SourceSpec};

    /// A sync database with one package per `(name, version, provides)`.
    fn write_db(dir: &Path, repo: &str, pkgs: &[(&str, &str, &[&str])]) {
        let file = std::fs::File::create(dir.join(format!("{repo}.db"))).unwrap();
        let mut tar = tar::Builder::new(file);
        for (name, version, provides) in pkgs {
            let mut desc = format!(
                "%FILENAME%\n{name}-{version}-x86_64.pkg.tar.zst\n\n%NAME%\n{name}\n\n%BASE%\n{name}\n\n\
                 %VERSION%\n{version}\n\n%ARCH%\nx86_64\n\n"
            );
            if !provides.is_empty() {
                desc.push_str(&format!("%PROVIDES%\n{}\n\n", provides.join("\n")));
            }
            let mut header = tar::Header::new_gnu();
            header.set_size(desc.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, format!("{name}-{version}/desc"), desc.as_bytes())
                .unwrap();
        }
        tar.finish().unwrap();
    }

    /// A fake AUR and mirror, and the directories of a controller.
    struct Bench {
        rpc: Arc<FakeRpc>,
        archive: Arc<FakeArchive>,
        aur_url: String,
        mirror: tempfile::TempDir,
        state: tempfile::TempDir,
        with_archive: bool,
    }

    impl Bench {
        async fn new(archived: &[serde_json::Value], rpc: FakeRpc) -> Bench {
            let mirror = tempfile::tempdir().unwrap();
            write_db(
                mirror.path(),
                "core",
                &[("glibc", "2.40-1", &[]), ("pacman", "7.1.0-1", &[])],
            );
            write_db(
                mirror.path(),
                "extra",
                &[("cmake", "3.31-1", &[]), ("python", "3.13.1-1", &["python3=3.13.1"])],
            );
            write_db(mirror.path(), "multilib", &[("lib32-glibc", "2.40-1", &[])]);
            let rpc = Arc::new(rpc);
            let archive = FakeArchive::new(archived);
            let aur_url = serve(rpc.router().merge(archive.router())).await;
            Bench {
                rpc,
                archive,
                aur_url,
                mirror,
                state: tempfile::tempdir().unwrap(),
                with_archive: true,
            }
        }

        /// A resolver as a new controller process starts it.
        fn resolver(&self) -> (Resolver, Metrics) {
            let metrics = Metrics::default();
            let config = ResolverConfig {
                db_root: self.state.path().join("sync"),
                mirror: format!("file://{}", self.mirror.path().display()),
                aur_rpc_url: format!("{}/rpc/", self.aur_url),
                aur_archive_url: self
                    .with_archive
                    .then(|| format!("{}/packages-meta-ext-v1.json.gz", self.aur_url)),
                archive_dir: self.state.path().join("aur-archive"),
                rpc_spacing: Duration::ZERO,
            };
            (Resolver::start(config, metrics.clone()).unwrap(), metrics)
        }
    }

    fn with_provides(mut pkg: serde_json::Value, provides: &[&str]) -> serde_json::Value {
        pkg["Provides"] = serde_json::json!(provides);
        pkg
    }

    fn modified(mut pkg: serde_json::Value, last_modified: i64) -> serde_json::Value {
        pkg["LastModified"] = last_modified.into();
        pkg
    }

    fn pkgbases(resolved: &Resolved) -> Vec<&str> {
        let mut bases: Vec<&str> = resolved.bases.iter().map(|b| b.pkgbase.as_str()).collect();
        bases.sort_unstable();
        bases
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[tokio::test]
    async fn resolves_aur_and_source_packages_against_the_official_repos() {
        let foo_app = aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo>=2"], &["cmake"]);
        let bench = Bench::new(
            &[
                foo_app.clone(),
                aur_pkg("libfoo", "1.0-1", &["glibc"], &[]),
                aur_pkg("bar", "3-1", &["python3"], &[]),
            ],
            FakeRpc {
                pkgs: vec![modified(foo_app, 1_800_000_000)],
                ..Default::default()
            },
        )
        .await;
        let (r, _) = bench.resolver();

        // libfoo 2 comes from a PackageSource and masks the AUR's libfoo 1.
        let srcinfo: srcinfo::Srcinfo =
            "pkgbase = libfoo\n\tpkgver = 2.0\n\tpkgrel = 1\n\tarch = x86_64\n\tdepends = glibc\n\npkgname = libfoo\n"
                .parse()
                .unwrap();
        let source = ScannedSource {
            spec: SourceSpec {
                name: "mine".into(),
                url: "https://example.com/pkgbuilds.git".into(),
                git_ref: "main".into(),
                path: String::new(),
                depth: 3,
                priority: 0,
            },
            commit: "c".repeat(40),
            pkgbuilds: vec![FoundPkgbuild {
                path: "libs/libfoo".into(),
                srcinfo,
                stale: false,
            }],
            broken: vec![],
        };
        r.begin_round(strings(&["foo-app"])).await.unwrap();
        let targets = strings(&["foo-app", "bar", "pacman", "nowhere"]);
        let resolved = r
            .resolve(Arch::X86_64, targets, vec![], vec![source], BTreeSet::new())
            .await
            .unwrap();
        let bases: BTreeMap<&str, &Origin> = resolved.bases.iter().map(|b| (b.pkgbase.as_str(), &b.origin)).collect();
        assert_eq!(bases.len(), 3, "{resolved:#?}");
        assert_eq!(bases["foo-app"], &Origin::Aur);
        assert_eq!(bases["bar"], &Origin::Aur);
        assert_eq!(
            bases["libfoo"],
            &Origin::Source {
                source: "mine".into(),
                path: "libs/libfoo".into()
            }
        );
        // LastModified is what the RPC said this round, not what the archive has.
        let modified: BTreeMap<&str, Option<i64>> = resolved
            .bases
            .iter()
            .map(|b| (b.pkgbase.as_str(), b.last_modified))
            .collect();
        assert_eq!(modified["foo-app"], Some(1_800_000_000));
        assert_eq!(modified["bar"], None);
        assert_eq!(modified["libfoo"], None);
        // Dependencies come before what needs them.
        let pos = |b: &str| resolved.bases.iter().position(|x| x.pkgbase == b).unwrap();
        assert!(pos("libfoo") < pos("foo-app"));
        assert_eq!(resolved.targets.get("foo-app").map(String::as_str), Some("foo-app"));
        assert!(!resolved.targets.contains_key("libfoo"));
        assert_eq!(resolved.official, ["pacman".to_owned()].into());
        assert_eq!(resolved.missing, ["nowhere".to_owned()].into());

        let official = r
            .official(
                Arch::X86_64,
                strings(&["glibc", "python3>=3", "cmake<3", "libfoo", "lib32-glibc"]),
            )
            .await
            .unwrap();
        assert_eq!(official, [true, true, false, false, true]);

        // Dependency strings resolve too, e.g. a split package's own needs.
        let deps = r
            .resolve(
                Arch::X86_64,
                vec![],
                strings(&["libfoo>=2", "glibc"]),
                vec![],
                BTreeSet::new(),
            )
            .await
            .unwrap();
        // Without the source only the AUR's libfoo 1 exists, which doesn't fit.
        assert!(deps.bases.is_empty(), "{deps:#?}");
        assert_eq!(deps.missing, ["libfoo>=2".to_owned()].into());
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn asks_the_rpc_only_for_names_the_archive_lacks() {
        let bench = Bench::new(
            &[
                aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo>=2", "newlib"], &[]),
                with_provides(aur_pkg("libfoo-git", "r5-1", &["glibc"], &[]), &["libfoo=2.1"]),
            ],
            FakeRpc {
                // Published after the archive was made.
                pkgs: vec![aur_pkg("newlib", "0.1-1", &["glibc"], &[])],
                ..Default::default()
            },
        )
        .await;
        let (r, metrics) = bench.resolver();

        r.begin_round(vec![]).await.unwrap();
        let targets = strings(&["foo-app", "nowhere"]);
        let resolved = r
            .resolve(Arch::X86_64, targets.clone(), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app", "libfoo-git", "newlib"]);
        assert_eq!(resolved.missing, ["nowhere".to_owned()].into());
        assert!(resolved.unchecked.is_empty(), "{resolved:#?}");
        let newlib = resolved.bases.iter().find(|b| b.pkgbase == "newlib").unwrap();
        assert_eq!(newlib.last_modified, Some(1_700_000_000));
        // One request for the target and one for the dependencies; the
        // provider of libfoo comes from the archive, without a search.
        assert_eq!(
            bench.rpc.asked(),
            [strings(&["nowhere"]), strings(&["libfoo", "newlib"])]
        );
        assert_eq!(bench.rpc.requests(), 2);

        // Within the round an answer is kept.
        let again = r
            .resolve(
                Arch::X86_64,
                vec![],
                strings(&["newlib", "libfoo"]),
                vec![],
                BTreeSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(pkgbases(&again), ["libfoo-git", "newlib"]);
        assert_eq!(bench.rpc.requests(), 2);
        r.end_round().await.unwrap();

        // The next round remembers what the RPC didn't have, and asks again
        // only about what it had.
        r.begin_round(vec![]).await.unwrap();
        let resolved = r
            .resolve(Arch::X86_64, targets, vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app", "libfoo-git", "newlib"]);
        assert_eq!(resolved.missing, ["nowhere".to_owned()].into());
        assert_eq!(bench.rpc.asked()[2..], [strings(&["newlib"])]);
        r.end_round().await.unwrap();
        // The copy is too new to fetch again, though it is behind.
        assert_eq!((bench.archive.downloads(), bench.archive.not_modified()), (1, 0));

        // A new process finds the copy on disk and only checks that it is current.
        let (restarted, restarted_metrics) = bench.resolver();
        restarted.begin_round(vec![]).await.unwrap();
        let resolved = restarted
            .resolve(Arch::X86_64, strings(&["libfoo-git"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["libfoo-git"]);
        assert_eq!((bench.archive.downloads(), bench.archive.not_modified()), (1, 1));
        let text = metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_archive_fetches_total{result="downloaded"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"aur_operator_aur_rpc_requests_total{kind="info",result="ok"} 3"#),
            "{text}"
        );
        let text = restarted_metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_archive_fetches_total{result="not_modified"} 1"#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn of_several_providers_one_already_wanted_is_picked_else_the_most_voted() {
        let server = |name: &str, abi: &str, votes: u32| {
            let mut pkg = with_provides(aur_pkg(name, "21-1", &["glibc"], &[]), &[abi]);
            pkg["NumVotes"] = votes.into();
            pkg
        };
        let bench = Bench::new(
            &[
                aur_pkg("driver-git", "1-1", &["glibc"], &["X-ABI=24.4"]),
                server("server-patched", "X-ABI=24.4", 2),
                server("server-git", "X-ABI=24.4", 50),
                server("server-tearfree", "X-ABI=24.4", 1),
                server("server-new", "X-ABI=26.0", 900),
            ],
            FakeRpc::default(),
        )
        .await;
        let (r, _) = bench.resolver();

        for _ in 0..5 {
            r.begin_round(vec![]).await.unwrap();
            let resolved = r
                .resolve(Arch::X86_64, strings(&["driver-git"]), vec![], vec![], BTreeSet::new())
                .await
                .unwrap();
            assert_eq!(pkgbases(&resolved), ["driver-git", "server-git"]);

            let resolved = r
                .resolve(
                    Arch::X86_64,
                    strings(&["driver-git", "server-tearfree"]),
                    vec![],
                    vec![],
                    BTreeSet::new(),
                )
                .await
                .unwrap();
            assert_eq!(pkgbases(&resolved), ["driver-git", "server-tearfree"]);

            let preferred = ["server-patched".to_owned()].into();
            let resolved = r
                .resolve(Arch::X86_64, vec![], strings(&["X-ABI=24.4"]), vec![], preferred)
                .await
                .unwrap();
            assert_eq!(pkgbases(&resolved), ["server-patched"]);
            r.end_round().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_target_another_target_pulls_in_as_a_provider_stays_a_target() {
        let bench = Bench::new(
            &[
                aur_pkg("app", "1-1", &["glibc", "java-runtime=21", "python3"], &[]),
                with_provides(aur_pkg("jdk-21-bin", "21-1", &["glibc"], &[]), &["java-runtime=21"]),
            ],
            FakeRpc::default(),
        )
        .await;
        let (r, _) = bench.resolver();

        r.begin_round(vec![]).await.unwrap();
        let resolved = r
            .resolve(
                Arch::X86_64,
                strings(&["app", "jdk-21-bin", "python"]),
                vec![],
                vec![],
                BTreeSet::new(),
            )
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["app", "jdk-21-bin"]);
        assert_eq!(resolved.targets.get("app").map(String::as_str), Some("app"));
        assert_eq!(
            resolved.targets.get("jdk-21-bin").map(String::as_str),
            Some("jdk-21-bin"),
            "{resolved:#?}"
        );
        assert_eq!(resolved.official, ["python".to_owned()].into());
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn a_provides_search_goes_by_what_the_rpc_said_this_round() {
        let libfoo_git = aur_pkg("libfoo-git", "r5-1", &["glibc"], &[]);
        let libbar_git = aur_pkg("libbar-git", "r5-1", &["glibc"], &[]);
        let bench = Bench::new(
            &[
                aur_pkg("foo-app", "1.0-1", &["libfoo", "libbar>=2"], &[]),
                with_provides(libfoo_git.clone(), &["libfoo"]),
                with_provides(libbar_git.clone(), &["libbar=1"]),
            ],
            FakeRpc {
                // Since the archive was made, one stopped providing libfoo
                // and the other went on to libbar 2.
                pkgs: vec![libfoo_git, with_provides(libbar_git, &["libbar=2"])],
                ..Default::default()
            },
        )
        .await;
        let (r, _) = bench.resolver();
        r.begin_round(strings(&["libfoo-git", "libbar-git"])).await.unwrap();
        let resolved = r
            .resolve(Arch::X86_64, strings(&["foo-app"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app", "libbar-git"]);
        assert_eq!(resolved.missing, ["libfoo".to_owned()].into());
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn a_round_while_the_rpc_is_rate_limited_plans_from_the_archive() {
        let bench = Bench::new(
            &[
                aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo"], &[]),
                aur_pkg("libfoo", "1.0-1", &["glibc"], &[]),
            ],
            FakeRpc {
                pkgs: vec![aur_pkg("newpkg", "1-1", &[], &[])],
                ..Default::default()
            },
        )
        .await;
        bench.rpc.rate_limited.store(true, Ordering::SeqCst);
        let (r, metrics) = bench.resolver();

        for _round in 0..2 {
            r.begin_round(strings(&["foo-app"])).await.unwrap();
            let targets = strings(&["foo-app", "newpkg"]);
            let resolved = r
                .resolve(Arch::X86_64, targets, vec![], vec![], BTreeSet::new())
                .await
                .unwrap();
            assert_eq!(pkgbases(&resolved), ["foo-app", "libfoo"]);
            assert!(
                resolved.bases.iter().all(|b| b.last_modified.is_none()),
                "{resolved:#?}"
            );
            assert_eq!(resolved.missing, ["newpkg".to_owned()].into());
            assert_eq!(resolved.unchecked, ["newpkg".to_owned()].into());
            // Another resolution, e.g. another profile's, has its own.
            let other = r
                .resolve(Arch::X86_64, strings(&["libfoo"]), vec![], vec![], BTreeSet::new())
                .await
                .unwrap();
            assert!(other.unchecked.is_empty(), "{other:#?}");
            r.end_round().await.unwrap();
        }
        // The 429 of the first round's request is the only one sent.
        assert_eq!(bench.rpc.requests(), 1);
        let text = metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_rpc_requests_total{kind="info",result="rate_limited"} 1"#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn dependencies_the_archive_lacks_while_the_rpc_is_rate_limited_dont_drop_what_needs_them() {
        let bench = Bench::new(
            &[
                aur_pkg("xf86-input-foo-git", "1-1", &["X-ABI-XINPUT_VERSION", "libfoo"], &[]),
                aur_pkg("libfoo", "1.0-1", &["glibc", "libwpe-1.0.so"], &[]),
            ],
            FakeRpc::default(),
        )
        .await;
        bench.rpc.rate_limited.store(true, Ordering::SeqCst);
        let (r, _) = bench.resolver();

        r.begin_round(strings(&["xf86-input-foo-git"])).await.unwrap();
        let targets = strings(&["xf86-input-foo-git", "paru-debug"]);
        let resolved = r
            .resolve(Arch::X86_64, targets, vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["libfoo", "xf86-input-foo-git"]);
        assert_eq!(resolved.targets["xf86-input-foo-git"], "xf86-input-foo-git");
        let lacking = strings(&["X-ABI-XINPUT_VERSION", "libwpe-1.0.so", "paru-debug"]);
        assert_eq!(resolved.missing, lacking.iter().cloned().collect());
        assert_eq!(resolved.unchecked, lacking.into_iter().collect());
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn a_name_the_rpc_couldnt_be_asked_about_is_asked_about_in_the_next_round() {
        let bench = Bench::new(
            &[aur_pkg("foo-app", "1.0-1", &["glibc"], &[])],
            FakeRpc {
                pkgs: vec![aur_pkg("newpkg", "1-1", &[], &[])],
                ..Default::default()
            },
        )
        .await;
        bench.rpc.fails.store(true, Ordering::SeqCst);
        let (r, _) = bench.resolver();

        r.begin_round(strings(&["foo-app"])).await.unwrap();
        let targets = strings(&["foo-app", "newpkg"]);
        let resolved = r
            .resolve(Arch::X86_64, targets.clone(), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app"]);
        assert_eq!(resolved.missing, ["newpkg".to_owned()].into());
        r.end_round().await.unwrap();
        // After a failure the RPC isn't asked again in the same round.
        assert_eq!(bench.rpc.requests(), 1);

        bench.rpc.fails.store(false, Ordering::SeqCst);
        r.begin_round(strings(&["foo-app"])).await.unwrap();
        let resolved = r
            .resolve(Arch::X86_64, targets, vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app", "newpkg"]);
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn without_a_copy_of_the_archive_the_rpc_answers() {
        let foo_app = aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo"], &[]);
        let bench = Bench::new(
            std::slice::from_ref(&foo_app),
            FakeRpc {
                pkgs: vec![foo_app.clone(), aur_pkg("libfoo", "1.0-1", &["glibc"], &[])],
                ..Default::default()
            },
        )
        .await;
        bench.archive.fails.store(true, Ordering::SeqCst);
        let (r, metrics) = bench.resolver();

        r.begin_round(vec![]).await.unwrap();
        let resolved = r
            .resolve(Arch::X86_64, strings(&["foo-app"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app", "libfoo"]);
        r.end_round().await.unwrap();
        let text = metrics.encode();
        assert!(
            text.contains(r#"aur_operator_aur_archive_fetches_total{result="error"} 1"#),
            "{text}"
        );

        // With neither, the round fails.
        bench.rpc.fails.store(true, Ordering::SeqCst);
        r.begin_round(vec![]).await.unwrap();
        let failed = r
            .resolve(Arch::X86_64, strings(&["foo-app"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap_err();
        assert!(
            format!("{failed:#}").contains("there is no copy of the AUR's metadata archive"),
            "{failed:#}"
        );
        r.end_round().await.unwrap();

        // The archive is fetched as soon as the AUR serves it again.
        bench.archive.fails.store(false, Ordering::SeqCst);
        r.begin_round(vec![]).await.unwrap();
        let resolved = r
            .resolve(Arch::X86_64, strings(&["foo-app"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(pkgbases(&resolved), ["foo-app"]);
        assert_eq!(resolved.missing, ["libfoo".to_owned()].into());
        r.end_round().await.unwrap();
    }

    #[tokio::test]
    async fn without_an_archive_url_the_rpc_answers() {
        let mut bench = Bench::new(
            &[aur_pkg("foo-app", "9-1", &["glibc"], &[])],
            FakeRpc {
                pkgs: vec![aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo"], &[])],
                ..Default::default()
            },
        )
        .await;
        bench.with_archive = false;
        let (r, metrics) = bench.resolver();
        let resolved = r
            .resolve(Arch::X86_64, strings(&["foo-app"]), vec![], vec![], BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(resolved.missing, ["libfoo".to_owned()].into());
        assert_eq!(bench.archive.downloads(), 0);
        assert!(!metrics.encode().contains("aur_archive_fetches_total{"));
    }

    #[tokio::test]
    async fn without_the_archive_a_failed_provides_search_fails_the_resolution() {
        let bench = Bench::new(
            &[],
            FakeRpc {
                pkgs: vec![aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo"], &[])],
                searches_fail: true,
                ..Default::default()
            },
        )
        .await;
        bench.archive.fails.store(true, Ordering::SeqCst);
        let (r, _) = bench.resolver();

        let targets = r
            .resolve(Arch::X86_64, vec!["foo-app".into()], vec![], vec![], BTreeSet::new())
            .await
            .unwrap_err();
        assert!(
            format!("{targets:#}").contains("searching the AUR by provides for libfoo"),
            "{targets:#}"
        );

        let deps = r
            .resolve(Arch::X86_64, vec![], vec!["libfoo".into()], vec![], BTreeSet::new())
            .await
            .unwrap_err();
        assert!(
            format!("{deps:#}").contains("searching the AUR by provides for libfoo"),
            "{deps:#}"
        );
    }

    #[test]
    fn refreshes_the_archive_daily_or_hourly_when_it_is_behind() {
        let hours = |h: u64| Some(Duration::from_secs(h * 60 * 60));
        assert!(archive_refresh_due(None, false));
        assert!(!archive_refresh_due(hours(23), false));
        assert!(archive_refresh_due(hours(24), false));
        assert!(!archive_refresh_due(Some(Duration::from_secs(59 * 60)), true));
        assert!(archive_refresh_due(hours(1), true));
    }
}
