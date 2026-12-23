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
    ls_remote_with(&[], url, git_ref).await
}

async fn ls_remote_with(config: &[&str], url: &str, git_ref: &str) -> anyhow::Result<String> {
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
    let mut args = config.to_vec();
    args.extend(["ls-remote", "--", url]);
    args.extend(patterns.iter().map(String::as_str));
    let out = git(&args, None).await?;
    pick_ref(&out, git_ref).with_context(|| format!("{url} has no ref {git_ref}"))
}

/// Git config for remotes named by untrusted metadata: only http(s), and no
/// redirects, which could lead elsewhere.
const UNTRUSTED_CONFIG: &[&str] = &[
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.http.allow=always",
    "-c",
    "http.followRedirects=false",
];

/// `ls_remote` for a URL from an AUR package's `.SRCINFO`, which anyone can
/// write: refuses anything but http(s) to hosts that resolve only to public
/// addresses, and pins git's connection to the addresses checked, so a second
/// DNS answer can't point it elsewhere.
pub async fn ls_remote_untrusted(url: &str, git_ref: &str) -> anyhow::Result<String> {
    let resolve = check_public_url(url).await?;
    let mut config = UNTRUSTED_CONFIG.to_vec();
    config.extend(["-c", &resolve]);
    ls_remote_with(&config, url, git_ref).await
}

/// Whether `ls_remote_untrusted` follows URLs of this scheme at all.
pub fn is_followed_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Checks `url` and returns the `http.curloptResolve` setting that pins its
/// host to the addresses checked.
async fn check_public_url(url: &str) -> anyhow::Result<String> {
    anyhow::ensure!(is_followed_url(url), "{url}: only https and http URLs are followed");
    let (scheme, rest) = url.split_once("://").context("not a URL")?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = match host_port.strip_prefix('[') {
        Some(v6) => {
            let (host, after) = v6.split_once(']').context("bad IPv6 host")?;
            (host, after.strip_prefix(':'))
        }
        None => match host_port.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        },
    };
    let port: u16 = match port {
        Some(p) => p.parse().with_context(|| format!("{url}: bad port"))?,
        None => default_port,
    };
    anyhow::ensure!(!host.is_empty(), "{url}: no host");
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("resolving {host}"))?
        .collect();
    anyhow::ensure!(!addrs.is_empty(), "{host} doesn't resolve");
    if let Some(a) = addrs.iter().find(|a| !is_public(a.ip())) {
        bail!("{url}: {host} resolves to {}, which isn't a public address", a.ip());
    }
    let pinned: Vec<String> = addrs
        .iter()
        .map(|a| match a.ip() {
            std::net::IpAddr::V6(v6) => format!("[{v6}]"),
            v4 => v4.to_string(),
        })
        .collect();
    Ok(format!("http.curloptResolve={host}:{port}:{}", pinned.join(",")))
}

fn is_public(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && v4.octets()[2] == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || first == 0x2001 && v6.segments()[1] == 0x0db8
                || (first == 0x64 && v6.segments()[1] == 0xff9b))
        }
    }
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
    fn only_public_addresses_are_public() {
        for ip in ["140.82.121.4", "2a01:4f8::1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn untrusted_urls_must_be_public_http_or_git() {
        for url in [
            "file:///etc",
            "ssh://git@example.com/x.git",
            "https://127.0.0.1/x.git",
            "https://[::1]:8443/x.git",
            "http://169.254.169.254/latest",
            "git://localhost/x",
            "https://user@10.0.0.1:443/x",
        ] {
            assert!(check_public_url(url).await.is_err(), "{url}");
        }
        assert_eq!(
            check_public_url("https://140.82.121.4/x.git").await.unwrap(),
            "http.curloptResolve=140.82.121.4:443:140.82.121.4"
        );
        assert!(check_public_url("git://140.82.121.4/x.git").await.is_err());
    }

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
