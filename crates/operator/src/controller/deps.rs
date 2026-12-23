//! Dependency strings as pacman writes them (`foo`, `foo>=2`, `libfoo.so=1-64`)
//! and when a package or a `provides` entry satisfies one.

use std::cmp::Ordering;

use crate::publisher::vercmp::vercmp;

/// A version constraint's operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Ge,
    Le,
    Eq,
    Lt,
    Gt,
}

/// A parsed dependency or `provides` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dep<'a> {
    pub name: &'a str,
    pub constraint: Option<(Op, &'a str)>,
}

impl<'a> Dep<'a> {
    /// Parses `name[op version]`. A `: description` suffix (optdepends style) is dropped.
    pub fn parse(s: &'a str) -> Dep<'a> {
        let s = s.split_once(": ").map_or(s, |(d, _)| d).trim();
        for (token, op) in [
            (">=", Op::Ge),
            ("<=", Op::Le),
            ("=", Op::Eq),
            ("<", Op::Lt),
            (">", Op::Gt),
        ] {
            if let Some((name, version)) = s.split_once(token) {
                return Dep {
                    name,
                    constraint: Some((op, version)),
                };
            }
        }
        Dep {
            name: s,
            constraint: None,
        }
    }

    /// Does `version` meet the constraint? No constraint: any version does.
    pub fn accepts(&self, version: &str) -> bool {
        let Some((op, want)) = self.constraint else {
            return true;
        };
        // pacman: a constraint without a pkgrel ignores the candidate's pkgrel.
        let have = if want.contains('-') {
            version
        } else {
            version.rsplit_once('-').map_or(version, |(v, _)| v)
        };
        let ord = vercmp(have, want);
        match op {
            Op::Ge => ord != Ordering::Less,
            Op::Le => ord != Ordering::Greater,
            Op::Eq => ord == Ordering::Equal,
            Op::Lt => ord == Ordering::Less,
            Op::Gt => ord == Ordering::Greater,
        }
    }
}

/// Is `requirement` met by package `name` at `version`, or by one of its
/// `provides`? Like alpm: a provide without a version only meets an
/// unversioned requirement.
pub fn satisfied_by<S: AsRef<str>>(requirement: &str, name: &str, version: &str, provides: &[S]) -> bool {
    let req = Dep::parse(requirement);
    if req.name == name && req.accepts(version) {
        return true;
    }
    provides.iter().any(|p| {
        let p = Dep::parse(p.as_ref());
        if p.name != req.name {
            return false;
        }
        match (req.constraint, p.constraint) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(_), Some((_, v))) => req.accepts(v),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: &[&str] = &[];

    #[test]
    fn parses_constraints() {
        assert_eq!(
            Dep::parse("foo>=2"),
            Dep {
                name: "foo",
                constraint: Some((Op::Ge, "2"))
            }
        );
        assert_eq!(Dep::parse("foo<3").constraint, Some((Op::Lt, "3")));
        assert_eq!(Dep::parse("foo=1:2-3").constraint, Some((Op::Eq, "1:2-3")));
        assert_eq!(
            Dep::parse("foo: for bar"),
            Dep {
                name: "foo",
                constraint: None
            }
        );
    }

    #[test]
    fn versions_meet_constraints() {
        assert!(satisfied_by("foo>=2", "foo", "2.0.1-1", NONE));
        assert!(!satisfied_by("foo>=2", "foo", "1.9-3", NONE));
        assert!(satisfied_by("foo", "foo", "0.1-1", NONE));
        assert!(!satisfied_by("foo", "bar", "1-1", NONE));
        // Without a pkgrel in the constraint the candidate's pkgrel is ignored.
        assert!(satisfied_by("foo=2.0", "foo", "2.0-5", NONE));
        assert!(!satisfied_by("foo=2.0-1", "foo", "2.0-5", NONE));
        assert!(satisfied_by("foo<2", "foo", "1.5-1", NONE));
        assert!(satisfied_by("foo>1", "foo", "1.0.1-1", NONE));
    }

    #[test]
    fn provides_meet_requirements() {
        assert!(satisfied_by("java-runtime", "jdk-bin", "21-1", &["java-runtime=21"]));
        assert!(satisfied_by(
            "java-runtime>=17",
            "jdk-bin",
            "21-1",
            &["java-runtime=21"]
        ));
        assert!(!satisfied_by(
            "java-runtime>=22",
            "jdk-bin",
            "21-1",
            &["java-runtime=21"]
        ));
        assert!(!satisfied_by("foo>=1", "foo-git", "r5-1", &["foo"]));
        assert!(satisfied_by("foo", "foo-git", "r5-1", &["foo"]));
    }
}
