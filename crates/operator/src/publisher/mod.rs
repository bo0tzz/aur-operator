//! The publisher (`docs/design.md` § 4): receives builds from builder pods,
//! checks and signs them, runs `repo-add`, and serves the repo.

pub mod auth;
pub mod cluster;
pub mod http;
pub mod lock;
pub mod metrics;
pub mod needs;
pub mod pkginfo;
pub mod signing_key;
pub mod store;
pub mod tools;
pub mod vercmp;

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::Instrument;

use anyhow::Context;
use aur_operator_api::crd::{
    Artifact, Condition, PUBLISHER_FINALIZER, Package, PackageBuild, PackageBuildStatus, PackageStatus, Phase,
    Published, Time, UpstreamState, condition,
};
use futures_util::{Stream, StreamExt};
use k8s_openapi::jiff::Timestamp;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use self::auth::Uploader;
use self::cluster::{Cluster, WriteError};
use self::lock::{LeaseLost, RepoLock};
use self::metrics::PublisherMetrics;
use self::needs::Needs;
use self::pkginfo::{PKGEXT, PkgInfo, split_file_name};
use self::store::{Store, remove_if_exists, safe_segment};
use self::tools::RepoTools;
use self::vercmp::{vercmp, with_pkgrel};

/// pkgbase suffixes of VCS packages, whose version is set by `pkgver()` at
/// build time. The same list as paru's default `--develsuffixes`.
pub const VCS_SUFFIXES: &[&str] = &["-git", "-cvs", "-svn", "-bzr", "-darcs", "-always", "-hg", "-fossil"];

/// The ConfigMap holding the repo's public key (`key.asc`), which the
/// controller mounts into builder pods so they trust the repo.
pub const REPO_KEY_CONFIG_MAP: &str = "aur-operator-repo-key";

pub fn is_vcs(pkgbase: &str) -> bool {
    VCS_SUFFIXES.iter().any(|s| pkgbase.ends_with(s))
}

