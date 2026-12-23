//! The few git operations the controller needs, through the `git` CLI:
//! `ls-remote` for upstream refs and shallow clones of PKGBUILD repos.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::process::Command;

/// How long one git command may take.
const TIMEOUT: Duration = Duration::from_secs(120);

async fn git(args: &[&str], cwd: Option<&Path>) -> anyhow::Result<String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let out = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("git {} timed out", args.join(" ")))?
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The commit a ref points to on a remote. `git_ref` is `HEAD`, a branch, a
/// tag or a full ref name. For an annotated tag this is the commit it tags.
pub async fn ls_remote(url: &str, git_ref: &str) -> anyhow::Result<String> {
    let patterns: Vec<String> = if git_ref.starts_with("refs/tags/") {
        vec![git_ref.to_owned(), format!("{git_ref}^{{}}")]
    } else if git_ref == "HEAD" || git_ref.starts_with("refs/") {
        vec![git_ref.to_owned()]
    } else {
        vec![
            format!("refs/heads/{git_ref}"),
            format!("refs/tags/{git_ref}"),
            format!("refs/tags/{git_ref}^{{}}"),
        ]
    };
    let mut args = vec!["ls-remote", "--", url];
    args.extend(patterns.iter().map(String::as_str));
    let out = git(&args, None).await?;
    pick_ref(&out, git_ref).with_context(|| format!("{url} has no ref {git_ref}"))
}

/// Picks the commit for `git_ref` from `ls-remote` output: a branch first,
/// then a peeled tag, then the tag itself.
fn pick_ref(out: &str, git_ref: &str) -> Option<String> {
    let refs: Vec<(&str, &str)> = out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(sha, name)| (sha.trim(), name.trim()))
        .collect();
    let find = |name: &str| refs.iter().find(|(_, n)| *n == name).map(|(sha, _)| (*sha).to_owned());
    if git_ref.starts_with("refs/tags/") {
        return find(&format!("{git_ref}^{{}}")).or_else(|| find(git_ref));
    }
    if git_ref == "HEAD" || git_ref.starts_with("refs/") {
        return find(git_ref);
    }
    find(&format!("refs/heads/{git_ref}"))
        .or_else(|| find(&format!("refs/tags/{git_ref}^{{}}")))
        .or_else(|| find(&format!("refs/tags/{git_ref}")))
}

/// Clones `url` at branch `git_ref` (or the default branch for `HEAD`) into
/// `dir` with depth 1. Returns the checked-out commit.
pub async fn shallow_clone(url: &str, git_ref: &str, dir: &Path) -> anyhow::Result<String> {
    let dir_str = dir.to_str().context("clone path is not UTF-8")?;
    let mut args = vec!["clone", "--quiet", "--depth", "1", "--no-tags"];
    if git_ref != "HEAD" {
        args.extend(["--branch", git_ref]);
    }
    args.extend(["--", url, dir_str]);
    git(&args, None).await?;
    let commit = git(&["rev-parse", "HEAD"], Some(dir)).await?;
    Ok(commit.trim().to_owned())
}

/// Fetches one commit of `url` into `dir` (a fresh directory) and returns
/// the content of `file` at that commit, or None if it has no such file.
pub async fn show_file(url: &str, commit: &str, file: &str, dir: &Path) -> anyhow::Result<Option<String>> {
    git(&["init", "--quiet", "--bare"], Some(dir)).await?;
    if git(&["fetch", "--quiet", "--depth", "1", "--", url, commit], Some(dir))
        .await
        .is_err()
    {
        // Not every server lets clients fetch a commit by hash.
        git(&["fetch", "--quiet", "--depth", "1", "--", url, "HEAD"], Some(dir)).await?;
    }
    match git(&["show", &format!("{commit}:{file}")], Some(dir)).await {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.to_string().contains("does not exist") || e.to_string().contains("exists on disk") => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const OUT: &str = "1111111111111111111111111111111111111111\trefs/heads/main\n\
                       2222222222222222222222222222222222222222\trefs/tags/v1\n\
                       3333333333333333333333333333333333333333\trefs/tags/v1^{}\n\
                       4444444444444444444444444444444444444444\tHEAD\n";

    #[test]
    fn picks_branches_peeled_tags_and_head() {
        assert_eq!(pick_ref(OUT, "main").unwrap(), "1".repeat(40));
        assert_eq!(pick_ref(OUT, "v1").unwrap(), "3".repeat(40));
        assert_eq!(pick_ref(OUT, "HEAD").unwrap(), "4".repeat(40));
        assert_eq!(pick_ref(OUT, "refs/tags/v1").unwrap(), "3".repeat(40));
        assert_eq!(pick_ref(OUT, "refs/heads/v1"), None);
        assert_eq!(pick_ref(OUT, "nope"), None);
    }

    async fn run(dir: &Path, args: &[&str]) {
        git(args, Some(dir)).await.unwrap();
    }

    /// A local repo with one commit holding `files`.
    pub async fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        run(p, &["init", "--quiet", "-b", "main"]).await;
        for (path, content) in files {
            let f = p.join(path);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, content).unwrap();
        }
        run(p, &["add", "."]).await;
        run(
            p,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "--quiet",
                "-m",
                "init",
            ],
        )
        .await;
        let commit = git(&["rev-parse", "HEAD"], Some(p)).await.unwrap().trim().to_owned();
        (dir, commit)
    }

    #[tokio::test]
    async fn clones_lists_and_shows() {
        let (repo, commit) = repo_with(&[("a/PKGBUILD", "x"), ("a/.SRCINFO", "pkgbase = a\n")]).await;
        let url = format!("file://{}", repo.path().display());
        assert_eq!(ls_remote(&url, "main").await.unwrap(), commit);
        assert_eq!(ls_remote(&url, "HEAD").await.unwrap(), commit);
        assert!(ls_remote(&url, "nope").await.is_err());

        let dest = tempfile::tempdir().unwrap();
        let clone = dest.path().join("c");
        assert_eq!(shallow_clone(&url, "main", &clone).await.unwrap(), commit);
        assert!(clone.join("a/.SRCINFO").exists());

        let bare = tempfile::tempdir().unwrap();
        let shown = show_file(&url, &commit, "a/.SRCINFO", bare.path()).await.unwrap();
        assert_eq!(shown.as_deref(), Some("pkgbase = a\n"));
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(show_file(&url, &commit, ".SRCINFO", bare.path()).await.unwrap(), None);

        let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        run(repo.path(), &[&id[..], &["tag", "-a", "rel", "-m", "rel"]].concat()).await;
        run(
            repo.path(),
            &[&id[..], &["commit", "--quiet", "--allow-empty", "-m", "2"]].concat(),
        )
        .await;
        run(repo.path(), &["branch", "rel"]).await;
        let second = ls_remote(&url, "main").await.unwrap();
        assert_ne!(second, commit);
        assert_eq!(ls_remote(&url, "refs/tags/rel").await.unwrap(), commit);
        assert_eq!(ls_remote(&url, "refs/heads/rel").await.unwrap(), second);
    }
}
