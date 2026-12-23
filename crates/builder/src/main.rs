//! aur-operator's builder: builds one pkgbase at one commit and uploads the
//! unsigned packages and the build log to the publisher.
//!
//! Contract: docs/design.md § 3 "Builder image". Inputs are env vars and
//! files under /config and /cache. Outputs are the uploads, or /out without
//! `BUILD_UPLOAD_URL`. Exits 0 only when the build and the upload succeeded.

mod proc;
mod srcinfo;
mod upload;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use proc::{BUILDER, Cmd, Log, builder_can_read, kill_builder};
use upload::Publisher;

const SRC: &str = "/build/src";
/// This run's packages, so old files in a mounted /out are never uploaded.
const PKGDEST: &str = "/build/pkg";
const OUT: &str = "/out";
/// Root-only: the log, the staged packages and a generated .SRCINFO.
const STATE: &str = "/run/aur-operator";
const SRCDEST: &str = "/cache/srcdest";
const CCACHE: &str = "/cache/ccache";

struct Inputs {
    source_url: String,
    commit: String,
    path: String,
}

impl Inputs {
    fn from_env() -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let source_url = var("BUILD_SOURCE_URL").context("BUILD_SOURCE_URL is not set")?;
        let commit = var("BUILD_SOURCE_COMMIT").unwrap_or_default();
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            bail!("BUILD_SOURCE_COMMIT must be a full commit hash, got {commit:?}");
        }
        Ok(Self {
            source_url,
            commit,
            path: var("BUILD_SOURCE_PATH").unwrap_or_default(),
        })
    }
}

/// The publisher's URL and the token file. Read apart from the other
/// inputs, so a bad source input still reaches the publisher as a failure.
fn upload_from_env() -> Result<Option<(String, PathBuf)>> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    match (var("BUILD_UPLOAD_URL"), var("BUILD_UPLOAD_TOKEN_FILE")) {
        (None, _) => Ok(None),
        (Some(_), None) => bail!("BUILD_UPLOAD_URL is set but BUILD_UPLOAD_TOKEN_FILE is not"),
        (Some(url), Some(token)) => Ok(Some((url, PathBuf::from(token)))),
    }
}

/// One run: where it is, and what it has found so far.
struct Build {
    log: Log,
    stage: &'static str,
    env: Vec<(&'static str, &'static OsStr)>,
    dir: PathBuf,
    files: Vec<String>,
}

impl Build {
    fn stage(&mut self, stage: &'static str) {
        self.stage = stage;
        self.log.line(stage);
    }

    fn builder(&self, program: &str) -> Cmd {
        Cmd::builder(program, &self.env)
    }

    fn run(&mut self, inputs: &Inputs, upload: Option<&(String, PathBuf)>) -> Result<()> {
        self.stage("checking inputs");
        if let Some((_, token)) = upload {
            File::open(token).with_context(|| format!("cannot read {}", token.display()))?;
            if builder_can_read(token) {
                bail!(
                    "the builder user can read {}; mount it readable by root only (mode 0400 or 0600)",
                    token.display()
                );
            }
        }

        self.setup_pacman()?;
        self.setup_makepkg()?;
        self.fetch_source(inputs)?;
        let srcinfo = self.install_dependencies()?;
        self.import_source_keys(&srcinfo)?;

        self.stage("building");
        let built = self
            .builder("makepkg")
            .args(["--noconfirm", "--nosign"])
            .dir(&self.dir)
            .run(&self.log);
        kill_builder();
        built?;

        self.stage("collecting packages");
        self.collect()?;

        if let Some((url, token)) = upload {
            self.stage("uploading packages");
            let publisher = Publisher::new(url, token.clone());
            for f in &self.files {
                publisher.put_file(f, &Path::new(STATE).join("pkg").join(f))?;
            }
        }
        Ok(())
    }

