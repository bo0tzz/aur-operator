//! The publisher's upload API.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ureq::{Agent, RequestBuilder};

const ATTEMPTS: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_secs(2);

pub struct Publisher {
    agent: Agent,
    url: String,
    token_file: PathBuf,
    traceparent: Option<String>,
}

impl Publisher {
    pub fn new(url: &str, token_file: PathBuf, traceparent: Option<String>) -> Self {
        let agent = Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_send_body(Some(Duration::from_secs(30 * 60)))
            .timeout_recv_response(Some(Duration::from_secs(5 * 60)))
            .timeout_recv_body(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            agent,
            url: url.trim_end_matches('/').to_owned(),
            token_file,
            traceparent,
        }
    }

    pub fn put_file(&self, name: &str, path: &Path) -> Result<()> {
        self.put(&format!("/files/{}", encode(name)), path, "application/octet-stream")
    }

    pub fn put_log(&self, path: &Path) -> Result<()> {
        self.put("/log", path, "text/plain; charset=utf-8")
    }

    pub fn put_log_text(&self, text: &str) -> Result<()> {
        self.retry("PUT /log", || {
            self.authorized(self.agent.put(format!("{}/log", self.url)))?
                .header("Content-Type", "text/plain; charset=utf-8")
                .send(text)?;
            Ok(())
        })
    }

    pub fn finish(&self, succeeded: bool, files: &[String], message: &str) -> Result<()> {
        let body = serde_json::json!({
            "result": if succeeded { "succeeded" } else { "failed" },
            "files": files,
            "message": message,
        })
        .to_string();
        self.retry("POST /finish", || {
            self.authorized(self.agent.post(format!("{}/finish", self.url)))?
                .header("Content-Type", "application/json")
                .send(&body)?;
            Ok(())
        })
    }

    fn put(&self, path: &str, file: &Path, content_type: &str) -> Result<()> {
        self.retry(&format!("PUT {path}"), || {
            let f = File::open(file).with_context(|| format!("opening {}", file.display()))?;
            let len = f.metadata()?.len();
            self.authorized(self.agent.put(format!("{}{path}", self.url)))?
                .header("Content-Type", content_type)
                .header("Content-Length", len.to_string())
                .send(f)?;
            Ok(())
        })
    }

    /// The token is re-read for every request, since kubelet rotates it.
    fn authorized<B>(&self, request: RequestBuilder<B>) -> Result<RequestBuilder<B>> {
        let token = std::fs::read_to_string(&self.token_file)
            .with_context(|| format!("reading {}", self.token_file.display()))?;
        let request = request.header("Authorization", format!("Bearer {}", token.trim()));
        Ok(match &self.traceparent {
            Some(t) => request.header("traceparent", t),
            None => request,
        })
    }

    /// Retries transport errors and 5xx/429 answers, not other refusals.
    fn retry(&self, what: &str, f: impl Fn() -> Result<()>) -> Result<()> {
        let mut attempt = 1;
        loop {
            let err = match f() {
                Ok(()) => return Ok(()),
                Err(err) => err,
            };
            let retryable = match err.downcast_ref::<ureq::Error>() {
                Some(ureq::Error::StatusCode(code)) => *code >= 500 || *code == 429,
                Some(_) => true,
                None => false,
            };
            if !retryable || attempt == ATTEMPTS {
                bail!("{what}: {err:#}");
            }
            attempt += 1;
            std::thread::sleep(RETRY_DELAY);
        }
    }
}

/// Percent-encodes everything but unreserved characters, for a URL path
/// segment.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_package_filenames() {
        assert_eq!(
            super::encode("qt6-base-1:6.5+2-1-x86_64.pkg.tar.zst"),
            "qt6-base-1%3A6.5%2B2-1-x86_64.pkg.tar.zst"
        );
    }
}
