//! Object names (`docs/design.md` § 2).
//!
//! A `Package` is named `{profile}.{pkgbase}`. A pkgbase may contain characters
//! object names can't (`+`, `_`, `@`, upper case); then the name is lowercased,
//! those characters become `-`, and a short hash of the real pkgbase is
//! appended, e.g. `znver4.gtk2-extra-3f9a`. A `PackageBuild` is
//! `{package}.{n}`, and its Job has the same name when that fits a label value.

use sha2::{Digest, Sha256};

/// Longest object name (a DNS subdomain).
const MAX_NAME: usize = 253;
/// Longest label value. A Job's name is copied into its pods' `job-name` label.
const MAX_LABEL: usize = 63;
/// Longest BuildProfile name the controller plans for. Generated names
/// embed it, so it has to leave them room.
pub const MAX_PROFILE: usize = 63;

/// A BuildProfile name the controller plans for: a DNS label (no dots, at most
/// 63 characters), so the first `.` of a Package name ends the profile.
pub fn is_profile_name(s: &str) -> bool {
    s.len() <= MAX_PROFILE && is_subdomain(s) && !s.contains('.')
}

/// The first `len` hex digits of the SHA-256 of `s`.
fn short_hash(s: &str, len: usize) -> String {
    let digest = Sha256::digest(s.as_bytes());
    hex::encode(digest)[..len].to_owned()
}

/// True for a DNS subdomain: dot-separated labels of `[a-z0-9-]` that start
/// and end with `[a-z0-9]`.
fn is_subdomain(s: &str) -> bool {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    s.len() <= MAX_NAME
        && s.split('.').all(|label| {
            label.starts_with(alnum) && label.ends_with(alnum) && label.chars().all(|c| alnum(c) || c == '-')
        })
}

/// Drops empty labels and the `-`s at the ends of each label.
fn clean_labels(s: &str) -> String {
    s.split('.')
        .map(|l| l.trim_matches('-'))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

/// The `Package` name for a pkgbase in a profile.
pub fn package_name(profile: &str, pkgbase: &str) -> String {
    let plain = format!("{profile}.{pkgbase}");
    // Keep the build suffix (`.{n}`) room to fit: 253 minus `.` and 10 digits.
    if is_subdomain(&plain) && plain.len() <= MAX_NAME - 11 {
        return plain;
    }
    let mut cleaned: String = pkgbase
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let max = (MAX_NAME - 11 - 1 - 5).saturating_sub(profile.len());
    cleaned = clean_labels(&cleaned);
    cleaned.truncate(max);
    let cleaned = clean_labels(&cleaned);
    let hash = short_hash(pkgbase, 4);
    if cleaned.is_empty() {
        format!("{profile}.{hash}")
    } else {
        format!("{profile}.{cleaned}-{hash}")
    }
}

/// The `PackageBuild` name for build `n` of a Package.
pub fn build_name(package: &str, n: u64) -> String {
    format!("{package}.{n}")
}

/// The build number in a `PackageBuild` name, if it is one of `package`'s.
pub fn build_number(package: &str, build: &str) -> Option<u64> {
    build.strip_prefix(package)?.strip_prefix('.')?.parse().ok()
}

/// The Job name for a build: the build's name when it fits a label value,
/// otherwise a prefix of it with a hash of the whole name.
pub fn job_name(build: &str) -> String {
    if build.len() <= MAX_LABEL {
        return build.to_owned();
    }
    let hash = short_hash(build, 8);
    let prefix = build[..MAX_LABEL - 9].trim_end_matches(['-', '.']);
    format!("{prefix}-{hash}")
}

/// The name of the ConfigMap holding a profile's `/config` files.
pub fn profile_config_map(profile: &str) -> String {
    format!("aur-operator-profile-{profile}")
}

/// A Host's ServiceAccount, and the Secret holding its report token under [`HOST_TOKEN_KEY`].
pub fn host_service_account(host: &str) -> String {
    format!("aur-operator-host-{host}")
}

pub const HOST_TOKEN_KEY: &str = "token";
/// On a Host's ServiceAccount and token Secret: the Host. The controller watches ServiceAccounts with this label.
pub const HOST_LABEL: &str = "aur-operator.bo0tzz.me/host";
/// The audience of host tokens. The API server refuses tokens for other audiences.
pub const INTAKE_AUDIENCE: &str = "aur-operator-intake";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_pass_through() {
        assert_eq!(package_name("znver4", "paru"), "znver4.paru");
        assert_eq!(package_name("x86-64", "python-foo.bar"), "x86-64.python-foo.bar");
    }

    #[test]
    fn profile_names_are_dns_labels() {
        assert!(is_profile_name("znver4"));
        assert!(is_profile_name("x86-64"));
        assert!(!is_profile_name("work.dev"));
        assert!(!is_profile_name(&"p".repeat(MAX_PROFILE + 1)));
    }

    #[test]
    fn long_profiles_and_pkgbases_still_fit() {
        let profile = "p".repeat(MAX_PROFILE);
        let name = package_name(&profile, &"X".repeat(300));
        assert!(name.len() <= MAX_NAME - 11, "{}", name.len());
        assert!(is_subdomain(&build_name(&name, u64::from(u32::MAX))));
        assert!(profile_config_map(&profile).len() <= MAX_NAME);
    }

    #[test]
    fn sanitizes_and_hashes_other_names() {
        let name = package_name("znver4", "gtk2_Extra");
        assert!(name.starts_with("znver4.gtk2-extra-"), "{name}");
        assert_eq!(name.len(), "znver4.gtk2-extra-".len() + 4);
        assert!(is_subdomain(&name));
        // Different pkgbases that clean up the same way get different names.
        assert_ne!(package_name("znver4", "a+b"), package_name("znver4", "a_b"));
        assert!(is_subdomain(&package_name("znver4", "libc++")));
        assert!(is_subdomain(&package_name("znver4", "_")));
        assert!(is_subdomain(&package_name("znver4", "@foo")));
        for pkgbase in ["foo..bar", "foo.-bar", "foo-.bar", ".foo", "foo."] {
            let name = package_name("znver4", pkgbase);
            assert!(is_subdomain(&name), "{pkgbase} -> {name}");
        }
        assert!(!is_subdomain("a..b"));
        assert!(!is_subdomain("a.-b"));
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(package_name("p", "Foo"), package_name("p", "Foo"));
    }

    #[test]
    fn long_names_fit_with_a_build_number() {
        let long = "a".repeat(300);
        let name = package_name("znver4", &long);
        assert!(is_subdomain(&build_name(&name, u32::MAX as u64)));
        assert!(build_name(&name, 9_999_999_999).len() <= MAX_NAME);
    }

    #[test]
    fn build_numbers_round_trip() {
        assert_eq!(build_number("znver4.paru", &build_name("znver4.paru", 7)), Some(7));
        assert_eq!(build_number("znver4.paru", "znver4.paru-bin.7"), None);
        assert_eq!(build_number("znver4.paru", "znver4.paru.x"), None);
    }

    #[test]
    fn job_names_fit_a_label() {
        assert_eq!(job_name("znver4.paru.7"), "znver4.paru.7");
        let long = format!("znver4.{}.12", "x".repeat(80));
        let job = job_name(&long);
        assert!(job.len() <= MAX_LABEL, "{job}");
        assert!(is_subdomain(&job));
        assert_ne!(job, job_name(&format!("znver4.{}.13", "x".repeat(80))));
    }
}
