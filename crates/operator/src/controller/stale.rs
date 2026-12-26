//! Which needs of a publication (`Published.needs`) the official repos and a
//! profile's own Packages no longer meet.

use std::collections::{BTreeMap, BTreeSet};

/// What meets needs now.
#[derive(Debug, Default)]
pub struct Providers {
    /// By need name: the versions of the official `provides` entries with
    /// that name (`libfoo.so` → `1-64`), and of the official package with that
    /// name (`python` → `3.13.1-1`).
    pub official: BTreeMap<String, Vec<String>>,
    /// The `provides` of every published Package in the profile.
    pub ours: BTreeSet<String>,
}

impl Providers {
    /// The needs nothing meets any more. A need that nothing provides at
    /// all isn't counted: it was never met by a package, e.g. a library that
    /// glibc ships without a `provides` entry.
    pub fn stale(&self, needs: &[String]) -> Vec<String> {
        needs.iter().filter(|n| self.is_stale(n)).cloned().collect()
    }

    fn is_stale(&self, need: &str) -> bool {
        let Some((name, version)) = need.split_once('=') else {
            return false;
        };
        if self.ours.contains(need) {
            return false;
        }
        let ours = self
            .ours
            .iter()
            .any(|p| p.split_once('=').is_some_and(|(n, _)| n == name));
        let official = self.official.get(name).map_or(&[][..], Vec::as_slice);
        if official.is_empty() && !ours {
            return false;
        }
        if name.contains(".so") {
            !official.iter().any(|v| v == version)
        } else {
            !official.iter().any(|v| language_matches(v, version))
        }
    }
}

/// Is a package version (`[epoch:]pkgver-pkgrel`) the language version
/// `need`, which may leave out trailing parts (`3.13` for `3.13.1`)?
fn language_matches(version: &str, need: &str) -> bool {
    let version = version.split_once(':').map_or(version, |(_, v)| v);
    let pkgver = version.rsplit_once('-').map_or(version, |(v, _)| v);
    pkgver == need || pkgver.strip_prefix(need).is_some_and(|rest| rest.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn providers(official: &[(&str, &[&str])], ours: &[&str]) -> Providers {
        Providers {
            official: official
                .iter()
                .map(|(n, vs)| (n.to_string(), vs.iter().map(|v| v.to_string()).collect()))
                .collect(),
            ours: ours.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn needs(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_soname_bump_makes_the_old_soname_stale() {
        let p = providers(&[("libboost_filesystem.so", &["1.93.0-64"])], &[]);
        assert_eq!(
            p.stale(&needs(&[
                "libboost_filesystem.so=1.86.0-64",
                "libboost_filesystem.so=1.93.0-64"
            ])),
            needs(&["libboost_filesystem.so=1.86.0-64"])
        );
    }

    #[test]
    fn a_soname_nobody_provides_isnt_judged() {
        let p = providers(&[], &[]);
        assert!(p.stale(&needs(&["libc.so=6-64", "python=3.13"])).is_empty());
    }

    #[test]
    fn the_profiles_own_packages_meet_needs() {
        let p = providers(&[], &["libfoo.so=2-64"]);
        assert_eq!(
            p.stale(&needs(&["libfoo.so=1-64", "libfoo.so=2-64"])),
            needs(&["libfoo.so=1-64"])
        );
    }

    #[test]
    fn language_versions_match_by_prefix() {
        let p = providers(
            &[
                ("python", &["3.14.2-1"]),
                ("perl", &["5.42.0-1"]),
                ("ruby", &["1:3.4.7-2"]),
                ("ghc", &["9.6.6-1"]),
            ],
            &[],
        );
        assert_eq!(
            p.stale(&needs(&[
                "python=3.13",
                "python=3.14",
                "perl=5.42",
                "ruby=3.4",
                "ghc=9.6.6",
                "ghc=9.4.8",
                "python=3.1",
            ])),
            needs(&["python=3.13", "ghc=9.4.8", "python=3.1"])
        );
    }
}
