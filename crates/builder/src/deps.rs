use alpm::{Depend, Version};
use alpm_utils::depends::{satisfies_dep, satisfies_provide};
use anyhow::{Result, bail};
use srcinfo::Srcinfo;

/// The dependencies to install for building `info` on `carch`. makepkg checks
/// the global `depends`, makedepends and checkdepends before it builds, so all
/// of those are kept. A split package's own `depends` that a sibling output
/// satisfies are left out, since that sibling may be unpublished.
pub fn dependencies(info: &Srcinfo, carch: &str) -> Vec<String> {
    let version = Version::new(info.version());
    let built_here = |dep: &str| {
        let dep = Depend::new(dep);
        info.pkgs.iter().any(|p| {
            satisfies_dep(&dep, &p.pkgname, &version)
                || p.provides
                    .arch(carch)
                    .any(|provide| satisfies_provide(&dep, Depend::new(provide)))
        })
    };
    let split = info
        .pkgs
        .iter()
        .flat_map(|p| p.depends.arch(carch))
        .filter(|dep| !built_here(dep));
    let global = info
        .pkg
        .depends
        .arch(carch)
        .chain(info.base.makedepends.arch(carch))
        .chain(info.base.checkdepends.arch(carch));
    let mut deps: Vec<String> = global
        .chain(split)
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect();
    deps.sort();
    deps.dedup();
    deps
}

/// The fingerprints in `validpgpkeys`, for verifying signed sources.
pub fn pgp_keys(info: &Srcinfo) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for fpr in &info.base.valid_pgp_keys {
        if fpr.len() != 40 || !fpr.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid validpgpkeys entry {fpr:?} in .SRCINFO");
        }
        keys.push(fpr.to_ascii_uppercase());
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRCINFO: &str = "\
pkgbase = example
\tpkgver = 1.0
\tpkgrel = 1
\tarch = x86_64
\tarch = aarch64
\tmakedepends = ninja
\tmakedepends = example-data
\tmakedepends_x86_64 = nasm
\tmakedepends_aarch64 = arm-only
\tcheckdepends = diffutils
\tdepends = zlib>=1.2
\tdepends = example-assets
\toptdepends = not-installed: for something
\tvalidpgpkeys = 0123456789abcdef0123456789ABCDEF01234567

pkgname = example
\tdepends = zlib>=1.2
\tdepends = example-data=1.0-1
\tdepends = example-assets>=1.0
\tdepends = example-old>=2

pkgname = example-data
\tarch = any
\tprovides = example-assets=1.0
\tprovides = example-old=1
\tdepends =
";

    fn parse(s: &str) -> Srcinfo {
        s.parse().unwrap()
    }

    #[test]
    fn collects_all_sections_for_the_arch() {
        assert_eq!(
            dependencies(&parse(SRCINFO), "x86_64"),
            [
                "diffutils",
                "example-assets",
                "example-data",
                "example-old>=2",
                "nasm",
                "ninja",
                "zlib>=1.2"
            ]
        );
    }

    #[test]
    fn pgp_keys_are_full_fingerprints() {
        assert_eq!(
            pgp_keys(&parse(SRCINFO)).unwrap(),
            ["0123456789ABCDEF0123456789ABCDEF01234567"]
        );
        let bad = parse("pkgbase = x\n\tpkgver = 1\n\tpkgrel = 1\n\tvalidpgpkeys = DEADBEEF\n\npkgname = x\n");
        assert!(pgp_keys(&bad).is_err());
    }
}
