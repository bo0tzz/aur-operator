//! The parts of `.SRCINFO` the builder needs: the dependencies to install.

use anyhow::{Result, bail};

/// The dependencies of every section (pkgbase and split packages): `depends`,
/// `makedepends` and `checkdepends`, generic and for `carch`, with their
/// version constraints, sorted and deduplicated. Each is checked with
/// [`check_dependency`]. Runtime `depends` on packages this pkgbase builds
/// itself are left out: a split package may depend on an unpublished sibling.
pub fn dependencies(srcinfo: &str, carch: &str) -> Result<Vec<String>> {
    let entries: Vec<(&str, &str)> = srcinfo
        .lines()
        .filter_map(|line| line.trim().split_once(" = "))
        .map(|(k, v)| (k, v.trim()))
        .collect();
    let siblings: Vec<&str> = entries
        .iter()
        .filter(|(k, _)| *k == "pkgname")
        .map(|(_, v)| *v)
        .collect();
    let mut deps = Vec::new();
    for (key, value) in entries {
        let base = key.strip_suffix(&format!("_{carch}")).unwrap_or(key);
        if value.is_empty() || !matches!(base, "depends" | "makedepends" | "checkdepends") {
            continue;
        }
        check_dependency(value)?;
        let name = &value[..value.find(['<', '>', '=']).unwrap_or(value.len())];
        if base != "depends" || !siblings.contains(&name) {
            deps.push(value.to_owned());
        }
    }
    deps.sort();
    deps.dedup();
    Ok(deps)
}

/// The fingerprints in `validpgpkeys`, for verifying signed sources.
pub fn pgp_keys(srcinfo: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for line in srcinfo.lines() {
        if let Some(("validpgpkeys", value)) = line.trim().split_once(" = ") {
            let fpr = value.trim();
            if fpr.len() != 40 || !fpr.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("invalid validpgpkeys entry {fpr:?} in .SRCINFO");
            }
            keys.push(fpr.to_ascii_uppercase());
        }
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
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
\tmakedepends = example-data
\tdepends = zlib>=1.2
\toptdepends = not-installed: for something

pkgname = example
\tdepends = zlib>=1.2
\tdepends = example-data=1.0-1

pkgname = example-data
\tarch = any
\tdepends =
";

    #[test]
    fn collects_all_sections_for_the_arch() {
        assert_eq!(
            dependencies(SRCINFO, "x86_64").unwrap(),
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

    #[test]
    fn pgp_keys_are_full_fingerprints() {
        let srcinfo = "pkgbase = x\n\tvalidpgpkeys = 0123456789abcdef0123456789ABCDEF01234567\n";
        assert_eq!(pgp_keys(srcinfo).unwrap(), ["0123456789ABCDEF0123456789ABCDEF01234567"]);
        assert!(pgp_keys("pkgbase = x\n\tvalidpgpkeys = --recv-keys\n").is_err());
        assert!(pgp_keys("pkgbase = x\n\tvalidpgpkeys = DEADBEEF\n").is_err());
    }
}
