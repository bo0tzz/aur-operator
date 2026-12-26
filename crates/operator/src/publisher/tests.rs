//! The publisher against a fake cluster and fake tools. `tests_real_tools`
//! below runs real gpg and repo-add when they are installed.

use std::sync::Arc;

use aur_operator_api::Arch;
use aur_operator_api::crd::{
    BuildProfile, BuildProfileSpec, Package, PackageSourceKind, PackageSourceRef, PackageSpec, PackageStatus,
};
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use futures_util::stream;
use tower::ServiceExt;

use super::auth::tests::{NS, add_build, add_pod, build};
use super::cluster::fake::FakeCluster;
use super::pkginfo::tests::{pkginfo, write_package};
use super::tools::fake::FakeTools;
use super::*;

type TestPublisher = Publisher<FakeCluster, FakeTools>;

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    p: TestPublisher,
}

fn package(name: &str, pkgbase: &str) -> Package {
    let mut p = Package::new(
        name,
        PackageSpec {
            pkgbase: pkgbase.into(),
            profile: "znver4".into(),
            source: PackageSourceRef {
                kind: PackageSourceKind::Aur,
                package_source: None,
                url: format!("https://aur.archlinux.org/{pkgbase}.git"),
                path: String::new(),
            },
            review: None,
        },
    );
    p.metadata.resource_version = Some("1".into());
    p.status = Some(PackageStatus::default());
    p
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let cluster = FakeCluster::default();
    add_build(
        &cluster,
        build("znver4.paru.7", "paru", "2.0.4-1", &["paru", "paru-debug"]),
    );
    cluster.packages.lock().unwrap().push(package("znver4.paru", "paru"));
    let config = Config {
        namespace: NS.into(),
        base_url: Some("https://aur.example.com".into()),
        fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
    };
    let p = Publisher::new(
        cluster,
        FakeTools::default(),
        Store::new(&root),
        config,
        RepoLock::local(),
    );
    Env { _dir: dir, root, p }
}

impl Env {
    async fn uploader(&self, build: &str, pod: &str) -> Uploader {
        auth::authorize(&self.p.cluster, NS, &format!("token-{pod}"), build)
            .await
            .unwrap()
    }

    /// Uploads a package built from `pkginfo` as `name`.
    async fn upload(&self, up: &Uploader, name: &str, pkginfo: &str) {
        let src = self.root.join(format!("src-{name}"));
        write_package(&src, pkginfo);
        let bytes = std::fs::read(&src).unwrap();
        self.p.put_file(up, name, body(bytes)).await.unwrap();
    }

    fn build(&self, name: &str) -> PackageBuild {
        self.p
            .cluster
            .builds
            .lock()
            .unwrap()
            .iter()
            .find(|b| b.metadata.name.as_deref() == Some(name))
            .unwrap()
            .clone()
    }

    fn package(&self, name: &str) -> Package {
        self.p
            .cluster
            .packages
            .lock()
            .unwrap()
            .iter()
            .find(|b| b.metadata.name.as_deref() == Some(name))
            .unwrap()
            .clone()
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo/znver4/x86_64")
    }

    /// Adds build `znver4.paru.{n}` at `version`, with a Running status.
    fn add_paru_build(&self, n: u32, version: &str) -> String {
        let name = format!("znver4.paru.{n}");
        add_build(&self.p.cluster, build(&name, "paru", version, &["paru", "paru-debug"]));
        name
    }
}

fn body(bytes: Vec<u8>) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Unpin {
    stream::iter([Ok(Bytes::from(bytes))])
}

fn succeeded(files: &[&str]) -> FinishRequest {
    FinishRequest {
        result: BuildResult::Succeeded,
        files: files.iter().map(|s| s.to_string()).collect(),
        message: String::new(),
    }
}

#[tokio::test]
async fn publishes_a_build() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    // The upload's file name is ignored: the publisher names files itself.
    e.upload(&up, "a.pkg.tar.zst", &pkginfo("paru", "paru", "2.0.4-1", "x86_64"))
        .await;
    e.upload(
        &up,
        "b.pkg.tar.zst",
        &pkginfo("paru-debug", "paru", "2.0.4-1", "x86_64"),
    )
    .await;

    let artifacts =
        e.p.finish(&up, succeeded(&["a.pkg.tar.zst", "b.pkg.tar.zst"]))
            .await
            .unwrap();
    let files: Vec<_> = artifacts.iter().map(|a| a.file.as_str()).collect();
    assert_eq!(
        files,
        [
            "paru-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst"
        ]
    );
    assert_eq!(
        artifacts[0].url,
        "/pacman/repo/znver4/x86_64/paru-2.0.4-1-x86_64.pkg.tar.zst"
    );
    assert!(artifacts[0].digest.starts_with("sha256:"));
    for f in &files {
        assert!(e.repo().join(f).exists());
        assert!(e.repo().join(format!("{f}.sig")).exists());
    }

    // One repo-add with every package of the build.
    let adds = e.p.tools.repo_adds.lock().unwrap().clone();
    assert_eq!(adds.len(), 1);
    assert_eq!(adds[0].0, e.repo().join("aur-operator.db.tar.gz"));
    assert_eq!(adds[0].1.len(), 2);

    let b = e.build("znver4.paru.7").status.unwrap();
    assert_eq!(b.phase, Phase::Succeeded);
    assert_eq!(b.artifacts, artifacts);
    assert!(b.finished_at.is_some());
    assert_eq!(b.log_url.as_deref(), Some("/api/v1/builds/znver4.paru.7/log"));

    let published = e.package("znver4.paru").status.unwrap().published.unwrap();
    assert_eq!(published.state.version, "2.0.4-1");
    assert_eq!(published.state.commit, "0123abcd");
    assert_eq!(published.build, "znver4.paru.7");
    assert_eq!(published.artifacts, artifacts);

    assert!(!e.root.join("staging/znver4.paru.7").exists());
}