    fn setup_pacman(&mut self) -> Result<()> {
        self.stage("setting up pacman");
        if Path::new("/config/pacman.conf").exists() {
            fs::copy("/config/pacman.conf", "/etc/pacman.conf")?;
        } else {
            self.log
                .line("no /config/pacman.conf, using the image's default (official repos only)");
        }
        Cmd::root("pacman-key").arg("--init").run(&self.log)?;
        Cmd::root("pacman-key")
            .args(["--populate", "archlinux"])
            .run(&self.log)?;

        let mut keys: Vec<PathBuf> = match fs::read_dir("/config/keys") {
            Ok(dir) => dir
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension() == Some(OsStr::new("asc")))
                .collect(),
            Err(_) => Vec::new(),
        };
        keys.sort();
        for key in keys {
            self.log.line(format_args!("trusting key {}", key.display()));
            Cmd::root("pacman-key").arg("--add").arg(&key).run(&self.log)?;
            let listing = Cmd::root("gpg")
                .args(["--batch", "--with-colons", "--import-options", "show-only", "--import"])
                .arg(&key)
                .output(&self.log)?;
            for fpr in primary_fingerprints(&listing) {
                Cmd::root("pacman-key").args(["--lsign-key", fpr]).run(&self.log)?;
            }
        }
        Ok(())
    }

    fn setup_makepkg(&mut self) -> Result<()> {
        if Path::new("/config/makepkg.conf").exists() {
            fs::copy("/config/makepkg.conf", "/etc/makepkg.conf.d/50-profile.conf")?;
        }
        self.env.push(("PKGDEST", OsStr::new(PKGDEST)));
        if Path::new(SRCDEST).is_dir() {
            own(SRCDEST, &self.log)?;
            self.env.push(("SRCDEST", OsStr::new(SRCDEST)));
        }
        if Path::new(CCACHE).is_dir() {
            own(CCACHE, &self.log)?;
            self.env.push(("CCACHE_DIR", OsStr::new(CCACHE)));
            // Last, so the profile can't turn it off by setting BUILDENV.
            fs::write(
                "/etc/makepkg.conf.d/90-ccache.conf",
                "BUILDENV=(\"${BUILDENV[@]/#!ccache/ccache}\")\n\
                 [[ \" ${BUILDENV[*]} \" == *\" ccache \"* ]] || BUILDENV+=(ccache)\n",
            )?;
        }
        for dir in [SRC, PKGDEST] {
            fs::create_dir_all(dir)?;
            own(dir, &self.log)?;
        }
        Ok(())
    }

    fn fetch_source(&mut self, inputs: &Inputs) -> Result<()> {
        self.stage("fetching the source");
        self.log
            .line(format_args!("{} at {}", inputs.source_url, inputs.commit));
        let git = |b: &Self| b.builder("git").args(["-C", SRC]);
        let format = if inputs.commit.len() == 64 { "sha256" } else { "sha1" };
        self.builder("git")
            .args(["init", "--quiet", &format!("--object-format={format}"), SRC])
            .run(&self.log)?;
        git(self)
            .args(["remote", "add", "origin", &inputs.source_url])
            .run(&self.log)?;
        // Fetching one commit by hash is fast, but not every server allows it.
        let shallow = git(self)
            .args(["fetch", "--quiet", "--depth", "1", "origin", &inputs.commit])
            .run(&self.log);
        if shallow.is_err() {
            self.log.line("shallow fetch of the commit failed, fetching everything");
            git(self)
                .args([
                    "fetch",
                    "--quiet",
                    "origin",
                    "+refs/heads/*:refs/remotes/origin/*",
                    "+refs/tags/*:refs/tags/*",
                ])
                .run(&self.log)?;
        }
        git(self)
            .args(["-c", "advice.detachedHead=false", "checkout", "--quiet", &inputs.commit])
            .run(&self.log)?;
        let head = git(self).args(["rev-parse", "HEAD"]).output(&self.log)?;
        if head.trim() != inputs.commit {
            bail!("checked out {} instead of {}", head.trim(), inputs.commit);
        }

        let dir = Path::new(SRC)
            .join(&inputs.path)
            .canonicalize()
            .with_context(|| format!("BUILD_SOURCE_PATH {:?} does not exist", inputs.path))?;
        if !dir.starts_with(SRC) {
            bail!("BUILD_SOURCE_PATH {:?} leaves the repository", inputs.path);
        }
        if !dir.join("PKGBUILD").is_file() {
            bail!("no PKGBUILD in {:?}", inputs.path);
        }
        self.dir = dir;
        Ok(())
    }

    /// Returns the .SRCINFO it read.
    fn install_dependencies(&mut self) -> Result<String> {
        self.stage("installing dependencies");
        let committed = self.dir.join(".SRCINFO");
        let srcinfo = if fs::symlink_metadata(&committed).is_ok_and(|m| m.is_file()) {
            self.builder("cat").arg("--").arg(&committed).output(&self.log)?
        } else if fs::symlink_metadata(&committed).is_ok() {
            bail!(".SRCINFO is not a regular file");
        } else {
            self.log
                .line("no .SRCINFO in the repository, generating it as the builder");
            // To a file, not a pipe: a process the PKGBUILD starts could
            // hold a pipe open forever.
            let generated = Path::new(STATE).join(".SRCINFO");
            let printed = self
                .builder("makepkg")
                .arg("--printsrcinfo")
                .dir(&self.dir)
                .run_to(&self.log, File::create(&generated)?);
            kill_builder();
            printed?;
            fs::read_to_string(&generated)?
        };
        let carch = Cmd::root("bash")
            .args([
                "-c",
                "source /etc/makepkg.conf; for f in /etc/makepkg.conf.d/*.conf; do source \"$f\"; done; printf %s \"$CARCH\"",
            ])
            .output(&self.log)?;
        let deps = srcinfo::dependencies(&srcinfo, carch.trim())?;
        self.log.line(format_args!(
            "dependencies: {}",
            if deps.is_empty() {
                "(none)".to_owned()
            } else {
                deps.join(" ")
            }
        ));
        // A full upgrade with the install, so the pod never has a partial
        // upgrade. pacman -S takes version constraints and provides.
        Cmd::root("pacman")
            .args(["-Syu", "--noconfirm", "--needed", "--"])
            .args(&deps)
            .run(&self.log)?;
        Ok(srcinfo)
    }

    /// Puts the keys in `validpgpkeys` into the build user's keyring, so
    /// makepkg can verify signed sources: from `keys/pgp/{fingerprint}.asc`
    /// in the repository, the AUR's convention, or else from a keyserver.
    fn import_source_keys(&mut self, srcinfo: &str) -> Result<()> {
        let keys = srcinfo::pgp_keys(srcinfo)?;
        if keys.is_empty() {
            return Ok(());
        }
        self.stage("importing source signing keys");
        for fpr in keys {
            let file = self.dir.join("keys/pgp").join(format!("{fpr}.asc"));
            let imported = if file.is_file() {
                self.builder("gpg")
                    .args(["--batch", "--import"])
                    .arg(&file)
                    .run(&self.log)
            } else {
                self.builder("gpg")
                    .args(["--batch", "--recv-keys", &fpr])
                    .run(&self.log)
            };
            if let Err(err) = imported {
                self.log.line(format_args!("could not import key {fpr}: {err:#}"));
            }
        }
        // A SIGKILL could lose what keyboxd hasn't written yet.
        let _ = self.builder("gpgconf").args(["--kill", "all"]).run(&self.log);
        kill_builder();
        Ok(())
    }

    /// Copies the packages, with the build user's read access, into a
    /// root-only directory that /out and the uploads read from.
    fn collect(&mut self) -> Result<()> {
        let mut files = Vec::new();
        for entry in fs::read_dir(PKGDEST)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|n| anyhow::anyhow!("non-UTF-8 filename {n:?}"))?;
            if !name.contains(".pkg.tar") || name.ends_with(".sig") {
                continue;
            }
            check_filename(&name)?;
            if !entry.file_type()?.is_file() {
                bail!("{name} is not a regular file");
            }
            files.push(name);
        }
        files.sort();
        if files.is_empty() {
            bail!("makepkg produced no packages");
        }
        let staged = Path::new(STATE).join("pkg");
        fs::DirBuilder::new().mode(0o700).create(&staged)?;
        for f in &files {
            let dest = File::create(staged.join(f))?;
            self.builder("cat")
                .arg("--")
                .arg(Path::new(PKGDEST).join(f))
                .run_to(&self.log, dest)?;
            if Path::new(OUT).is_dir() {
                write_out(&staged.join(f), f)?;
            }
        }
        self.log.line(format_args!("built: {}", files.join(" ")));
        self.files = files;
        Ok(())
    }
}

