//! Reading a package's `.PKGINFO` and naming its file.

use std::io::Read;
use std::path::Path;

/// The fields of a `.PKGINFO` the publisher checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkgInfo {
    pub pkgname: String,
    pub pkgbase: String,
    /// `[epoch:]pkgver-pkgrel`, as pacman writes it.
    pub pkgver: String,
    pub arch: String,
}

/// The extension of every package the publisher accepts. The builder's
/// `PKGEXT` is `.pkg.tar.zst`, pacman's default.
pub const PKGEXT: &str = ".pkg.tar.zst";

#[derive(Debug, thiserror::Error)]
pub enum PkgInfoError {
    #[error("not a zstd-compressed tar archive: {0}")]
    Archive(#[from] std::io::Error),
    #[error("the archive has no .PKGINFO")]
    Missing,
    #[error(".PKGINFO is not UTF-8")]
    NotUtf8,
    #[error(".PKGINFO has no {0}")]
    MissingField(&'static str),
    #[error(".PKGINFO has more than one {0}")]
    DuplicateField(&'static str),
    #[error(".PKGINFO field {field} has an invalid value {value:?}")]
    InvalidValue { field: &'static str, value: String },
}

impl PkgInfo {
    /// Parses the text of a `.PKGINFO`: `key = value` lines and `#` comments.
    pub fn parse(text: &str) -> Result<PkgInfo, PkgInfoError> {
        let mut pkgname = None;
        let mut pkgbase = None;
        let mut pkgver = None;
        let mut arch = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let slot = match key.trim() {
                "pkgname" => (&mut pkgname, "pkgname"),
                "pkgbase" => (&mut pkgbase, "pkgbase"),
                "pkgver" => (&mut pkgver, "pkgver"),
                "arch" => (&mut arch, "arch"),
                _ => continue,
            };
            if slot.0.replace(value.trim().to_owned()).is_some() {
                return Err(PkgInfoError::DuplicateField(slot.1));
            }
        }
        let pkgname = pkgname.ok_or(PkgInfoError::MissingField("pkgname"))?;
        let info = PkgInfo {
            // makepkg always writes pkgbase; fall back like pacman does.
            pkgbase: pkgbase.unwrap_or_else(|| pkgname.clone()),
            pkgname,
            pkgver: pkgver.ok_or(PkgInfoError::MissingField("pkgver"))?,
            arch: arch.ok_or(PkgInfoError::MissingField("arch"))?,
        };
        info.validate()?;
        Ok(info)
    }

    /// Reads the `.PKGINFO` of a `.pkg.tar.zst`.
    pub fn read(path: &Path) -> Result<PkgInfo, PkgInfoError> {
        let file = std::fs::File::open(path)?;
        let mut archive = tar::Archive::new(zstd::Decoder::new(file)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            if entry.path()?.as_os_str() != ".PKGINFO" {
                continue;
            }
            let mut text = Vec::new();
            // A real .PKGINFO is a few KiB; don't read a huge one.
            entry.by_ref().take(1 << 20).read_to_end(&mut text)?;
            let text = String::from_utf8(text).map_err(|_| PkgInfoError::NotUtf8)?;
            return PkgInfo::parse(&text);
        }
        Err(PkgInfoError::Missing)
    }

    /// The file name the publisher gives this package:
    /// `{pkgname}-{pkgver}-{arch}.pkg.tar.zst`, as makepkg names it.
    pub fn file_name(&self) -> String {
        format!("{}-{}-{}{PKGEXT}", self.pkgname, self.pkgver, self.arch)
    }

    /// The values go into a file name and pacman's database, so allow only
    /// what pacman allows (see makepkg's `lint_pkgbuild`).
    fn validate(&self) -> Result<(), PkgInfoError> {
        let invalid = |field, value: &str| PkgInfoError::InvalidValue {
            field,
            value: value.to_owned(),
        };
        let name_ok = |s: &str| {
            !s.is_empty()
                && !s.starts_with(['-', '.'])
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"@._+-".contains(&c))
        };
        if !name_ok(&self.pkgname) {
            return Err(invalid("pkgname", &self.pkgname));
        }
        if !name_ok(&self.pkgbase) {
            return Err(invalid("pkgbase", &self.pkgbase));
        }
        if !version_ok(&self.pkgver) {
            return Err(invalid("pkgver", &self.pkgver));
        }
        if self.arch.is_empty() || !self.arch.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Err(invalid("arch", &self.arch));
        }
        Ok(())
    }
}

/// `[epoch:]pkgver-pkgrel` with makepkg's character rules: a numeric epoch,
/// a pkgver without `-`, `:` or `/`, and a pkgrel of digits and dots.
fn version_ok(v: &str) -> bool {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) => (Some(e), r),
        None => (None, v),
    };
    if epoch.is_some_and(|e| e.is_empty() || !e.bytes().all(|c| c.is_ascii_digit())) {
        return false;
    }
    let Some((pkgver, pkgrel)) = rest.rsplit_once('-') else {
        return false;
    };
    !pkgver.is_empty()
        && pkgver.bytes().all(|c| c.is_ascii_graphic() && !b"-:/".contains(&c))
        && !pkgrel.is_empty()
        && pkgrel.bytes().all(|c| c.is_ascii_digit() || c == b'.')
}

