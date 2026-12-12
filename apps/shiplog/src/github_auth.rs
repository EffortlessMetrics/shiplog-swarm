use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::process::Command;
use std::time::Duration;

mod command;

const GH_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_LIMIT: usize = 1024 * 1024;
const TOKEN_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubAuthSource {
    GhToken,
    GithubToken,
    GhEnterpriseToken,
    GithubEnterpriseToken,
    GhCli,
    Unavailable,
}

impl GithubAuthSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::GhToken => "GH_TOKEN",
            Self::GithubToken => "GITHUB_TOKEN",
            Self::GhEnterpriseToken => "GH_ENTERPRISE_TOKEN",
            Self::GithubEnterpriseToken => "GITHUB_ENTERPRISE_TOKEN",
            Self::GhCli => "gh_cli",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubAuthAvailability {
    Ready,
    Unavailable,
}

impl GithubAuthAvailability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubAuthReason {
    InvalidApiBase,
    MissingCredential,
    GhUnavailable,
    GhLoggedOut,
    GhMalformedOutput,
    GhCommandFailed,
    GhTimedOut,
    GhHostAmbiguous,
}

impl GithubAuthReason {
    /// Stable machine code. Scripts and agents match on this, so it does not
    /// change with wording.
    pub fn label(self) -> &'static str {
        match self {
            Self::InvalidApiBase => "invalid_api_base",
            Self::MissingCredential => "missing_credential",
            Self::GhUnavailable => "gh_unavailable",
            Self::GhLoggedOut => "gh_logged_out",
            Self::GhMalformedOutput => "gh_malformed_output",
            Self::GhCommandFailed => "gh_command_failed",
            Self::GhTimedOut => "gh_timed_out",
            Self::GhHostAmbiguous => "gh_host_ambiguous",
        }
    }

    /// What went wrong, in words. Reported alongside `label`, never instead of
    /// it, so the machine code stays available to anything matching on it.
    pub fn description(self) -> &'static str {
        match self {
            Self::InvalidApiBase => "the configured API base is not a usable HTTPS URL",
            Self::MissingCredential => {
                "no GitHub credential was found in the environment or the gh CLI"
            }
            Self::GhUnavailable => "the gh CLI is not installed or not on PATH",
            Self::GhLoggedOut => "the gh CLI is not logged in to this host",
            Self::GhMalformedOutput => "the gh CLI returned output shiplog could not read",
            Self::GhCommandFailed => "the gh CLI exited with an error",
            Self::GhTimedOut => "the gh CLI did not respond in time",
            // Reached whenever no logged-in host matches, which includes being
            // logged in to exactly one other host. Do not claim there are several.
            Self::GhHostAmbiguous => "the gh CLI is logged in, but not to the configured host",
        }
    }
}

