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