/// The pkgname of a package file the publisher named, from the right:
/// `{pkgname}-{pkgver}-{pkgrel}-{arch}.pkg.tar.zst`. pkgver, pkgrel and arch
/// contain no `-`, so this is unambiguous.
pub fn split_file_name(file: &str) -> Option<(&str, &str)> {
    let stem = file.strip_suffix(PKGEXT)?;
    let (rest, _arch) = stem.rsplit_once('-')?;
    let (rest, _pkgrel) = rest.rsplit_once('-')?;
    let (pkgname, _pkgver) = rest.rsplit_once('-')?;
    let version = &stem[pkgname.len() + 1..stem.rfind('-')?];
    Some((pkgname, version))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes a minimal package: a zstd tar with `.PKGINFO` first, like makepkg.
    pub fn write_package(path: &Path, pkginfo: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut builder = tar::Builder::new(zstd::Encoder::new(file, 3).unwrap().auto_finish());
        for (name, body) in [(".PKGINFO", pkginfo), ("usr/share/doc/test/README", "hello\n")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, body.as_bytes()).unwrap();
        }
        builder.into_inner().unwrap();
    }

    pub fn pkginfo(pkgname: &str, pkgbase: &str, pkgver: &str, arch: &str) -> String {
        format!(
            "# Generated by makepkg 7.0.0\npkgname = {pkgname}\npkgbase = {pkgbase}\npkgver = {pkgver}\n\
             pkgdesc = test package\nurl = https://example.com\nbuilddate = 1766491200\n\
             packager = Unknown Packager\nsize = 6\narch = {arch}\nlicense = MIT\ndepend = glibc\n"
        )
    }

    #[test]
    fn reads_pkginfo_from_package() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload");
        write_package(&path, &pkginfo("paru", "paru", "1:2.0.4-1", "x86_64"));
        let info = PkgInfo::read(&path).unwrap();
        assert_eq!(
            info,
            PkgInfo {
                pkgname: "paru".into(),
                pkgbase: "paru".into(),
                pkgver: "1:2.0.4-1".into(),
                arch: "x86_64".into(),
            }
        );
        assert_eq!(info.file_name(), "paru-1:2.0.4-1-x86_64.pkg.tar.zst");
    }

    #[test]
    fn rejects_non_packages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload");
        std::fs::write(&path, b"not a package").unwrap();
        assert!(matches!(PkgInfo::read(&path), Err(PkgInfoError::Archive(_))));
    }

    #[test]
    fn rejects_bad_values() {
        for (name, base, ver, arch) in [
            ("../glibc", "x", "1-1", "x86_64"),
            ("a/b", "x", "1-1", "x86_64"),
            ("ok", "x", "1", "x86_64"),
            ("ok", "x", "1/2-1", "x86_64"),
            ("ok", "x", "a:1-1", "x86_64"),
            ("ok", "x", "1-1", "x86/64"),
        ] {
            let res = PkgInfo::parse(&pkginfo(name, base, ver, arch));
            assert!(
                matches!(res, Err(PkgInfoError::InvalidValue { .. })),
                "{name} {ver} {arch}: {res:?}"
            );
        }
        assert!(matches!(
            PkgInfo::parse("pkgname = a\npkgname = b\npkgver = 1-1\narch = any\n"),
            Err(PkgInfoError::DuplicateField("pkgname"))
        ));
    }

    #[test]
    fn splits_file_names() {
        assert_eq!(
            split_file_name("paru-debug-1:2.0.4-1.1-x86_64.pkg.tar.zst"),
            Some(("paru-debug", "1:2.0.4-1.1"))
        );
        assert_eq!(split_file_name("aur-operator.db.tar.gz"), None);
        assert_eq!(split_file_name("paru-1-x86_64.pkg.tar.zst"), None);
    }
}
