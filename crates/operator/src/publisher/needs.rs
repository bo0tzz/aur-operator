//! What a package needs at run time from other packages, read from its
//! files: the sonames its ELF files link against, and the language versions
//! its install paths are tied to.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use object::elf::{DT_NEEDED, DT_NULL, DT_SONAME, FileHeader32, FileHeader64, SHT_DYNAMIC};
use object::read::elf::{Dyn, FileHeader, SectionHeader};
use object::read::{ReadCache, StringTable};
use object::{Endianness, FileKind};

// Bounds on what a crafted package can make the publisher hold in memory.
const MAX_SECTION: u64 = 16 << 20;
const MAX_NAME: usize = 255;
const MAX_NAMES_PER_FILE: usize = 1024;
const MAX_NAMES: usize = 16384;

/// What the files of one or more packages need and provide.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// `libfoo.so=1-64` and `python=3.13`, minus what the packages provide themselves.
    pub needs: BTreeSet<String>,
    /// `libfoo.so=1-64`, for the libraries in `usr/lib` and `usr/lib32`.
    pub provides: BTreeSet<String>,
}

#[derive(Default)]
struct Scan {
    needed: BTreeSet<String>,
    languages: BTreeSet<String>,
    provides: BTreeSet<String>,
    own: BTreeSet<String>,
}

impl Needs {
    /// Reads every file of the packages at `paths`.
    pub fn read(paths: &[&Path]) -> std::io::Result<Needs> {
        let mut scan = Scan::default();
        let mut scratch = tempfile::tempfile()?;
        for path in paths {
            scan.package(path, &mut scratch)?;
        }
        Ok(scan.finish())
    }
}

impl Scan {
    fn package(&mut self, path: &Path, scratch: &mut File) -> std::io::Result<()> {
        let file = File::open(path)?;
        let mut archive = tar::Archive::new(zstd::Decoder::new(file)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            if let Some(need) = language(&name) {
                self.languages.insert(need);
            }
            if entry.header().entry_type() != tar::EntryType::Regular {
                continue;
            }
            let mut magic = [0; 4];
            if entry.read_exact(&mut magic).is_err() || magic != *b"\x7fELF" {
                continue;
            }
            scratch.set_len(0)?;
            scratch.seek(SeekFrom::Start(0))?;
            std::io::Write::write_all(scratch, &magic)?;
            std::io::copy(&mut entry, scratch)?;
            let Some(elf) = read_elf(scratch) else { continue };
            if self.needed.len() + self.own.len() > MAX_NAMES {
                continue;
            }
            for lib in &elf.needed {
                if let Some(need) = soname_dep(lib, elf.bits) {
                    self.needed.insert(need);
                }
            }
            // A bundled library without a soname is found by its file name.
            let file_name = name.rsplit('/').next().and_then(|base| soname_dep(base, elf.bits));
            self.own.extend(file_name);
            if let Some(provide) = elf.soname.and_then(|s| soname_dep(&s, elf.bits)) {
                if in_library_path(&name) {
                    self.provides.insert(provide.clone());
                }
                self.own.insert(provide);
            }
        }
        Ok(())
    }

    fn finish(self) -> Needs {
        let own = |need: &String| self.own.contains(need);
        let mut needs: BTreeSet<String> = self.needed.iter().filter(|n| !own(n)).cloned().collect();
        needs.extend(self.languages);
        Needs {
            needs,
            provides: self.provides,
        }
    }
}

struct Elf {
    bits: u8,
    needed: Vec<String>,
    soname: Option<String>,
}

/// The dynamic section's `DT_NEEDED` and `DT_SONAME`. None for anything
/// that isn't a well-formed dynamic ELF file.
fn read_elf(file: &mut File) -> Option<Elf> {
    let cache = ReadCache::new(&*file);
    match FileKind::parse(&cache).ok()? {
        FileKind::Elf32 => dynamic::<FileHeader32<Endianness>>(&cache, 32),
        FileKind::Elf64 => dynamic::<FileHeader64<Endianness>>(&cache, 64),
        _ => None,
    }
}

fn dynamic<H: FileHeader<Endian = Endianness>>(data: &ReadCache<&File>, bits: u8) -> Option<Elf> {
    let header = H::parse(data).ok()?;
    let endian = header.endian().ok()?;
    let sections = header.sections(endian, data).ok()?;
    let section = sections.iter().find(|s| s.sh_type(endian) == SHT_DYNAMIC)?;
    if section.sh_size(endian).into() > MAX_SECTION {
        return None;
    }
    let (dyns, link) = section.dynamic(endian, data).ok()??;
    let strtab = sections.section(link).ok()?;
    if strtab.sh_size(endian).into() > MAX_SECTION {
        return None;
    }
    let bytes = strtab.data(endian, data).ok()?;
    let strings = StringTable::new(bytes, 0, bytes.len() as u64);
    let mut elf = Elf {
        bits,
        needed: Vec::new(),
        soname: None,
    };
    for d in dyns {
        let tag = d.tag32(endian);
        let needed = tag == Some(DT_NEEDED as i32);
        if tag == Some(DT_NULL as i32) || elf.needed.len() >= MAX_NAMES_PER_FILE {
            break;
        }
        if !needed && tag != Some(DT_SONAME as i32) {
            continue;
        }
        let Ok(s) = d.string(endian, strings) else { continue };
        if s.len() > MAX_NAME {
            continue;
        }
        let s = String::from_utf8_lossy(s).into_owned();
        if needed {
            elf.needed.push(s);
        } else {
            elf.soname = Some(s);
        }
    }
    Some(elf)
}

