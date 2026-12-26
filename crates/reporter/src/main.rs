//! aur-operator-report: sends the host's AUR-sourced packages to aur-operator
//! and prints what the server says needs attention. A pacman hook runs it
//! after every transaction, so it always exits 0: a failure is a warning, and
//! the next transaction reports again. `setup` writes its config.

mod config;
mod packages;
mod send;
mod setup;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

use config::Config;
use send::Target;

#[derive(Parser)]
#[command(
    name = "aur-operator-report",
    version,
    about = "Report this host's AUR-sourced packages to aur-operator"
)]
struct Args {
    #[arg(long, global = true, default_value = config::DEFAULT_PATH)]
    config: PathBuf,
    /// Print the report instead of sending it.
    #[arg(long)]
    dry_run: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Configure this host from pacman.conf and its token, then send the first report.
    Setup(setup::Args),
}

fn parse<I: IntoIterator<Item = std::ffi::OsString>>(argv: I) -> Result<Args, clap::Error> {
    let args = Args::try_parse_from(argv)?;
    if args.dry_run && args.command.is_some() {
        return Err(Args::command().error(ErrorKind::ArgumentConflict, "--dry-run only applies to reporting"));
    }
    Ok(args)
}

fn main() {
    let args = parse(std::env::args_os()).unwrap_or_else(|e| e.exit());
    match &args.command {
        None => {
            if let Err(err) = run(&args) {
                eprintln!("warning: aur-operator: not reported: {err:#}");
            }
        }
        Some(Command::Setup(setup_args)) => {
            if let Err(err) = run_setup(&args.config, setup_args) {
                eprintln!("error: {err:#}");
                std::process::exit(1);
            }
        }
    }
}

fn run(args: &Args) -> Result<()> {
    let config = Config::load(&args.config).context("run `sudo aur-operator-report setup` to configure this host")?;
    if args.dry_run {
        print!("{}", packages::collect(&config.repo)?);
        return Ok(());
    }
    for line in report(&config)?.lines().filter(|l| !l.is_empty()) {
        println!("{line}");
    }
    Ok(())
}

fn run_setup(path: &std::path::Path, args: &setup::Args) -> Result<()> {
    let (config, replaces) = setup::configure(path, args)?;
    let answer = match report(&config) {
        Ok(answer) => answer,
        Err(e) if replaces => {
            return Err(e.context(format!("sending the first report; kept the current {}", path.display())));
        }
        Err(e) => {
            config.write(path)?;
            println!("Wrote {}.", path.display());
            return Err(e.context("sending the first report"));
        }
    };
    config.write(path)?;
    println!("Wrote {}.", path.display());
    println!("Reported this host's packages to {}.", config.server);
    for line in answer.lines().filter(|l| !l.is_empty()) {
        println!("{line}");
    }
    Ok(())
}

fn report(config: &Config) -> Result<String> {
    let report = packages::collect(&config.repo)?;
    let host = config.host()?;
    let uname = nix::sys::utsname::uname().context("reading the architecture")?;
    let arch = uname.machine().to_string_lossy();
    let target = Target {
        server: &config.server,
        token: &config.token,
        host: &host,
        arch: &arch,
        profile: &config.profile,
    };
    let traceparent = std::env::var("TRACEPARENT")
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    send::send(&target, &report, traceparent.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_dry_run_with_setup() {
        let parse = |argv: &[&str]| parse(argv.iter().map(Into::into));
        assert!(parse(&["aur-operator-report", "--dry-run", "setup"]).is_err());
        assert!(parse(&["aur-operator-report", "setup", "--config", "x"]).is_ok());
        assert!(parse(&["aur-operator-report", "--dry-run"]).is_ok());
    }
}
