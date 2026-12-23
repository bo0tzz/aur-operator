//! The report a host sends (`docs/design.md` § 1): its AUR-sourced packages, in
//! the output format of `pacman -Qm`.
//!
//! ```text
//! paru 2.0.4-1
//! visual-studio-code-bin 1.96.2-1
//! ```
//!
//! One package per line, name and installed version separated by one space,
//! lines ending in `\n`, sorted by name, names unique. The parser ignores empty
//! lines and accepts any order (pacman's order isn't guaranteed to be Rust's
//! byte order); it rejects duplicates. The printer always writes sorted lines.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A host's report: package name → installed version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    packages: BTreeMap<String, Version>,
}

impl Report {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a package. Returns the previous version if the name was there already.
    pub fn insert(&mut self, name: PackageName, version: Version) -> Option<Version> {
        self.packages.insert(name.0, version)
    }

    pub fn get(&self, name: &str) -> Option<&Version> {
        self.packages.get(name)
    }

    pub fn len(&self) -> usize {
        self.packages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// The packages, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Version)> {
        self.packages.iter().map(|(n, v)| (n.as_str(), v))
    }

    /// Parses a report body.
    pub fn parse(body: &str) -> Result<Self, ParseError> {
        let mut report = Report::new();
        for (index, line) in body.split('\n').enumerate() {
            if line.is_empty() {
                continue;
            }
            let err = |kind| ParseError { line: index + 1, kind };
            let (name, version) = line.split_once(' ').ok_or(err(ParseErrorKind::MissingVersion))?;
            let name: PackageName = name.parse().map_err(|_| err(ParseErrorKind::InvalidName))?;
            if version.contains(' ') {
                return Err(err(ParseErrorKind::ExtraField));
            }
            let version: Version = version.parse().map_err(|_| err(ParseErrorKind::InvalidVersion))?;
            if report.packages.contains_key(name.as_str()) {
                return Err(err(ParseErrorKind::Duplicate(name.0)));
            }
            report.insert(name, version);
        }
        Ok(report)
    }

    /// The report as `PackageSet.spec.packages`.
    pub fn to_packages(&self) -> Vec<ReportedPackage> {
        self.iter()
            .map(|(name, version)| ReportedPackage {
                name: name.to_owned(),
                version: version.to_string(),
            })
            .collect()
    }

    /// Reads `PackageSet.spec.packages` back into a report, checking it as the
    /// parser would.
    pub fn from_packages(packages: &[ReportedPackage]) -> Result<Self, ParseError> {
        let mut report = Report::new();
        for (index, p) in packages.iter().enumerate() {
            let err = |kind| ParseError { line: index + 1, kind };
            let name: PackageName = p.name.parse().map_err(|_| err(ParseErrorKind::InvalidName))?;
            let version: Version = p.version.parse().map_err(|_| err(ParseErrorKind::InvalidVersion))?;
            if report.insert(name, version).is_some() {
                return Err(err(ParseErrorKind::Duplicate(p.name.clone())));
            }
        }
        Ok(report)
    }
}

impl FromStr for Report {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Report::parse(s)
    }
}

/// Prints the report body: sorted lines, each ending in `\n`. An empty report
/// prints as the empty string.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, version) in self.iter() {
            writeln!(f, "{name} {version}")?;
        }
        Ok(())
    }
}

impl FromIterator<(PackageName, Version)> for Report {
    /// Collects packages; a later duplicate name replaces an earlier one.
    fn from_iter<I: IntoIterator<Item = (PackageName, Version)>>(iter: I) -> Self {
        let mut report = Report::new();
        for (name, version) in iter {
            report.insert(name, version);
        }
        report
    }
}

/// One line of a report, as stored in `PackageSet.spec.packages`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReportedPackage {
    /// The installed package's name (a pkgname, not a pkgbase).
    pub name: String,
    /// The installed version, `[epoch:]pkgver-pkgrel`.
    pub version: String,
}