/// Is the file directly in a directory the dynamic loader searches?
fn in_library_path(path: &str) -> bool {
    ["usr/lib/", "usr/lib32/"]
        .iter()
        .any(|dir| path.strip_prefix(dir).is_some_and(|f| !f.contains('/')))
}

/// A soname the way makepkg writes it into `depends` and `provides`:
/// `libfoo.so.1.2` is `libfoo.so=1.2-64`. A soname without a version has no such form.
pub fn soname_dep(soname: &str, bits: u8) -> Option<String> {
    let (name, version) = soname.split_once(".so.")?;
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some(format!("{name}.so={version}-{bits}"))
}

/// The language version an install path is tied to: Arch rebuilds the
/// packages under these directories when the language's version moves on.
fn language(path: &str) -> Option<String> {
    let path = path.strip_prefix("./").unwrap_or(path);
    let rest = path.strip_prefix("usr/lib/")?;
    let (dir, rest) = rest.split_once('/')?;
    let numeric = |v: &str, parts: usize| {
        let mut n = 0;
        for p in v.split('.') {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            n += 1;
        }
        n == parts
    };
    if let Some(minor) = dir.strip_prefix("python3.")
        && numeric(minor, 1)
    {
        return Some(format!("python=3.{minor}"));
    }
    if let Some(v) = dir.strip_prefix("ghc-")
        && numeric(v, 3)
    {
        return Some(format!("ghc={v}"));
    }
    if dir == "perl5" {
        let v = rest.split('/').next()?;
        return numeric(v, 2).then(|| format!("perl={v}"));
    }
    if dir == "ruby" {
        let v = rest.strip_prefix("gems/")?.split('/').next()?;
        if !numeric(v, 3) {
            return None;
        }
        let (major_minor, _) = v.rsplit_once('.')?;
        return Some(format!("ruby={major_minor}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sonames_take_makepkgs_form() {
        assert_eq!(
            soname_dep("libboost_filesystem.so.1.93.0", 64).as_deref(),
            Some("libboost_filesystem.so=1.93.0-64")
        );
        assert_eq!(soname_dep("libc.so.6", 32).as_deref(), Some("libc.so=6-32"));
        assert_eq!(soname_dep("libfoo.so", 64), None);
        assert_eq!(
            soname_dep("ld-linux-x86-64.so.2", 64).as_deref(),
            Some("ld-linux-x86-64.so=2-64")
        );
    }

    #[test]
    fn language_versions_come_from_install_paths() {
        let l = |p| language(p);
        assert_eq!(
            l("usr/lib/python3.13/site-packages/foo/__init__.py").as_deref(),
            Some("python=3.13")
        );
        assert_eq!(l("usr/lib/python3.13/").as_deref(), Some("python=3.13"));
        assert_eq!(l("usr/lib/python3/dist-packages/x.py"), None);
        assert_eq!(l("usr/lib/perl5/5.40/vendor_perl/Foo.pm").as_deref(), Some("perl=5.40"));
        assert_eq!(l("usr/lib/perl5/vendor_perl/Foo.pm"), None);
        assert_eq!(
            l("usr/lib/ruby/gems/3.4.0/gems/foo/lib/foo.rb").as_deref(),
            Some("ruby=3.4")
        );
        assert_eq!(l("usr/lib/ghc-9.6.6/site-local/foo.conf").as_deref(), Some("ghc=9.6.6"));
        assert_eq!(l("usr/share/python3.13/x"), None);
        assert_eq!(l("usr/lib/python3.13"), None);
    }

    fn package(dir: &Path, name: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut tar = tar::Builder::new(
            zstd::Encoder::new(File::create(&path).unwrap(), 1)
                .unwrap()
                .auto_finish(),
        );
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, name, *data).unwrap();
        }
        tar.into_inner().unwrap();
        path
    }

    /// An ELF file that needs `ld-linux-x86-64.so.2` and is `libc.so.6`.
    fn libc() -> Vec<u8> {
        [
            "/usr/lib/libc.so.6",
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/lib64/libc.so.6",
        ]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .expect("no libc.so.6 to test with")
    }

    #[test]
    fn reads_the_sonames_an_elf_file_needs() {
        let dir = tempfile::tempdir().unwrap();
        let bin = libc();
        let p = package(
            dir.path(),
            "a.pkg.tar.zst",
            &[
                (".PKGINFO", b"pkgname = a\n"),
                ("opt/a/libc.so.6", &bin),
                ("usr/lib/python3.13/site-packages/a.py", b"print()\n"),
                ("usr/share/doc/a", b"\x7fELF but not really"),
            ],
        );
        let needs = Needs::read(&[&p]).unwrap();
        assert!(needs.needs.contains("ld-linux-x86-64.so=2-64"), "{needs:?}");
        assert!(needs.needs.contains("python=3.13"), "{needs:?}");
        assert!(!needs.needs.contains("libc.so=6-64"), "{needs:?}");
        assert!(needs.provides.is_empty(), "{needs:?}");
    }

    #[test]
    fn a_package_providing_a_soname_doesnt_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let libc = libc();
        let a = package(dir.path(), "a.pkg.tar.zst", &[("usr/lib/libc.so.6", &libc)]);
        let b = package(dir.path(), "b.pkg.tar.zst", &[("usr/lib/ld-linux-x86-64.so.2", &libc)]);
        let needs = Needs::read(&[&a, &b]).unwrap();
        assert!(needs.provides.contains("libc.so=6-64"), "{needs:?}");
        assert!(!needs.needs.contains("ld-linux-x86-64.so=2-64"), "{needs:?}");

        let private = package(dir.path(), "c.pkg.tar.zst", &[("usr/lib/app/libc.so.6", &libc)]);
        let needs = Needs::read(&[&private]).unwrap();
        assert!(needs.provides.is_empty(), "{needs:?}");
    }
}