async fn finish_rejected(e: &Env, pkginfo: &str) -> String {
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "x.pkg.tar.zst", pkginfo).await;
    let err = e.p.finish(&up, succeeded(&["x.pkg.tar.zst"])).await.unwrap_err();
    let PublishError::Rejected(msg) = err else {
        panic!("not rejected: {err}");
    };
    let status = e.build("znver4.paru.7").status.unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.message.contains(&msg), "{} vs {msg}", status.message);
    assert!(e.p.tools.repo_adds.lock().unwrap().is_empty());
    assert!(e.package("znver4.paru").status.unwrap().published.is_none());
    msg
}

#[tokio::test]
async fn rejects_another_pkgname() {
    let e = env();
    let msg = finish_rejected(&e, &pkginfo("glibc", "paru", "2.0.4-1", "x86_64")).await;
    assert!(msg.contains("pkgname glibc is not one of"), "{msg}");
    assert!(!e.repo().exists() || std::fs::read_dir(e.repo()).unwrap().next().is_none());
}

#[tokio::test]
async fn rejects_another_pkgbase_arch_or_version() {
    let msg = finish_rejected(&env(), &pkginfo("paru", "glibc", "2.0.4-1", "x86_64")).await;
    assert!(msg.contains("pkgbase is glibc"), "{msg}");
    let msg = finish_rejected(&env(), &pkginfo("paru", "paru", "2.0.4-1", "aarch64")).await;
    assert!(msg.contains("arch is aarch64"), "{msg}");
    let msg = finish_rejected(&env(), &pkginfo("paru", "paru", "2.0.5-1", "x86_64")).await;
    assert!(msg.contains("version is 2.0.5-1, not 2.0.4-1"), "{msg}");
}

#[tokio::test]
async fn a_rebuild_publishes_its_pkgrel_and_records_the_upstream_version() {
    let e = env();
    let name = "znver4.paru.8";
    let mut b = build(name, "paru", "2.0.4-1", &["paru"]);
    b.spec.pkgrel = Some("1.1".into());
    b.spec.stale_needs = vec!["libalpm.so=15-64".into()];
    b.spec.rebuild_request = "again".into();
    add_build(&e.p.cluster, b);
    let up = e.uploader(name, &format!("{name}-a")).await;
    e.upload(&up, "a.pkg.tar.zst", &pkginfo("paru", "paru", "2.0.4-1", "x86_64"))
        .await;
    let err = e.p.finish(&up, succeeded(&["a.pkg.tar.zst"])).await.unwrap_err();
    assert!(err.to_string().contains("version is 2.0.4-1, not 2.0.4-1.1"), "{err}");

    add_build(&e.p.cluster, {
        let mut b = build("znver4.paru.9", "paru", "2.0.4-1", &["paru"]);
        b.spec.pkgrel = Some("1.1".into());
        b.spec.stale_needs = vec!["libalpm.so=15-64".into()];
        b.spec.rebuild_request = "again".into();
        b
    });
    let up = e.uploader("znver4.paru.9", "znver4.paru.9-a").await;
    e.upload(&up, "a.pkg.tar.zst", &pkginfo("paru", "paru", "2.0.4-1.1", "x86_64"))
        .await;
    let artifacts = e.p.finish(&up, succeeded(&["a.pkg.tar.zst"])).await.unwrap();
    assert_eq!(artifacts[0].file, "paru-2.0.4-1.1-x86_64.pkg.tar.zst");
    let published = e.package("znver4.paru").status.unwrap().published.unwrap();
    assert_eq!(published.state.version, "2.0.4-1");
    assert_eq!(published.pkgrel.as_deref(), Some("1.1"));
    assert_eq!(published.stale_needs, ["libalpm.so=15-64"]);
    assert_eq!(published.rebuild_request, "again");
    assert!(published.needs.is_empty(), "{:?}", published.needs);
}

#[tokio::test]
async fn rejects_non_packages_and_missing_uploads() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.p.put_file(&up, "x.pkg.tar.zst", body(b"junk".to_vec()))
        .await
        .unwrap();
    let err =
        e.p.finish(&up, succeeded(&["x.pkg.tar.zst", "y.pkg.tar.zst"]))
            .await
            .unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("x.pkg.tar.zst")),
        "{err}"
    );

    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    let err = e.p.finish(&up, succeeded(&["never.pkg.tar.zst"])).await.unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("nothing was uploaded")),
        "{err}"
    );

    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    let err = e.p.finish(&up, succeeded(&[])).await.unwrap_err();
    assert!(matches!(err, PublishError::Rejected(_)), "{err}");
}

#[tokio::test]
async fn rejects_bad_upload_names() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    for name in ["../x", ".hidden", "a/b", ""] {
        let err = e.p.put_file(&up, name, body(vec![1])).await.unwrap_err();
        assert!(matches!(err, UploadError::BadName(_)), "{name}: {err}");
    }
}

