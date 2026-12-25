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
        ProviderUnreachable(format!("{provider} {reason}")).into()
    })
}

/// The provider gave no complete answer: the connection failed, timed out or
/// dropped. This concerns the provider or the network, not one resource.
#[derive(Debug)]
pub(super) struct ProviderUnreachable(String);

impl std::fmt::Display for ProviderUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProviderUnreachable {}

/// A definite answer that the provider will not serve a request. Use a typed
/// signal so callers never have to parse a user-facing diagnostic. A plain
/// server error is not a refusal because a retry may succeed.
#[derive(Debug)]
pub(super) struct ProviderRefusal {
    message: String,
    /// Every later request would be refused too, so collection must stop even
    /// during optional detail enrichment. Otherwise only this resource is lost.
    pub(super) stops_collection: bool,
}

impl std::fmt::Display for ProviderRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderRefusal {}

/// Return a successful response, or classify the failure. Provider and proxy
/// error bodies may echo credentials, so diagnostics use only the status and
/// the presence of documented rate-limit signals.
pub fn check_status(response: Response, provider: &'static str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let headers = response.headers();
    let retry_after = headers.contains_key("retry-after");
    let exhausted = headers
        .get("x-ratelimit-remaining")
        .is_some_and(|n| n == "0");
    let limited = status.as_u16() == 429
        || (status.as_u16() == 403
            && (retry_after || exhausted || body_reports_rate_limit(response)));
    let (message, stops_collection) = if limited {
        (
            format!(
                "{provider} API rate limit exceeded ({status}); wait for the limit to reset, then \
                 rerun with a larger throttle (`--throttle-ms`, or `throttle_ms` in shiplog.toml). \
                 Responses already in the cache are reused"
            ),
            true,
        )
    } else if status.as_u16() == 401 {
        (format!("{provider} authentication failed ({status})"), true)
    } else if status.as_u16() == 403 {
        // One organization can refuse a token that works everywhere else.
        (format!("{provider} access forbidden ({status})"), false)
    } else if status.is_redirection() {
        // A renamed repository redirects only its own requests.
        (format!("{provider} API redirect refused ({status})"), false)
    } else if status.is_server_error() && retry_after {
        (
            format!("{provider} API temporarily unavailable ({status})"),
            true,
        )
    } else if status.is_client_error() {
        (format!("{provider} API error {status}"), false)
    } else {
        anyhow::bail!("{provider} API error {status}")
    };
    Err(ProviderRefusal {
        message,
        stops_collection,
    }
    .into())
}

/// GitHub may send a secondary rate limit as a 403 whose only signal is the
/// message. Older Enterprise versions call it abuse detection. Inspect a bounded prefix and never copy it into a diagnostic.
fn body_reports_rate_limit(response: Response) -> bool {
    let mut body = Vec::new();
    // A body that cannot be read gives no evidence of a limit.
    let _ = response.take(64 * 1024).read_to_end(&mut body);
    let body = String::from_utf8_lossy(&body).to_ascii_lowercase();
    body.contains("rate limit") || body.contains("abuse detection")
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
            ProviderUnreachable("failed to read provider response".into()).into()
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