/// The body of `POST /api/v1/builds/{build}/finish`.
#[derive(Clone, Debug, Deserialize)]
pub struct FinishRequest {
    pub result: BuildResult,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildResult {
    Succeeded,
    Failed,
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("invalid file name {0:?}")]
    BadName(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// The build's output fails a check; the build is marked Failed.
    #[error("{0}")]
    Rejected(String),
    /// The upload may no longer commit (checked again under the lock).
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Checking the upload's authorization failed, e.g. the API server is
    /// unreachable; the build may retry.
    #[error("authorization check failed: {0:#}")]
    Unavailable(anyhow::Error),
    /// Another replica may be writing the repo now; the build may retry.
    #[error(transparent)]
    LeaseLost(#[from] LeaseLost),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

fn reject(msg: impl Into<String>) -> PublishError {
    PublishError::Rejected(msg.into())
}

struct Publication {
    artifacts: Vec<Artifact>,
    version: String,
    previous_files: Vec<String>,
    needs: Needs,
}

pub struct Config {
    /// The namespace of the operator, its builds and their pods.
    pub namespace: String,
    /// The public base URL, for the setup page. Without it, the request's Host is used.
    pub base_url: Option<String>,
    /// The signing key's fingerprint, for the setup page.
    pub fingerprint: String,
}

pub struct Publisher<C, T> {
    pub cluster: C,
    pub tools: T,
    pub store: Store,
    pub config: Config,
    pub metrics: PublisherMetrics,
    lock: RepoLock,
}

/// A checked package, ready to move into the repo.
struct Checked {
    staged: PathBuf,
    info: PkgInfo,
    file: String,
    digest: String,
    size: u64,
}

impl<C: Cluster, T: RepoTools> Publisher<C, T> {
    pub fn new(cluster: C, tools: T, store: Store, config: Config, lock: RepoLock) -> Self {
        Publisher {
            cluster,
            tools,
            store,
            config,
            metrics: PublisherMetrics::default(),
            lock,
        }
    }

    /// Stages one uploaded file for the uploader's pod. Discards whatever
    /// earlier pods of the same build staged.
    pub async fn put_file<S, E>(&self, up: &Uploader, name: &str, body: S) -> Result<(), UploadError>
    where
        S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
        E: Into<axum::BoxError>,
    {
        if !safe_segment(name) {
            return Err(UploadError::BadName(name.to_owned()));
        }
        let build = build_name(&up.build);
        let build_dir = self.store.staging_build_dir(build);
        discard_other_pods(&build_dir, &up.pod_uid).await?;
        let dir = self.store.staging_dir(build, &up.pod_uid);
        tokio::fs::create_dir_all(&dir)
            .await
            .context("creating staging directory")?;
        write_stream(&dir.join(name), body).await
    }

    /// Stores the build log, replacing an earlier upload of it, and keeps the
    /// last [`store::LOGS_PER_PACKAGE`] logs of the Package.
    pub async fn put_log<S, E>(&self, up: &Uploader, body: S) -> Result<(), UploadError>
    where
        S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
        E: Into<axum::BoxError>,
    {
        let package = &up.build.spec.package;
        let dir = self.store.log_dir(package);
        tokio::fs::create_dir_all(&dir)
            .await
            .context("creating log directory")?;
        write_stream(&self.store.log_path(package, build_name(&up.build)), body).await?;
        self.store.prune_logs(package).await.context("pruning logs")?;
        Ok(())
    }

    /// The path of a build's log. Builds are named `{package}.{n}`.
    pub fn log_path(&self, build: &str) -> Option<PathBuf> {
        let (package, n) = build.rsplit_once('.')?;
        (safe_segment(build) && n.bytes().all(|c| c.is_ascii_digit())).then(|| self.store.log_path(package, build))
    }

    /// Handles `finish`: publishes a succeeded build, or records a failed one.
    /// Either way the staged files are dropped.
    pub async fn finish(&self, up: &Uploader, req: FinishRequest) -> Result<Vec<Artifact>, PublishError> {
        let build_failed = matches!(req.result, BuildResult::Failed);
        let span = tracing::info_span!(
            "publish",
            build = build_name(&up.build),
            package = up.build.spec.package,
            result = ?req.result,
            otel.status_code = tracing::field::Empty,
        );
        let result = self.finish_build(up, req).instrument(span.clone()).await;
        let label = match &result {
            Ok(_) if build_failed => "failed",
            Ok(_) => "published",
            Err(PublishError::Rejected(_)) => "rejected",
            Err(PublishError::Forbidden(_) | PublishError::Unavailable(_) | PublishError::LeaseLost(_)) => "retry",
            Err(PublishError::Internal(_)) => "error",
        };
        if matches!(label, "rejected" | "error") {
            span.record("otel.status_code", "ERROR");
        }
        self.metrics.finish(&up.build.spec.profile, label);
        result
    }

    async fn finish_build(&self, up: &Uploader, req: FinishRequest) -> Result<Vec<Artifact>, PublishError> {
        let build = build_name(&up.build).to_owned();
        tracing::info!(build, pod = up.pod_name, result = ?req.result, files = ?req.files, "finish");
        // One finish at a time, and only for a build that is still Running
        // with this pod as its newest: an earlier finish may have committed.
        let _guard = self.lock.lock().await;
        let up = self.reauthorize(up).await?;
        let uid = up.build.metadata.uid.clone().unwrap_or_default();
        let frozen = self.store.publishing_dir(&build, &up.pod_uid);
        let result = match req.result {
            BuildResult::Failed => {
                let message = if req.message.is_empty() {
                    "build failed".to_owned()
                } else {
                    req.message.clone()
                };
                self.record_failure(&build, &uid, &message).await?;
                Ok(Vec::new())
            }
            BuildResult::Succeeded => match self.committed(&up).await? {
                // A retry after the Package was written but the build wasn't.
                Some(artifacts) => {
                    self.record_build_success(&build, &uid, &artifacts).await?;
                    Ok(artifacts)
                }
                None => match self.publish(&up, &frozen, &req.files).await {
                    Ok(publication) => {
                        let artifacts = publication.artifacts.clone();
                        self.record_success(&up.build, publication).await?;
                        Ok(artifacts)
                    }
                    // Not this build's fault: leave it and every upload for a
                    // retry or for the replacement pod.
                    Err(
                        e @ (PublishError::Forbidden(_) | PublishError::Unavailable(_) | PublishError::LeaseLost(_)),
                    ) => {
                        return Err(e);
                    }
                    Err(e) => {
                        let message = match &e {
                            PublishError::Rejected(m) => format!("rejected: {m}"),
                            e => format!("publishing failed: {e:#}"),
                        };
                        if let Err(re) = self.record_failure(&build, &uid, &message).await {
                            tracing::warn!(build, "recording the failure: {re:#}");
                        }
                        Err(e)
                    }
                },
            },
        };
        for dir in [
            self.store.staging_build_dir(&build),
            self.store.publishing_build_dir(&build),
        ] {
            if let Err(e) = tokio::fs::remove_dir_all(&dir).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(build, "removing {}: {e}", dir.display());
            }
        }
        result
    }

    async fn reauthorize(&self, up: &Uploader) -> Result<Uploader, PublishError> {
        auth::authorize(&self.cluster, &self.config.namespace, &up.token, build_name(&up.build))
            .await
            .map_err(|e| match e {
                auth::AuthError::Internal(e) => PublishError::Unavailable(e),
                e => PublishError::Forbidden(e.to_string()),
            })
    }

    /// The artifacts, when the Package already records this build as published.
    async fn committed(&self, up: &Uploader) -> anyhow::Result<Option<Vec<Artifact>>> {
        let published = self
            .cluster
            .package(&up.build.spec.package)
            .await?
            .and_then(|p| p.status)
            .and_then(|s| s.published);
        Ok(published
            .filter(|p| p.build == build_name(&up.build))
            .map(|p| p.artifacts))
    }

    /// Checks the staged files, moves them into the repo, signs them and runs
    /// repo-add.
    async fn publish(&self, up: &Uploader, frozen: &Path, files: &[String]) -> Result<Publication, PublishError> {
        let spec = &up.build.spec;
        if files.is_empty() {
            return Err(reject("the build reported no files"));
        }
        let Some(package) = self.cluster.package(&spec.package).await? else {
            return Err(reject(format!("Package {} is gone", spec.package)));
        };
        if package.metadata.deletion_timestamp.is_some() {
            return Err(reject(format!("Package {} is being deleted", spec.package)));
        }
        let previous = package.status.and_then(|s| s.published);
        let published_version = previous
            .as_ref()
            .filter(|_| is_vcs(&spec.pkgbase))
            .map(|p| p.state.version.clone());
        let previous_files: Vec<String> = previous
            .iter()
            .flat_map(|p| &p.artifacts)
            .map(|a| a.file.clone())
            .collect();

        // Take the uploads away from the upload path first, so a concurrent
        // PUT can't change a file between its check and its signature.
        let staging = frozen;
        if let Some(parent) = frozen.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .context("creating publishing directory")?;
        }
        // After an interrupted finish (e.g. a restart), the uploads are still
        // in `frozen`; newer uploads in staging replace them.
        let upload_dir = self.store.staging_dir(build_name(&up.build), &up.pod_uid);
        if tokio::fs::try_exists(&upload_dir).await.unwrap_or(false) {
            remove_dir_if_exists(frozen)
                .await
                .context("replacing earlier uploads")?;
            tokio::fs::rename(&upload_dir, frozen)
                .await
                .context("taking the uploads")?;
        } else if !tokio::fs::try_exists(frozen).await.unwrap_or(false) {
            return Err(reject("nothing was uploaded"));
        }
        let checked = self
            .metrics
            .timed(
                "check",
                self.check_uploads(up, staging, files, published_version.as_deref()),
            )
            .await?;

        let paths: Vec<PathBuf> = checked.iter().map(|c| c.staged.clone()).collect();
        let needs =
            tokio::task::spawn_blocking(move || Needs::read(&paths.iter().map(PathBuf::as_path).collect::<Vec<_>>()))
                .await
                .context("reading what the packages need")?
                .map_err(|e| reject(format!("reading the packages' files: {e}")))?;

        let arch = spec.arch.pacman();
        let dir = self.store.repo_dir(&spec.profile, arch);
        tokio::fs::create_dir_all(&dir)
            .await
            .context("creating repo directory")?;
        let mut is_new = Vec::new();
        for c in &checked {
            let target = dir.join(&c.file);
            let new = match self.store.digest(&target).await {
                Ok((digest, _)) if digest == c.digest => false,
                Ok(_) => {
                    return Err(reject(format!(
                        "{} is already published with different content; rebuilding a published version needs a new pkgrel",
                        c.file
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => return Err(anyhow::Error::from(e).context("hashing published file").into()),
            };
            is_new.push(new);
        }

        self.hold_package(&spec.package).await?;
        let targets: Vec<PathBuf> = checked.iter().map(|c| dir.join(&c.file)).collect();
        let result: Result<(), PublishError> = async {
            self.install(&checked, &targets, &is_new).await?;
            // Hashing and signing can take minutes; the pod or build may have
            // changed since finish was authorized.
            self.reauthorize(up).await?;
            self.lock.check()?;
            self.metrics
                .timed(
                    "repo_add",
                    self.tools.repo_add(&self.store.db_path(&spec.profile, arch), &targets),
                )
                .await
                .context("updating the repo database")?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            // Leave the repo as it was: the database never saw these files.
            for (target, new) in targets.iter().zip(&is_new) {
                if self.lock.check().is_err() {
                    break;
                }
                if *new {
                    let _ = remove_if_exists(target).await;
                    if self.lock.check().is_err() {
                        break;
                    }
                    let _ = remove_if_exists(&sig_path(target)).await;
                }
            }
            return Err(e);
        }

        let current: Vec<String> = checked.iter().map(|c| c.file.clone()).collect();
        let names: Vec<&str> = checked.iter().map(|c| c.info.pkgname.as_str()).collect();
        let may_write = || self.lock.check().is_ok();
        match self
            .store
            .prune(&dir, &names, &current, &previous_files, may_write)
            .await
        {
            Ok(deleted) if !deleted.is_empty() => tracing::info!(?deleted, "pruned old packages"),
            Ok(_) => {}
            Err(e) => tracing::warn!("pruning {}: {e}", dir.display()),
        }
        // Only a file the last database listed is worth keeping for hosts; a
        // file pruning kept for want of one may be an interrupted publish's.
        let kept = previous_files.into_iter().filter(|f| !current.contains(f)).collect();

        let artifacts = checked
            .iter()
            .map(|c| Artifact {
                url: Store::artifact_url(&spec.profile, arch, &c.file),
                file: c.file.clone(),
                digest: c.digest.clone(),
                size: c.size,
            })
            .collect();
        // Every package of a pkgbase shares its version; prefer the one named
        // after the pkgbase.
        let version = checked
            .iter()
            .find(|c| c.info.pkgname == spec.pkgbase)
            .unwrap_or(&checked[0])
            .info
            .pkgver
            .clone();
        Ok(Publication {
            artifacts,
            version,
            previous_files: kept,
            needs,
        })
    }

    async fn check_uploads(
        &self,
        up: &Uploader,
        staging: &Path,
        files: &[String],
        published_version: Option<&str>,
    ) -> Result<Vec<Checked>, PublishError> {
        let mut checked = Vec::new();
        let mut seen = HashSet::new();
        for name in files {
            if !safe_segment(name) || !seen.insert(name) {
                return Err(reject(format!("invalid or repeated file name {name:?}")));
            }
            let staged = staging.join(name);
            if !tokio::fs::try_exists(&staged).await.unwrap_or(false) {
                return Err(reject(format!("{name} was not uploaded")));
            }
            let path = staged.clone();
            let info = tokio::task::spawn_blocking(move || PkgInfo::read(&path))
                .await
                .context("reading .PKGINFO")?
                .map_err(|e| reject(format!("{name}: {e}")))?;
            check_package(&up.build, published_version, &info).map_err(|e| reject(format!("{name}: {e}")))?;
            let (digest, size) = self.store.digest(&staged).await.context("hashing upload")?;
            checked.push(Checked {
                file: info.file_name(),
                staged,
                info,
                digest,
                size,
            });
        }
        let mut pkgnames = HashSet::new();
        for c in &checked {
            if !pkgnames.insert(c.info.pkgname.as_str()) {
                return Err(reject(format!("more than one package named {}", c.info.pkgname)));
            }
        }
        Ok(checked)
    }

    /// Moves new files into the repo and signs any without a signature.
    async fn install(&self, checked: &[Checked], targets: &[PathBuf], is_new: &[bool]) -> Result<(), PublishError> {
        for ((c, target), new) in checked.iter().zip(targets).zip(is_new) {
            if *new {
                self.lock.check()?;
                // A link, not a move: until the result is recorded, a retried
                // finish needs the uploads.
                tokio::fs::hard_link(&c.staged, target)
                    .await
                    .with_context(|| format!("adding {} to the repo", c.file))?;
            }
            if *new || !tokio::fs::try_exists(sig_path(target)).await.unwrap_or(false) {
                self.lock.check()?;
                self.metrics
                    .timed("sign", self.tools.sign(target))
                    .await
                    .with_context(|| format!("signing {}", c.file))?;
            }
        }
        Ok(())
    }

    async fn record_success(&self, build: &PackageBuild, publication: Publication) -> anyhow::Result<()> {
        let name = build_name(build);
        let now = Time(Timestamp::now());
        let Publication {
            artifacts,
            version,
            previous_files,
            needs,
        } = publication;
        // A non-VCS publication records the upstream version it was built
        // for, which differs from the built one by the rebuild's pkgrel.
        let version = if is_vcs(&build.spec.pkgbase) {
            version
        } else {
            build.spec.version.clone()
        };
        let published = Published {
            state: UpstreamState {
                commit: build.spec.source.commit.clone(),
                version,
                vcs_ref: build.spec.vcs_ref.clone(),
            },
            build: name.to_owned(),
            at: now.clone(),
            artifacts: artifacts.clone(),
            previous_files: Some(previous_files),
            pkgrel: build.spec.pkgrel.clone(),
            needs: needs.needs.into_iter().collect(),
            provides: needs.provides.into_iter().collect(),
            stale_needs: build.spec.stale_needs.clone(),
            rebuild_request: build.spec.rebuild_request.clone(),
        };
        // The Package first: a build that shows Succeeded must be published.
        self.update_package(&build.spec.package, |s| {
            s.published = Some(published.clone());
            s.conditions.retain(|c| c.type_ != condition::ARTIFACT_MISSING);
        })
        .await
        .context("recording the published state")?;
        self.record_build_success(name, build.metadata.uid.as_deref().unwrap_or_default(), &artifacts)
            .await
    }

    async fn record_build_success(&self, name: &str, uid: &str, artifacts: &[Artifact]) -> anyhow::Result<()> {
        let now = Time(Timestamp::now());
        self.update_build(name, uid, |s| {
            s.phase = Phase::Succeeded;
            s.artifacts = artifacts.to_vec();
            s.finished_at = Some(now.clone());
            s.message.clear();
            s.log_url.get_or_insert_with(|| log_url(name));
        })
        .await
        .context("recording the build result")
    }

    async fn record_failure(&self, build: &str, uid: &str, message: &str) -> anyhow::Result<()> {
        let now = Time(Timestamp::now());
        self.update_build(build, uid, |s| {
            s.phase = Phase::Failed;
            s.finished_at = Some(now.clone());
            s.message = message.to_owned();
            s.log_url.get_or_insert_with(|| log_url(build));
        })
        .await
    }

    /// Updates a build's status, but only the build with this UID and only
    /// while it is Running: the result of a build is written once.
    async fn update_build(&self, name: &str, uid: &str, f: impl Fn(&mut PackageBuildStatus)) -> anyhow::Result<()> {
        for _ in 0..5 {
            let Some(mut build) = self.cluster.build(name).await? else {
                anyhow::bail!("build {name} is gone");
            };
            if build.metadata.uid.as_deref() != Some(uid) {
                anyhow::bail!("build {name} was replaced");
            }
            let phase = build.status.as_ref().map(|s| s.phase).unwrap_or_default();
            if phase != Phase::Running {
                anyhow::bail!("build {name} is already {phase:?}");
            }
            f(build.status.get_or_insert_default());
            match self.cluster.replace_build_status(&build).await {
                Ok(()) => return Ok(()),
                Err(WriteError::Conflict) => continue,
                Err(WriteError::Other(e)) => return Err(e),
            }
        }
        anyhow::bail!("build {name} kept changing")
    }

    async fn update_package(&self, name: &str, f: impl Fn(&mut PackageStatus)) -> anyhow::Result<()> {
        for _ in 0..5 {
            let Some(mut package) = self.cluster.package(name).await? else {
                anyhow::bail!("package {name} is gone");
            };
            f(package.status.get_or_insert_default());
            match self.cluster.replace_package_status(&package).await {
                Ok(()) => return Ok(()),
                Err(WriteError::Conflict) => continue,
                Err(WriteError::Other(e)) => return Err(e),
            }
        }
        anyhow::bail!("package {name} kept changing")
    }

    /// Adds the publisher's finalizer, unless the Package is gone or being
    /// deleted: then nothing of it may be published.
    async fn hold_package(&self, name: &str) -> Result<(), PublishError> {
        for _ in 0..5 {
            let Some(mut package) = self.cluster.package(name).await? else {
                return Err(reject(format!("Package {name} is gone")));
            };
            if package.metadata.deletion_timestamp.is_some() {
                return Err(reject(format!("Package {name} is being deleted")));
            }
            if has_finalizer(&package) {
                return Ok(());
            }
            package
                .metadata
                .finalizers
                .get_or_insert_default()
                .push(PUBLISHER_FINALIZER.to_owned());
            match self.cluster.replace_package_finalizers(&package).await {
                Ok(()) => return Ok(()),
                Err(WriteError::Conflict) => continue,
                Err(WriteError::Other(e)) => return Err(e.context("adding the publisher's finalizer").into()),
            }
        }
        Err(anyhow::anyhow!("package {name} kept changing").into())
    }

    async fn release_package(&self, name: &str) -> anyhow::Result<()> {
        for _ in 0..5 {
            let Some(mut package) = self.cluster.package(name).await? else {
                return Ok(());
            };
            if !has_finalizer(&package) {
                return Ok(());
            }
            if let Some(f) = package.metadata.finalizers.as_mut() {
                f.retain(|f| f != PUBLISHER_FINALIZER);
            }
            match self.cluster.replace_package_finalizers(&package).await {
                Ok(()) => return Ok(()),
                Err(WriteError::Conflict) => continue,
                Err(WriteError::Other(e)) => return Err(e),
            }
        }
        anyhow::bail!("package {name} kept changing")
    }

    /// Drops the files of each deleted Package from the repo, then removes the
    /// publisher's finalizer so the deletion completes. Also adds the finalizer
    /// to published Packages that lack it.
    pub async fn drop_deleted(&self) -> anyhow::Result<()> {
        if !self.cluster.packages().await?.iter().any(needs_finalizer_work) {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        let packages = self.cluster.packages().await?;
        for package in packages.iter().filter(|p| needs_finalizer_work(p)) {
            let name = package.metadata.name.as_deref().unwrap_or_default();
            let result = if package.metadata.deletion_timestamp.is_none() {
                self.hold_package(name).await.map_err(anyhow::Error::from)
            } else {
                match self.drop_files(package, &packages).await {
                    Ok(()) => self.release_package(name).await,
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = result {
                tracing::warn!(package = name, "{e:#}");
            }
        }
        Ok(())
    }

    /// In each database of the Package's profile, `repo-remove`s the pkgnames
    /// it lists under the Package's pkgbase, then deletes every package file
    /// whose `.PKGINFO` names that pkgbase, with its signature. The files are
    /// matched by their own pkgbase so that a run interrupted after
    /// `repo-remove` still finds them. Files another Package publishes stay.
    async fn drop_files(&self, package: &Package, all: &[Package]) -> anyhow::Result<()> {
        let profile = &package.spec.profile;
        let pkgbase = &package.spec.pkgbase;
        if !safe_segment(profile) {
            anyhow::bail!("invalid profile name {profile:?}");
        }
        let others: HashSet<&str> = all
            .iter()
            .filter(|p| {
                p.metadata.deletion_timestamp.is_none()
                    && p.metadata.name != package.metadata.name
                    && p.spec.profile == *profile
            })
            .flat_map(published_files)
            .collect();
        let mut arches = match tokio::fs::read_dir(self.store.repo_root().join(profile)).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        while let Some(arch) = arches.next_entry().await? {
            let Some(arch) = arch.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let db = self.store.db_path(profile, &arch);
            let listed = self
                .tools
                .db_pkgnames(&db, pkgbase)
                .await
                .with_context(|| format!("reading the {profile}/{arch} database"))?;
            if !listed.is_empty() {
                self.lock.check()?;
                self.tools
                    .repo_remove(&db, &listed)
                    .await
                    .with_context(|| format!("removing {} from the {profile}/{arch} database", listed.join(", ")))?;
            }
            let mut files = tokio::fs::read_dir(self.store.repo_dir(profile, &arch)).await?;
            let mut deleted = Vec::new();
            while let Some(e) = files.next_entry().await? {
                let Some(file) = e.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !file.ends_with(PKGEXT) || others.contains(file.as_str()) {
                    continue;
                }
                let path = e.path();
                let info = tokio::task::spawn_blocking(move || PkgInfo::read(&path))
                    .await
                    .context("reading .PKGINFO")?;
                match info {
                    Ok(info) if info.pkgbase == *pkgbase => {}
                    Ok(_) => continue,
                    Err(_) if published_files(package).any(|f| f == file) => {}
                    Err(err) => {
                        tracing::warn!(file, "reading .PKGINFO: {err}");
                        continue;
                    }
                }
                // The signature first: once the package is gone, nothing
                // would match a leftover signature to this pkgbase.
                self.lock.check()?;
                remove_if_exists(&sig_path(&e.path())).await?;
                self.lock.check()?;
                remove_if_exists(&e.path()).await?;
                deleted.push(file);
            }
            deleted.sort();
            tracing::info!(
                package = package.metadata.name,
                profile,
                arch,
                ?deleted,
                removed = ?listed,
                "dropped a deleted Package from the repo"
            );
        }
        Ok(())
    }

    /// Publishes the public key: at `/pacman/repo/key.asc` for hosts, and in
    /// ConfigMap [`REPO_KEY_CONFIG_MAP`] for the builder pods' `/config/keys/`.
    pub async fn publish_key(&self, armored: &str) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(self.store.repo_root()).await?;
        let mut tmp = tempfile::NamedTempFile::new_in(self.store.repo_root())?;
        std::io::Write::write_all(&mut tmp, armored.as_bytes()).context("writing key.asc")?;
        tmp.persist(self.store.key_path()).context("writing key.asc")?;
        self.cluster
            .apply_config_map(REPO_KEY_CONFIG_MAP, [("key.asc".to_owned(), armored.to_owned())].into())
            .await
            .context("writing the repo key ConfigMap")
    }

    /// Creates an empty signed database for every profile that has none, so
    /// pacman can sync a repo before its first build (and after a lost volume).
    pub async fn ensure_repos(&self) -> anyhow::Result<()> {
        let _guard = self.lock.lock().await;
        for profile in self.cluster.profiles().await? {
            let Some(name) = profile.metadata.name.as_deref() else {
                continue;
            };
            let arch = profile.spec.arch.pacman();
            let db = self.store.db_path(name, arch);
            if tokio::fs::try_exists(&db).await.unwrap_or(false) {
                continue;
            }
            tokio::fs::create_dir_all(self.store.repo_dir(name, arch)).await?;
            self.lock.check()?;
            self.tools
                .repo_add(&db, &[])
                .await
                .with_context(|| format!("creating the {name}/{arch} database"))?;
            tracing::info!(profile = name, arch, "created an empty repo database");
        }
        Ok(())
    }

    /// Checks that every Package's published files exist with their recorded
    /// size. For a Package with a missing file or one of another size, clears
    /// `status.published` and sets `ArtifactMissing`, so the controller
    /// rebuilds it. Content is checked at publish; pacman checks signatures.
    /// Last, it deletes package files that nothing lists (see [`Self::sweep`]).
    pub async fn audit(&self) -> anyhow::Result<()> {
        let _guard = self.lock.lock().await;
        if let Err(e) = self.collect_staging().await {
            tracing::warn!("cleaning up staging: {e:#}");
        }
        for package in self.cluster.packages().await? {
            let Some(name) = package.metadata.name.as_deref() else {
                continue;
            };
            let problems = match self.missing_artifacts(&package).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(package = name, "checking artifacts: {e:#}");
                    continue;
                }
            };
            if problems.is_empty() {
                continue;
            }
            let message = problems.join("; ");
            tracing::warn!(package = name, "published artifacts are missing: {message}");
            let now = Time(Timestamp::now());
            self.update_package(name, |s| {
                s.published = None;
                condition::set(
                    &mut s.conditions,
                    Condition {
                        type_: condition::ARTIFACT_MISSING.to_owned(),
                        status: "True".to_owned(),
                        reason: "ArtifactMissing".to_owned(),
                        message: message.clone(),
                        last_transition_time: now.clone(),
                        observed_generation: package.metadata.generation,
                    },
                );
            })
            .await?;
        }
        self.sweep().await
    }

    /// Deletes the package files, and signatures, that no repo database lists
    /// and no Package's `published` names, e.g. those a publish linked before
    /// it stopped short of `repo-add`. Left in place, they would make a
    /// rebuild of that version with other bytes fail as an overwrite. The
    /// caller holds the lock, so no publish is between linking and `repo-add`.
    async fn sweep(&self) -> anyhow::Result<()> {
        let mut keep = Keep::default();
        for package in self.cluster.packages().await? {
            let Some(published) = package.status.and_then(|s| s.published) else {
                continue;
            };
            for a in &published.artifacts {
                let Some(path) = self.store.artifact_path(&a.url) else {
                    continue;
                };
                match &published.previous_files {
                    Some(previous) => {
                        for f in previous.iter().filter(|f| safe_segment(f)) {
                            keep.named.insert(path.with_file_name(f));
                        }
                    }
                    None => {
                        if let (Some(dir), Some((name, version))) = (path.parent(), split_file_name(&a.file)) {
                            keep.older_than
                                .push((dir.to_owned(), name.to_owned(), version.to_owned()));
                        }
                    }
                }
                keep.named.insert(path);
            }
        }
        let mut profiles = match tokio::fs::read_dir(self.store.repo_root()).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        while let Some(profile) = profiles.next_entry().await? {
            if !profile.file_type().await?.is_dir() {
                continue;
            }
            let Some(profile) = profile.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let mut arches = tokio::fs::read_dir(self.store.repo_root().join(&profile)).await?;
            while let Some(arch) = arches.next_entry().await? {
                let Some(arch) = arch.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if let Err(e) = self.sweep_dir(&profile, &arch, &keep).await {
                    tracing::warn!(profile, arch, "sweeping unlisted files: {e:#}");
                }
            }
        }
        Ok(())
    }

    async fn sweep_dir(&self, profile: &str, arch: &str, keep: &Keep) -> anyhow::Result<()> {
        let dir = self.store.repo_dir(profile, arch);
        // Without a database, nothing says which files are served.
        let Some(listed) = self
            .tools
            .db_files(&self.store.db_path(profile, arch))
            .await
            .context("reading the database")?
        else {
            return Ok(());
        };
        let listed: HashSet<String> = listed.into_iter().collect();
        let mut deleted = Vec::new();
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(e) = entries.next_entry().await? {
            let Some(file) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let package = file.strip_suffix(".sig").unwrap_or(&file);
            if !package.ends_with(PKGEXT) || listed.contains(package) || keep.keeps(&dir, package) {
                continue;
            }
            self.lock.check()?;
            remove_if_exists(&e.path()).await?;
            deleted.push(file);
        }
        if !deleted.is_empty() {
            deleted.sort();
            tracing::info!(profile, arch, ?deleted, "deleted files no publication lists");
        }
        Ok(())
    }

    /// Removes the uploads, staged or frozen, of builds that are gone or no
    /// longer Running, i.e. that will never call `finish`. A Running build's
    /// frozen uploads stay, so a finish interrupted by a restart can resume.
    async fn collect_staging(&self) -> anyhow::Result<()> {
        for root in [self.store.staging_root(), self.store.publishing_root()] {
            let mut entries = match tokio::fs::read_dir(&root).await {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            while let Some(e) = entries.next_entry().await? {
                let Some(build) = e.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let running = self
                    .cluster
                    .build(&build)
                    .await?
                    .and_then(|b| b.status)
                    .is_some_and(|s| s.phase == Phase::Running);
                if !running {
                    self.lock.check()?;
                    tracing::info!(build, "removing uploads of a build that will not finish");
                    remove_dir_if_exists(&e.path()).await?;
                }
            }
        }
        Ok(())
    }

    async fn missing_artifacts(&self, package: &Package) -> anyhow::Result<Vec<String>> {
        let Some(published) = package.status.as_ref().and_then(|s| s.published.as_ref()) else {
            return Ok(Vec::new());
        };
        let mut problems = Vec::new();
        for a in &published.artifacts {
            let Some(path) = self.store.artifact_path(&a.url) else {
                problems.push(format!("{}: invalid URL {}", a.file, a.url));
                continue;
            };
            match tokio::fs::metadata(&path).await {
                Ok(meta) if meta.len() == a.size => {}
                Ok(meta) => problems.push(format!("{}: size is {}, not {}", a.file, meta.len(), a.size)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => problems.push(format!("{}: missing", a.file)),
                Err(e) => return Err(e.into()),
            }
        }
        if !problems.is_empty() {
            // The rebuild republishes every package of the pkgbase under the
            // same names, and its files need not match the intact ones byte
            // for byte, so none of them may stay.
            for a in &published.artifacts {
                if let Some(path) = self.store.artifact_path(&a.url) {
                    self.lock.check()?;
                    remove_if_exists(&path).await?;
                    self.lock.check()?;
                    remove_if_exists(&sig_path(&path)).await?;
                }
            }
        }
        Ok(problems)
    }
}

/// What the sweep keeps besides the files a database lists.
#[derive(Default)]
struct Keep {
    named: HashSet<PathBuf>,
    /// For publications without `previousFiles`: (dir, pkgname, version) of
    /// each artifact. Older files of that pkgname may be the one pruning kept;
    /// newer ones are taken as leftovers, which is wrong only after a downgrade.
    older_than: Vec<(PathBuf, String, String)>,
}

impl Keep {
    fn keeps(&self, dir: &Path, file: &str) -> bool {
        if self.named.contains(&dir.join(file)) {
            return true;
        }
        let Some((name, version)) = split_file_name(file) else {
            return false;
        };
        self.older_than
            .iter()
            .any(|(d, n, v)| d == dir && n == name && vercmp(version, v) == Ordering::Less)
    }
}

async fn remove_dir_if_exists(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn has_finalizer(package: &Package) -> bool {
    package
        .metadata
        .finalizers
        .iter()
        .flatten()
        .any(|f| f == PUBLISHER_FINALIZER)
}

/// A deleted Package with the finalizer, or a published one without it.
fn needs_finalizer_work(package: &Package) -> bool {
    if package.metadata.deletion_timestamp.is_some() {
        has_finalizer(package)
    } else {
        !has_finalizer(package) && package.status.as_ref().is_some_and(|s| s.published.is_some())
    }
}

fn published_files(package: &Package) -> impl Iterator<Item = &str> {
    package
        .status
        .iter()
        .flat_map(|s| &s.published)
        .flat_map(|p| &p.artifacts)
        .map(|a| a.file.as_str())
}

fn build_name(build: &PackageBuild) -> &str {
    build.metadata.name.as_deref().unwrap_or_default()
}

pub fn log_url(build: &str) -> String {
    format!("/api/v1/builds/{build}/log")
}

fn sig_path(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sig", file.display()))
}

/// The checks before signing (`docs/design.md` § 4): the package must be one
/// of the build's pkgnames, from its pkgbase, for its arch (or `any`), at the
/// expected version. A VCS package only has to be newer than the published one.
fn check_package(build: &PackageBuild, published_version: Option<&str>, info: &PkgInfo) -> Result<(), String> {
    let spec = &build.spec;
    if !spec.pkgnames.contains(&info.pkgname) {
        return Err(format!(
            "pkgname {} is not one of this build's pkgnames ({})",
            info.pkgname,
            spec.pkgnames.join(", ")
        ));
    }
    if info.pkgbase != spec.pkgbase {
        return Err(format!("pkgbase is {}, not {}", info.pkgbase, spec.pkgbase));
    }
    if info.arch != spec.arch.pacman() && info.arch != "any" {
        return Err(format!("arch is {}, not {} or any", info.arch, spec.arch));
    }
    if is_vcs(&spec.pkgbase) {
        if let Some(published) = published_version
            && vercmp(&info.pkgver, published) != Ordering::Greater
        {
            return Err(format!(
                "version {} is not newer than the published {published}",
                info.pkgver
            ));
        }
    } else {
        let expected = match &spec.pkgrel {
            Some(pkgrel) => with_pkgrel(&spec.version, pkgrel),
            None => spec.version.clone(),
        };
        if info.pkgver != expected {
            return Err(format!("version is {}, not {expected}", info.pkgver));
        }
    }
    debug_assert!(info.file_name().ends_with(PKGEXT));
    Ok(())
}

/// Removes the staging directories of every other pod of the build.
async fn discard_other_pods(build_dir: &Path, pod_uid: &str) -> anyhow::Result<()> {
    let mut entries = match tokio::fs::read_dir(build_dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    while let Some(e) = entries.next_entry().await? {
        if e.file_name() != pod_uid {
            tokio::fs::remove_dir_all(e.path()).await?;
        }
    }
    Ok(())
}

/// Writes a request body to `path` through a temporary file, so a broken
/// upload never leaves a partial file under the real name.
async fn write_stream<S, E>(path: &Path, mut body: S) -> Result<(), UploadError>
where
    S: Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
    E: Into<axum::BoxError>,
{
    let dir = path.parent().context("upload path has no directory")?;
    let (file, tmp) = tempfile::Builder::new()
        .prefix(".upload-")
        .suffix(".part")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))
        .tempfile_in(dir)
        .context("creating upload file")?
        .into_parts();
    let mut file = tokio::fs::File::from_std(file);
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("reading the upload: {}", e.into()))?;
        file.write_all(&chunk).await.context("writing upload")?;
    }
    file.sync_all().await.context("writing upload")?;
    tmp.persist(path).context("storing upload")?;
    Ok(())
}

#[cfg(test)]
mod tests;