#[tokio::test]
async fn never_overwrites_a_file_with_other_content() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let before = std::fs::read(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst")).unwrap();

    // A rebuild of the same version with different content is rejected...
    let name = e.add_paru_build(8, "2.0.4-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(
        &up,
        "a",
        &format!("{}# different\n", pkginfo("paru", "paru", "2.0.4-1", "x86_64")),
    )
    .await;
    let err = e.p.finish(&up, succeeded(&["a"])).await.unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("different content")),
        "{err}"
    );
    assert_eq!(
        std::fs::read(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst")).unwrap(),
        before
    );

    // ...but identical content is accepted, e.g. a retried finish.
    let name = e.add_paru_build(9, "2.0.4-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    let src = e.root.join("same");
    std::fs::write(&src, &before).unwrap();
    e.p.put_file(&up, "a", body(before.clone())).await.unwrap();
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(e.build(&name).status.unwrap().phase, Phase::Succeeded);
}

#[tokio::test]
async fn vcs_packages_only_need_a_newer_version() {
    let e = env();
    add_build(
        &e.p.cluster,
        build("znver4.foo-git.1", "foo-git", "r1.aaaaaaa-1", &["foo-git"]),
    );
    e.p.cluster
        .packages
        .lock()
        .unwrap()
        .push(package("znver4.foo-git", "foo-git"));
    let up = e.uploader("znver4.foo-git.1", "znver4.foo-git.1-a").await;
    // pkgver() made a newer version than .SRCINFO's; nothing is published yet.
    e.upload(&up, "a", &pkginfo("foo-git", "foo-git", "r5.bbbbbbb-1", "x86_64"))
        .await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let published = e.package("znver4.foo-git").status.unwrap().published.unwrap();
    assert_eq!(published.state.version, "r5.bbbbbbb-1");

    // The same version again is not newer.
    let mut b = build("znver4.foo-git.2", "foo-git", "r1.aaaaaaa-1", &["foo-git"]);
    b.spec.vcs_ref = "cafe".into();
    add_build(&e.p.cluster, b);
    let up = e.uploader("znver4.foo-git.2", "znver4.foo-git.2-a").await;
    e.upload(&up, "a", &pkginfo("foo-git", "foo-git", "r5.bbbbbbb-1", "x86_64"))
        .await;
    let err = e.p.finish(&up, succeeded(&["a"])).await.unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("not newer")),
        "{err}"
    );

    let mut b = build("znver4.foo-git.3", "foo-git", "r1.aaaaaaa-1", &["foo-git"]);
    b.spec.vcs_ref = "cafe".into();
    add_build(&e.p.cluster, b);
    let up = e.uploader("znver4.foo-git.3", "znver4.foo-git.3-a").await;
    e.upload(&up, "a", &pkginfo("foo-git", "foo-git", "r6.ccccccc-1", "x86_64"))
        .await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let published = e.package("znver4.foo-git").status.unwrap().published.unwrap();
    assert_eq!(published.state.version, "r6.ccccccc-1");
    assert_eq!(published.state.vcs_ref, "cafe");
}

#[tokio::test]
async fn records_a_failed_build() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.p.put_log(&up, body(b"==> ERROR: A failure occurred in build().\n".to_vec()))
        .await
        .unwrap();
    let req = FinishRequest {
        result: BuildResult::Failed,
        files: vec![],
        message: "makepkg failed".into(),
    };
    assert!(e.p.finish(&up, req).await.unwrap().is_empty());
    let status = e.build("znver4.paru.7").status.unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.message, "makepkg failed");
    let log = std::fs::read_to_string(e.p.log_path("znver4.paru.7").unwrap()).unwrap();
    assert!(log.contains("failure occurred"));
}

#[tokio::test]
async fn rolls_back_when_repo_add_fails() {
    let e = env();
    *e.p.tools.fail_repo_add.lock().unwrap() = true;
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    let err = e.p.finish(&up, succeeded(&["a"])).await.unwrap_err();
    assert!(matches!(err, PublishError::Internal(_)), "{err}");
    assert_eq!(std::fs::read_dir(e.repo()).unwrap().count(), 0);
    let status = e.build("znver4.paru.7").status.unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.message.starts_with("publishing failed"), "{}", status.message);
}

#[tokio::test]
async fn discards_uploads_of_earlier_pods() {
    let e = env();
    let a = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&a, "old", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    // The pod was evicted; the Job's new pod uploads.
    add_pod(&e.p.cluster, "znver4.paru.7", "znver4.paru.7-b", "2026-12-23T13:00:00Z");
    assert!(
        auth::authorize(&e.p.cluster, NS, "token-znver4.paru.7-a", "znver4.paru.7")
            .await
            .is_err()
    );
    let b = e.uploader("znver4.paru.7", "znver4.paru.7-b").await;
    e.upload(&b, "new", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    assert!(!e.root.join("staging/znver4.paru.7/uid-znver4.paru.7-a").exists());
    let err = e.p.finish(&b, succeeded(&["old"])).await.unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("was not uploaded")),
        "{err}"
    );
}

#[tokio::test]
async fn prunes_older_versions_after_publishing() {
    let e = env();
    for (n, version) in [(1, "1-1"), (2, "2-1"), (3, "3-1")] {
        let name = e.add_paru_build(n, version);
        let up = e.uploader(&name, &format!("{name}-a")).await;
        e.upload(&up, "a", &pkginfo("paru", "paru", version, "x86_64")).await;
        e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    }
    let mut left: Vec<_> = std::fs::read_dir(e.repo())
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .filter(|f| f.starts_with("paru-"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "paru-2-1-x86_64.pkg.tar.zst",
            "paru-2-1-x86_64.pkg.tar.zst.sig",
            "paru-3-1-x86_64.pkg.tar.zst",
            "paru-3-1-x86_64.pkg.tar.zst.sig",
        ]
    );
}

#[tokio::test]
async fn retries_status_writes_on_conflict() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    *e.p.cluster.conflicts.lock().unwrap() = 2;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Succeeded);
}

