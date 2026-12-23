//! aur-operator-report: sends the host's AUR-sourced packages to aur-operator
//! and prints what the server says needs attention. A pacman hook runs it
//! after every transaction, so it always exits 0: a failure is a warning, and
//! the next transaction reports again.

mod config;
mod packages;
mod send;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

use config::Config;
use send::Target;

#[derive(Parser)]
#[command(version, about = "Report this host's AUR-sourced packages to aur-operator")]
struct Args {
    #[arg(long, default_value = config::DEFAULT_PATH)]
    config: PathBuf,
    /// Print the report instead of sending it.
    #[arg(long)]
    dry_run: bool,
}

fn main() {
    let args = Args::parse();
    if let Err(err) = run(&args) {
        eprintln!("warning: aur-operator: not reported: {err:#}");
    }
}

fn run(args: &Args) -> Result<()> {
    let config = Config::load(&args.config)?;
    let report = packages::collect(&config.repo)?;
    if args.dry_run {
        print!("{report}");
        return Ok(());
    }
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
    for line in send::send(&target, &report)?.lines().filter(|l| !l.is_empty()) {
        println!("{line}");
    }
    Ok(())
}
