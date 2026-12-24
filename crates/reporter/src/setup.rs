//! `aur-operator-report setup`: writes the config from pacman's
//! `[aur-operator]` section and the host's token, then sends the first report.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use aur_operator_api::paths;
use aur_operator_api::report::is_valid_host;
use dialoguer::{Input, Password};
use nix::unistd::{AccessFlags, access};

use crate::config::{self, Config};

#[derive(clap::Args)]
pub struct Args {
    /// Read the token from this file, or from stdin if it is `-`, instead of asking for it.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// The name of this host's Host resource. Asked for if stdin is a terminal.
    #[arg(long)]
    host: Option<String>,
}

/// The new config, and whether it replaces one that was valid.
pub fn configure(path: &Path, args: &Args) -> Result<(Config, bool)> {
    let dir = config::parent_dir(path);
    access(dir, AccessFlags::W_OK).with_context(|| format!("can't write to {}; run this with sudo", dir.display()))?;

    let current = path.exists().then(|| Config::load(path).ok()).flatten();
    let replaces = current.is_some();
    let repo = current.as_ref().map_or_else(config::default_repo, |c| c.repo.clone());
    let (server, profile) = from_pacman_conf(&repo)?;
    println!("Server:  {server}\nProfile: {profile}");

    let interactive = std::io::stdin().is_terminal() && args.token_file.as_deref() != Some(Path::new("-"));

    let default_host = match current.as_ref().and_then(|c| c.host.clone()) {
        Some(host) => host,
        None => config::system_host()?,
    };
    let host = match &args.host {
        Some(host) => host.clone(),
        None if interactive => Input::new()
            .with_prompt("Host")
            .default(default_host)
            .validate_with(|h: &String| {
                if is_valid_host(h) {
                    Ok(())
                } else {
                    Err("must be a DNS label: a-z, 0-9 and -")
                }
            })
            .interact_text()?,
        None => default_host,
    };
    if !is_valid_host(&host) {
        bail!("the host name {host:?} is not a DNS label; pass --host");
    }

    let current_token = current.and_then(|c| reusable_token(c, &server, &host));
    let token = match &args.token_file {
        Some(file) => read_token(file)?,
        None if interactive => {
            println!("The token is in the Secret aur-operator-host-{host}, in aur-operator's namespace.");
            let prompt = if current_token.is_some() {
                "Token (empty keeps the current one)"
            } else {
                "Token"
            };
            let typed = Password::new()
                .with_prompt(prompt)
                .allow_empty_password(current_token.is_some())
                .interact()?;
            match current_token {
                Some(current) if typed.trim().is_empty() => current,
                _ => typed.trim().to_owned(),
            }
        }
        None => current_token.context("no token: pass --token-file")?,
    };

    let config = Config {
        server,
        token,
        profile,
        host: Some(host),
        repo,
    };
    config.validate()?;
    Ok((config, replaces))
}

/// A token is for one Host on one server, so it is never sent anywhere else.
fn reusable_token(current: Config, server: &str, host: &str) -> Option<String> {
    (current.server == server && current.host().is_ok_and(|h| h == host)).then_some(current.token)
}

fn read_token(file: &Path) -> Result<String> {
    let mut token = String::new();
    if file == Path::new("-") {
        std::io::stdin()
            .read_to_string(&mut token)
            .context("reading the token from stdin")?;
    } else {
        token = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    }
    Ok(token.trim().to_owned())
}

/// The server and profile from the repo's first `Server` in pacman.conf.
fn from_pacman_conf(repo: &str) -> Result<(String, String)> {
    let conf = pacmanconf::Config::new().context("reading pacman.conf")?;
    let Some(section) = conf.repos.iter().find(|r| r.name == repo) else {
        bail!(
            "pacman.conf has no [{repo}] section. Add aur-operator's repo first, \
             as https://<server>{} shows, then run this again",
            paths::SETUP
        );
    };
    let url = section
        .servers
        .first()
        .with_context(|| format!("[{repo}] in pacman.conf has no Server"))?;
    server_and_profile(url).with_context(|| {
        format!(
            "Server = {url} in [{repo}] is not https://<server>{}/<profile>/$arch",
            paths::REPO
        )
    })
}

/// pacman-conf may print the URL with `$arch` already filled in, so the last
/// segment is not checked.
fn server_and_profile(url: &str) -> Result<(String, String)> {
    let (rest, _arch) = url.trim_end_matches('/').rsplit_once('/').context("no path")?;
    let (base, profile) = rest.rsplit_once('/').context("no profile")?;
    let server = base.strip_suffix(paths::REPO).context("not the repo path")?;
    if profile.is_empty() || server.is_empty() {
        bail!("no server or profile");
    }
    Ok((server.to_owned(), profile.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_server_and_profile() {
        for url in [
            "https://aur.example.com/pacman/repo/znver4/$arch",
            "https://aur.example.com/pacman/repo/znver4/x86_64",
            "https://aur.example.com/pacman/repo/znver4/$arch/",
        ] {
            assert_eq!(
                server_and_profile(url).unwrap(),
                ("https://aur.example.com".to_owned(), "znver4".to_owned()),
                "{url}"
            );
        }
        assert_eq!(
            server_and_profile("https://example.com/aur/pacman/repo/x86-64/$arch").unwrap(),
            ("https://example.com/aur".to_owned(), "x86-64".to_owned())
        );
    }

    #[test]
    fn reuses_the_token_only_for_the_same_server_and_host() {
        let current = || Config {
            server: "https://aur.example.com".into(),
            token: "secret".into(),
            profile: "znver4".into(),
            host: Some("shiva".into()),
            repo: config::default_repo(),
        };
        assert_eq!(
            reusable_token(current(), "https://aur.example.com", "shiva").as_deref(),
            Some("secret")
        );
        assert_eq!(reusable_token(current(), "https://mirror.example.com", "shiva"), None);
        assert_eq!(reusable_token(current(), "https://aur.example.com", "vishnu"), None);
    }

    #[test]
    fn refuses_other_urls() {
        for url in [
            "https://mirror.example.com/$repo/os/$arch",
            "https://aur.example.com/pacman/repo//$arch",
            "/pacman/repo/znver4/$arch",
            "https://aur.example.com",
        ] {
            assert!(server_and_profile(url).is_err(), "{url}");
        }
    }
}
