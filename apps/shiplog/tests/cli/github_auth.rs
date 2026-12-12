//! End-to-end discovery against a private fixture PATH. No real accounts,
//! credentials or provider traffic are needed.

use super::{CliTestResult, shiplog_cmd};
use predicates::prelude::*;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

#[test]
fn unrelated_non_unicode_environment_is_ignored_before_cli_discovery() -> CliTestResult {
    let tmp = TempDir::new()?;
    shiplog_cmd()
        .current_dir(tmp.path())
        .env("PATH", tmp.path())
        .env("SHIPLOG_UNUSED_FIXTURE", OsString::from_vec(vec![0xff]))
        .env("GH_TOKEN", "shiplog-fixture-value")
        .args(["auth", "github", "status", "--json"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("gh_token")
                .and(predicate::str::contains("shiplog-fixture-value").not()),
        );
    Ok(())
}

#[test]
fn fallback_selects_active_host_and_discloses_no_subprocess_output_on_failure() -> CliTestResult {
    let tmp = TempDir::new()?;
    let gh = tmp.path().join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
printf '%s\n' 'raw-private-diagnostic' >&2
case "$*" in
  'auth status --json hosts')
    case "$FIXTURE" in
      duplicate) printf '%s\n' '{"hosts":{"github.com":[{"login":"one"}],"github.com":[{"login":"two"}]}}' ;;
      conflict) printf '%s\n' '{"hosts":{"github.com":[{"active":true,"user":"one","login":"two"}]}}' ;;
      echoed-token) printf '%s\n' '{"hosts":{"github.com":[{"user":"raw-private-token","active":true}]}}' ;;
      signed-out) printf '%s\n' '{"hosts":{"github.com":[]}}' ;;
      wrong-host) printf '%s\n' '{"hosts":{"other.example":[{"user":"other"}]}}' ;;
      malformed) printf '%s\n' 'raw-private-error' ;;
      *) printf '%s\n' '{"hosts":{"github.com":[{"user":"old","active":false},{"user":"current","active":true}]}}' ;;
    esac ;;
  'auth token --hostname github.com')
    printf '%s\n' called > token-called
    printf '%s\n' raw-private-token
    if [ "$FIXTURE" = mixed ]; then printf '%s\n' raw-private-extra; fi ;;
  *) exit 99 ;;
esac
"#,
    )?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700))?;
    for (fixture, reason, called) in [
        ("duplicate", Some("gh_host_ambiguous"), false),
        ("conflict", Some("gh_malformed_output"), false),
        ("signed-out", Some("gh_logged_out"), false),
        ("wrong-host", Some("gh_host_ambiguous"), false),
        ("malformed", Some("gh_malformed_output"), false),
        ("mixed", Some("gh_malformed_output"), true),
        ("echoed-token", Some("gh_malformed_output"), true),
        ("ready", None, true),
    ] {
        let dir = tmp.path().join(fixture);
        fs::create_dir(&dir)?;
        let result = shiplog_cmd()
            .current_dir(&dir)
            .env("PATH", tmp.path())
            .env("FIXTURE", fixture)
            .args(["auth", "github", "status", "--json"])
            .assert()
            .stdout(predicate::str::contains("raw-private").not())
            .stderr(predicate::str::contains("raw-private").not());
        let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout)?;
        if let Some(expected) = reason {
            result.failure();
            assert_eq!(json["reason"], expected);
        } else {
            result.success();
            assert_eq!(json["account"], "current");
            assert_eq!(json["source"], "gh_cli");
        }
        assert_eq!(dir.join("token-called").exists(), called, "{fixture}");
    }
    Ok(())
}

#[test]
fn ambiguous_authorities_never_select_credentials_or_invoke_gh() -> CliTestResult {
    let dir = TempDir::new()?;
    let stub = dir.path().join("gh");
    fs::write(&stub, "#!/bin/sh\nprintf called > called\n")?;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700))?;
    for base in [
        "https:///api/v3",
        "https:gh.example:8443/api/v3",
        r"https://corp.example\other",
        "https://@example.com",
    ] {
        fs::write(
            dir.path().join("shiplog.toml"),
            format!("[sources.github]\napi_base = '{base}'\n"),
        )?;
        for supply_env in [true, false] {
            let mut cmd = shiplog_cmd();
            cmd.current_dir(dir.path()).env("PATH", dir.path());
            if supply_env {
                cmd.env("GITHUB_ENTERPRISE_TOKEN", "fixture-secret");
            }
            cmd.args(["auth", "github", "status", "--json"])
                .assert()
                .failure()
                .stdout(
                    predicate::str::contains("invalid_api_base")
                        .and(predicate::str::contains("fixture-secret").not()),
                )
                .stderr(predicate::str::contains("fixture-secret").not());
            assert!(!dir.path().join("called").exists());
        }
    }
    Ok(())
}

fn assert_invalid_status(status: &str) -> CliTestResult {
    let dir = TempDir::new()?;
    let stub = dir.path().join("gh");
    fs::write(
        &stub,
        r#"#!/bin/sh
case "$*" in
  'auth status --json hosts') printf '%s' "$STATUS_FIXTURE" ;;
  *) printf called > token-called; printf 'fixture-token' ;;
esac
"#,
    )?;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700))?;
    shiplog_cmd()
        .current_dir(dir.path())
        .env("PATH", dir.path())
        .env("STATUS_FIXTURE", status)
        .args(["auth", "github", "status", "--json"])
        .assert()
        .failure()
        .stdout(
            predicate::str::contains("gh_malformed_output")
                .and(predicate::str::contains("private-output").not()),
        )
        .stderr(predicate::str::contains("private-output").not());
    assert!(!dir.path().join("token-called").exists());
    Ok(())
}

#[test]
fn positional_account_never_discloses_a_login_or_requests_a_token() -> CliTestResult {
    assert_invalid_status(r#"{"hosts":{"github.com":[["private-output",null,true,"success"]]}}"#)
}

#[test]
fn positional_status_envelope_never_requests_a_token() -> CliTestResult {
    assert_invalid_status(r#"[{"github.com":[{"active":true,"login":"private-output"}]}]"#)
}

#[test]
fn empty_legacy_record_is_not_an_authenticated_host() -> CliTestResult {
    for entry in [
        r#"{}"#,
        r#"{"unexpected":"private-output"}"#,
        r#"{"login":null}"#,
    ] {
        assert_invalid_status(&format!(r#"{{"hosts":{{"github.com":[{entry}]}}}}"#))?;
    }
    Ok(())
}

#[test]
fn active_or_successful_status_still_requires_a_named_login() -> CliTestResult {
    for entry in [
        r#"{"active":true}"#,
        r#"{"state":"success"}"#,
        r#"{"user":null,"login":null,"active":true,"state":"success"}"#,
        r#"{"user":"","active":true}"#,
        r#"{"login":"named","active":false},{"active":true}"#,
    ] {
        assert_invalid_status(&format!(r#"{{"hosts":{{"github.com":[{entry}]}}}}"#))?;
    }
    Ok(())
}
