//! The parts of `.SRCINFO` the builder needs: the dependencies to install.

use anyhow::{Result, bail};

/// The dependencies of every section (pkgbase and split packages): `depends`,
/// `makedepends` and `checkdepends`, generic and for `carch`, with their
/// version constraints, sorted and deduplicated. Each is checked with
/// [`check_dependency`].
pub fn dependencies(srcinfo: &str, carch: &str) -> Result<Vec<String>> {
    let mut deps = Vec::new();
    for line in srcinfo.lines() {
        let Some((key, value)) = line.trim().split_once(" = ") else {
            continue;
        };
        let base = key.strip_suffix(&format!("_{carch}")).unwrap_or(key);
        if !matches!(base, "depends" | "makedepends" | "checkdepends") {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        check_dependency(value)?;
        deps.push(value.to_owned());
    }
    deps.sort();
    deps.dedup();
    Ok(deps)
}

/// A dependency is a package name with an optional version constraint
/// (`foo`, `foo>=1.2`, `foo=1:2.0-1`). Anything else is refused, so nothing
/// from the repository can reach pacman as an option.
pub fn check_dependency(dep: &str) -> Result<()> {
    let name_end = dep.find(['<', '>', '=']).unwrap_or(dep.len());
    let (name, constraint) = dep.split_at(name_end);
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
        || (!version.is_empty()
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "@._+:~-".contains(c)));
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
\tmakedepends = ninja
\tmakedepends_x86_64 = nasm
\tmakedepends_aarch64 = arm-only
\tcheckdepends = diffutils
\tdepends = zlib>=1.2
\toptdepends = not-installed: for something

pkgname = example
\tdepends = zlib>=1.2

pkgname = example-data
\tarch = any
\tdepends =
";

    #[test]
    fn collects_all_sections_for_the_arch() {
        assert_eq!(
            dependencies(SRCINFO, "x86_64").unwrap(),
            ["diffutils", "nasm", "ninja", "zlib>=1.2"]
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
    fn a_bad_dependency_fails_the_parse() {
        assert!(dependencies("pkgbase = x\n\tdepends = --overwrite=*\n", "x86_64").is_err());
    }
}