/// One-line summary of a failed GitHub credential resolution.
///
/// Every unavailable path records `GithubAuthSource::Unavailable`, so the
/// older `via {source}` phrasing always rendered as "unavailable via
/// unavailable". Name the source only when there is one to name, and pair the
/// machine code with a description so a first-time user is not handed a bare
/// `gh_unavailable`.
pub fn describe_unavailable(metadata: &GithubAuthMetadata) -> String {
    let via = match metadata.source {
        GithubAuthSource::Unavailable => String::new(),
        source => format!(" via {}", source.label()),
    };
    match metadata.reason {
        Some(reason) => format!(
            "GitHub authentication unavailable{via} for {}: {} ({})",
            metadata.host,
            reason.description(),
            reason.label()
        ),
        None => format!(
            "GitHub authentication unavailable{via} for {}",
            metadata.host
        ),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GithubAuthMetadata {
    pub source: GithubAuthSource,
    pub host: String,
    pub account: Option<String>,
    pub availability: GithubAuthAvailability,
    pub reason: Option<GithubAuthReason>,
}

pub struct GithubCredential {
    secret: String,
    metadata: GithubAuthMetadata,
}

impl GithubCredential {
    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn metadata(&self) -> &GithubAuthMetadata {
        &self.metadata
    }
}

pub enum GithubAuthResolution {
    Available(GithubCredential),
    Unavailable(GithubAuthMetadata),
}

impl GithubAuthResolution {
    pub fn metadata(&self) -> &GithubAuthMetadata {
        match self {
            Self::Available(credential) => credential.metadata(),
            Self::Unavailable(metadata) => metadata,
        }
    }
}

pub fn resolve(api_base: Option<&str>) -> GithubAuthResolution {
    let host = match github_host(api_base) {
        Ok(host) => host,
        Err(reason) => {
            return GithubAuthResolution::Unavailable(GithubAuthMetadata {
                source: GithubAuthSource::Unavailable,
                host: String::new(),
                account: None,
                availability: GithubAuthAvailability::Unavailable,
                reason: Some(reason),
            });
        }
    };

    // Reading all environment variables both copies unrelated secrets and
    // panics if an unrelated variable is not valid UTF-8.
    if let Some((source, secret)) = environment_credential(&host, |name| std::env::var(name).ok()) {
        return GithubAuthResolution::Available(GithubCredential {
            secret,
            metadata: GithubAuthMetadata {
                source,
                host,
                account: None,
                availability: GithubAuthAvailability::Ready,
                reason: None,
            },
        });
    }

    resolve_from_gh(host)
}

fn github_host(api_base: Option<&str>) -> Result<String, GithubAuthReason> {
    let api_base = api_base.unwrap_or("https://api.github.com");
    let url = shiplog::ingest::github::parse_api_base(api_base)
        .map_err(|_| GithubAuthReason::InvalidApiBase)?;
    let host = url
        .host()
        .ok_or(GithubAuthReason::InvalidApiBase)?
        .to_string();
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    Ok(if host == "api.github.com" {
        "github.com".to_owned()
    } else {
        host
    })
}

fn environment_credential(
    host: &str,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Option<(GithubAuthSource, String)> {
    let candidates = if host == "github.com" || is_local_test_host(host) {
        [
            ("GH_TOKEN", GithubAuthSource::GhToken),
            ("GITHUB_TOKEN", GithubAuthSource::GithubToken),
        ]
        .as_slice()
    } else {
        [
            ("GH_ENTERPRISE_TOKEN", GithubAuthSource::GhEnterpriseToken),
            (
                "GITHUB_ENTERPRISE_TOKEN",
                GithubAuthSource::GithubEnterpriseToken,
            ),
        ]
        .as_slice()
    };

    candidates.iter().find_map(|(name, source)| {
        let value = lookup(name)?;
        let value = value.trim();
        (!value.is_empty()).then(|| (*source, value.to_owned()))
    })
}

fn is_local_test_host(host: &str) -> bool {
    host == "localhost"
        || host == "::1"
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[derive(Debug, Deserialize)]
struct GhAuthStatus {
    #[serde(deserialize_with = "host_entries")]
    hosts: HostEntries,
}

type HostEntries = Vec<(String, Vec<GhHost>)>;

// A map would silently keep only the last JSON member for a repeated
// hostname. Preserve every entry for the case-insensitive ambiguity check.
fn host_entries<'de, D: serde::Deserializer<'de>>(input: D) -> Result<HostEntries, D::Error> {
    struct Hosts;

    impl<'de> serde::de::Visitor<'de> for Hosts {
        type Value = HostEntries;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("accounts grouped by hostname")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut hosts = Vec::new();
            while let Some(entry) = map.next_entry()? {
                hosts.push(entry);
            }
            Ok(hosts)
        }
    }

    input.deserialize_map(Hosts)
}

#[derive(Debug, Deserialize)]
struct GhHost {
    user: Option<String>,
    login: Option<String>,
    active: Option<bool>,
    state: Option<String>,
}

impl GhAuthStatus {
    fn account(&self, host: &str) -> Result<Option<String>, GithubAuthReason> {
        if self.hosts.is_empty() {
            return Err(GithubAuthReason::GhLoggedOut);
        }
        let mut matching = self
            .hosts
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(host));
        let (_, entries) = matching.next().ok_or(GithubAuthReason::GhHostAmbiguous)?;
        if matching.next().is_some() {
            return Err(GithubAuthReason::GhHostAmbiguous);
        }
        // New gh versions expose the active account. Older versions may
        // report just a single login. Never attribute a token to the first
        // account in an ambiguous list.
        let mut active = entries.iter().filter(|entry| entry.active == Some(true));
        let entry = match active.next() {
            Some(entry) if active.next().is_none() => entry,
            Some(_) => return Err(GithubAuthReason::GhMalformedOutput),
            None => match entries.as_slice() {
                [entry] if entry.active.is_none() => entry,
                _ if entries.iter().any(|entry| entry.active.is_none()) => {
                    return Err(GithubAuthReason::GhMalformedOutput);
                }
                _ => return Err(GithubAuthReason::GhLoggedOut),
            },
        };
        if entry
            .state
            .as_deref()
            .is_some_and(|state| !state.eq_ignore_ascii_case("success"))
        {
            return Err(GithubAuthReason::GhLoggedOut);
        }
        if let (Some(user), Some(login)) = (&entry.user, &entry.login)
            && !user.eq_ignore_ascii_case(login)
        {
            return Err(GithubAuthReason::GhMalformedOutput);
        }
        let account = entry.user.as_ref().or(entry.login.as_ref());
        if account.is_some_and(|name| {
            name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'[' | b']'))
        }) {
            return Err(GithubAuthReason::GhMalformedOutput);
        }
        Ok(account.cloned())
    }
}

