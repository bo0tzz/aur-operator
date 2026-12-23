//! The external tools: `gpg` for detached signatures and `repo-add` for the
//! signed repo database. The publisher is the only place the signing key lives.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context, bail};
use tokio::process::Command;

pub trait RepoTools: Send + Sync + 'static {
    /// Writes a binary detached signature to `{file}.sig`.
    fn sign(&self, file: &Path) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// `repo-add --sign` of `packages` to `db`, in one call, without
    /// `--remove`. With no packages it creates an empty database if there is none.
    fn repo_add(&self, db: &Path, packages: &[PathBuf]) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// gpg and repo-add with a key in a private `GNUPGHOME`.
pub struct Gpg {
    home: PathBuf,
    fingerprint: String,
}

fn check(what: &str, out: Output) -> anyhow::Result<Output> {
    if !out.status.success() {
        bail!(
            "{what} failed ({}): {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out)
}

impl Gpg {
    /// Imports the secret key in `key_file` (armored or binary, without a
    /// passphrase) into a fresh keyring at `home`.
    pub async fn import(home: &Path, key_file: &Path) -> anyhow::Result<Gpg> {
        tokio::fs::create_dir_all(home).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700)).await?;
        }
        let gpg = |args: &[&str]| {
            let mut c = Command::new("gpg");
            c.arg("--batch").arg("--homedir").arg(home).args(args);
            c
        };
        let out = gpg(&["--import"]).arg(key_file).output().await.context("running gpg")?;
        check("gpg --import", out)?;
        let out = check(
            "gpg --list-secret-keys",
            gpg(&["--with-colons", "--list-secret-keys"]).output().await?,
        )?;
        let listing = String::from_utf8_lossy(&out.stdout);
        let fingerprints = primary_fingerprints(&listing, "sec");
        let [fingerprint] = fingerprints.as_slice() else {
            bail!(
                "the signing key file must hold exactly one secret key, found {}",
                fingerprints.len()
            );
        };
        Ok(Gpg {
            home: home.to_owned(),
            fingerprint: fingerprint.clone(),
        })
    }

    /// Generates a new ed25519 signing key without a passphrase, in a
    /// throwaway keyring, and returns it as an armored secret key.
    pub async fn generate(user_id: &str) -> anyhow::Result<String> {
        let home = tempfile::tempdir()?;
        let key = generate_in(home.path(), user_id).await;
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(home.path())
            .args(["--kill", "gpg-agent"])
            .output()
            .await;
        key
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The armored public key, for `/repo/key.asc`.
    pub async fn export_public(&self) -> anyhow::Result<String> {
        let out = Command::new("gpg")
            .arg("--batch")
            .arg("--homedir")
            .arg(&self.home)
            .args(["--armor", "--export", &self.fingerprint])
            .output()
            .await?;
        Ok(String::from_utf8(check("gpg --export", out)?.stdout)?)
    }

    /// The primary keys' fingerprints in a public key file, without importing it.
    pub async fn fingerprints_in(&self, file: &Path) -> anyhow::Result<Vec<String>> {
        let out = Command::new("gpg")
            .arg("--batch")
            .arg("--homedir")
            .arg(&self.home)
            .args(["--with-colons", "--show-keys"])
            .arg(file)
            .output()
            .await
            .context("running gpg")?;
        let listing = String::from_utf8_lossy(&check("gpg --show-keys", out)?.stdout).into_owned();
        Ok(primary_fingerprints(&listing, "pub"))
    }
}

async fn generate_in(home: &Path, user_id: &str) -> anyhow::Result<String> {
    let gpg = |args: &[&str]| {
        let mut c = Command::new("gpg");
        c.arg("--batch").arg("--homedir").arg(home).args(args);
        c
    };
    let out = gpg(&[
        "--passphrase",
        "",
        "--quick-gen-key",
        user_id,
        "ed25519",
        "sign",
        "never",
    ])
    .output()
    .await
    .context("running gpg")?;
    check("gpg --quick-gen-key", out)?;
    let out = gpg(&["--armor", "--export-secret-keys"])
        .output()
        .await
        .context("running gpg")?;
    Ok(String::from_utf8(check("gpg --export-secret-keys", out)?.stdout)?)
}

/// The primary keys' fingerprints in `gpg --with-colons` output: each `record`
/// (`sec` or `pub`) line is followed by its `fpr` line.
fn primary_fingerprints(listing: &str, record: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut after_record = false;
    for line in listing.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.first() {
            Some(&r) if r == record => after_record = true,
            Some(&"fpr") if after_record => {
                if let Some(f) = fields.get(9) {
                    out.push((*f).to_owned());
                }
                after_record = false;
            }
            _ => {}
        }
    }
    out
}

impl RepoTools for Gpg {
    async fn sign(&self, file: &Path) -> anyhow::Result<()> {
        let sig = PathBuf::from(format!("{}.sig", file.display()));
        let tmp = PathBuf::from(format!("{}.sig.tmp", file.display()));
        let out = Command::new("gpg")
            .arg("--batch")
            .arg("--yes")
            .arg("--homedir")
            .arg(&self.home)
            .args([
                "--local-user",
                &self.fingerprint,
                "--detach-sign",
                "--no-armor",
                "--output",
            ])
            .arg(&tmp)
            .arg(file)
            .output()
            .await
            .context("running gpg")?;
        check("gpg --detach-sign", out)?;
        tokio::fs::rename(&tmp, &sig).await?;
        Ok(())
    }

    async fn repo_add(&self, db: &Path, packages: &[PathBuf]) -> anyhow::Result<()> {
        let out = Command::new("repo-add")
            .env("GNUPGHOME", &self.home)
            .args(["--sign", "--key", &self.fingerprint, "--nocolor"])
            .arg(db)
            .args(packages)
            .output()
            .await
            .context("running repo-add")?;
        check("repo-add", out)?;
        Ok(())
    }
}

#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    /// Writes placeholder signatures and databases, and records repo-add calls.
    #[derive(Default)]
    pub struct FakeTools {
        pub repo_adds: Mutex<Vec<(PathBuf, Vec<PathBuf>)>>,
        pub fail_repo_add: Mutex<bool>,
    }

    impl RepoTools for FakeTools {
        async fn sign(&self, file: &Path) -> anyhow::Result<()> {
            tokio::fs::write(format!("{}.sig", file.display()), b"sig").await?;
            Ok(())
        }

        async fn repo_add(&self, db: &Path, packages: &[PathBuf]) -> anyhow::Result<()> {
            if *self.fail_repo_add.lock().unwrap() {
                bail!("repo-add failed");
            }
            self.repo_adds.lock().unwrap().push((db.to_owned(), packages.to_vec()));
            tokio::fs::write(db, b"db").await?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_secret_key_fingerprints() {
        let listing = "sec:u:255:22:ABCDEF0123456789:1766491200:::u:::scESC:::+:::ed25519:::0:\n\
                       fpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:\n\
                       grp:::::::::AAAA:\n\
                       uid:u::::1766491200::HASH::aur-operator <aur@example.com>::::::::::0:\n\
                       ssb:u:255:18:1111111111111111:1766491200::::::e:::+:::cv25519::\n\
                       fpr:::::::::1111111111111111111111111111111111111111:\n";
        assert_eq!(
            primary_fingerprints(listing, "sec"),
            ["0123456789ABCDEF0123456789ABCDEF01234567"]
        );
    }
}
