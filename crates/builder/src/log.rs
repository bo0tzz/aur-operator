use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::path::Path;
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use duct::Expression;

/// The build log: our messages and every command's output, written to the
/// log file and to stdout.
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

    pub fn writer(&self) -> Result<PipeWriter> {
        Ok(self.writer.as_ref().context("the log is closed")?.try_clone()?)
    }

    /// Runs `expr` with its stdout and stderr in the log.
    pub fn run(&self, expr: Expression) -> Result<()> {
        let w = self.writer.as_ref().context("the log is closed")?;
        expr.stdin_null()
            .stdout_file(w.try_clone()?)
            .stderr_file(w.try_clone()?)
            .run()?;
        Ok(())
    }

    /// Runs `expr` with its stdout in `out` and its stderr in the log.
    pub fn run_to(&self, expr: Expression, out: File) -> Result<()> {
        let w = self.writer.as_ref().context("the log is closed")?;
        expr.stdin_null().stdout_file(out).stderr_file(w.try_clone()?).run()?;
        Ok(())
    }

    /// Closes the log and waits until all of it is in the file. Every process
    /// holding the pipe must have exited.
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