#[tokio::test]
async fn audit_clears_published_when_a_file_is_missing() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();

    e.p.audit().await.unwrap();
    assert!(
        e.package("znver4.paru").status.unwrap().published.is_some(),
        "intact files stay published"
    );

    std::fs::remove_file(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst")).unwrap();
    e.p.audit().await.unwrap();
    let status = e.package("znver4.paru").status.unwrap();
    assert!(status.published.is_none());
    let c = status
        .conditions
        .iter()
        .find(|c| c.type_ == condition::ARTIFACT_MISSING)
        .unwrap();
    assert_eq!(c.status, "True");
    assert!(
        c.message.contains("paru-2.0.4-1-x86_64.pkg.tar.zst: missing"),
        "{}",
        c.message
    );

    // The rebuild publishes again and clears the condition.
    let name = e.add_paru_build(8, "2.0.4-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let status = e.package("znver4.paru").status.unwrap();
    assert!(status.published.is_some());
    assert!(status.conditions.iter().all(|c| c.type_ != condition::ARTIFACT_MISSING));
}

#[tokio::test]
async fn audit_notices_changed_files() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    std::fs::write(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst"), "tampered").unwrap();
    e.p.audit().await.unwrap();
    let status = e.package("znver4.paru").status.unwrap();
    assert!(status.published.is_none());
    assert!(
        status.conditions[0].message.contains("size is"),
        "{}",
        status.conditions[0].message
    );

    // The bad file is deleted, so the rebuild of the same version publishes.
    assert!(!e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst").exists());
    let name = e.add_paru_build(8, "2.0.4-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert!(e.package("znver4.paru").status.unwrap().published.is_some());
}

#[tokio::test]
async fn a_second_finish_cannot_undo_the_first() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    // Both authenticated while the build was Running.
    let again = up.clone();
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let err = e.p.finish(&again, succeeded(&["a"])).await.unwrap_err();
    assert!(matches!(err, PublishError::Forbidden(_)), "{err}");
    let failed = FinishRequest {
        result: BuildResult::Failed,
        files: vec![],
        message: "late".into(),
    };
    assert!(matches!(
        e.p.finish(&again, failed).await,
        Err(PublishError::Forbidden(_))
    ));
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Succeeded);
}

#[tokio::test]
async fn completes_a_build_whose_package_was_already_written() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    let artifacts = e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    // As if the build status write had failed after the Package's succeeded.
    {
        let mut builds = e.p.cluster.builds.lock().unwrap();
        let s = builds[0].status.as_mut().unwrap();
        s.phase = Phase::Running;
        s.artifacts.clear();
    }
    let retried = e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(retried, artifacts);
    let status = e.build("znver4.paru.7").status.unwrap();
    assert_eq!((status.phase, status.artifacts), (Phase::Succeeded, artifacts));
}

#[tokio::test]
async fn audit_removes_uploads_of_builds_that_never_finish() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    let name = e.add_paru_build(8, "2.0.4-1");
    let running = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&running, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64"))
        .await;
    std::fs::create_dir_all(e.root.join("staging/znver4.gone.1/pod")).unwrap();
    std::fs::create_dir_all(e.root.join("publishing/znver4.crashed.1/pod")).unwrap();
    e.p.cluster.builds.lock().unwrap()[0].status.as_mut().unwrap().phase = Phase::Failed;

    e.p.audit().await.unwrap();
    assert!(!e.root.join("staging/znver4.paru.7").exists());
    assert!(!e.root.join("staging/znver4.gone.1").exists());
    assert!(!e.root.join("publishing/znver4.crashed.1").exists());
    assert!(
        e.root.join("staging/znver4.paru.8").exists(),
        "a Running build keeps its uploads"
    );
}

#[tokio::test]
async fn creates_empty_databases_for_profiles() {
    let e = env();
    e.p.cluster.profiles.lock().unwrap().push(BuildProfile::new(
        "znver4",
        BuildProfileSpec {
            arch: Arch::X86_64,
            makepkg_conf: String::new(),
            node_selector: Default::default(),
            tolerations: Vec::new(),
            priority_class_name: None,
            resources: None,
            timeout: None,
        },
    ));
    e.p.ensure_repos().await.unwrap();
    e.p.ensure_repos().await.unwrap();
    let adds = e.p.tools.repo_adds.lock().unwrap().clone();
    assert_eq!(adds, [(e.repo().join("aur-operator.db.tar.gz"), vec![])]);
}

#[tokio::test]
async fn publishes_the_key_for_hosts_and_builders() {
    let e = env();
    e.p.publish_key("-----BEGIN PGP PUBLIC KEY BLOCK-----\n").await.unwrap();
    assert!(
        std::fs::read_to_string(e.root.join("repo/key.asc"))
            .unwrap()
            .starts_with("-----BEGIN")
    );
    let cms = e.p.cluster.config_maps.lock().unwrap();
    assert!(cms[REPO_KEY_CONFIG_MAP]["key.asc"].starts_with("-----BEGIN"));
}

