//! A service is ready once a GET on its URL answers with a status below 400.
//!
//! Plain HTTP only, spoken directly over a TCP connection: a health endpoint
//! on a local port needs one request line and one status line, not a client.

use super::{HostContext, Probe, ReadyCheck};
use crate::config::ReadyProbe;
use async_trait::async_trait;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// The name this probe registers under.
pub const NAME: &str = "http";

/// How long one request gets, connect to status line, before it counts as a
/// failed attempt. Matches the tcp probe so both are polled at the same rate.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

/// A status line longer than this is not one.
const MAX_STATUS_LINE: u64 = 1024;

pub struct HttpProbe;

impl Probe for HttpProbe {
    fn name(&self) -> &'static str {
        NAME
    }

    fn claims(&self, spec: &ReadyProbe) -> bool {
        spec.http.is_some()
    }

    fn prepare(
        &self,
        spec: &ReadyProbe,
        _context: &HostContext,
    ) -> anyhow::Result<Box<dyn ReadyCheck>> {
        let url = spec
            .http
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ready block has no http url"))?;
        let (authority, path) = split_url(&url)?;
        Ok(Box::new(HttpCheck {
            addr: with_port(&authority),
            authority,
            path,
            url,
        }))
    }
}

/// Split `http://host[:port][/path]` into its authority and path.
fn split_url(url: &str) -> anyhow::Result<(String, String)> {
    let Some(rest) = url.strip_prefix("http://") else {
        if url.starts_with("https://") {
            anyhow::bail!("ready.http '{url}': https is not supported, only plain http");
        }
        anyhow::bail!("ready.http '{url}': expected a url starting with http://");
    };
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) if rest[at..].starts_with('/') => (&rest[..at], rest[at..].to_string()),
        Some(at) => (&rest[..at], format!("/{}", &rest[at..])),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') {
        anyhow::bail!("ready.http '{url}': expected http://host[:port][/path]");
    }
    if url.contains(|c: char| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("ready.http '{url}': a url cannot contain whitespace");
    }
    Ok((authority.to_string(), path))
}

/// The address to connect to: the authority, with port 80 when it names none.
fn with_port(authority: &str) -> String {
    // What follows the last ']' is the port of a bracketed IPv6 literal, or
    // the whole authority when there are no brackets.
    let after_host = authority.rsplit(']').next().unwrap_or(authority);
    if after_host.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    }
}

struct HttpCheck {
    url: String,
    addr: String,
    authority: String,
    path: String,
}

impl HttpCheck {
    async fn status(&self) -> Result<u16, String> {
        let mut stream = TcpStream::connect(&self.addr)
            .await
            .map_err(|e| e.to_string())?;
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: arig\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            self.path, self.authority
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        let mut line = String::new();
        let mut reader = BufReader::new(stream).take(MAX_STATUS_LINE);
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        parse_status(&line)
    }
}

/// The status code out of a line like `HTTP/1.1 200 OK`.
fn parse_status(line: &str) -> Result<u16, String> {
    let mut parts = line.split_whitespace();
    match (parts.next(), parts.next().map(str::parse::<u16>)) {
        (Some(version), Some(Ok(code))) if version.starts_with("HTTP/") => Ok(code),
        _ if line.is_empty() => Err("connection closed before a response".to_string()),
        _ => Err("not an http response".to_string()),
    }
}

#[async_trait]
impl ReadyCheck for HttpCheck {
    fn target(&self) -> &str {
        &self.url
    }

