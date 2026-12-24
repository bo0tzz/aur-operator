//! The external tools: `gpg` for detached signatures and `repo-add` for the
//! signed repo database. The publisher is the only place the signing key lives.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context, bail};
use pgp::composed::{ArmorOptions, Deserializable, KeyType, SecretKeyParamsBuilder, SignedPublicKey};
use pgp::types::KeyDetails;
use tokio::process::Command;

pub trait RepoTools: Send + Sync + 'static {
    /// Writes a binary detached signature to `{file}.sig`.
    fn sign(&self, file: &Path) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// `repo-add --sign` of `packages` to `db`, in one call, without
    /// `--remove`. With no packages it creates an empty database if there is none.
    fn repo_add(&self, db: &Path, packages: &[PathBuf]) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// `repo-remove --sign` of those of `pkgnames` that `db` lists, in one
    /// call. Does nothing when it lists none of them or doesn't exist.
    fn repo_remove(&self, db: &Path, pkgnames: &[String]) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// gpg and repo-add with a key in a private `GNUPGHOME`.
pub struct Gpg {
    home: tempfile::TempDir,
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
    /// passphrase) into a new keyring in `parent`, which lives as long as the `Gpg`.
    pub async fn import(parent: &Path, key_file: &Path) -> anyhow::Result<Gpg> {
        tokio::fs::create_dir_all(parent).await?;
        let home = tempfile::Builder::new()
            .prefix("keyring-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(parent)?;
        let dir = home.path();
        let gpg = |args: &[&str]| {
            let mut c = Command::new("gpg");
            c.arg("--batch").arg("--homedir").arg(dir).args(args);
            c
        };
        let out = gpg(&["--import"]).arg(key_file).output().await.context("running gpg")?;
        check("gpg --import", out)?;
        let out = check(
            "gpg --list-secret-keys",
            gpg(&["--with-colons", "--list-secret-keys"]).output().await?,
        )?;
        let listing = String::from_utf8_lossy(&out.stdout);
        let fingerprints = secret_key_fingerprints(&listing);
        let [fingerprint] = fingerprints.as_slice() else {
            bail!(
                "the signing key file must hold exactly one secret key, found {}",
                fingerprints.len()
            );
        };
        Ok(Gpg {
            home,
            fingerprint: fingerprint.clone(),
        })
    }

    /// Generates a new ed25519 signing key without a passphrase and returns it
    /// as an armored secret key.
    pub fn generate(user_id: &str) -> anyhow::Result<String> {
        let params = SecretKeyParamsBuilder::default()
            .key_type(KeyType::Ed25519Legacy)
            .can_certify(true)
            .can_sign(true)
            .primary_user_id(user_id.into())
            .build()?;
        let key = params.generate(&mut rand::rng())?;
        Ok(key.to_armored_string(ArmorOptions::default())?)
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The armored public key, for `/pacman/repo/key.asc`.
    pub async fn export_public(&self) -> anyhow::Result<String> {
        let out = Command::new("gpg")
            .arg("--batch")
            .arg("--homedir")
            .arg(self.home.path())
            .args(["--armor", "--export", &self.fingerprint])
            .output()
            .await?;
        Ok(String::from_utf8(check("gpg --export", out)?.stdout)?)
    }
}

/// The fingerprint of the primary key in an armored public key.
pub fn public_key_fingerprint(armored: &str) -> anyhow::Result<String> {
    let (key, _) = SignedPublicKey::from_string(armored)?;
    Ok(format!("{:X}", key.fingerprint()))
}

/// The primary secret keys' fingerprints in `gpg --with-colons` output: each
/// `sec` line is followed by its `fpr` line.
fn secret_key_fingerprints(listing: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut after_sec = false;
    for line in listing.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.first() {
            Some(&"sec") => after_sec = true,
            Some(&"fpr") if after_sec => {
                if let Some(f) = fields.get(9) {
                    out.push((*f).to_owned());
                }
                after_sec = false;
            }
            _ => {}
        }
    }
    out
}

/// The pkgnames in a `bsdtar -tf` listing of a repo database, whose entries
/// are `{pkgname}-{pkgver}-{pkgrel}/` and files in them.
fn db_pkgnames(listing: &str) -> HashSet<&str> {
    listing
        .lines()
        .filter_map(|l| l.split('/').next())
        .filter_map(|dir| dir.rsplitn(3, '-').nth(2))
        .collect()
}

impl RepoTools for Gpg {
    async fn sign(&self, file: &Path) -> anyhow::Result<()> {
        let sig = PathBuf::from(format!("{}.sig", file.display()));
        let tmp = PathBuf::from(format!("{}.sig.tmp", file.display()));
        let out = Command::new("gpg")
            .arg("--batch")
            .arg("--yes")
            .arg("--homedir")
            .arg(self.home.path())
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
            .env("GNUPGHOME", self.home.path())
            .args(["--sign", "--key", &self.fingerprint, "--nocolor"])
            .arg(db)
            .args(packages)
            .output()
            .await
            .context("running repo-add")?;
        check("repo-add", out)?;
        Ok(())
    }

    async fn repo_remove(&self, db: &Path, pkgnames: &[String]) -> anyhow::Result<()> {
        if !tokio::fs::try_exists(db).await? {
            return Ok(());
        }
        let out = Command::new("bsdtar")
            .arg("-tf")
            .arg(db)
            .output()
            .await
            .context("running bsdtar")?;
        let out = check("bsdtar -tf", out)?;
        let listing = String::from_utf8_lossy(&out.stdout);
        let listed = db_pkgnames(&listing);
        let remove: Vec<&String> = pkgnames.iter().filter(|n| listed.contains(n.as_str())).collect();
        // repo-remove fails when it removes nothing.
        if remove.is_empty() {
            return Ok(());
        }
        let out = Command::new("repo-remove")
            .env("GNUPGHOME", self.home.path())
            .args(["--sign", "--key", &self.fingerprint, "--nocolor"])
            .arg(db)
            .args(remove)
            .output()
            .await
            .context("running repo-remove")?;
        check("repo-remove", out)?;
        Ok(())
    }
}

#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    /// Writes placeholder signatures and databases, and records repo-add and
    /// repo-remove calls.
    #[derive(Default)]
    pub struct FakeTools {
        pub repo_adds: Mutex<Vec<(PathBuf, Vec<PathBuf>)>>,
        pub fail_repo_add: Mutex<bool>,
        pub repo_removes: Mutex<Vec<(PathBuf, Vec<String>)>>,
        pub fail_repo_remove: Mutex<bool>,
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

        async fn repo_remove(&self, db: &Path, pkgnames: &[String]) -> anyhow::Result<()> {
            if *self.fail_repo_remove.lock().unwrap() {
                bail!("repo-remove failed");
            }
            if tokio::fs::try_exists(db).await? {
                self.repo_removes
                    .lock()
                    .unwrap()
                    .push((db.to_owned(), pkgnames.to_vec()));
            }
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
            secret_key_fingerprints(listing),
            ["0123456789ABCDEF0123456789ABCDEF01234567"]
        );
    }

    #[test]
    fn finds_pkgnames_in_a_db_listing() {
        let listing = "paru-2.0.4-1/\nparu-2.0.4-1/desc\nparu-debug-1:2.0.4-1/\nparu-debug-1:2.0.4-1/desc\n";
        assert_eq!(db_pkgnames(listing), HashSet::from(["paru", "paru-debug"]));
    }
}