#[tokio::test]
async fn http_flow() {
    let e = env();
    let p = Arc::new(e.p);
    let app = http::router(p.clone());
    let src = e.root.join("src");
    write_package(&src, &pkginfo("paru", "paru", "2.0.4-1", "x86_64"));
    let pkg = std::fs::read(&src).unwrap();
    let token = "Bearer token-znver4.paru.7-a";

    let send = |req: Request<Body>| {
        let app = app.clone();
        async move {
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    let put = |uri: &str, auth: Option<&str>, body: Vec<u8>| {
        let mut r = Request::put(uri);
        if let Some(a) = auth {
            r = r.header("authorization", a);
        }
        r.body(Body::from(body)).unwrap()
    };

    let (status, _) = send(put(
        "/api/v1/builds/znver4.paru.7/files/paru.pkg.tar.zst",
        None,
        pkg.clone(),
    ))
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(put(
        "/api/v1/builds/znver4.paru.7/files/paru.pkg.tar.zst",
        Some("Bearer nope"),
        pkg.clone(),
    ))
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send(put(
        "/api/v1/builds/znver4.paru.7/files/paru.pkg.tar.zst",
        Some(token),
        pkg,
    ))
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = send(put(
        "/api/v1/builds/znver4.paru.7/log",
        Some(token),
        b"build log\n".to_vec(),
    ))
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let finish = Request::post("/api/v1/builds/znver4.paru.7/finish")
        .header("authorization", token)
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"result":"succeeded","files":["paru.pkg.tar.zst"],"message":""}"#,
        ))
        .unwrap();
    let (status, body) = send(finish).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("paru-2.0.4-1-x86_64.pkg.tar.zst"), "{body}");

    // The build is no longer Running, so later uploads are refused.
    let (status, _) = send(put("/api/v1/builds/znver4.paru.7/log", Some(token), b"again".to_vec())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
    let (status, body) = send(get("/api/v1/builds/znver4.paru.7/log")).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "build log\n"));
    let (status, _) = send(get("/api/v1/builds/znver4.paru.99/log")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(get("/api/v1/builds/..%2F..%2Fetc/log")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(get("/pacman/repo/znver4/x86_64/paru-2.0.4-1-x86_64.pkg.tar.zst")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(get("/pacman/repo/znver4/x86_64/paru-2.0.4-1-x86_64.pkg.tar.zst.sig")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = send(get("/pacman/setup?profile=znver4")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Server = https://aur.example.com/pacman/repo/znver4/$arch"),
        "{body}"
    );
    assert!(
        body.contains("pacman-key --lsign-key 0123456789ABCDEF0123456789ABCDEF01234567"),
        "{body}"
    );
    assert!(body.contains("sudo aur-operator-report setup"), "{body}");

    let metrics = p.metrics.encode();
    for line in [
        r#"aur_operator_publisher_requests_total{route="file",method="PUT",code="401"} 2"#,
        r#"aur_operator_publisher_requests_total{route="file",method="PUT",code="204"} 1"#,
        r#"aur_operator_publisher_requests_total{route="finish",method="POST",code="200"} 1"#,
        r#"aur_operator_publisher_finishes_total{profile="znver4",result="published"} 1"#,
        r#"aur_operator_publisher_step_duration_seconds_count{step="check"} 1"#,
        r#"aur_operator_publisher_step_duration_seconds_count{step="sign"} 1"#,
        r#"aur_operator_publisher_step_duration_seconds_count{step="repo_add"} 1"#,
    ] {
        assert!(metrics.contains(line), "{metrics}");
    }
    assert!(!metrics.contains("/pacman"), "{metrics}");
}

async fn publish_paru(e: &Env) {
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.upload(&up, "b", &pkginfo("paru-debug", "paru", "2.0.4-1", "x86_64"))
        .await;
    e.p.finish(&up, succeeded(&["a", "b"])).await.unwrap();
}

fn repo_files(e: &Env) -> Vec<String> {
    let mut files: Vec<_> = std::fs::read_dir(e.repo())
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .filter(|f| !f.starts_with("aur-operator."))
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn publishing_adds_the_finalizer() {
    let e = env();
    publish_paru(&e).await;
    assert_eq!(
        e.package("znver4.paru").metadata.finalizers,
        Some(vec![PUBLISHER_FINALIZER.to_owned()])
    );
}

#[tokio::test]
async fn drops_a_deleted_package_from_the_repo() {
    let e = env();
    publish_paru(&e).await;
    // An older file that pruning kept, and another Package's file.
    write_package(
        &e.repo().join("paru-2.0.3-1-x86_64.pkg.tar.zst"),
        &pkginfo("paru", "paru", "2.0.3-1", "x86_64"),
    );
    write_package(
        &e.repo().join("yay-12.0.0-1-x86_64.pkg.tar.zst"),
        &pkginfo("yay", "yay", "12.0.0-1", "x86_64"),
    );
    std::fs::write(e.repo().join("yay-12.0.0-1-x86_64.pkg.tar.zst.sig"), b"sig").unwrap();
    let mut yay = package("znver4.yay", "yay");
    yay.status.as_mut().unwrap().pkgnames = vec!["yay".into()];
    e.p.cluster.packages.lock().unwrap().push(yay);

    e.p.cluster.delete_package("znver4.paru");
    assert!(e.package("znver4.paru").metadata.deletion_timestamp.is_some());
    e.p.drop_deleted().await.unwrap();

    let removes = e.p.tools.repo_removes.lock().unwrap().clone();
    assert_eq!(
        removes,
        [(
            e.repo().join("aur-operator.db.tar.gz"),
            vec!["paru".to_owned(), "paru-debug".to_owned()]
        )]
    );
    assert_eq!(
        repo_files(&e),
        ["yay-12.0.0-1-x86_64.pkg.tar.zst", "yay-12.0.0-1-x86_64.pkg.tar.zst.sig"]
    );
    assert!(e.p.cluster.package("znver4.paru").await.unwrap().is_none());
}

#[tokio::test]
async fn drops_a_split_package_a_later_build_left_out() {
    let e = env();
    publish_paru(&e).await;
    let name = e.add_paru_build(8, "2.0.5-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.5-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();

    e.p.cluster.delete_package("znver4.paru");
    e.p.drop_deleted().await.unwrap();

    let removes = e.p.tools.repo_removes.lock().unwrap().clone();
    assert_eq!(removes[0].1, ["paru", "paru-debug"]);
    assert!(repo_files(&e).is_empty(), "{:?}", repo_files(&e));
}

#[tokio::test]
async fn keeps_files_another_package_publishes() {
    let e = env();
    publish_paru(&e).await;
    let mut other = package("znver4.paru-bin", "paru-bin");
    let debug = e.package("znver4.paru").status.unwrap().published.unwrap().artifacts[1].clone();
    other.status.as_mut().unwrap().published = Some(Published {
        state: UpstreamState::default(),
        build: "znver4.paru-bin.1".into(),
        at: Time(Timestamp::now()),
        artifacts: vec![debug],
        previous_files: None,
        pkgrel: None,
        needs: Vec::new(),
        provides: Vec::new(),
        stale_needs: Vec::new(),
        rebuild_request: String::new(),
    });
    e.p.cluster.packages.lock().unwrap().push(other);

    e.p.cluster.delete_package("znver4.paru");
    e.p.drop_deleted().await.unwrap();

    assert_eq!(
        repo_files(&e),
        [
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst.sig"
        ]
    );
}

#[tokio::test]
async fn a_failed_repo_remove_keeps_the_files_until_a_later_pass() {
    let e = env();
    publish_paru(&e).await;
    *e.p.tools.fail_repo_remove.lock().unwrap() = true;
    e.p.cluster.delete_package("znver4.paru");
    e.p.drop_deleted().await.unwrap();
    assert!(e.package("znver4.paru").metadata.deletion_timestamp.is_some());
    assert_eq!(repo_files(&e).len(), 4);

    *e.p.tools.fail_repo_remove.lock().unwrap() = false;
    e.p.drop_deleted().await.unwrap();
    assert!(e.p.cluster.package("znver4.paru").await.unwrap().is_none());
    assert!(repo_files(&e).is_empty(), "{:?}", repo_files(&e));
}

#[tokio::test]
async fn a_pass_interrupted_after_repo_remove_is_finished_by_the_next() {
    let e = env();
    publish_paru(&e).await;
    let db = e.repo().join("aur-operator.db.tar.gz");
    let names = e.p.tools.db_pkgnames(&db, "paru").await.unwrap();
    e.p.tools.repo_remove(&db, &names).await.unwrap();
    // And stopped between a signature and its package.
    std::fs::remove_file(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst.sig")).unwrap();

    e.p.cluster.delete_package("znver4.paru");
    e.p.drop_deleted().await.unwrap();
    assert!(e.p.cluster.package("znver4.paru").await.unwrap().is_none());
    assert!(repo_files(&e).is_empty(), "{:?}", repo_files(&e));
}

#[tokio::test]
async fn drops_a_published_file_that_is_no_longer_readable() {
    let e = env();
    publish_paru(&e).await;
    std::fs::write(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst"), b"truncated").unwrap();
    e.p.cluster.delete_package("znver4.paru");
    e.p.drop_deleted().await.unwrap();
    assert!(repo_files(&e).is_empty(), "{:?}", repo_files(&e));
}

#[tokio::test]
async fn never_holds_a_package_being_deleted() {
    let e = env();
    publish_paru(&e).await;
    e.p.cluster.delete_package("znver4.paru");
    let err = e.p.hold_package("znver4.paru").await.unwrap_err();
    assert!(
        matches!(err, PublishError::Rejected(ref m) if m.contains("being deleted")),
        "{err}"
    );
}

#[tokio::test]
async fn adds_the_finalizer_to_published_packages_without_it() {
    let e = env();
    publish_paru(&e).await;
    e.p.cluster.packages.lock().unwrap()[0].metadata.finalizers = None;
    e.p.drop_deleted().await.unwrap();
    assert_eq!(
        e.package("znver4.paru").metadata.finalizers,
        Some(vec![PUBLISHER_FINALIZER.to_owned()])
    );
}

#[tokio::test]
async fn rejects_a_build_of_a_package_being_deleted() {
    let e = env();
    e.p.cluster.packages.lock().unwrap()[0].metadata.finalizers = Some(vec!["other".into()]);
    e.p.cluster.delete_package("znver4.paru");
    let msg = finish_rejected(&e, &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    assert!(msg.contains("being deleted"), "{msg}");
}

/// The real tools: gpg signs and repo-add writes a signed database that
/// lists the package. Skipped where gpg or repo-add is missing (CI runs it in
/// an Arch Linux container).
mod real_tools {
    use std::process::Command;

    use super::*;
    use pgp::composed::{Deserializable, DetachedSignature, SignedPublicKey};

    use crate::publisher::signing_key;
    use crate::publisher::tools::{Gpg, RepoTools};

    fn have(cmd: &str) -> bool {
        Command::new(cmd)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[tokio::test]
    async fn gpg_and_repo_add() {
        if !(have("gpg") && have("repo-add")) {
            eprintln!("skipped: gpg or repo-add is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // A throwaway signing key, exported like the Secret would hold it.
        let genhome = dir.path().join("gen");
        std::fs::create_dir(&genhome).unwrap();
        let gpg = |args: &[&str]| {
            let out = Command::new("gpg")
                .arg("--batch")
                .arg("--homedir")
                .arg(&genhome)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "gpg {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        gpg(&[
            "--passphrase",
            "",
            "--quick-gen-key",
            "aur-operator test <test@example.com>",
            "ed25519",
            "sign",
            "never",
        ]);
        let key = gpg(&["--armor", "--export-secret-keys"]);
        let key_file = dir.path().join("key.asc");
        std::fs::write(&key_file, key).unwrap();

        let tools = Gpg::import(&dir.path().join("home"), &key_file).await.unwrap();
        assert_eq!(tools.fingerprint().len(), 40);
        assert!(
            tools
                .export_public()
                .await
                .unwrap()
                .contains("BEGIN PGP PUBLIC KEY BLOCK")
        );

        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let db = repo.join("aur-operator.db.tar.gz");
        // An empty database first, as for a new profile.
        tools.repo_add(&db, &[]).await.unwrap();
        assert!(repo.join("aur-operator.db").exists());
        assert!(repo.join("aur-operator.db.sig").exists());

        let pkg = repo.join("paru-2.0.4-1-x86_64.pkg.tar.zst");
        write_package(&pkg, &pkginfo("paru", "paru", "2.0.4-1", "x86_64"));
        tools.sign(&pkg).await.unwrap();
        let (public, _) = SignedPublicKey::from_string(&tools.export_public().await.unwrap()).unwrap();
        let sig = std::fs::read(repo.join("paru-2.0.4-1-x86_64.pkg.tar.zst.sig")).unwrap();
        DetachedSignature::from_bytes(&sig[..])
            .unwrap()
            .verify(&public, &std::fs::read(&pkg).unwrap())
            .unwrap();

        tools.repo_add(&db, std::slice::from_ref(&pkg)).await.unwrap();
        let listing = Command::new("bsdtar").arg("-tf").arg(&db).output().unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout);
        assert!(listing.contains("paru-2.0.4-1/desc"), "{listing}");
        assert!(repo.join("aur-operator.files.sig").exists());

        let names = tools.db_pkgnames(&db, "paru").await.unwrap();
        assert_eq!(names, ["paru"]);
        assert!(tools.db_pkgnames(&db, "yay").await.unwrap().is_empty());
        tools.repo_remove(&db, &names).await.unwrap();
        let listing = Command::new("bsdtar").arg("-tf").arg(&db).output().unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout);
        assert!(!listing.contains("paru-2.0.4-1"), "{listing}");
        let sig = std::fs::read(repo.join("aur-operator.db.sig")).unwrap();
        DetachedSignature::from_bytes(&sig[..])
            .unwrap()
            .verify(&public, &std::fs::read(&db).unwrap())
            .unwrap();
        assert!(tools.db_pkgnames(&db, "paru").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn generated_key_signs_and_must_match_the_published_key() {
        if !have("gpg") {
            eprintln!("skipped: gpg is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let gnupg = dir.path().join("gnupg");
        let new_key = |name: &str| {
            let key_file = dir.path().join(format!("{name}.asc"));
            std::fs::write(&key_file, Gpg::generate("aur-operator test").unwrap()).unwrap();
            key_file
        };
        let key = new_key("signing");
        let tools = Gpg::import(&gnupg, &key).await.unwrap();

        let file = dir.path().join("file");
        std::fs::write(&file, "signed").unwrap();
        tools.sign(&file).await.unwrap();
        let (public, _) = SignedPublicKey::from_string(&tools.export_public().await.unwrap()).unwrap();
        let sig = DetachedSignature::from_bytes(&std::fs::read(dir.path().join("file.sig")).unwrap()[..]).unwrap();
        sig.verify(&public, b"signed").unwrap();

        let published = dir.path().join("key.asc");
        signing_key::check_matches_published(&tools, &published).await.unwrap();
        std::fs::write(&published, tools.export_public().await.unwrap()).unwrap();
        signing_key::check_matches_published(&tools, &published).await.unwrap();

        // A restarted container keeps its emptyDir: a wrong key, then the right one again.
        let other = Gpg::import(&gnupg, &new_key("other")).await.unwrap();
        let err = signing_key::check_matches_published(&other, &published)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(tools.fingerprint()), "{err}");
        let restored = Gpg::import(&gnupg, &key).await.unwrap();
        assert_eq!(restored.fingerprint(), tools.fingerprint());
        signing_key::check_matches_published(&restored, &published)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn resumes_a_finish_interrupted_after_taking_the_uploads() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    // As if the publisher restarted right after moving the uploads.
    let frozen = e.root.join("publishing/znver4.paru.7/uid-znver4.paru.7-a");
    std::fs::create_dir_all(frozen.parent().unwrap()).unwrap();
    std::fs::rename(e.root.join("staging/znver4.paru.7/uid-znver4.paru.7-a"), &frozen).unwrap();
    e.p.audit().await.unwrap();
    assert!(frozen.join("a").exists(), "a Running build keeps its frozen uploads");

    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Succeeded);
    assert!(!e.root.join("publishing/znver4.paru.7").exists());
}

#[tokio::test]
async fn a_retry_completes_after_the_package_write_failed() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    *e.p.cluster.package_write_failures.lock().unwrap() = 1;
    let err = e.p.finish(&up, succeeded(&["a"])).await.unwrap_err();
    assert!(matches!(err, PublishError::Internal(_)), "{err}");
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Running);

    let artifacts = e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(artifacts[0].file, "paru-2.0.4-1-x86_64.pkg.tar.zst");
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Succeeded);
    assert!(e.package("znver4.paru").status.unwrap().published.is_some());
}

#[tokio::test]
async fn a_retry_completes_after_an_interrupted_install() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.upload(&up, "b", &pkginfo("paru-debug", "paru", "2.0.4-1", "x86_64"))
        .await;
    // As if the publisher stopped after taking the uploads and linking one.
    let frozen = e.root.join("publishing/znver4.paru.7/uid-znver4.paru.7-a");
    std::fs::create_dir_all(frozen.parent().unwrap()).unwrap();
    std::fs::rename(e.root.join("staging/znver4.paru.7/uid-znver4.paru.7-a"), &frozen).unwrap();
    std::fs::create_dir_all(e.repo()).unwrap();
    std::fs::hard_link(frozen.join("a"), e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst")).unwrap();

    let artifacts = e.p.finish(&up, succeeded(&["a", "b"])).await.unwrap();
    assert_eq!(artifacts.len(), 2);
    for a in &artifacts {
        assert!(e.repo().join(format!("{}.sig", a.file)).exists());
    }
}

#[tokio::test]
async fn repairs_a_split_build_with_one_file_missing() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.upload(&up, "b", &pkginfo("paru-debug", "paru", "2.0.4-1", "x86_64"))
        .await;
    e.p.finish(&up, succeeded(&["a", "b"])).await.unwrap();
    std::fs::remove_file(e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst")).unwrap();
    e.p.audit().await.unwrap();
    assert!(!e.repo().join("paru-debug-2.0.4-1-x86_64.pkg.tar.zst").exists());

    // The rebuild's intact sibling differs byte for byte (e.g. its build date).
    let name = e.add_paru_build(8, "2.0.4-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    e.upload(
        &up,
        "b",
        &format!("{}# rebuilt\n", pkginfo("paru-debug", "paru", "2.0.4-1", "x86_64")),
    )
    .await;
    e.p.finish(&up, succeeded(&["a", "b"])).await.unwrap();
    assert!(e.package("znver4.paru").status.unwrap().published.is_some());
}

#[tokio::test]
async fn a_late_authorization_failure_keeps_the_build_and_its_uploads() {
    let e = env();
    let up = e.uploader("znver4.paru.7", "znver4.paru.7-a").await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2.0.4-1", "x86_64")).await;
    // The check at the start of finish passes; the one before repo-add fails.
    *e.p.cluster.review_budget.lock().unwrap() = Some(1);
    let err = e.p.finish(&up, succeeded(&["a"])).await.unwrap_err();
    assert!(matches!(err, PublishError::Unavailable(_)), "{err}");
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Running);
    assert!(e.p.tools.repo_adds.lock().unwrap().is_empty());
    assert!(!e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst").exists());

    *e.p.cluster.review_budget.lock().unwrap() = None;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(e.build("znver4.paru.7").status.unwrap().phase, Phase::Succeeded);
}

#[tokio::test]
async fn audit_sweeps_files_an_interrupted_publish_left() {
    let e = env();
    publish_paru(&e).await;
    let leftover = e.repo().join("paru-2.0.5-1-x86_64.pkg.tar.zst");
    write_package(&leftover, &pkginfo("paru", "paru", "2.0.5-1", "x86_64"));
    std::fs::write(sig_path(&leftover), "sig").unwrap();
    std::fs::write(e.repo().join("paru-debug-2.0.5-1-x86_64.pkg.tar.zst.sig"), "sig").unwrap();

    e.p.audit().await.unwrap();
    assert_eq!(
        repo_files(&e),
        [
            "paru-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-2.0.4-1-x86_64.pkg.tar.zst.sig",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst.sig",
        ]
    );
    assert!(e.p.store.db_path("znver4", "x86_64").exists());

    let name = e.add_paru_build(8, "2.0.5-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(
        &up,
        "a",
        &format!("{}# different\n", pkginfo("paru", "paru", "2.0.5-1", "x86_64")),
    )
    .await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    assert_eq!(e.build(&name).status.unwrap().phase, Phase::Succeeded);
}

#[tokio::test]
async fn audit_keeps_the_file_pruning_kept() {
    let e = env();
    for (n, version) in [(1, "1-1"), (2, "2-1"), (3, "3-1")] {
        let name = e.add_paru_build(n, version);
        let up = e.uploader(&name, &format!("{name}-a")).await;
        e.upload(&up, "a", &pkginfo("paru", "paru", version, "x86_64")).await;
        e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    }
    let published = e.package("znver4.paru").status.unwrap().published.unwrap();
    assert_eq!(published.previous_files.unwrap(), ["paru-2-1-x86_64.pkg.tar.zst"]);

    e.p.audit().await.unwrap();
    assert_eq!(
        repo_files(&e),
        [
            "paru-2-1-x86_64.pkg.tar.zst",
            "paru-2-1-x86_64.pkg.tar.zst.sig",
            "paru-3-1-x86_64.pkg.tar.zst",
            "paru-3-1-x86_64.pkg.tar.zst.sig",
        ]
    );
}

#[tokio::test]
async fn audit_sweeps_nothing_without_a_database() {
    let e = env();
    std::fs::create_dir_all(e.repo()).unwrap();
    let file = e.repo().join("paru-2.0.4-1-x86_64.pkg.tar.zst");
    write_package(&file, &pkginfo("paru", "paru", "2.0.4-1", "x86_64"));

    e.p.audit().await.unwrap();
    assert!(file.exists());
}

#[tokio::test]
async fn audit_keeps_older_files_of_a_publication_recorded_before_previous_files() {
    let e = env();
    for (n, version) in [(1, "1-1"), (2, "2-1")] {
        let name = e.add_paru_build(n, version);
        let up = e.uploader(&name, &format!("{name}-a")).await;
        e.upload(&up, "a", &pkginfo("paru", "paru", version, "x86_64")).await;
        e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    }
    e.p.cluster.packages.lock().unwrap()[0]
        .status
        .as_mut()
        .unwrap()
        .published
        .as_mut()
        .unwrap()
        .previous_files = None;
    write_package(
        &e.repo().join("paru-3-1-x86_64.pkg.tar.zst"),
        &pkginfo("paru", "paru", "3-1", "x86_64"),
    );

    e.p.audit().await.unwrap();
    assert_eq!(
        repo_files(&e),
        [
            "paru-1-1-x86_64.pkg.tar.zst",
            "paru-1-1-x86_64.pkg.tar.zst.sig",
            "paru-2-1-x86_64.pkg.tar.zst",
            "paru-2-1-x86_64.pkg.tar.zst.sig",
        ]
    );
}

#[tokio::test]
async fn audit_keeps_files_only_the_database_lists() {
    let e = env();
    publish_paru(&e).await;
    // As if repo-add ran but recording the Package's status failed.
    e.p.cluster.packages.lock().unwrap()[0]
        .status
        .as_mut()
        .unwrap()
        .published = None;

    e.p.audit().await.unwrap();
    assert_eq!(
        repo_files(&e),
        [
            "paru-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-2.0.4-1-x86_64.pkg.tar.zst.sig",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst",
            "paru-debug-2.0.4-1-x86_64.pkg.tar.zst.sig",
        ]
    );
}

#[tokio::test]
async fn audit_sweeps_a_leftover_pruning_kept_for_want_of_a_previous_file() {
    let e = env();
    std::fs::create_dir_all(e.repo()).unwrap();
    write_package(
        &e.repo().join("paru-1-1-x86_64.pkg.tar.zst"),
        &pkginfo("paru", "paru", "1-1", "x86_64"),
    );
    let name = e.add_paru_build(2, "2-1");
    let up = e.uploader(&name, &format!("{name}-a")).await;
    e.upload(&up, "a", &pkginfo("paru", "paru", "2-1", "x86_64")).await;
    e.p.finish(&up, succeeded(&["a"])).await.unwrap();
    let published = e.package("znver4.paru").status.unwrap().published.unwrap();
    assert_eq!(published.previous_files, Some(vec![]));

    e.p.audit().await.unwrap();
    assert_eq!(
        repo_files(&e),
        ["paru-2-1-x86_64.pkg.tar.zst", "paru-2-1-x86_64.pkg.tar.zst.sig"]
    );
}
