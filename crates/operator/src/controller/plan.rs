//! What the planner derives from a resolution, without I/O: each pkgbase's
//! facts from its `.SRCINFO`, the dependency edges between pkgbases, and who
//! wants each Package (`docs/design.md` § Package).

use std::collections::{BTreeMap, BTreeSet};

use aur_operator_api::Arch;
use aur_operator_api::crd::{Dependency, PackageSourceKind, PackageSourceRef, WantedBy, WantedByKind};
use srcinfo::Srcinfo;

use super::deps::{Dep, satisfied_by};
use super::resolve::Origin;
use crate::names::package_name;

/// The facts about one pkgbase at one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseFacts {
    pub pkgbase: String,
    pub source: PackageSourceRef,
    pub commit: String,
    /// `[epoch:]pkgver-pkgrel` from `.SRCINFO`.
    pub version: String,
    /// Every pkgname the build may produce, including `{pkgbase}-debug`.
    pub pkgnames: Vec<String>,
    /// `(pkgname, version)` and its provides, for matching dependencies.
    pub provides: Vec<(String, Vec<String>)>,
    /// `depends` of every package, `makedepends` and `checkdepends`, deduplicated.
    pub deps: Vec<String>,
    /// For VCS packages: the git sources whose upstream refs make up `vcsRef`.
    pub vcs_sources: Vec<VcsSource>,
}

/// A git source of a VCS package and the ref it follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VcsSource {
    pub url: String,
    /// `HEAD`, a branch or a tag. Sources pinned to a commit aren't listed.
    pub git_ref: String,
}

impl BaseFacts {
    pub fn new(source: PackageSourceRef, commit: String, srcinfo: &Srcinfo, arch: Arch, vcs: bool) -> BaseFacts {
        let arch = arch.pacman();
        let pkgbase = srcinfo.base.pkgbase.clone();
        let mut pkgnames: Vec<String> = srcinfo.pkgnames().map(str::to_owned).collect();
        let debug = format!("{pkgbase}-debug");
        if !pkgnames.contains(&debug) {
            pkgnames.push(debug);
        }
        let provides = srcinfo
            .pkgs()
            .iter()
            .map(|p| {
                let provides = srcinfo
                    .pkg
                    .provides
                    .arch(arch)
                    .chain(p.provides.arch(arch))
                    .map(str::to_owned)
                    .collect();
                (p.pkgname.clone(), provides)
            })
            .collect();
        let mut seen = BTreeSet::new();
        let deps = srcinfo
            .base
            .makedepends
            .arch(arch)
            .chain(srcinfo.base.checkdepends.arch(arch))
            .chain(srcinfo.pkg.depends.arch(arch))
            .chain(srcinfo.pkgs().iter().flat_map(|p| p.depends.arch(arch)))
            .filter(|d| seen.insert(*d))
            .map(str::to_owned)
            .collect();
        let vcs_sources = if vcs {
            srcinfo.base.source.arch(arch).filter_map(parse_git_source).collect()
        } else {
            Vec::new()
        };
        BaseFacts {
            pkgbase,
            source,
            commit,
            version: srcinfo.version(),
            pkgnames,
            provides,
            deps,
            vcs_sources,
        }
    }

    /// Does one of this pkgbase's packages meet `requirement`?
    pub fn satisfies(&self, requirement: &str) -> bool {
        self.provides
            .iter()
            .any(|(name, provides)| satisfied_by(requirement, name, &self.version, provides))
    }
}

