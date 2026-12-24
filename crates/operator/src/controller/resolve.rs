//! Dependency resolution with paru's crates: `aur-depends` on top of `alpm`
//! (the official repos' sync databases) and `raur` (the AUR RPC).
//!
//! An `alpm::Alpm` handle isn't `Send`, so one thread owns the handles (one
//! per arch, each with its own sync databases) and runs requests on a
//! current-thread runtime. Callers talk to it through [`Resolver`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use alpm::{Alpm, SigLevel};
use anyhow::{Context, anyhow};
use aur_depends::{Base, Flags, PkgbuildRepo};
use aur_operator_api::Arch;
use tokio::sync::oneshot;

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
    /// For an AUR base: its `LastModified` in the AUR RPC, which every push bumps.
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

struct State {
    db_root: PathBuf,
    mirror: String,
    aur_rpc_url: String,
    http: reqwest::Client,
    handles: HashMap<Arch, (Alpm, Instant)>,
    rt: tokio::runtime::Runtime,
}

/// A [`raur::Handle`] that remembers a failed search. aur-depends treats a
/// failed provides search as finding nothing, so a dependency only an AUR
/// package provides would come back missing.
struct CheckedRaur {
    inner: raur::Handle,
    search_error: std::sync::Mutex<Option<String>>,
}