fn parse_token(bytes: &[u8]) -> Result<String, GithubAuthReason> {
    let value = std::str::from_utf8(bytes)
        .map_err(|_| GithubAuthReason::GhMalformedOutput)?
        .trim();
    if value.is_empty() {
        return Err(GithubAuthReason::GhLoggedOut);
    }
    if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(GithubAuthReason::GhMalformedOutput);
    }
    Ok(value.to_owned())
}

fn resolve_from_gh(host: String) -> GithubAuthResolution {
    let metadata = |account: Option<String>, reason: Option<GithubAuthReason>| GithubAuthMetadata {
        source: if reason.is_none() {
            GithubAuthSource::GhCli
        } else {
            GithubAuthSource::Unavailable
        },
        host: host.clone(),
        account,
        availability: if reason.is_none() {
            GithubAuthAvailability::Ready
        } else {
            GithubAuthAvailability::Unavailable
        },
        reason,
    };

    let status_output = match command::capture(
        gh_command(&["auth", "status", "--json", "hosts"]),
        STATUS_LIMIT,
        GH_COMMAND_TIMEOUT,
    ) {
        Ok(output) if output.status.success() => output,
        Ok(_) => {
            return GithubAuthResolution::Unavailable(metadata(
                None,
                Some(GithubAuthReason::GhLoggedOut),
            ));
        }
        Err(reason) => return GithubAuthResolution::Unavailable(metadata(None, Some(reason))),
    };

    let status = match serde_json::from_slice::<GhAuthStatus>(&status_output.stdout) {
        Ok(status) => status,
        Err(_) => {
            return GithubAuthResolution::Unavailable(metadata(
                None,
                Some(GithubAuthReason::GhMalformedOutput),
            ));
        }
    };
    let account = match status.account(&host) {
        Ok(account) => account,
        Err(reason) => return GithubAuthResolution::Unavailable(metadata(None, Some(reason))),
    };

    let token_output = match command::capture(
        gh_command(&["auth", "token", "--hostname", &host]),
        TOKEN_LIMIT,
        GH_COMMAND_TIMEOUT,
    ) {
        Ok(output) if output.status.success() => output,
        Ok(_) => {
            return GithubAuthResolution::Unavailable(metadata(
                None,
                Some(GithubAuthReason::GhCommandFailed),
            ));
        }
        Err(reason) => return GithubAuthResolution::Unavailable(metadata(None, Some(reason))),
    };
    let secret = match parse_token(&token_output.stdout) {
        Ok(secret) => secret,
        Err(reason) => return GithubAuthResolution::Unavailable(metadata(None, Some(reason))),
    };

    // Only publish advisory identity after obtaining a valid credential.
    // A broken helper may put its token in both fields.
    if account
        .as_deref()
        .is_some_and(|name| name.contains(secret.as_str()))
    {
        return GithubAuthResolution::Unavailable(metadata(
            None,
            Some(GithubAuthReason::GhMalformedOutput),
        ));
    }

    GithubAuthResolution::Available(GithubCredential {
        secret,
        metadata: metadata(account, None),
    })
}

