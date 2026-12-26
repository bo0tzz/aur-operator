use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use duct::Expression;
use nix::sys::signal::{Signal, kill};
use nix::unistd::{Gid, Pid, Uid, User, setfsgid, setfsuid};

const NAME: &str = "builder";

/// The unprivileged user makepkg and everything from the repository runs as.
pub struct Builder {
    uid: Uid,
    gid: Gid,
    env: Vec<(String, OsString)>,
}

impl Builder {
    pub fn lookup() -> Result<Self> {
        let user = User::from_name(NAME)?.with_context(|| format!("no user {NAME}"))?;
        let env = vec![
            ("HOME".to_owned(), user.dir.into_os_string()),
            ("USER".to_owned(), NAME.into()),
            ("LOGNAME".to_owned(), NAME.into()),
            ("PATH".to_owned(), "/usr/local/sbin:/usr/local/bin:/usr/bin".into()),
            ("LANG".to_owned(), "C.UTF-8".into()),
            ("TERM".to_owned(), "dumb".into()),
        ];
        Ok(Self {
            uid: user.uid,
            gid: user.gid,
            env,
        })
    }

    pub fn set_env(&mut self, name: &str, value: impl Into<OsString>) {
        self.env.push((name.to_owned(), value.into()));
    }

    pub fn prepend_path(&mut self, dir: &str) {
        for (name, value) in &mut self.env {
            if name == "PATH" {
                let mut path = OsString::from(format!("{dir}:"));
                path.push(&*value);
                *value = path;
            }
        }
    }

    /// A command run as the builder, with only the builder's environment.
    /// Leaving root drops every capability, and the process-wide
    /// no_new_privs keeps the builder from getting any back.
    pub fn cmd<I>(&self, program: &str, args: I) -> Expression
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        let (uid, gid) = (self.uid.as_raw(), self.gid.as_raw());
        duct::cmd(program, args)
            .full_env(self.env.clone())
            .before_spawn(move |cmd| {
                cmd.gid(gid).uid(uid);
                Ok(())
            })
    }

    /// makepkg in a login shell, as devtools runs it, so /etc/profile.d puts
    /// the installed dependencies' tools (core_perl, a JDK, CUDA) on PATH.
    pub fn makepkg(&self, args: &[&str]) -> Expression {
        let mut argv = vec!["--login", "-c", "exec makepkg \"$@\"", "makepkg"];
        argv.extend_from_slice(args);
        self.cmd("bash", argv)
    }

    pub fn chown(&self, path: impl AsRef<Path>) -> io::Result<()> {
        std::os::unix::fs::chown(path, Some(self.uid.as_raw()), Some(self.gid.as_raw()))
    }

    /// Opens a file with the builder's access rights, not root's.
    pub fn open(&self, path: impl AsRef<Path>) -> io::Result<File> {
        self.with_access(|| File::open(path))
    }

    /// Opens a file for appending with the builder's access rights.
    pub fn open_append(&self, path: impl AsRef<Path>) -> io::Result<File> {
        self.with_access(|| std::fs::OpenOptions::new().append(true).open(path))
    }

    fn with_access<T>(&self, f: impl FnOnce() -> T) -> T {
        let gid = setfsgid(self.gid);
        let uid = setfsuid(self.uid);
        let out = f();
        setfsuid(uid);
        setfsgid(gid);
        out
    }

    pub fn can_read(&self, path: impl AsRef<Path>) -> bool {
        self.open(path).is_ok()
    }

    /// SIGKILLs every process of the builder, so nothing the PKGBUILD
    /// started outlives the step that started it.
    pub fn kill_all(&self) {
        for _ in 0..20 {
            let Ok(procs) = procfs::process::all_processes() else {
                return;
            };
            let pids: Vec<i32> = procs
                .filter_map(Result::ok)
                // Not the owner of /proc/<pid>, which is root for a nondumpable process.
                .filter(|p| {
                    p.status().is_ok_and(|s| {
                        (s.ruid == self.uid.as_raw() || s.euid == self.uid.as_raw()) && !s.state.starts_with('Z')
                    })
                })
                .map(|p| p.pid)
                .collect();
            if pids.is_empty() {
                return;
            }
            for pid in pids {
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
