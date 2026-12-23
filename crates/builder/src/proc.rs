//! Running commands, as root or as the build user, with their output in the
//! build log.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};

pub const BUILDER: &str = "builder";

/// Everything written to it, ours and the commands', goes to stdout and the
/// log file.
pub struct Log {
    writer: Option<PipeWriter>,
    tee: Option<JoinHandle<io::Result<()>>>,
}

impl Log {
    pub fn create(path: &Path) -> Result<Self> {
        let mut file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let (mut reader, writer) = io::pipe()?;
        let tee = std::thread::spawn(move || {
            let mut stdout = io::stdout();
            let mut buf = [0; 8192];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    return file.flush();
                }
                file.write_all(&buf[..n])?;
                // A closed stdout mustn't lose the log.
                let _ = stdout.write_all(&buf[..n]).and_then(|()| stdout.flush());
            }
        });
        Ok(Self {
            writer: Some(writer),
            tee: Some(tee),
        })
    }

    pub fn line(&mut self, msg: impl std::fmt::Display) {
        if let Some(w) = &mut self.writer {
            let _ = writeln!(w, "==> aur-operator: {msg}");
        }
    }

    fn stdio(&self) -> Result<(Stdio, Stdio)> {
        let w = self.writer.as_ref().context("the log is closed")?;
        Ok((w.try_clone()?.into(), w.try_clone()?.into()))
    }

    /// Closes the log and waits until everything written to it is in the
    /// file. Every process holding the pipe must have exited.
    pub fn close(&mut self) -> Result<()> {
        self.writer = None;
        if let Some(tee) = self.tee.take() {
            tee.join()
                .map_err(|_| anyhow::anyhow!("the log thread panicked"))?
                .context("writing the log")?;
        }
        Ok(())
    }
}

/// A command run as root, or as the build user through `setpriv`: no
/// capabilities, no new privileges, its own groups and a clean environment.
pub struct Cmd {
    cmd: Command,
    desc: String,
}

impl Cmd {
    pub fn root(program: &str) -> Self {
        Self {
            cmd: Command::new(program),
            desc: program.to_owned(),
        }
    }

    pub fn builder(program: &str, env: &[(&str, &OsStr)]) -> Self {
        let mut cmd = Command::new("setpriv");
        cmd.args([
            &format!("--reuid={BUILDER}"),
            &format!("--regid={BUILDER}"),
            "--init-groups",
            "--inh-caps=-all",
            "--bounding-set=-all",
            "--no-new-privs",
            "env",
            "-i",
        ]);
        cmd.arg(format!("HOME=/home/{BUILDER}"))
            .arg(format!("USER={BUILDER}"))
            .arg(format!("LOGNAME={BUILDER}"))
            .args([
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/bin",
                "LANG=C.UTF-8",
                "TERM=dumb",
            ]);
        for (k, v) in env {
            let mut kv = std::ffi::OsString::from(format!("{k}="));
            kv.push(v);
            cmd.arg(kv);
        }
        cmd.arg(program);
        Self {
            cmd,
            desc: program.to_owned(),
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.cmd.arg(arg);
        self
    }

    pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(mut self, args: I) -> Self {
        self.cmd.args(args);
        self
    }

    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cmd.current_dir(dir.into());
        self
    }

    /// Runs it with its output in the log.
    pub fn run(mut self, log: &Log) -> Result<()> {
        let (out, err) = log.stdio()?;
        let status = self
            .cmd
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .status()
            .with_context(|| format!("running {}", self.desc))?;
        if !status.success() {
            bail!("{} failed ({status})", self.desc);
        }
        Ok(())
    }

    /// Runs it with its stdout in `out` and its stderr in the log.
    pub fn run_to(mut self, log: &Log, out: impl Into<Stdio>) -> Result<()> {
        let (_, err) = log.stdio()?;
        let status = self
            .cmd
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .status()
            .with_context(|| format!("running {}", self.desc))?;
        if !status.success() {
            bail!("{} failed ({status})", self.desc);
        }
        Ok(())
    }

    /// Runs it and returns its stdout, with its stderr in the log.
    pub fn output(mut self, log: &Log) -> Result<String> {
        let (_, err) = log.stdio()?;
        let out = self
            .cmd
            .stdin(Stdio::null())
            .stderr(err)
            .output()
            .with_context(|| format!("running {}", self.desc))?;
        if !out.status.success() {
            bail!("{} failed ({})", self.desc, out.status);
        }
        String::from_utf8(out.stdout).with_context(|| format!("{} printed non-UTF-8", self.desc))
    }
}

/// Kills every process of the build user, so nothing the PKGBUILD started
/// can change the packages after they were checked or hold the log open.
pub fn kill_builder() {
    let _ = Command::new("pkill")
        .args(["-KILL", "-u", BUILDER])
        .stdin(Stdio::null())
        .status();
}

/// Whether the build user can read `path`.
pub fn builder_can_read(path: &Path) -> bool {
    Command::new("setpriv")
        .args([
            &format!("--reuid={BUILDER}"),
            &format!("--regid={BUILDER}"),
            "--init-groups",
            "test",
            "-r",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
