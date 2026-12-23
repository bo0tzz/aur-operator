//! The host's AUR-sourced packages: the foreign ones (what `pacman -Qm` lists)
//! and the installed ones that aur-operator's repo serves.
//!
//! Computed from `pacman -Q` and `pacman -Sl` rather than `pacman -Qm`, which
//! exits 1 when nothing is foreign, so an empty list would look like a failure.
//! Not through libalpm: when pacman's soname changes, a reporter linked to the
//! old one would stop reporting until it was rebuilt.

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use aur_operator_api::report::Report;
use duct::cmd;

pub fn collect(repo: &str) -> Result<Report> {
    let installed = pacman("-Q")?;
    let sync = pacman("-Sl")?;
    aur_packages(&installed, &sync, repo)
}

fn pacman(op: &str) -> Result<String> {
    cmd("pacman", [op])
        .env("LC_ALL", "C")
        .read()
        .with_context(|| format!("running pacman {op}"))
}

/// `installed` is `pacman -Q`'s output, `sync` is `pacman -Sl`'s.
pub fn aur_packages(installed: &str, sync: &str, repo: &str) -> Result<Report> {
    let installed = Report::parse(installed).context("reading pacman -Q")?;
    let mut in_sync = HashSet::new();
    let mut in_repo = HashSet::new();
    for (index, line) in sync.lines().enumerate() {
        let mut fields = line.split(' ');
        let (Some(db), Some(name)) = (fields.next(), fields.next()) else {
            bail!("reading pacman -Sl: line {}: {line:?}", index + 1);
        };
        in_sync.insert(name);
        if db == repo {
            in_repo.insert(name);
        }
    }
    Ok(installed
        .iter()
        .filter(|(name, _)| !in_sync.contains(name) || in_repo.contains(name))
        .map(|(name, version)| (name.parse().expect("parsed above"), version.clone()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTALLED: &str = "\
glibc 2.42+r17+gd7274d718e6f-1
paru 2.0.4-1
pacman 7.1.0.r9.g54d9411-1
visual-studio-code-bin 1.96.2-1
zfs-dkms 2.2.7-1
";

    #[test]
    fn reports_foreign_packages() {
        let sync = "\
core glibc 2.42+r17+gd7274d718e6f-1 [installed]
core pacman 7.1.0.r9.g54d9411-1 [installed]
extra paru-bin 2.1.0-1
";
        let report = aur_packages(INSTALLED, sync, "aur-operator").unwrap();
        assert_eq!(
            report.to_string(),
            "paru 2.0.4-1\nvisual-studio-code-bin 1.96.2-1\nzfs-dkms 2.2.7-1\n"
        );
    }

    #[test]
    fn keeps_packages_once_the_repo_serves_them() {
        let sync = "\
core glibc 2.42+r17+gd7274d718e6f-1 [installed]
core pacman 7.1.0.r9.g54d9411-1 [installed]
aur-operator aur-operator-reporter 0.1.0-1
aur-operator paru 2.2.1-1 [installed: 2.0.4-1]
aur-operator zfs-dkms 2.2.7-1 [installed]
";
        let report = aur_packages(INSTALLED, sync, "aur-operator").unwrap();
        assert_eq!(
            report.to_string(),
            "paru 2.0.4-1\nvisual-studio-code-bin 1.96.2-1\nzfs-dkms 2.2.7-1\n",
            "versions are the installed ones, and served but uninstalled packages are left out"
        );
    }

    #[test]
    fn drops_packages_another_repo_also_serves() {
        let sync = "\
extra zfs-dkms 2.2.7-1 [installed]
aur-operator paru 2.2.1-1
";
        let report = aur_packages(INSTALLED, sync, "aur-operator").unwrap();
        assert_eq!(report.get("zfs-dkms"), None);
        assert!(report.get("paru").is_some());
    }

    #[test]
    fn reports_nothing_when_nothing_is_foreign() {
        let sync = "core glibc 2.42+r17+gd7274d718e6f-1\ncore pacman 7.1.0.r9.g54d9411-1\n";
        let report = aur_packages(
            "glibc 2.42+r17+gd7274d718e6f-1\npacman 7.1.0.r9.g54d9411-1\n",
            sync,
            "aur-operator",
        );
        assert_eq!(report.unwrap().to_string(), "");
    }

    #[test]
    fn refuses_output_it_cannot_read() {
        assert!(aur_packages("paru\n", "", "aur-operator").is_err());
        assert!(aur_packages(INSTALLED, "core\n", "aur-operator").is_err());
    }
}
