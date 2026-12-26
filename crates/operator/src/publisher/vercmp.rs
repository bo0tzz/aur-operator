//! pacman's version comparison (`vercmp`, alpm's `alpm_pkg_vercmp`), ported
//! from libalpm's `version.c`.

use std::cmp::Ordering;

/// Compares two pacman versions `[epoch:]pkgver[-pkgrel]` the way pacman does.
///
/// The release is compared only when both versions have one, so `1.5` and
/// `1.5-1` are equal.
pub fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (epoch_a, ver_a, rel_a) = parse_evr(a);
    let (epoch_b, ver_b, rel_b) = parse_evr(b);
    rpmvercmp(epoch_a, epoch_b)
        .then_with(|| rpmvercmp(ver_a, ver_b))
        .then_with(|| match (rel_a, rel_b) {
            (Some(x), Some(y)) => rpmvercmp(x, y),
            _ => Ordering::Equal,
        })
}

/// `version` with its release replaced by `pkgrel`.
pub fn with_pkgrel(version: &str, pkgrel: &str) -> String {
    let base = version.rsplit_once('-').map_or(version, |(base, _)| base);
    format!("{base}-{pkgrel}")
}

/// The release of a `[epoch:]version-release`, `1` when it has none.
pub fn pkgrel(version: &str) -> &str {
    parse_evr(version).2.unwrap_or("1")
}

/// The release a rebuild of `pkgrel` gets: `1` → `1.1`, `1.1` → `1.2`.
/// makepkg allows only `integer[.integer]`.
pub fn next_pkgrel(pkgrel: &str) -> String {
    let (major, minor) = pkgrel.split_once('.').unwrap_or((pkgrel, "0"));
    let minor: u64 = minor.parse().unwrap_or(0);
    format!("{major}.{}", minor + 1)
}

/// Splits `[epoch:]version[-release]`. The epoch is `0` when missing.
fn parse_evr(evr: &str) -> (&str, &str, Option<&str>) {
    let digits = evr.bytes().take_while(u8::is_ascii_digit).count();
    let (epoch, rest) = match evr.as_bytes().get(digits) {
        Some(b':') => {
            let epoch = &evr[..digits];
            (if epoch.is_empty() { "0" } else { epoch }, &evr[digits + 1..])
        }
        _ => ("0", evr),
    };
    match rest.rfind('-') {
        Some(i) => (epoch, &rest[..i], Some(&rest[i + 1..])),
        None => (epoch, rest, None),
    }
}