/// Gives a directory to the build user. Only the top: what's inside is the
/// builder's from earlier runs.
fn own(dir: &str, log: &Log) -> Result<()> {
    Cmd::root("chown").arg(format!("{BUILDER}:{BUILDER}")).arg(dir).run(log)
}

/// Copies `src` to /out/`name` through a new file renamed over it: a symlink
/// there is replaced, not written through, and a failed copy keeps the old file.
fn write_out(src: &Path, name: &str) -> Result<()> {
    let dest = Path::new(OUT).join(name);
    let (tmp, mut out) = create_temp().with_context(|| format!("creating a temporary file in {OUT}"))?;
    let written = std::io::copy(&mut File::open(src)?, &mut out).and_then(|_| fs::rename(&tmp, &dest));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", dest.display()))?;
    Ok(())
}

/// A new file in /out with a short name no other run uses.
fn create_temp() -> std::io::Result<(PathBuf, File)> {
    use std::hash::{BuildHasher, RandomState};
    loop {
        let tmp = Path::new(OUT).join(format!(
            ".tmp-{:016x}",
            RandomState::new().hash_one(std::time::SystemTime::now())
        ));
        match File::options().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The publisher names files itself, so this only keeps a name to one safe
/// path segment.
fn check_filename(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('.')
        || !name.bytes().all(|c| c.is_ascii_graphic() && c != b'/' && c != b'\\')
    {
        bail!("unexpected package filename {name:?}");
    }
    Ok(())
}

/// The fingerprints of the primary keys in `gpg --with-colons` output.
fn primary_fingerprints(listing: &str) -> Vec<&str> {
    let mut fprs = Vec::new();
    let mut want = false;
    for line in listing.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.first() {
            Some(&"pub") => want = true,
            Some(&"fpr") if want => {
                if let Some(fpr) = fields.get(9) {
                    fprs.push(*fpr);
                }
                want = false;
            }
            _ => {}
        }
    }
    fprs
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("==> aur-operator: ERROR: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let upload = upload_from_env();
    let log_path = Path::new(STATE).join("build.log");
    let log = fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(STATE)
        .map_err(anyhow::Error::from)
        .and_then(|()| Log::create(&log_path));
    let log = match (log, &upload) {
        (Ok(log), _) => log,
        (Err(err), Ok(Some((url, token)))) => {
            let message = format!("failed while starting: creating the log: {err:#}");
            Publisher::new(url, token.clone()).finish(false, &[], &message)?;
            bail!("{message}");
        }
        (Err(err), _) => return Err(err.context("creating the log")),
    };
    let mut build = Build {
        log,
        stage: "checking inputs",
        env: Vec::new(),
        dir: PathBuf::from(SRC),
        files: Vec::new(),
    };

    let inputs = Inputs::from_env();
    let result = match (&upload, &inputs) {
        (Ok(upload), Ok(inputs)) => build.run(inputs, upload.as_ref()),
        (Err(e), _) | (_, Err(e)) => Err(anyhow::anyhow!("{e:#}")),
    };
    // Nothing of the build's may hold the log open.
    kill_builder();
    let message = match &result {
        Ok(()) => String::new(),
        Err(err) => {
            let message = format!("failed while {}: {err:#}", build.stage);
            build.log.line(format_args!("ERROR: {message}"));
            message
        }
    };
    let (result, message) = match (result, build.log.close()) {
        (result, Ok(())) => (result, message),
        (Ok(()), Err(err)) => {
            let message = format!("writing the log failed: {err:#}");
            (Err(anyhow::anyhow!("{message}")), message)
        }
        (Err(e), Err(err)) => {
            eprintln!("==> aur-operator: ERROR: writing the log failed: {err:#}");
            (Err(e), message)
        }
    };

    let Some((url, token)) = upload.ok().flatten() else {
        if Path::new(OUT).is_dir() {
            write_out(&log_path, "build.log")?;
        }
        return result;
    };

    // The log and finish go up even when the build failed. Without its log,
    // a build doesn't count as succeeded.
    let publisher = Publisher::new(&url, token);
    let (succeeded, message) = match (&result, publisher.put_log(&log_path)) {
        (Ok(()), Ok(())) => (true, message),
        (Err(_), Ok(())) => (false, message),
        (Ok(()), Err(err)) => (false, format!("uploading the log failed: {err:#}")),
        (Err(_), Err(err)) => {
            eprintln!("==> aur-operator: ERROR: uploading the log failed: {err:#}");
            (false, message)
        }
    };
    let files = if succeeded { build.files.clone() } else { Vec::new() };
    publisher
        .finish(succeeded, &files, &message)
        .context("the finish call failed")?;
    if !succeeded {
        bail!("{message}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_filenames() {
        check_filename("qt6-base-1:6.5+2-1-x86_64.pkg.tar.zst").unwrap();
        check_filename("foo-1.0#rc1-1-any.pkg.tar.zst").unwrap();
        for bad in [
            "../x.pkg.tar.zst",
            "a\\b.pkg.tar.zst",
            "a b.pkg.tar.zst",
            "a\n.pkg.tar.zst",
            ".pkg.tar.zst",
        ] {
            assert!(check_filename(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn fingerprints_of_primary_keys_only() {
        let listing = "\
pub:-:255:22:AAAA:1:::-:::scESC::::::23::0:
fpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:
uid:-::::1::HASH::Someone <someone@example.com>::::::::::0:
sub:-:255:18:BBBB:1::::::e::::::23:
fpr:::::::::FEDCBA9876543210FEDCBA9876543210FEDCBA98:
";
        assert_eq!(
            primary_fingerprints(listing),
            ["0123456789ABCDEF0123456789ABCDEF01234567"]
        );
    }
}
