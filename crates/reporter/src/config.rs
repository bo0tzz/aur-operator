//! `/etc/aur-operator/reporter.conf`, a TOML file.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use aur_operator_api::report::is_valid_host;
use serde::Deserialize;
use ureq::http::Uri;

pub const DEFAULT_PATH: &str = "/etc/aur-operator/reporter.conf";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The base URL that serves `/api/v1/reports`.
    pub server: String,
    pub token: String,
    pub profile: String,
    /// Defaults to the first label of the system host name.
    pub host: Option<String>,
    /// The `pacman.conf` section that serves aur-operator's repo.
    #[serde(default = "default_repo")]
    pub repo: String,
}

fn default_repo() -> String {
    "aur-operator".to_owned()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("reading {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        // toml's Display quotes the offending line, which can be the token.
        let config: Config = toml::from_str(text).map_err(|e| {
            let line = e.span().map(|s| text[..s.start].matches('\n').count() + 1);
            match line {
                Some(line) => anyhow!("line {line}: {}", e.message().trim()),
                None => anyhow!("{}", e.message().trim()),
            }
        })?;
        for (key, value) in [
            ("server", &config.server),
            ("token", &config.token),
            ("profile", &config.profile),
        ] {
            if value.trim().is_empty() {
                bail!("{key} is empty");
            }
        }
        if !is_safe_server(&config.server) {
            bail!("server must be an https:// URL (http:// only for localhost)");
        }
        Ok(config)
    }

    pub fn host(&self) -> Result<String> {
        let host = match &self.host {
            Some(h) => h.clone(),
            None => system_host()?,
        };
        if !is_valid_host(&host) {
            bail!("the host name {host:?} is not a DNS label; set host in the config");
        }
        Ok(host)
    }
}

fn system_host() -> Result<String> {
    let name = nix::unistd::gethostname().context("reading the host name")?;
    let name = name.to_string_lossy();
    Ok(name.split('.').next().unwrap_or_default().to_ascii_lowercase())
}

/// The token goes in every request, so only loopback may go without TLS.
fn is_safe_server(server: &str) -> bool {
    let Ok(uri) = server.parse::<Uri>() else {
        return false;
    };
    match uri.scheme_str() {
        Some("https") => uri.host().is_some(),
        Some("http") => matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_full_config() {
        let config = Config::parse(
            r#"
server = "https://aur.example.com"
token = "secret"
profile = "znver4"
host = "shiva"
repo = "mine"
"#,
        )
        .unwrap();
        assert_eq!(
            config,
            Config {
                server: "https://aur.example.com".into(),
                token: "secret".into(),
                profile: "znver4".into(),
                host: Some("shiva".into()),
                repo: "mine".into(),
            }
        );
        assert_eq!(config.host().unwrap(), "shiva");
    }

    #[test]
    fn defaults_the_repo() {
        let config = Config::parse("server = \"https://x\"\ntoken = \"t\"\nprofile = \"p\"\n").unwrap();
        assert_eq!(config.repo, "aur-operator");
        assert_eq!(config.host, None);
    }

    #[test]
    fn refuses_the_shipped_template() {
        let template = include_str!("../../../packaging/reporter/reporter.conf");
        assert!(Config::parse(template).is_err());
    }

    #[test]
    fn refuses_empty_and_unknown_keys() {
        assert!(Config::parse("server = \"https://x\"\ntoken = \"\"\nprofile = \"p\"\n").is_err());
        assert!(Config::parse("server = \"https://x\"\ntoken = \"t\"\nprofile = \"p\"\nprofle = \"q\"\n").is_err());
    }

    #[test]
    fn refuses_hosts_that_are_not_dns_labels() {
        for host in ["Shiva", "shiva.lan", "-shiva", "", "shiva_1"] {
            let config = Config {
                server: "https://x".into(),
                token: "t".into(),
                profile: "p".into(),
                host: Some(host.into()),
                repo: default_repo(),
            };
            assert!(config.host().is_err(), "{host:?}");
        }
    }

    #[test]
    fn keeps_the_token_out_of_syntax_errors() {
        let err = Config::parse("server = \"https://x\"\ntoken = hunter2secret\nprofile = \"p\"\n").unwrap_err();
        let shown = format!("{err:#}");
        assert!(shown.starts_with("line 2: "), "{shown}");
        assert!(!shown.contains("hunter2secret"), "{shown}");
    }

    #[test]
    fn refuses_plain_http_except_to_loopback() {
        let config = |server: &str| Config::parse(&format!("server = \"{server}\"\ntoken = \"t\"\nprofile = \"p\"\n"));
        for server in [
            "https://aur.example.com",
            "http://127.0.0.1:9",
            "http://localhost/",
            "http://[::1]:8080",
        ] {
            assert!(config(server).is_ok(), "{server}");
        }
        for server in [
            "http://aur.example.com",
            "http://127.0.0.1.example.com",
            "aur.example.com",
            "ftp://x",
            "https://",
        ] {
            assert!(config(server).is_err(), "{server}");
        }
    }
}
