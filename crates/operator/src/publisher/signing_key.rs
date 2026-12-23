//! The signing key's home: a Secret the publisher creates on its first start.

use std::path::Path;

use anyhow::{Context, bail};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::Api;
use kube::api::{ObjectMeta, PostParams};

use super::tools::{Gpg, public_key_fingerprint};

/// The Secret's data key holding the armored secret key.
pub const SECRET_DATA_KEY: &str = "signing-key.asc";

/// Returns the armored key from Secret `name`. Without the Secret, generates a
/// key and creates the Secret, unless `repo_root` has contents: then the repo is
/// already signed with a key that would be lost.
pub async fn load_or_create(secrets: &Api<Secret>, name: &str, repo_root: &Path) -> anyhow::Result<String> {
    if let Some(secret) = secrets.get_opt(name).await.context("reading the signing key Secret")? {
        return key_from(&secret, name);
    }
    if has_contents(repo_root).await? {
        // Another publisher may have created the Secret and published since the first read.
        if let Some(secret) = secrets.get_opt(name).await.context("reading the signing key Secret")? {
            return key_from(&secret, name);
        }
        bail!(
            "Secret {name} is missing, but the repo was signed before ({} has contents). \
             Restore the Secret, or delete that directory on the volume to rebuild everything with a new key",
            repo_root.display()
        );
    }
    let key = Gpg::generate("aur-operator").context("generating a signing key")?;
    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            ..Default::default()
        },
        data: Some([(SECRET_DATA_KEY.to_owned(), ByteString(key.clone().into_bytes()))].into()),
        ..Default::default()
    };
    match secrets.create(&PostParams::default(), &secret).await {
        Ok(_) => {
            tracing::info!(secret = name, "generated a new signing key");
            Ok(key)
        }
        Err(kube::Error::Api(e)) if e.code == 409 => key_from(&secrets.get(name).await?, name),
        Err(e) => Err(e).context("creating the signing key Secret"),
    }
}

/// Fails if `published_key` exists and holds another key than `gpg`'s: the
/// repo's signatures would then not match the key builders and hosts trust.
pub async fn check_matches_published(gpg: &Gpg, published_key: &Path) -> anyhow::Result<()> {
    if !tokio::fs::try_exists(published_key).await? {
        return Ok(());
    }
    let armored = tokio::fs::read_to_string(published_key).await?;
    let published = public_key_fingerprint(&armored).with_context(|| format!("reading {}", published_key.display()))?;
    if published != gpg.fingerprint() {
        bail!(
            "the repo was signed with key {}, but the signing key is {}. \
             Restore the key the repo was signed with, or delete the repo directory on the volume to rebuild everything with this key",
            published,
            gpg.fingerprint()
        );
    }
    Ok(())
}

fn key_from(secret: &Secret, name: &str) -> anyhow::Result<String> {
    let Some(ByteString(bytes)) = secret.data.as_ref().and_then(|d| d.get(SECRET_DATA_KEY)) else {
        bail!("Secret {name} has no {SECRET_DATA_KEY}");
    };
    String::from_utf8(bytes.clone()).with_context(|| format!("Secret {name}: {SECRET_DATA_KEY} is not text"))
}

async fn has_contents(dir: &Path) -> anyhow::Result<bool> {
    match tokio::fs::read_dir(dir).await {
        Ok(mut entries) => Ok(entries.next_entry().await?.is_some()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_repo_with_any_file_has_contents() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        assert!(!has_contents(&repo).await.unwrap());
        std::fs::create_dir(&repo).unwrap();
        assert!(!has_contents(&repo).await.unwrap());
        std::fs::create_dir(repo.join("x86-64")).unwrap();
        assert!(has_contents(&repo).await.unwrap());
    }
}