impl CheckedRaur {
    fn new(inner: raur::Handle) -> Self {
        CheckedRaur {
            inner,
            search_error: Default::default(),
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        match self.search_error.lock().unwrap().take() {
            Some(e) => Err(anyhow!(e)),
            None => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl raur::Raur for CheckedRaur {
    type Err = raur::Error;

    async fn raw_info<S: AsRef<str> + Send + Sync>(&self, pkg_names: &[S]) -> Result<Vec<raur::Package>, raur::Error> {
        self.inner.raw_info(pkg_names).await
    }

    async fn search_by<S: AsRef<str> + Send + Sync>(
        &self,
        query: S,
        strategy: raur::SearchBy,
    ) -> Result<Vec<raur::Package>, raur::Error> {
        let query = query.as_ref();
        let result = self.inner.search_by(query, strategy).await;
        if let Err(e) = &result {
            self.search_error
                .lock()
                .unwrap()
                .get_or_insert_with(|| format!("searching the AUR by {strategy} for {query}: {e}"));
        }
        result
    }
}

impl Resolver {
    /// Starts the thread. `db_root` holds one sync database directory per
    /// arch; `mirror` is a pacman `Server` URL with `$repo` and `$arch`.
    pub fn start(db_root: PathBuf, mirror: String, aur_rpc_url: String) -> anyhow::Result<Resolver> {
        let (tx, rx) = mpsc::channel::<Job>();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        // A request without a timeout would hang the resolver thread, and planning with it.
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(120))
            .build()?;
        std::thread::Builder::new().name("resolver".into()).spawn(move || {
            let mut state = State {
                db_root,
                mirror,
                aur_rpc_url,
                http,
                handles: HashMap::new(),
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

    /// Resolves `targets` (reported pkgnames) and `deps` (dependency
    /// strings), with the PKGBUILD repos taking priority over the AUR in
    /// the order given.
    pub async fn resolve(
        &self,
        arch: Arch,
        targets: Vec<String>,
        deps: Vec<String>,
        sources: Vec<ScannedSource>,
    ) -> anyhow::Result<Resolved> {
        self.run(move |state| state.resolve(arch, &targets, &deps, &sources))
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
}

impl State {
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
    ) -> anyhow::Result<Resolved> {
        let raur = CheckedRaur::new(raur::Handle::new_with_settings(self.http.clone(), &self.aur_rpc_url));
        // Borrow the handle and the runtime separately.
        self.alpm(arch)?;
        let alpm = &self.handles[&arch].0;
        let rt = &self.rt;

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

        let mut out = Resolved::default();
        let mut seen = BTreeSet::new();
        let mut add = |actions: aur_depends::Actions<'_>, targets_round: bool, out: &mut Resolved| {
            for m in &actions.missing {
                out.missing.insert(m.dep.clone());
            }
            if targets_round {
                for pkg in actions.install.iter().filter(|p| p.target) {
                    out.official.insert(pkg.pkg.name().to_owned());
                }
            }
            for base in &actions.build {
                let pkgbase = base.package_base().to_owned();
                if targets_round {
                    let names: Vec<(String, bool)> = match base {
                        Base::Aur(b) => b.pkgs.iter().map(|p| (p.pkg.name.clone(), p.target)).collect(),
                        Base::Pkgbuild(b) => b.pkgs.iter().map(|p| (p.pkg.pkgname.clone(), p.target)).collect(),
                    };
                    for (name, target) in names {
                        if target {
                            out.targets.insert(name, pkgbase.clone());
                        }
                    }
                }
                if !seen.insert(pkgbase.clone()) {
                    continue;
                }
                let last_modified = match base {
                    Base::Aur(b) => b.pkgs.first().map(|p| p.pkg.last_modified),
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
            let resolver = aur_depends::Resolver::new(alpm, &mut cache, &raur, flags).pkgbuild_repos(repos());
            let actions = rt
                .block_on(resolver.resolve_targets(targets))
                .context("resolving the reported packages")?;
            raur.check().context("resolving the reported packages")?;
            add(actions, true, &mut out);
        }
        if !deps.is_empty() {
            let mut cache = raur::Cache::new();
            let resolver = aur_depends::Resolver::new(alpm, &mut cache, &raur, flags).pkgbuild_repos(repos());
            let none: &[String] = &[];
            let actions = rt
                .block_on(resolver.resolve_depends(deps, none))
                .context("resolving dependencies")?;
            raur.check().context("resolving dependencies")?;
            add(actions, false, &mut out);
        }
        // A missing target is reported by name; drop the ones found after all.
        out.missing.retain(|m| !out.targets.contains_key(m));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use axum::extract::{Form, State};
    use axum::routing::post;

    use super::*;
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

    /// A fake AUR RPC: `info` answers from `pkgs`, `search` finds nothing, or
    /// fails with `searches_fail`. Like the real one, it answers a request
    /// without a User-Agent with HTML.
    async fn fake_aur(pkgs: Vec<serde_json::Value>, searches_fail: bool) -> String {
        async fn rpc(
            State((pkgs, searches_fail)): State<(Arc<Vec<serde_json::Value>>, bool)>,
            headers: axum::http::HeaderMap,
            Form(form): Form<Vec<(String, String)>>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            if headers.get("user-agent").is_none() {
                return axum::response::Html("<title>Oh noes!</title>").into_response();
            }
            let is_info = form.iter().any(|(k, v)| k == "type" && v == "info");
            if !is_info && searches_fail {
                return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "try again later").into_response();
            }
            let wanted: Vec<&String> = form.iter().filter(|(k, _)| k == "arg[]").map(|(_, v)| v).collect();
            let results: Vec<&serde_json::Value> = if is_info {
                pkgs.iter()
                    .filter(|p| wanted.iter().any(|w| p["Name"] == w.as_str()))
                    .collect()
            } else {
                Vec::new()
            };
            axum::Json(serde_json::json!({
                "version": 5, "type": if is_info { "multiinfo" } else { "search" },
                "resultcount": results.len(), "results": results,
            }))
            .into_response()
        }
        let app = axum::Router::new()
            .route("/rpc/", post(rpc))
            .with_state((Arc::new(pkgs), searches_fail));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/rpc/")
    }

    fn aur_pkg(name: &str, version: &str, depends: &[&str], make_depends: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "ID": 1, "Name": name, "PackageBaseID": 1, "PackageBase": name, "Version": version,
            "NumVotes": 0, "Popularity": 0.0, "FirstSubmitted": 0, "LastModified": 1_700_000_000,
            "Depends": depends, "MakeDepends": make_depends,
        })
    }

    #[tokio::test]
    async fn resolves_aur_and_source_packages_against_the_official_repos() {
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
        let rpc = fake_aur(
            vec![
                aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo>=2"], &["cmake"]),
                aur_pkg("libfoo", "1.0-1", &["glibc"], &[]),
                aur_pkg("bar", "3-1", &["python3"], &[]),
            ],
            false,
        )
        .await;
        let dbs = tempfile::tempdir().unwrap();
        let mirror_url = format!("file://{}", mirror.path().display());
        let r = Resolver::start(dbs.path().into(), mirror_url, rpc).unwrap();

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
        let targets = ["foo-app", "bar", "pacman", "nowhere"].map(String::from).to_vec();
        let resolved = r.resolve(Arch::X86_64, targets, vec![], vec![source]).await.unwrap();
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
        let modified: BTreeMap<&str, Option<i64>> = resolved
            .bases
            .iter()
            .map(|b| (b.pkgbase.as_str(), b.last_modified))
            .collect();
        assert_eq!(modified["foo-app"], Some(1_700_000_000));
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
                ["glibc", "python3>=3", "cmake<3", "libfoo", "lib32-glibc"]
                    .map(String::from)
                    .to_vec(),
            )
            .await
            .unwrap();
        assert_eq!(official, [true, true, false, false, true]);

        // Dependency strings resolve too, e.g. a split package's own needs.
        let deps = r
            .resolve(Arch::X86_64, vec![], vec!["libfoo>=2".into(), "glibc".into()], vec![])
            .await
            .unwrap();
        // Without the source only the AUR's libfoo 1 exists, which doesn't fit.
        assert!(deps.bases.is_empty(), "{deps:#?}");
        assert_eq!(deps.missing, ["libfoo>=2".to_owned()].into());
    }

    #[tokio::test]
    async fn a_failed_provides_search_fails_the_resolution() {
        let mirror = tempfile::tempdir().unwrap();
        write_db(mirror.path(), "core", &[("glibc", "2.40-1", &[])]);
        write_db(mirror.path(), "extra", &[]);
        write_db(mirror.path(), "multilib", &[]);
        let rpc = fake_aur(vec![aur_pkg("foo-app", "1.0-1", &["glibc", "libfoo"], &[])], true).await;
        let dbs = tempfile::tempdir().unwrap();
        let mirror_url = format!("file://{}", mirror.path().display());
        let r = Resolver::start(dbs.path().into(), mirror_url, rpc).unwrap();

        let targets = r
            .resolve(Arch::X86_64, vec!["foo-app".into()], vec![], vec![])
            .await
            .unwrap_err();
        assert!(
            format!("{targets:#}").contains("searching the AUR by provides for libfoo"),
            "{targets:#}"
        );

        let deps = r
            .resolve(Arch::X86_64, vec![], vec!["libfoo".into()], vec![])
            .await
            .unwrap_err();
        assert!(
            format!("{deps:#}").contains("searching the AUR by provides for libfoo"),
            "{deps:#}"
        );
    }
}
