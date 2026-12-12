//! Scripted loopback responses for authenticated provider tests.

use super::provider_client;
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) struct Server {
    pub base: String,
    worker: Option<JoinHandle<Result<Vec<String>>>>,
}

impl Server {
    pub fn new(responses: impl IntoIterator<Item = String>) -> Result<Self> {
        let responses: Vec<_> = responses.into_iter().collect();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept()?;
                requests.push(read_request(&mut stream)?);
                stream.write_all(response.as_bytes())?;
            }
            Ok(requests)
        });
        Ok(Self {
            base,
            worker: Some(worker),
        })
    }

    pub fn requests(mut self) -> Result<Vec<String>> {
        self.join()
    }

    fn join(&mut self) -> Result<Vec<String>> {
        let Some(worker) = self.worker.take() else {
            return Ok(Vec::new());
        };
        // Wake a pending accept if collection did not use every response.
        let _ = TcpStream::connect(self.base.trim_start_matches("http://"));
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("HTTP fixture panicked"))?
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

fn read_request(stream: &mut TcpStream) -> Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    let mut len = 0;
    loop {
        let start = request.len();
        ensure!(
            reader.read_line(&mut request)? > 0,
            "expected another HTTP request"
        );
        let line = request[start..].trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            len = value.trim().parse().context("parse test content length")?;
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    request.push_str(std::str::from_utf8(&body)?);
    Ok(request)
}

#[test]
fn follows_local_redirects_and_stops_before_changing_origin() -> Result<()> {
    let redirect = |location: &str| {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    let server = Server::new([
        redirect("/same-origin"),
        redirect("http://127.0.0.1:0/elsewhere"),
    ])?;
    let response = provider_client()?
        .get(&server.base)
        .header("PRIVATE-TOKEN", "fixture")
        .send()?;
    assert_eq!(response.status(), 302);
    assert_eq!(response.url().path(), "/same-origin");
    let requests = server.requests()?;
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|r| r.to_lowercase().contains("private-token: fixture"))
    );
    Ok(())
}

pub(crate) fn json(body: serde_json::Value) -> String {
    response("200 OK", "", body)
}

pub(crate) fn response(status: &str, headers: &str, body: serde_json::Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn github_debug_output_omits_credentials() -> Result<()> {
    let marker = "synthetic-sensitive";
    let mut github = crate::ingest::github::GithubIngestor::new(
        "user".into(),
        "2026-01-01".parse()?,
        "2026-01-02".parse()?,
    );
    github.token = Some(marker.into());
    let text = format!("{github:#?}");
    assert!(text.contains("GithubIngestor"));
    assert!(!text.contains(marker));
    Ok(())
}

#[test]
fn provider_errors_do_not_include_private_response_or_query_values() -> Result<()> {
    use crate::ingest::github::GithubIngestor;
    use crate::ports::Ingestor;
    let marker = "synthetic-sensitive";
    for body in [
        response("502 Bad Gateway", "", serde_json::json!({"message":marker})),
        json(serde_json::json!({"total_count":marker, "items":[]})),
    ] {
        let server = Server::new([body])?;
        let mut github =
            GithubIngestor::new(marker.into(), "2025-01-01".parse()?, "2025-01-02".parse()?);
        github.api_base = server.base.clone();
        github.token = Some(marker.into());
        let result = github
            .ingest()
            .expect_err("unsuccessful or malformed search");
        assert!(!format!("{result:#}").contains(marker));
        assert!(!format!("{result:?}").contains(marker));
        assert_eq!(server.requests()?.len(), 1);
    }
    Ok(())
}

#[test]
fn sending_one_byte_at_a_time_cannot_renew_the_page_deadline() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let worker = std::thread::spawn(move || -> Result<()> {
        let (mut stream, _) = listener.accept()?;
        read_request(&mut stream)?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 21\r\nConnection: close\r\n\r\n")?;
        for _ in 0..20 {
            if stream.write_all(b" ").is_err() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        // Without a total deadline the client would accept the complete JSON.
        let _ = stream.write_all(b"0");
        Ok(())
    });

    let request = provider_client()?.get(&endpoint);
    let response = super::send_with_timeout(request, "fixture", Duration::from_millis(350))?;
    let result = super::decode_json::<u64>(response);
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("deadline fixture panicked"))??;
    assert_eq!(
        result.unwrap_err().to_string(),
        "failed to read provider response"
    );
    Ok(())
}

#[test]
fn page_limit_counts_actual_bytes_including_trailing_whitespace() -> Result<()> {
    let text = br#"{"ok":true}"#;
    let parsed: serde_json::Value = super::decode_page(&text[..], text.len() as u64)?;
    assert_eq!(parsed["ok"], true);
    let error = super::decode_page::<serde_json::Value>(&br#"{"ok":true} "#[..], text.len() as u64)
        .expect_err("one byte over the limit");
    assert!(error.to_string().contains("exceeds"));
    Ok(())
}

#[test]
fn rejects_oversized_declared_body_and_classifies_retry_after_without_the_body() -> Result<()> {
    let server = Server::new([
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            super::MAX_JSON_BYTES + 1
        ),
        response(
            "403 Forbidden",
            "Retry-After: 2\r\n",
            serde_json::json!({"message":"private"}),
        ),
    ])?;
    let client = provider_client()?;
    let error = super::decode_json::<serde_json::Value>(client.get(&server.base).send()?)
        .expect_err("declared size exceeds cap");
    assert!(error.to_string().contains("exceeds"));
    let error = super::check_status(&client.get(&server.base).send()?, "GitHub")
        .expect_err("request was limited");
    assert!(error.to_string().contains("rate limit"));
    assert!(!format!("{error:#}").contains("private"));
    assert_eq!(server.requests()?.len(), 2);
    Ok(())
}
