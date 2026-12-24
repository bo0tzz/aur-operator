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
use clap::{Parser, Subcommand};

use config::Config;
use send::Target;

#[derive(Parser)]
#[command(version, about = "Report this host's AUR-sourced packages to aur-operator")]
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

fn main() {
    let args = Args::parse();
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
    let config = setup::run(path, args)?;
    let answer = report(&config).context("sending the first report")?;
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
    send::send(&target, &report)
}