    async fn check(&self) -> Result<(), String> {
        match tokio::time::timeout(REQUEST_TIMEOUT, self.status()).await {
            Ok(Ok(code)) if (200..400).contains(&code) => Ok(()),
            Ok(Ok(code)) => Err(format!("status {code}")),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("request timed out".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn spec(http: Option<&str>) -> ReadyProbe {
        ReadyProbe {
            tcp: None,
            command: None,
            http: http.map(|s| s.to_string()),
            timeout: Duration::from_secs(60),
        }
    }

    fn rejected(url: &str) -> String {
        match HttpProbe.prepare(&spec(Some(url)), &HostContext::default()) {
            Ok(_) => panic!("'{url}' must be rejected"),
            Err(err) => err.to_string(),
        }
    }

    /// Answer every connection with `response`, and hand back what each
    /// request said along with the address to reach it on.
    async fn serve(response: &'static str) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr").to_string();
        let (seen_tx, seen_rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 512];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let _ = seen_tx
                    .send(String::from_utf8_lossy(&request).into_owned())
                    .await;
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (addr, seen_rx)
    }

    async fn check(url: &str) -> Result<(), String> {
        HttpProbe
            .prepare(&spec(Some(url)), &HostContext::default())
            .expect("prepare")
            .check()
            .await
    }

    #[test]
    fn a_ready_block_without_an_http_url_is_not_ours() {
        assert!(!HttpProbe.claims(&spec(None)));
        assert!(HttpProbe.claims(&spec(Some("http://127.0.0.1:1/"))));
    }

    #[test]
    fn a_url_splits_into_where_to_connect_and_what_to_ask_for() {
        let split = |url| split_url(url).expect("a valid url");
        assert_eq!(
            split("http://a:8080/healthz?x=1"),
            ("a:8080".into(), "/healthz?x=1".into())
        );
        assert_eq!(split("http://a:8080"), ("a:8080".into(), "/".into()));
        assert_eq!(split("http://a?x=1"), ("a".into(), "/?x=1".into()));

        assert_eq!(with_port("a"), "a:80");
        assert_eq!(with_port("a:8080"), "a:8080");
        assert_eq!(with_port("[::1]"), "[::1]:80");
        assert_eq!(with_port("[::1]:8080"), "[::1]:8080");
    }

    #[test]
    fn a_url_the_probe_cannot_serve_is_rejected_before_anything_starts() {
        assert!(rejected("https://a/").contains("https is not supported"));
        assert!(rejected("a:8080/healthz").contains("starting with http://"));
        assert!(rejected("http:///healthz").contains("host"));
        assert!(rejected("http://a/x y").contains("whitespace"));
    }

    #[tokio::test]
    async fn a_success_status_is_ready() {
        let (addr, mut seen) = serve("HTTP/1.1 204 No Content\r\n\r\n").await;

        assert_eq!(
            check(&format!("http://{addr}/healthz?deep=1")).await,
            Ok(())
        );

        let request = seen.recv().await.expect("the request");
        assert!(
            request.starts_with("GET /healthz?deep=1 HTTP/1.1\r\n"),
            "got: {request}"
        );
        assert!(
            request.contains(&format!("\r\nHost: {addr}\r\n")),
            "got: {request}"
        );
    }

    #[tokio::test]
    async fn an_error_status_is_not_ready_and_says_which() {
        let (addr, _seen) = serve("HTTP/1.1 503 Service Unavailable\r\n\r\n").await;

        assert_eq!(
            check(&format!("http://{addr}/")).await,
            Err("status 503".to_string())
        );
    }

    #[tokio::test]
    async fn something_that_does_not_speak_http_is_not_ready() {
        let (addr, _seen) = serve("220 smtp.example ESMTP\r\n").await;

        assert_eq!(
            check(&format!("http://{addr}/")).await,
            Err("not an http response".to_string())
        );
    }

    #[tokio::test]
    async fn a_closed_port_reports_why_it_failed() {
        // Bound but never listening, so it refuses, and held to the end so
        // that no test running alongside is handed the same port.
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind("127.0.0.1:0".parse().expect("address"))
            .expect("bind");
        let addr = socket.local_addr().expect("local addr").to_string();

        let err = check(&format!("http://{addr}/"))
            .await
            .expect_err("nothing is listening on a closed port");
        assert!(!err.is_empty(), "the kernel reports this verbatim");
    }
}
