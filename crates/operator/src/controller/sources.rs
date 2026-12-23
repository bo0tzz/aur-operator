//! PKGBUILD repos in paru's `[pkgbuilds]` layout: `PackageSource`s and the
//! built-in source for the reporter (`docs/design.md` § PackageSource).
//!
//! A repo is a tree of directories, scanned up to `depth` levels below
//! `path`. Each directory with a `PKGBUILD` and a `.SRCINFO` is one pkgbase.
//! The `.SRCINFO` must be committed: the controller never runs makepkg.

use std::path::{Path, PathBuf};

use anyhow::Context;
use srcinfo::Srcinfo;

use super::git;

/// One PKGBUILD repo to scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSpec {
    /// The `PackageSource`'s name, or [`BUILTIN`].
    pub name: String,
    pub url: String,
    pub git_ref: String,
    pub path: String,
    pub depth: u32,
    pub priority: i32,
}

/// The name of the built-in source, which holds `aur-operator-reporter`.
pub const BUILTIN: &str = "aur-operator";

/// A scanned repo.
#[derive(Clone, Debug)]
pub struct ScannedSource {
    pub spec: SourceSpec,
    /// The commit the scan saw.
    pub commit: String,
    pub pkgbuilds: Vec<FoundPkgbuild>,
    /// Directories with a PKGBUILD but no readable `.SRCINFO`.
    pub broken: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct FoundPkgbuild {
    /// The directory, relative to the repo root.
    pub path: String,
    pub srcinfo: Srcinfo,
    /// From an earlier scan: this scan couldn't read the `.SRCINFO`.
    pub stale: bool,
}

impl From<&aur_operator_api::crd::PackageSource> for SourceSpec {
    fn from(s: &aur_operator_api::crd::PackageSource) -> Self {
        SourceSpec {
            name: kube::ResourceExt::name_any(s),
            url: s.spec.url.clone(),
            git_ref: s.spec.git_ref.clone(),
            path: s.spec.path.clone(),
            depth: s.spec.depth,
            priority: s.spec.priority,
        }
    }
}

/// Clones a source and scans it.
pub async fn scan(spec: &SourceSpec, scratch: &Path) -> anyhow::Result<ScannedSource> {
    let dir = tempfile::tempdir_in(scratch).context("creating a clone directory")?;
    let clone = dir.path().join("repo");
    let commit = git::shallow_clone(&spec.url, &spec.git_ref, &clone)
        .await
        .with_context(|| format!("cloning {} at {}", spec.url, spec.git_ref))?;
    let root = clone.clone();
    let spec2 = spec.clone();
    let (pkgbuilds, broken) = tokio::task::spawn_blocking(move || scan_tree(&root, &spec2.path, spec2.depth)).await??;
    Ok(ScannedSource {
        spec: spec.clone(),
        commit,
        pkgbuilds,
        broken,
    })
}

/// Scans a checked-out tree. `sub` is the subdirectory to start in. Returns
/// the PKGBUILDs found and the directories whose `.SRCINFO` is missing or bad.
pub fn scan_tree(root: &Path, sub: &str, depth: u32) -> anyhow::Result<(Vec<FoundPkgbuild>, Vec<String>)> {
    let sub = sub.trim_matches('/');
    let start = if sub.is_empty() {
        root.to_path_buf()
    } else {
        root.join(sub)
    };
    // Refuse a path that leaves the repo (`..`, symlinks).
    let real_root = root.canonicalize()?;
    let real_start = match start.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(real_start.starts_with(&real_root), "path {sub:?} leaves the repo");

    let mut found = Vec::new();
    let mut broken = Vec::new();
    let mut queue: Vec<(PathBuf, u32)> = vec![(real_start, 0)];
    while let Some((dir, level)) = queue.pop() {
        let srcinfo_path = dir.join(".SRCINFO");
        if dir.join("PKGBUILD").is_file() {
            let rel = dir
                .strip_prefix(&real_root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .into_owned();
            if !srcinfo_path.is_file() {
                broken.push(rel);
            } else {
                match Srcinfo::from_path(&srcinfo_path) {
                    Ok(srcinfo) => found.push(FoundPkgbuild {
                        path: rel,
                        srcinfo,
                        stale: false,
                    }),
                    Err(e) => {
                        tracing::warn!(path = rel, "skipping a bad .SRCINFO: {e}");
                        broken.push(rel);
                    }
                }
                continue;
            }
        }
        if level >= depth {
            continue;
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            // file_type doesn't follow symlinks, so a link can't leave the repo.
            if entry.file_type()?.is_dir() {
                queue.push((entry.path(), level + 1));
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    broken.sort();
    Ok((found, broken))
}

/// Sources by priority, highest first; the built-in source wins over all.
/// Ties go by name, so the order is stable.
pub fn by_priority(sources: &mut [ScannedSource]) {
    sources.sort_by(|a, b| {
        let builtin = |s: &ScannedSource| s.spec.name == BUILTIN;
        builtin(b)
            .cmp(&builtin(a))
            .then(b.spec.priority.cmp(&a.spec.priority))
            .then(a.spec.name.cmp(&b.spec.name))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::git::tests::repo_with;

    pub const SRCINFO_FOO: &str =
        "pkgbase = foo\n\tpkgver = 1.0\n\tpkgrel = 1\n\tarch = x86_64\n\tdepends = bar>=2\n\npkgname = foo\n";

    #[test]
    fn scans_up_to_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (d, srcinfo) in [
            ("foo", true),
            ("group/bar", true),
            ("a/b/c/deep", true),
            ("nosrcinfo", false),
            ("nosrcinfo/child", true),
        ] {
            let p = root.join(d);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("PKGBUILD"), "").unwrap();
            if srcinfo {
                let name = d.rsplit('/').next().unwrap();
                std::fs::write(p.join(".SRCINFO"), SRCINFO_FOO.replace("foo", name)).unwrap();
            }
        }
        let paths = |depth| -> Vec<String> {
            scan_tree(root, "", depth)
                .unwrap()
                .0
                .into_iter()
                .map(|f| f.path)
                .collect()
        };
        assert_eq!(paths(2), ["foo", "group/bar", "nosrcinfo/child"]);
        assert_eq!(paths(4), ["a/b/c/deep", "foo", "group/bar", "nosrcinfo/child"]);
        assert_eq!(scan_tree(root, "", 2).unwrap().1, ["nosrcinfo"]);
        let (found, _) = scan_tree(root, "group", 1).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "group/bar");
        assert_eq!(found[0].srcinfo.base.pkgbase, "bar");
        assert!(scan_tree(root, "missing", 3).unwrap().0.is_empty());
        assert!(scan_tree(root, "..", 3).is_err());
    }

    #[test]
    fn a_pkgbuild_at_the_root_counts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("PKGBUILD"), "").unwrap();
        std::fs::write(dir.path().join(".SRCINFO"), SRCINFO_FOO).unwrap();
        let (found, _) = scan_tree(dir.path(), "", 0).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "");
    }

    #[tokio::test]
    async fn scans_a_clone() {
        let (repo, commit) = repo_with(&[("pkgs/foo/PKGBUILD", ""), ("pkgs/foo/.SRCINFO", SRCINFO_FOO)]).await;
        let spec = SourceSpec {
            name: "mine".into(),
            url: format!("file://{}", repo.path().display()),
            git_ref: "main".into(),
            path: "pkgs".into(),
            depth: 3,
            priority: 0,
        };
        let scratch = tempfile::tempdir().unwrap();
        let scanned = scan(&spec, scratch.path()).await.unwrap();
        assert_eq!(scanned.commit, commit);
        assert_eq!(scanned.pkgbuilds.len(), 1);
        assert_eq!(scanned.pkgbuilds[0].path, "pkgs/foo");
    }

    #[test]
    fn orders_by_priority() {
        let s = |name: &str, priority| ScannedSource {
            spec: SourceSpec {
                name: name.into(),
                url: String::new(),
                git_ref: String::new(),
                path: String::new(),
                depth: 1,
                priority,
            },
            commit: String::new(),
            pkgbuilds: vec![],
            broken: vec![],
        };
        let mut v = vec![s("low", 0), s(BUILTIN, -5), s("high", 10), s("also-high", 10)];
        by_priority(&mut v);
        let names: Vec<_> = v.iter().map(|s| s.spec.name.as_str()).collect();
        assert_eq!(names, [BUILTIN, "also-high", "high", "low"]);
    }
}
