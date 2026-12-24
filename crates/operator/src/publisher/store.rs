//! The publisher's disk layout (`docs/design.md` § Artifacts and storage):
//!
//! ```text
//! {root}/repo/{profile}/{arch}/   aur-operator.db, .files, packages, .sig files
//! {root}/repo/key.asc             the public signing key
//! {root}/logs/{package}/{build}.log
//! {root}/staging/{build}/{pod}/   uploads before finish
//! {root}/publishing/{build}/{pod}/ uploads while finish checks them
//! ```

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use aur_operator_api::paths;
use sha2::{Digest, Sha256};

use super::pkginfo::split_file_name;
use super::vercmp::vercmp;

/// The repo database's name: `[aur-operator]` in `pacman.conf`.
pub const DB_NAME: &str = "aur-operator";
/// Logs kept per Package.
pub const LOGS_PER_PACKAGE: usize = 10;

pub struct Store {
    root: PathBuf,
}

#[derive(Debug, Default, PartialEq)]
pub struct Pruned {
    pub deleted: Vec<String>,
    pub kept: Vec<String>,
}

/// A name that is safe as one path component: no separators, not `.` or
/// `..`, not hidden (staging uses hidden names for partial files).
pub fn safe_segment(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('.') && !s.contains(['/', '\\', '\0']) && s.len() <= 255
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Store { root: root.into() }
    }

    pub fn repo_root(&self) -> PathBuf {
        self.root.join("repo")
    }

    pub fn repo_dir(&self, profile: &str, arch: &str) -> PathBuf {
        self.repo_root().join(profile).join(arch)
    }

    /// The `repo-add` database path; repo-add also creates the `aur-operator.db`
    /// symlink and the `.files` database next to it.
    pub fn db_path(&self, profile: &str, arch: &str) -> PathBuf {
        self.repo_dir(profile, arch).join(format!("{DB_NAME}.db.tar.gz"))
    }

    pub fn key_path(&self) -> PathBuf {
        self.repo_root().join("key.asc")
    }

    pub fn staging_build_dir(&self, build: &str) -> PathBuf {
        self.root.join("staging").join(build)
    }

    pub fn staging_dir(&self, build: &str, pod_uid: &str) -> PathBuf {
        self.staging_build_dir(build).join(pod_uid)
    }

    /// Where `finish` moves a pod's uploads before checking them, out of
    /// reach of further uploads.
    pub fn publishing_build_dir(&self, build: &str) -> PathBuf {
        self.root.join("publishing").join(build)
    }

    pub fn publishing_dir(&self, build: &str, pod_uid: &str) -> PathBuf {
        self.publishing_build_dir(build).join(pod_uid)
    }

    pub fn staging_root(&self) -> PathBuf {
        self.root.join("staging")
    }

    pub fn publishing_root(&self) -> PathBuf {
        self.root.join("publishing")
    }

    pub fn log_dir(&self, package: &str) -> PathBuf {
        self.root.join("logs").join(package)
    }

    pub fn log_path(&self, package: &str, build: &str) -> PathBuf {
        self.log_dir(package).join(format!("{build}.log"))
    }

    /// The URL of a repo file, relative to the public base URL.
    pub fn artifact_url(profile: &str, arch: &str, file: &str) -> String {
        format!("{}/{profile}/{arch}/{}", paths::REPO, percent_encode(file))
    }

    /// The path an artifact URL points to, if it is a well-formed repo URL.
    pub fn artifact_path(&self, url: &str) -> Option<PathBuf> {
        let rest = url.strip_prefix(paths::REPO)?.strip_prefix('/')?;
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [profile, arch, file] => {
                let file = percent_decode(file)?;
                [profile, arch, file.as_str()]
                    .iter()
                    .all(|p| safe_segment(p))
                    .then(|| self.repo_dir(profile, arch).join(&file))
            }
            _ => None,
        }
    }

    /// `sha256:<hex>` and the size of a file.
    pub async fn digest(&self, path: &Path) -> std::io::Result<(String, u64)> {
        let p = path.to_owned();
        tokio::task::spawn_blocking(move || sha256_file(&p))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Deletes all but the current and the previous file of each of
    /// `pkgnames` in a repo directory, with their signatures. `current` are the
    /// files just published, `previous` the files of the publication before
    /// (the database hosts may still have). A pkgname with no previous file
    /// keeps its newest other file. Stops early once `may_write` says no.
    /// Returns the deleted and the kept file names.
    pub async fn prune(
        &self,
        dir: &Path,
        pkgnames: &[&str],
        current: &[String],
        previous: &[String],
        may_write: impl Fn() -> bool,
    ) -> std::io::Result<Pruned> {
        let mut by_name: HashMap<&str, Vec<(String, String)>> = HashMap::new();
        let mut entries = tokio::fs::read_dir(dir).await?;
        let mut files = Vec::new();
        while let Some(e) = entries.next_entry().await? {
            if let Some(name) = e.file_name().to_str() {
                files.push(name.to_owned());
            }
        }
        for file in &files {
            if let Some((name, version)) = split_file_name(file)
                && let Some(&n) = pkgnames.iter().find(|&&n| n == name)
            {
                by_name.entry(n).or_default().push((file.clone(), version.to_owned()));
            }
        }
        let mut deleted = Vec::new();
        let mut kept = Vec::new();
        for (_, mut versions) in by_name {
            versions.retain(|(f, _)| !current.contains(f));
            versions.sort_by(|a, b| vercmp(&b.1, &a.1));
            let keep = match versions.iter().find(|(f, _)| previous.contains(f)) {
                Some((f, _)) => f.clone(),
                None => versions.first().map(|(f, _)| f.clone()).unwrap_or_default(),
            };
            if !keep.is_empty() {
                kept.push(keep.clone());
            }
            for (file, _) in versions {
                if file == keep {
                    continue;
                }
                if !may_write() {
                    break;
                }
                remove_if_exists(&dir.join(&file)).await?;
                if !may_write() {
                    break;
                }
                remove_if_exists(&dir.join(format!("{file}.sig"))).await?;
                deleted.push(file);
            }
        }
        deleted.sort();
        kept.sort();
        Ok(Pruned { deleted, kept })
    }

    /// Keeps the newest [`LOGS_PER_PACKAGE`] logs of a package, by build number.
    pub async fn prune_logs(&self, package: &str) -> std::io::Result<()> {
        let dir = self.log_dir(package);
        let mut entries = tokio::fs::read_dir(&dir).await?;
        let mut logs = Vec::new();
        while let Some(e) = entries.next_entry().await? {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(build) = name.strip_suffix(".log") else {
                continue;
            };
            let n: u64 = build
                .strip_prefix(package)
                .and_then(|r| r.strip_prefix('.'))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            logs.push((n, name));
        }
        logs.sort();
        let excess = logs.len().saturating_sub(LOGS_PER_PACKAGE);
        for (_, name) in &logs[..excess] {
            remove_if_exists(&dir.join(name)).await?;
        }
        Ok(())
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters and `:@+`,
/// so a pkgver with `#` or `?` stays part of the path.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~:@+".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub async fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((format!("sha256:{}", hex::encode(hasher.finalize())), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_paths_stay_in_the_repo() {
        let store = Store::new("/data");
        assert_eq!(
            store.artifact_path("/pacman/repo/znver4/x86_64/paru-2.0.4-1-x86_64.pkg.tar.zst"),
            Some(PathBuf::from(
                "/data/repo/znver4/x86_64/paru-2.0.4-1-x86_64.pkg.tar.zst"
            ))
        );
        for bad in [
            "/pacman/repo/znver4/../../etc/passwd",
            "/pacman/repo/../x86_64/f",
            "/pacman/repo/znver4/x86_64/",
            "/pacman/repo/a/b/c/d",
            "pacman/repo/a/b/c",
            "/repo/a/b/c",
            "/pacman/repo/a/b/..%2Fc",
            "/pacman/repo/a/b/%zz",
        ] {
            assert_eq!(store.artifact_path(bad), None, "{bad}");
        }
        let file = "foo-1.0#rc?1+x-1-any.pkg.tar.zst";
        let url = Store::artifact_url("znver4", "x86_64", file);
        assert_eq!(url, "/pacman/repo/znver4/x86_64/foo-1.0%23rc%3F1+x-1-any.pkg.tar.zst");
        assert_eq!(
            store.artifact_path(&url),
            Some(PathBuf::from("/data/repo/znver4/x86_64").join(file))
        );
    }

    #[tokio::test]
    async fn prunes_all_but_current_and_previous() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let files = [
            "foo-1.0-1-x86_64.pkg.tar.zst",
            "foo-1.1-1-x86_64.pkg.tar.zst",
            "foo-1.10-1-x86_64.pkg.tar.zst",
            "foo-1.9-1-x86_64.pkg.tar.zst",
            "foo-bar-0.1-1-x86_64.pkg.tar.zst",
            "foo-bar-0.2-1-x86_64.pkg.tar.zst",
            "foo-bar-0.3-1-x86_64.pkg.tar.zst",
            "other-1-1-any.pkg.tar.zst",
            "other-2-1-any.pkg.tar.zst",
            "other-3-1-any.pkg.tar.zst",
        ];
        for f in files {
            std::fs::write(dir.path().join(f), f).unwrap();
            std::fs::write(dir.path().join(format!("{f}.sig")), f).unwrap();
        }
        let pruned = store
            .prune(
                dir.path(),
                &["foo"],
                &["foo-1.10-1-x86_64.pkg.tar.zst".into()],
                &[],
                || true,
            )
            .await
            .unwrap();
        // 1.10 is current, 1.9 the previous; foo-bar and other are other pkgnames.
        assert_eq!(
            pruned.deleted,
            ["foo-1.0-1-x86_64.pkg.tar.zst", "foo-1.1-1-x86_64.pkg.tar.zst"]
        );
        assert_eq!(pruned.kept, ["foo-1.9-1-x86_64.pkg.tar.zst"]);
        assert!(!dir.path().join("foo-1.0-1-x86_64.pkg.tar.zst.sig").exists());
        assert!(dir.path().join("foo-1.9-1-x86_64.pkg.tar.zst.sig").exists());
        assert!(dir.path().join("foo-bar-0.1-1-x86_64.pkg.tar.zst").exists());
    }

    #[tokio::test]
    async fn keeps_the_previous_publication_after_a_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        for f in [
            "foo-3-1-any.pkg.tar.zst",
            "foo-2-1-any.pkg.tar.zst",
            "foo-1-1-any.pkg.tar.zst",
        ] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        // 2 was published before 1; 3 is older still, though newer by version.
        let pruned = store
            .prune(
                dir.path(),
                &["foo"],
                &["foo-1-1-any.pkg.tar.zst".into()],
                &["foo-2-1-any.pkg.tar.zst".into()],
                || true,
            )
            .await
            .unwrap();
        assert_eq!(pruned.deleted, ["foo-3-1-any.pkg.tar.zst"]);
        assert_eq!(pruned.kept, ["foo-2-1-any.pkg.tar.zst"]);
    }

    #[tokio::test]
    async fn deletes_nothing_once_it_may_no_longer_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        for f in [
            "foo-1-1-any.pkg.tar.zst",
            "foo-2-1-any.pkg.tar.zst",
            "foo-3-1-any.pkg.tar.zst",
        ] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        let pruned = store
            .prune(dir.path(), &["foo"], &["foo-3-1-any.pkg.tar.zst".into()], &[], || false)
            .await
            .unwrap();
        assert!(pruned.deleted.is_empty());
        assert!(dir.path().join("foo-1-1-any.pkg.tar.zst").exists());
    }

    #[tokio::test]
    async fn keeps_ten_logs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        std::fs::create_dir_all(store.log_dir("znver4.paru")).unwrap();
        for n in 1..=12 {
            std::fs::write(store.log_path("znver4.paru", &format!("znver4.paru.{n}")), "log").unwrap();
        }
        store.prune_logs("znver4.paru").await.unwrap();
        let mut left: Vec<_> = std::fs::read_dir(store.log_dir("znver4.paru"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left.len(), 10);
        assert!(!left.contains(&"znver4.paru.1.log".to_owned()));
        assert!(!left.contains(&"znver4.paru.2.log".to_owned()));
        assert!(left.contains(&"znver4.paru.12.log".to_owned()));
    }

    #[tokio::test]
    async fn digests_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let f = dir.path().join("f");
        std::fs::write(&f, "a").unwrap();
        let (d1, s1) = store.digest(&f).await.unwrap();
        assert_eq!(s1, 1);
        assert_eq!(
            d1,
            "sha256:ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"
        );
        std::fs::write(&f, "bb").unwrap();
        let (d2, s2) = store.digest(&f).await.unwrap();
        assert_ne!(d1, d2);
        assert_eq!(s2, 2);
    }
}
