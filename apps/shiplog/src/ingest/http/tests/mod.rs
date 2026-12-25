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
fn redirects_cannot_spend_another_request_or_leave_the_api_root() -> Result<()> {
    use crate::ingest::github::{GithubApiBudget, GithubIngestor};
    use crate::ports::Ingestor;
    for location in [
        "/api/v3/other",
        "/web/preferences",
        "http://127.0.0.1:0/other",
    ] {
        let server = Server::new([format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )])?;
        let mut github =
            GithubIngestor::new("me".into(), "2025-06-01".parse()?, "2025-06-02".parse()?)
                .with_api_budget(GithubApiBudget {
                    max_search_requests: Some(1),
                    max_core_requests: Some(0),
                });
        github.api_base = format!("{}/api/v3", server.base);
        github.token = Some("fixture".into());
        let error = github
            .ingest()
            .expect_err("redirect must stop before a second request");
        assert!(format!("{error:#}").contains("302"), "{error:#}");
        assert_eq!(github.api_request_counts().search, 1);
        assert_eq!(server.requests()?.len(), 1);
    }
    Ok(())
}

#[test]
fn detail_refusals_are_local_but_limits_and_bad_credentials_stop_collection() -> Result<()> {
    use crate::cache::CacheKey;
    use crate::ingest::github::{GithubApiBudget, GithubIngestor};
    use crate::ports::Ingestor;
    use crate::schema::coverage::Completeness;
    for (status, signal, stop_reason) in [
        (
            "429 Too Many Requests",
            "Retry-After: 60\r\n",
            Some("rate limit"),
        ),
        ("403 Forbidden", "Retry-After: 60\r\n", Some("rate limit")),
        (
            "403 Forbidden",
            "X-RateLimit-Remaining: 0\r\n",
            Some("rate limit"),
        ),
        ("401 Unauthorized", "", Some("authentication failed")),
        (
            "503 Service Unavailable",
            "Retry-After: 60\r\n",
            Some("temporarily unavailable"),
        ),
        ("404 Not Found", "", None),
        ("403 Forbidden", "", None),
        ("302 Found", "Location: /renamed\r\n", None),
    ] {
        let headers =
            format!("X-RateLimit-Resource: private-marker\r\nX-RateLimit-Limit: 1000\r\n{signal}");
        let server = Server::new([response(
            status,
            &headers,
            serde_json::json!({"error":"private-marker"}),
        )])?;
        let mut github =
            GithubIngestor::new("me".into(), "2025-06-01".parse()?, "2025-06-02".parse()?)
                .with_in_memory_cache()?
                .with_api_budget(GithubApiBudget {
                    max_search_requests: Some(0),
                    max_core_requests: Some(1),
                });
        github.api_base = server.base.clone();
        let count = if stop_reason.is_some() { 2 } else { 1 };
        let query = "is:pr is:merged author:me merged:2025-06-01..2025-06-01";
        for size in [1, 100] {
            let rows: Vec<_> = (1..=count.min(size))
                .map(|id| {
                    serde_json::json!({
                        "id":id, "number":id, "title":"example",
                        "html_url":format!("{}/team/repo/pull/{id}",server.base),
                        "repository_url":format!("{}/repos/team/repo",server.base),
                        "pull_request":{"url":format!("{}/repos/team/repo/pulls/{id}",server.base),
                        "merged_at":"2025-06-01T05:00:00Z"},
                        "created_at":"2025-05-01T12:00:00Z"
                    })
                })
                .collect();
            let key = CacheKey::for_api(&server.base, None, &CacheKey::search(query, 1, size));
            github
                .cache
                .as_ref()
                .context("missing fixture cache")?
                .set(
                    &key,
                    &serde_json::json!({
                        "total_count":count,"incomplete_results":false,"items":rows
                    }),
                )?;
        }
        let result = github.ingest();
        if let Some(reason) = stop_reason {
            let err = result
                .err()
                .context("collection should stop on the first provider refusal")?;
            anyhow::ensure!(format!("{err:#}").contains(reason), "{status}: {err:#}");
            anyhow::ensure!(!format!("{err:#}").contains("private-marker"));
            if reason == "rate limit" {
                let events = github.secondary_limit_events();
                anyhow::ensure!(matches!(events.as_slice(), [event] if event.resource == "core"));
                if signal.contains("Remaining") {
                    let snapshots = github.rate_limit_snapshots();
                    anyhow::ensure!(
                        matches!(snapshots.as_slice(), [snapshot] if snapshot.resource == "core")
                    );
                }
            }
        } else {
            let output =
                result.with_context(|| format!("{status} should affect only that pull request"))?;
            anyhow::ensure!(output.events.len() == 1);
            anyhow::ensure!(output.coverage.completeness == Completeness::Partial);
            anyhow::ensure!(!format!("{:?}", output.coverage).contains("private-marker"));
        }
        anyhow::ensure!(github.api_request_counts().core == 1);
        anyhow::ensure!(server.requests()?.len() == 1);
    }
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
    let error = super::check_status(client.get(&server.base).send()?, "GitHub")
        .expect_err("request was limited");
    assert!(error.to_string().contains("rate limit"));
    assert!(!format!("{error:#}").contains("private"));
    assert_eq!(server.requests()?.len(), 2);
    Ok(())
}