/// Where and why a report body failed to parse.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {kind}")]
pub struct ParseError {
    /// 1-based line number (or entry number, for [`Report::from_packages`]).
    pub line: usize,
    pub kind: ParseErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseErrorKind {
    #[error("expected \"<name> <version>\", found no space")]
    MissingVersion,
    #[error("expected \"<name> <version>\", found more than one space")]
    ExtraField,
    #[error("invalid package name")]
    InvalidName,
    #[error("invalid version, expected [epoch:]pkgver-pkgrel")]
    InvalidVersion,
    #[error("duplicate package {0:?}")]
    Duplicate(String),
}

/// A pacman package name: ASCII letters, digits and `@._+-`, not starting with
/// `-` or `.` (makepkg's rule).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackageName(String);

impl PackageName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid package name {0:?}")]
pub struct InvalidPackageName(pub String);

impl FromStr for PackageName {
    type Err = InvalidPackageName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid = !s.is_empty()
            && !s.starts_with(['-', '.'])
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b));
        if valid {
            Ok(PackageName(s.to_owned()))
        } else {
            Err(InvalidPackageName(s.to_owned()))
        }
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A pacman version, `[epoch:]pkgver-pkgrel`.
///
/// This only checks the shape. Comparing versions is alpm's `vercmp`, which
/// lives with the controller.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    full: String,
    /// Byte offset of `pkgver` in `full` (after `epoch:`, or 0).
    pkgver_start: usize,
    /// Byte offset of the `-` before `pkgrel`.
    pkgrel_dash: usize,
}

impl Version {
    /// The epoch, if the version has one.
    pub fn epoch(&self) -> Option<&str> {
        (self.pkgver_start > 0).then(|| &self.full[..self.pkgver_start - 1])
    }

    pub fn pkgver(&self) -> &str {
        &self.full[self.pkgver_start..self.pkgrel_dash]
    }

    pub fn pkgrel(&self) -> &str {
        &self.full[self.pkgrel_dash + 1..]
    }

