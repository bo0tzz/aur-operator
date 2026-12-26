use std::time::Duration;

use anyhow::{Result, bail};
use aur_operator_api::paths;
use aur_operator_api::report::Report;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

pub struct Target<'a> {
    pub server: &'a str,
    pub token: &'a str,
    pub host: &'a str,
    pub arch: &'a str,
    pub profile: &'a str,
}

/// Sends the report and returns the server's lines about packages that need
/// attention.
/// Sends the report, with `traceparent` when it is part of a trace.
pub fn send(target: &Target, report: &Report, traceparent: Option<&str>) -> Result<String> {
    // pacman waits on the hook, so a server that hangs mustn't hang the transaction.
    let agent: Agent = Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(concat!("aur-operator-report/", env!("CARGO_PKG_VERSION")))
        .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into();
    let url = format!(
        "{}{}/{}",
        target.server.trim_end_matches('/'),
        paths::REPORTS,
        target.host
    );
    let mut request = agent
        .put(&url)
        .query("arch", target.arch)
        .query("profile", target.profile)
        .header("Authorization", format!("Bearer {}", target.token))
        .content_type("text/plain; charset=utf-8");
    if let Some(t) = traceparent {
        request = request.header("traceparent", t);
    }
    let mut response = request.send(report.to_string())?;
    let status = response.status();
    if !status.is_success() {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        bail!("{url} answered {status}: {}", body.trim());
    }
    Ok(response.body_mut().read_to_string()?)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// Answers one request with `status` and `body`, and returns the request
    /// line, the headers and the body it received.
    fn serve_once(
        status: &'static str,
        body: &'static str,
    ) -> (String, thread::JoinHandle<(String, Vec<String>, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                headers.push(line.trim().to_ascii_lowercase());
            }
            let length: usize = headers
                .iter()
                .find_map(|h| h.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut received = vec![0; length];
            reader.read_exact(&mut received).unwrap();
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            (
                request_line.trim().to_owned(),
                headers,
                String::from_utf8(received).unwrap(),
            )
        });
        (url, handle)
    }

    fn report() -> Report {
        Report::parse("zfs-dkms 2.2.7-1\nparu 2.0.4-1\n").unwrap()
    }

    #[test]
    fn puts_the_report_and_returns_the_answer() {
        let (url, server) = serve_once("200 OK", "paru building: 2.0.4-1 -> 2.2.1-1");
        let target = Target {
            server: &url,
            token: "secret",
            host: "shiva",
            arch: "x86_64",
            profile: "znver4",
        };
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let answer = send(&target, &report(), Some(traceparent)).unwrap();
        let (request_line, headers, body) = server.join().unwrap();
        assert_eq!(answer, "paru building: 2.0.4-1 -> 2.2.1-1");
        assert_eq!(
            request_line,
            "PUT /pacman/reports/shiva?arch=x86_64&profile=znver4 HTTP/1.1"
        );
        assert!(
            headers.contains(&"authorization: bearer secret".to_owned()),
            "{headers:?}"
        );
        assert!(headers.contains(&format!("traceparent: {traceparent}")), "{headers:?}");
        assert!(
            headers.contains(&"content-type: text/plain; charset=utf-8".to_owned()),
            "{headers:?}"
        );
        assert_eq!(body, "paru 2.0.4-1\nzfs-dkms 2.2.7-1\n");
    }

    #[test]
    fn fails_on_an_error_status() {
        let (url, server) = serve_once("403 Forbidden", "this token is for host vishnu");
        let target = Target {
            server: &url,
            token: "secret",
            host: "shiva",
            arch: "x86_64",
            profile: "znver4",
        };
        let err = send(&target, &report(), None).unwrap_err().to_string();
        server.join().unwrap();
        assert!(
            err.contains("403") && err.contains("this token is for host vishnu"),
            "{err}"
        );
    }
}
