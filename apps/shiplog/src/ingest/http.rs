//! Shared transport and URL validation for authenticated provider requests.

use anyhow::{Context, Result, ensure};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::redirect::Policy;
use serde::de::DeserializeOwned;
use std::io::{BufReader, Read};
use std::time::Duration;
use url::Url;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the client used by both identity lookup and evidence collection.
pub fn provider_client() -> Result<Client> {
    // Each authenticated request must be scoped and budgeted by its
    // adapter. Following even a same-origin redirect bypasses both checks.
    Client::builder()
        .user_agent(concat!("shiplog/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .context("build provider HTTP client")
}

/// Keep diagnostic chains safe to write to a failure receipt. Request URLs
/// can contain private search terms or opaque pagination tokens.
pub fn send(request: RequestBuilder, provider: &'static str) -> Result<Response> {
    send_with_timeout(request, provider, REQUEST_TIMEOUT)
}

fn send_with_timeout(
    request: RequestBuilder,
    provider: &'static str,
    timeout: Duration,
) -> Result<Response> {
    // The blocking client's timeout restarts on every read. The request
    // timeout also covers the entire response body, even if it trickles in.
    request.timeout(timeout).send().map_err(|error| {
        let reason = if error.is_timeout() {
            "request timed out"
        } else if error.is_connect() {
            "connection failed"
        } else if error.is_redirect() {
            "redirect failed"
        } else if error.is_builder() {
            "invalid request settings"
        } else {
            "request failed"
        };
        anyhow::anyhow!("{provider} {reason}")
    })
}

/// Errors that must interrupt even optional detail enrichment. Use a typed
/// signal so callers never have to parse a user-facing diagnostic.
#[derive(Debug)]
pub(super) struct ProviderStop {
    provider: &'static str,
    reason: &'static str,
    status: reqwest::StatusCode,
}

impl std::fmt::Display for ProviderStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} ({})", self.provider, self.reason, self.status)
    }
}

impl std::error::Error for ProviderStop {}

/// Provider and proxy error bodies may echo credentials. Use only the
/// status and the presence of documented rate-limit signals.
pub fn check_status(response: &Response, provider: &'static str) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let headers = response.headers();
    let limited = status.as_u16() == 429
        || (status.as_u16() == 403
            && (headers.contains_key("retry-after")
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|n| n == "0")));
    let reason = if limited {
        "API rate limit exceeded"
    } else if status.as_u16() == 401 {
        "authentication failed"
    } else if status.as_u16() == 403 {
        "access forbidden"
    } else if status.is_redirection() {
        "API redirect refused"
    } else if status.is_server_error() && headers.contains_key("retry-after") {
        "API temporarily unavailable"
    } else {
        anyhow::bail!("{provider} API error {status}")
    };
    Err(ProviderStop {
        provider,
        reason,
        status,
    }
    .into())
}

// Bound each decoded JSON page independently, including chunked bodies.
// An advertised length is only a fast rejection hint.
const MAX_JSON_BYTES: u64 = 64 * 1024 * 1024;

/// Stream a single provider response without including returned values
/// or the raw serde error in CLI output or saved failure reports.
pub fn decode_json<T: DeserializeOwned>(response: Response) -> Result<T> {
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= MAX_JSON_BYTES),
        "provider JSON response exceeds {MAX_JSON_BYTES} bytes"
    );
    decode_page(response, MAX_JSON_BYTES)
}

fn decode_page<T: DeserializeOwned>(body: impl Read, limit: u64) -> Result<T> {
    let mut capped = body.take(limit + 1);
    let parsed = serde_json::from_reader(BufReader::new(&mut capped));
    ensure!(
        capped.limit() > 0,
        "provider JSON response exceeds {limit} bytes"
    );
    parsed.map_err(|error| {
        if error.is_io() {
            anyhow::anyhow!("failed to read provider response")
        } else {
            anyhow::anyhow!(
                "invalid provider JSON at line {}, column {}",
                error.line(),
                error.column()
            )
        }
    })
}

fn has_user_info(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Require the authority to be present in the input. Browser-style URL
/// recovery can silently turn the first path segment into a hostname.
pub(super) fn parse_web_base(api_base: &str, name: &str) -> Result<Url> {
    let authority = api_base
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
        })
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .with_context(|| format!("{name} must include an HTTP(S) authority"))?;
    ensure!(
        !authority.is_empty()
            && !authority.ends_with(':')
            && !authority.contains('@')
            && !api_base.contains('\\')
            && !api_base
                .chars()
                .any(|c| c.is_control() || c.is_whitespace()),
        "Invalid {name} authority"
    );
    let parsed = Url::parse(api_base).with_context(|| format!("parse {name} URL"))?;
    ensure!(
        parsed.has_host()
            && !has_user_info(&parsed)
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "{name} must not contain credentials, a query or a fragment"
    );
    Ok(parsed)
}

pub(super) fn build_url_with_params(base: &str, params: &[(&str, String)]) -> Result<Url> {
    let mut url = Url::parse(base).context("parse provider URL")?;
    if !params.is_empty() {
        url.query_pairs_mut().extend_pairs(params);
    }
    Ok(url)
}

#[cfg(test)]
pub(crate) mod tests;