fn gh_command(arguments: &[&str]) -> Command {
    #[cfg(all(windows, debug_assertions))]
    if let Some(test_command) = std::env::var_os("SHIPLOG_TEST_GH_COMMAND") {
        // Windows does not execute batch files through Command::new("gh").
        // Keep this explicit debug-test seam so the normal binary always
        // resolves the real GitHub CLI from PATH.
        let mut command = Command::new("cmd.exe");
        command
            .args(["/D", "/S", "/C"])
            .arg(test_command)
            .args(arguments);
        return command;
    }

    let mut command = Command::new("gh");
    command.args(arguments);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, ensure};
    use std::collections::BTreeMap;

    fn unavailable_metadata(reason: GithubAuthReason) -> GithubAuthMetadata {
        GithubAuthMetadata {
            source: GithubAuthSource::Unavailable,
            host: "github.com".to_owned(),
            account: None,
            availability: GithubAuthAvailability::Unavailable,
            reason: Some(reason),
        }
    }

    #[test]
    fn unavailable_summary_never_says_via_unavailable() {
        // Every unavailable path records source Unavailable, so the old
        // "via {source}" clause always rendered as "unavailable via unavailable".
        let summary = describe_unavailable(&unavailable_metadata(GithubAuthReason::GhUnavailable));
        assert!(
            !summary.contains("via unavailable"),
            "unexpected summary: {summary}"
        );
        assert!(
            summary.contains("the gh CLI is not installed or not on PATH"),
            "unexpected summary: {summary}"
        );
    }

    #[test]
    fn unavailable_summary_keeps_the_machine_code_for_scripts() {
        // doctor --setup --json exposes this string and no separate reason
        // field, so the code has to survive alongside the description.
        for reason in [
            GithubAuthReason::InvalidApiBase,
            GithubAuthReason::MissingCredential,
            GithubAuthReason::GhUnavailable,
            GithubAuthReason::GhLoggedOut,
            GithubAuthReason::GhMalformedOutput,
            GithubAuthReason::GhCommandFailed,
            GithubAuthReason::GhTimedOut,
            GithubAuthReason::GhHostAmbiguous,
        ] {
            let summary = describe_unavailable(&unavailable_metadata(reason));
            assert!(
                summary.contains(reason.label()),
                "{} dropped its machine code: {summary}",
                reason.label()
            );
            assert!(
                summary.contains(reason.description()),
                "{} dropped its description: {summary}",
                reason.label()
            );
        }
    }

    #[test]
    fn host_mismatch_does_not_claim_several_logged_in_hosts() {
        // resolve_from_gh returns GhHostAmbiguous whenever no logged-in host
        // matches, so a user logged in to exactly one other host reaches it.
        let summary =
            describe_unavailable(&unavailable_metadata(GithubAuthReason::GhHostAmbiguous));
        assert!(
            !summary.contains("several"),
            "one non-matching host must not be described as several: {summary}"
        );
        assert!(
            summary.contains("not to the configured host"),
            "unexpected summary: {summary}"
        );
    }

    #[test]
    fn unavailable_summary_names_a_source_when_there_is_one() {
        let mut metadata = unavailable_metadata(GithubAuthReason::GhLoggedOut);
        metadata.source = GithubAuthSource::GhToken;
        let summary = describe_unavailable(&metadata);
        assert!(
            summary.contains("via GH_TOKEN"),
            "unexpected summary: {summary}"
        );
    }

    #[test]
    fn selects_dotcom_environment_variables_in_order() -> Result<()> {
        let environment = BTreeMap::from([
            ("GH_TOKEN".to_owned(), "first".to_owned()),
            ("GITHUB_TOKEN".to_owned(), "second".to_owned()),
        ]);
        let selected = environment_credential("github.com", |key| environment.get(key).cloned())
            .ok_or_else(|| anyhow!("expected environment credential"))?;
        ensure!(selected == (GithubAuthSource::GhToken, "first".to_owned()));
        Ok(())
    }

    #[test]
    fn selects_enterprise_environment_variables_without_cross_host_fallback() -> Result<()> {
        let environment = BTreeMap::from([
            ("GH_TOKEN".to_owned(), "dotcom".to_owned()),
            (
                "GITHUB_ENTERPRISE_TOKEN".to_owned(),
                "enterprise".to_owned(),
            ),
        ]);
        let selected =
            environment_credential("github.example.com", |key| environment.get(key).cloned())
                .ok_or_else(|| anyhow!("expected enterprise credential"))?;
        ensure!(
            selected
                == (
                    GithubAuthSource::GithubEnterpriseToken,
                    "enterprise".to_owned()
                )
        );
        Ok(())
    }

    #[test]
    fn ignores_empty_environment_values() -> Result<()> {
        let environment = BTreeMap::from([("GH_TOKEN".to_owned(), "  ".to_owned())]);
        ensure!(
            environment_credential("github.com", |key| environment.get(key).cloned()).is_none()
        );
        Ok(())
    }

    #[test]
    fn normalizes_configured_api_hosts() -> Result<()> {
        ensure!(github_host(None).map_err(|_| anyhow!("invalid default host"))? == "github.com");
        ensure!(
            github_host(Some("https://GitHub.Example.com/api/v3"))
                .map_err(|_| anyhow!("invalid enterprise host"))?
                == "github.example.com"
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_api_hosts() -> Result<()> {
        ensure!(github_host(Some("github.example.com")).is_err());
        ensure!(github_host(Some("https://")).is_err());
        Ok(())
    }

    #[test]
    fn status_uses_active_login_and_rejects_unavailable_or_ambiguous_entries() -> Result<()> {
        let status = |entries: &str| -> Result<GhAuthStatus> {
            Ok(serde_json::from_str(&format!(
                r#"{{"hosts":{{"GitHub.com":{entries}}}}}"#
            ))?)
        };
        let accounts = status(
            r#"[{"user":"first","active":false},{"login":"second","active":true,"state":"success"}]"#,
        )?;
        assert_eq!(accounts.account("github.com"), Ok(Some("second".into())));
        assert_eq!(
            accounts.account("elsewhere.example"),
            Err(GithubAuthReason::GhHostAmbiguous)
        );
        for entries in ["[]", r#"[{"active":false}]"#, r#"[{"state":"error"}]"#] {
            assert_eq!(
                status(entries)?.account("github.com"),
                Err(GithubAuthReason::GhLoggedOut)
            );
        }
        for entries in [
            r#"[{"active":true},{"active":true}]"#,
            r#"[{"user":"one"},{"user":"two"}]"#,
            r#"[{"user":"one","login":"two","active":true}]"#,
            r#"[{"user":"name\nextra"}]"#,
        ] {
            assert_eq!(
                status(entries)?.account("github.com"),
                Err(GithubAuthReason::GhMalformedOutput)
            );
        }
        Ok(())
    }

    #[test]
    fn token_output_must_be_one_nonempty_ascii_value() {
        assert_eq!(parse_token(b"fixture-only\r\n"), Ok("fixture-only".into()));
        assert_eq!(parse_token(b" \n"), Err(GithubAuthReason::GhLoggedOut));
        for value in [
            b"one\ntwo".as_slice(),
            b"bad \rvalue",
            &[0xff],
            b"bad\0byte",
        ] {
            assert_eq!(parse_token(value), Err(GithubAuthReason::GhMalformedOutput));
        }
    }

    #[test]
    fn api_base_uses_the_url_host_and_never_exposes_user_info() {
        assert_eq!(github_host(Some("http://[::1]:4567/api")), Ok("::1".into()));
        for url in [
            "https://name:marker@example.org",
            "https://host/api?key=marker",
            "https://host/#marker",
            "ftp://localhost",
            "https:///api/v3",
            "https:gh.example:8443/api/v3",
            "https://@example.com",
            "https://foo\tbar.example/",
            r"https://example.org\api",
            "https://example.org:/api",
            " https://example.org",
        ] {
            assert_eq!(
                github_host(Some(url)),
                Err(GithubAuthReason::InvalidApiBase)
            );
        }
    }

    #[test]
    fn safe_metadata_does_not_serialize_credential_material() -> Result<()> {
        let resolution = GithubAuthResolution::Available(GithubCredential {
            secret: "SHIPLOG_SECRET_SENTINEL".to_owned(),
            metadata: GithubAuthMetadata {
                source: GithubAuthSource::GhToken,
                host: "github.com".to_owned(),
                account: None,
                availability: GithubAuthAvailability::Ready,
                reason: None,
            },
        });
        let json = serde_json::to_string(resolution.metadata())?;
        ensure!(!json.contains("SHIPLOG_SECRET_SENTINEL"));
        ensure!(json.contains("gh_token"));
        ensure!(json.contains("github.com"));
        Ok(())
    }
}