    pub fn as_str(&self) -> &str {
        &self.full
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid version {0:?}, expected [epoch:]pkgver-pkgrel")]
pub struct InvalidVersion(pub String);

impl FromStr for Version {
    type Err = InvalidVersion;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidVersion(s.to_owned());
        let pkgver_start = match s.split_once(':') {
            Some((epoch, _)) if is_digits(epoch) => epoch.len() + 1,
            Some(_) => return Err(invalid()),
            None => 0,
        };
        let pkgrel_dash = s.rfind('-').filter(|&i| i >= pkgver_start).ok_or_else(invalid)?;
        let pkgver = &s[pkgver_start..pkgrel_dash];
        let pkgrel = &s[pkgrel_dash + 1..];
        // makepkg: pkgver has no colons, slashes, hyphens or whitespace.
        let pkgver_ok = !pkgver.is_empty()
            && pkgver
                .chars()
                .all(|c| !c.is_whitespace() && !c.is_control() && !":/-".contains(c));
        // makepkg: pkgrel is integer[.integer].
        let pkgrel_ok = pkgrel.split('.').all(is_digits) && pkgrel.split('.').count() <= 2;
        if pkgver_ok && pkgrel_ok {
            Ok(Version {
                full: s.to_owned(),
                pkgver_start,
                pkgrel_dash,
            })
        } else {
            Err(invalid())
        }
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

/// Whether `host` can name a host: an RFC 1123 DNS label (`[a-z0-9-]{1,63}`,
/// starting and ending with a letter or digit), since it names the host's
/// `PackageSet`.
pub fn is_valid_host(host: &str) -> bool {
    (1..=63).contains(&host.len())
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !host.starts_with('-')
        && !host.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "paru 2.0.4-1\nvisual-studio-code-bin 1.96.2-1\nzfs-dkms 2.2.7-1\n";

    fn kind(body: &str) -> ParseErrorKind {
        Report::parse(body).unwrap_err().kind
    }

    #[test]
    fn round_trips_the_design_example() {
        let report = Report::parse(EXAMPLE).unwrap();
        assert_eq!(report.len(), 3);
        assert_eq!(report.get("paru").unwrap().as_str(), "2.0.4-1");
        assert_eq!(report.to_string(), EXAMPLE);
    }

    #[test]
    fn empty_report_is_empty_body() {
        assert!(Report::parse("").unwrap().is_empty());
        assert!(Report::parse("\n\n").unwrap().is_empty());
        assert_eq!(Report::new().to_string(), "");
    }

    #[test]
    fn ignores_empty_lines_and_missing_final_newline() {
        let report = Report::parse("\npacman-git 6.1.0.r10.gabc-1\n\nyay 12.0-1").unwrap();
        assert_eq!(report.to_string(), "pacman-git 6.1.0.r10.gabc-1\nyay 12.0-1\n");
    }

    #[test]
    fn accepts_unsorted_input_and_prints_sorted() {
        let report = Report::parse("zfs-dkms 2.2.7-1\nparu 2.0.4-1\n").unwrap();
        assert_eq!(report.to_string(), "paru 2.0.4-1\nzfs-dkms 2.2.7-1\n");
    }

    #[test]
    fn rejects_duplicates() {
        let err = Report::parse("paru 2.0.4-1\nyay 1-1\nparu 2.0.5-1\n").unwrap_err();
        assert_eq!(
            err,
            ParseError {
                line: 3,
                kind: ParseErrorKind::Duplicate("paru".into())
            }
        );
    }

    #[test]
    fn rejects_malformed_lines() {
        assert_eq!(kind("paru\n"), ParseErrorKind::MissingVersion);
        assert_eq!(kind("paru  2.0.4-1\n"), ParseErrorKind::ExtraField);
        assert_eq!(kind("paru 2.0.4-1 extra\n"), ParseErrorKind::ExtraField);
        assert_eq!(kind("paru\t2.0.4-1\n"), ParseErrorKind::MissingVersion);
        assert_eq!(kind(" paru 2.0.4-1\n"), ParseErrorKind::InvalidName);
        assert_eq!(kind("paru 2.0.4-1\r\n"), ParseErrorKind::InvalidVersion);
        assert_eq!(kind("-paru 2.0.4-1\n"), ParseErrorKind::InvalidName);
        assert_eq!(kind("paru 2.0.4\n"), ParseErrorKind::InvalidVersion);
    }

    #[test]
    fn reports_line_numbers() {
        let err = Report::parse("paru 2.0.4-1\n\nbad\n").unwrap_err();
        assert_eq!(err.line, 3);
        assert_eq!(err.to_string(), "line 3: expected \"<name> <version>\", found no space");
    }

    #[test]
    fn package_names() {
        for ok in [
            "paru",
            "lib32-gtk2",
            "gtk2+extra",
            "python-foo_bar",
            "foo@bar",
            "Ugly.Name",
            "0ad",
        ] {
            assert!(ok.parse::<PackageName>().is_ok(), "{ok}");
        }
        for bad in ["", "-foo", ".foo", "foo/bar", "foo bar", "foo:bar", "föö"] {
            assert!(bad.parse::<PackageName>().is_err(), "{bad}");
        }
    }

    #[test]
    fn version_parts() {
        let v: Version = "2.0.4-1".parse().unwrap();
        assert_eq!((v.epoch(), v.pkgver(), v.pkgrel()), (None, "2.0.4", "1"));
        let v: Version = "1:6.1.0.r10.gabc_d+e-1.1".parse().unwrap();
        assert_eq!(
            (v.epoch(), v.pkgver(), v.pkgrel()),
            (Some("1"), "6.1.0.r10.gabc_d+e", "1.1")
        );
    }

    #[test]
    fn accepts_non_ascii_pkgver() {
        let report = Report::parse("foo 1.0β-1\n").unwrap();
        assert_eq!(report.get("foo").unwrap().pkgver(), "1.0β");
        assert_eq!(report.to_string(), "foo 1.0β-1\n");
    }

    #[test]
    fn invalid_versions() {
        for bad in [
            "",
            "1",
            "-1",
            "1-",
            "1.0-a",
            "1.0-1.1.1",
            ":1.0-1",
            "a:1.0-1",
            "1:2:3-1",
            "1.0-1-1x",
            "1 0-1",
            "1/0-1",
        ] {
            assert!(bad.parse::<Version>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hosts() {
        for ok in ["shiva", "a", "host-1", "0", &"a".repeat(63)] {
            assert!(is_valid_host(ok), "{ok}");
        }
        for bad in ["", "Shiva", "-a", "a-", "a.b", "a_b", &"a".repeat(64)] {
            assert!(!is_valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn package_set_round_trip() {
        let report = Report::parse(EXAMPLE).unwrap();
        let packages = report.to_packages();
        assert_eq!(
            packages[0],
            ReportedPackage {
                name: "paru".into(),
                version: "2.0.4-1".into()
            }
        );
        assert_eq!(Report::from_packages(&packages).unwrap(), report);

        let dup = [packages[0].clone(), packages[0].clone()];
        assert_eq!(Report::from_packages(&dup).unwrap_err().line, 2);
    }
}
