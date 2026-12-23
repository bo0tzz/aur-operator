use anyhow::{Result, bail};
use srcinfo::Srcinfo;

/// The dependencies to install for building `info` on `carch`, each checked
/// with [`check_dependency`]. Runtime dependencies on the pkgbase's own
/// packages, or on what they provide, are left out: a split package may depend
/// on an unpublished sibling.
pub fn dependencies(info: &Srcinfo, carch: &str) -> Result<Vec<String>> {
    let pkgs = std::iter::once(&info.pkg).chain(&info.pkgs);
    let siblings: Vec<&str> = pkgs
        .clone()
        .flat_map(|p| std::iter::once(p.pkgname.as_str()).chain(p.provides.arch(carch).map(dependency_name)))
        .collect();
    let runtime = pkgs
        .flat_map(|p| p.depends.arch(carch))
        .filter(|dep| !siblings.contains(&dependency_name(dep)));
    let build = info
        .base
        .makedepends
        .arch(carch)
        .chain(info.base.checkdepends.arch(carch));
    let mut deps = Vec::new();
    for dep in runtime.chain(build).filter(|d| !d.is_empty()) {
        check_dependency(dep)?;
        deps.push(dep.to_owned());
    }
    deps.sort();
    deps.dedup();
    Ok(deps)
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

fn dependency_name(dep: &str) -> &str {
    &dep[..dep.find(['<', '>', '=']).unwrap_or(dep.len())]
}

/// A dependency is a package name with an optional version constraint
/// (`foo`, `foo>=1.2`, `foo=1:2.0-1`). Anything else is refused, so nothing
/// from the repository can reach pacman as an option.
pub fn check_dependency(dep: &str) -> Result<()> {
    let name = dependency_name(dep);
    let constraint = &dep[name.len()..];
    let name_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || "@_+".contains(c))
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c));
    let version = constraint
        .strip_prefix(">=")
        .or_else(|| constraint.strip_prefix("<="))
        .or_else(|| constraint.strip_prefix(['<', '>', '=']))
        .unwrap_or(constraint);
    let version_ok = constraint.is_empty()
        || (!version.is_empty() && version.bytes().all(|c| c.is_ascii_graphic() && !b"<>=/".contains(&c)));
    if !name_ok || !version_ok {
        bail!("invalid dependency {dep:?} in .SRCINFO");
    }
    Ok(())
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
\toptdepends = not-installed: for something
\tvalidpgpkeys = 0123456789abcdef0123456789ABCDEF01234567

pkgname = example
\tdepends = zlib>=1.2
\tdepends = example-data=1.0-1
\tdepends = example-assets>=1.0

pkgname = example-data
\tarch = any
\tprovides = example-assets=1.0
\tdepends =
";

    fn parse(s: &str) -> Srcinfo {
        s.parse().unwrap()
    }

    #[test]
    fn collects_all_sections_for_the_arch() {
        assert_eq!(
            dependencies(&parse(SRCINFO), "x86_64").unwrap(),
            ["diffutils", "example-data", "nasm", "ninja", "zlib>=1.2"]
        );
    }

    #[test]
    fn accepts_names_and_constraints() {
        for dep in [
            "zlib>=1.2",
            "pacman>6.1",
            "gcc-libs",
            "qt6-base=1:6.5-2",
            "lib32-glibc<2",
            "libc++",
            "python-foo<=2.0~rc1",
            "foo=1.0#rc1-1",
        ] {
            check_dependency(dep).unwrap();
        }
    }

    #[test]
    fn refuses_options_and_junk() {
        for dep in ["--config=/x", "-Sdd", "a b", "foo>=", "foo>=1 bar", ""] {
            assert!(check_dependency(dep).is_err(), "{dep:?}");
        }
    }

    #[test]
    fn a_bad_dependency_fails() {
        let info = parse("pkgbase = x\n\tpkgver = 1\n\tpkgrel = 1\n\tdepends = --overwrite=*\n\npkgname = x\n");
        assert!(dependencies(&info, "x86_64").is_err());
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