/// A makepkg `source` entry as a git source: `[name::]git+URL[#fragment]`.
/// `#branch=` and `#tag=` follow that ref, no fragment follows `HEAD`, and
/// `#commit=` is pinned, so it isn't watched.
pub fn parse_git_source(entry: &str) -> Option<VcsSource> {
    let entry = entry.split_once("::").map_or(entry, |(_, e)| e);
    let rest = entry.strip_prefix("git+")?;
    let (url, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let url = url.split_once('?').map_or(url, |(u, _)| u);
    let fragment = fragment.split_once('?').map_or(fragment, |(f, _)| f);
    let git_ref = match fragment.split_once('=') {
        Some(("branch", b)) => format!("refs/heads/{b}"),
        Some(("tag", t)) => format!("refs/tags/{t}"),
        Some(("commit", _)) => return None,
        _ => "HEAD".to_owned(),
    };
    Some(VcsSource {
        url: url.to_owned(),
        git_ref,
    })
}

/// The source reference for a pkgbase.
pub fn source_ref(origin: &Origin, pkgbase: &str, aur_url: &str, source_url: Option<&str>) -> PackageSourceRef {
    match origin {
        Origin::Aur => PackageSourceRef {
            kind: PackageSourceKind::Aur,
            package_source: None,
            url: format!("{}/{pkgbase}.git", aur_url.trim_end_matches('/')),
            path: String::new(),
        },
        Origin::Source { source, path } => PackageSourceRef {
            kind: PackageSourceKind::PackageSource,
            package_source: Some(source.clone()),
            url: source_url.unwrap_or_default().to_owned(),
            path: path.clone(),
        },
    }
}

/// Dependency edges: for each pkgbase, the Packages that meet its
/// dependencies. Dependencies met by the official repos (`official`) or by
/// the pkgbase itself are skipped. Also returns, for each pkgbase, the
/// dependency strings no known pkgbase meets.
pub fn edges(
    profile: &str,
    facts: &BTreeMap<String, BaseFacts>,
    official: &BTreeSet<String>,
) -> (BTreeMap<String, Vec<Dependency>>, BTreeMap<String, Vec<String>>) {
    let mut edges = BTreeMap::new();
    let mut unmet = BTreeMap::new();
    for (pkgbase, f) in facts {
        let mut deps = Vec::new();
        let mut missing = Vec::new();
        for req in &f.deps {
            if official.contains(req) || f.satisfies(req) {
                continue;
            }
            // Prefer a pkgbase with a package of exactly that name over a provider.
            let name = Dep::parse(req).name;
            let provider = facts
                .values()
                .filter(|o| o.pkgbase != *pkgbase && o.satisfies(req))
                .min_by_key(|o| !o.provides.iter().any(|(n, _)| n == name));
            match provider {
                Some(o) => deps.push(Dependency {
                    package: package_name(profile, &o.pkgbase),
                    requirement: req.clone(),
                }),
                None => missing.push(req.clone()),
            }
        }
        deps.sort_by(|a, b| (&a.package, &a.requirement).cmp(&(&b.package, &b.requirement)));
        deps.dedup();
        edges.insert(pkgbase.clone(), deps);
        unmet.insert(pkgbase.clone(), missing);
    }
    (edges, unmet)
}

/// Who wants each pkgbase: the PackageSets that report one of its pkgnames,
/// and the pkgbases that depend on it.
pub fn wanted_by(
    profile: &str,
    sets: &BTreeMap<String, Vec<String>>,
    targets: &BTreeMap<String, String>,
    edges: &BTreeMap<String, Vec<Dependency>>,
) -> BTreeMap<String, Vec<WantedBy>> {
    let mut out: BTreeMap<String, BTreeSet<(u8, String)>> = BTreeMap::new();
    for (set, names) in sets {
        for name in names {
            if let Some(pkgbase) = targets.get(name) {
                out.entry(pkgbase.clone()).or_default().insert((0, set.clone()));
            }
        }
    }
    let by_name: BTreeMap<String, &String> = edges.keys().map(|b| (package_name(profile, b), b)).collect();
    for (pkgbase, deps) in edges {
        for dep in deps {
            if let Some(dep_base) = by_name.get(&dep.package) {
                out.entry((*dep_base).clone())
                    .or_default()
                    .insert((1, package_name(profile, pkgbase)));
            }
        }
    }
    out.into_iter()
        .map(|(base, w)| {
            let w = w
                .into_iter()
                .map(|(k, name)| WantedBy {
                    kind: if k == 0 {
                        WantedByKind::PackageSet
                    } else {
                        WantedByKind::Package
                    },
                    name,
                })
                .collect();
            (base, w)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aur(pkgbase: &str) -> PackageSourceRef {
        source_ref(&Origin::Aur, pkgbase, "https://aur.archlinux.org", None)
    }

    fn facts(srcinfo: &str) -> BaseFacts {
        let s: Srcinfo = srcinfo.parse().unwrap();
        let vcs = s.base.pkgbase.ends_with("-git");
        BaseFacts::new(aur(&s.base.pkgbase), "c0ffee".into(), &s, Arch::X86_64, vcs)
    }

    const SPLIT: &str = "pkgbase = foo\n\tpkgver = 1.2\n\tpkgrel = 3\n\tepoch = 1\n\tarch = x86_64\n\tarch = aarch64\n\
        \tmakedepends = cmake\n\tmakedepends_x86_64 = nasm\n\tmakedepends_aarch64 = arm-only\n\tcheckdepends = check-tool\n\
        \tdepends = glibc\n\tsource = foo-1.2.tar.gz\n\n\
        pkgname = foo\n\tprovides = libfoo.so=1-64\n\n\
        pkgname = foo-extras\n\tdepends = foo\n\tdepends = bar>=2\n\tprovides = foo-plugins=1.2\n";

    #[test]
    fn reads_facts_from_srcinfo() {
        let f = facts(SPLIT);
        assert_eq!(f.version, "1:1.2-3");
        assert_eq!(f.pkgnames, ["foo", "foo-extras", "foo-debug"]);
        assert_eq!(f.deps, ["cmake", "nasm", "check-tool", "glibc", "foo", "bar>=2"]);
        assert!(f.satisfies("libfoo.so=1-64"));
        assert!(f.satisfies("foo>=1:1"));
        assert!(f.satisfies("foo-plugins"));
        assert!(!f.satisfies("bar"));
        assert!(f.vcs_sources.is_empty());
    }

    #[test]
    fn parses_git_sources() {
        let s = |e| parse_git_source(e);
        assert_eq!(
            s("paru::git+https://github.com/Morganamilo/paru.git"),
            Some(VcsSource {
                url: "https://github.com/Morganamilo/paru.git".into(),
                git_ref: "HEAD".into()
            })
        );
        assert_eq!(s("git+https://x/y.git#branch=dev").unwrap().git_ref, "refs/heads/dev");
        assert_eq!(s("git+https://x/y.git#tag=v1?signed").unwrap().git_ref, "refs/tags/v1");
        assert_eq!(s("git+https://x/y.git?signed#tag=v1").unwrap().url, "https://x/y.git");
        assert_eq!(s("git+https://x/y.git#commit=abc"), None);
        assert_eq!(s("https://x/y.tar.gz"), None);
        assert_eq!(s("svn+https://x/y"), None);
    }

    #[test]
    fn vcs_packages_list_their_git_sources() {
        let f = facts(
            "pkgbase = paru-git\n\tpkgver = 2.0.r1.gabc\n\tpkgrel = 1\n\tarch = x86_64\n\
             \tsource = paru::git+https://github.com/Morganamilo/paru.git\n\tsource = extra.patch\n\n\
             pkgname = paru-git\n",
        );
        assert_eq!(f.vcs_sources.len(), 1);
        assert_eq!(f.vcs_sources[0].git_ref, "HEAD");
    }

    #[test]
    fn links_dependencies_and_reports_unmet_ones() {
        let mut all = BTreeMap::new();
        for s in [
            SPLIT,
            "pkgbase = bar\n\tpkgver = 2.1\n\tpkgrel = 1\n\tarch = any\n\tdepends = missing-thing\n\npkgname = bar\n",
            "pkgbase = bar-git\n\tpkgver = 3\n\tpkgrel = 1\n\tarch = any\n\tprovides = bar=3\n\npkgname = bar-git\n",
        ] {
            let f = facts(s);
            all.insert(f.pkgbase.clone(), f);
        }
        let official: BTreeSet<String> = ["cmake", "nasm", "check-tool", "glibc"].map(String::from).into();
        let (edges, unmet) = edges("znver4", &all, &official);
        // `foo` is met by its own pkgbase; `bar>=2` by bar, which has the exact name.
        assert_eq!(
            edges["foo"],
            [Dependency {
                package: "znver4.bar".into(),
                requirement: "bar>=2".into()
            }]
        );
        assert!(edges["bar"].is_empty());
        assert_eq!(unmet["bar"], ["missing-thing"]);
        assert!(unmet["foo"].is_empty());
    }

    #[test]
    fn computes_wanted_by() {
        let sets: BTreeMap<String, Vec<String>> = [
            (
                "shiva".to_owned(),
                vec!["foo-extras".to_owned(), "local-thing".to_owned()],
            ),
            ("vishnu".to_owned(), vec!["foo".to_owned()]),
        ]
        .into();
        let targets: BTreeMap<String, String> = [
            ("foo".to_owned(), "foo".to_owned()),
            ("foo-extras".to_owned(), "foo".to_owned()),
        ]
        .into();
        let edges: BTreeMap<String, Vec<Dependency>> = [
            (
                "foo".to_owned(),
                vec![Dependency {
                    package: "p.bar".into(),
                    requirement: "bar".into(),
                }],
            ),
            ("bar".to_owned(), vec![]),
        ]
        .into();
        let w = wanted_by("p", &sets, &targets, &edges);
        let names = |b: &str| w[b].iter().map(|w| (w.kind, w.name.as_str())).collect::<Vec<_>>();
        assert_eq!(
            names("foo"),
            [
                (WantedByKind::PackageSet, "shiva"),
                (WantedByKind::PackageSet, "vishnu")
            ]
        );
        assert_eq!(names("bar"), [(WantedByKind::Package, "p.foo")]);
    }
}