/// rpm's segment-wise comparison, as libalpm implements it.
fn rpmvercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    // `one`/`two` mark the start of the current segment, `p1`/`p2` scan.
    let (mut one, mut two) = (0usize, 0usize);
    let (mut p1, mut p2) = (0usize, 0usize);
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);

    while at(a, p1) != 0 && at(b, p2) != 0 {
        while at(a, p1) != 0 && !at(a, p1).is_ascii_alphanumeric() {
            p1 += 1;
        }
        while at(b, p2) != 0 && !at(b, p2).is_ascii_alphanumeric() {
            p2 += 1;
        }
        if at(a, p1) == 0 || at(b, p2) == 0 {
            break;
        }
        // Separators of different length: the longer one wins.
        if p1 - one != p2 - two {
            return (p1 - one).cmp(&(p2 - two));
        }
        one = p1;
        two = p2;
        let is_num = at(a, p1).is_ascii_digit();
        if is_num {
            while at(a, p1).is_ascii_digit() {
                p1 += 1;
            }
            while at(b, p2).is_ascii_digit() {
                p2 += 1;
            }
        } else {
            while at(a, p1).is_ascii_alphabetic() {
                p1 += 1;
            }
            while at(b, p2).is_ascii_alphabetic() {
                p2 += 1;
            }
        }
        // `one..p1` is never empty here. When `two..p2` is, the segments are of
        // different types: a number beats letters.
        if two == p2 {
            return if is_num { Ordering::Greater } else { Ordering::Less };
        }
        let (mut s1, mut s2) = (&a[one..p1], &b[two..p2]);
        if is_num {
            while s1.first() == Some(&b'0') {
                s1 = &s1[1..];
            }
            while s2.first() == Some(&b'0') {
                s2 = &s2[1..];
            }
            match s1.len().cmp(&s2.len()) {
                Ordering::Equal => {}
                other => return other,
            }
        }
        match s1.cmp(s2) {
            Ordering::Equal => {}
            other => return other,
        }
        one = p1;
        two = p2;
    }

    let (c1, c2) = (at(a, one), at(b, two));
    if c1 == 0 && c2 == 0 {
        return Ordering::Equal;
    }
    // A remaining letter segment never beats an empty string: 1.0a < 1.0 < 1.0.1.
    if (c1 == 0 && !c2.is_ascii_alphabetic()) || c1.is_ascii_alphabetic() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases from pacman's `test/util/vercmptest.sh`.
    #[test]
    fn matches_pacman() {
        let cases: &[(&str, &str, i32)] = &[
            ("1.5.0", "1.5.0", 0),
            ("1.5.1", "1.5.0", 1),
            ("1.5.1", "1.5", 1),
            ("1.5.0-1", "1.5.0-1", 0),
            ("1.5.0-1", "1.5.0-2", -1),
            ("1.5.0-1", "1.5.1-1", -1),
            ("1.5.0-2", "1.5.1-1", -1),
            ("1.5-1", "1.5.1-1", -1),
            ("1.5-2", "1.5.1-1", -1),
            ("1.5-2", "1.5.1-2", -1),
            ("1.5", "1.5-1", 0),
            ("1.5-1", "1.5", 0),
            ("1.1-1", "1.1", 0),
            ("1.0-1", "1.1", -1),
            ("1.1-1", "1.0", 1),
            ("1.5b-1", "1.5-1", -1),
            ("1.5b", "1.5", -1),
            ("1.5b-1", "1.5", -1),
            ("1.5b", "1.5.1", -1),
            ("1.0a", "1.0alpha", -1),
            ("1.0alpha", "1.0b", -1),
            ("1.0b", "1.0beta", -1),
            ("1.0beta", "1.0rc", -1),
            ("1.0rc", "1.0", -1),
            ("1.5.a", "1.5", 1),
            ("1.5.b", "1.5.a", 1),
            ("1.5.1", "1.5.b", 1),
            ("1.5.b-1", "1.5.b", 0),
            ("1.5-1", "1.5.b", -1),
            ("2.0", "2_0", 0),
            ("2.0_a", "2_0.a", 0),
            ("2.0a", "2.0.a", -1),
            ("2___a", "2_a", 1),
            ("0:1.0", "0:1.0", 0),
            ("0:1.0", "0:1.1", -1),
            ("1:1.0", "0:1.0", 1),
            ("1:1.0", "0:1.1", 1),
            ("1:1.0", "2:1.1", -1),
            ("1:1.0", "0:1.0-1", 1),
            ("1:1.0-1", "0:1.1-1", 1),
            ("0:1.0", "1.0", 0),
            ("0:1.0", "1.1", -1),
            ("0:1.1", "1.0", 1),
            ("1:1.0", "1.0", 1),
            ("1:1.0", "1.1", 1),
            ("1:1.1", "1.1", 1),
            ("r123.abcdef0-1", "r122.fffffff-1", 1),
            ("1.2.r10.g1234567-1", "1.2.r9.gabcdef0-1", 1),
        ];
        for &(a, b, want) in cases {
            let want = want.cmp(&0);
            assert_eq!(vercmp(a, b), want, "vercmp({a}, {b})");
            assert_eq!(vercmp(b, a), want.reverse(), "vercmp({b}, {a})");
        }
    }
}
