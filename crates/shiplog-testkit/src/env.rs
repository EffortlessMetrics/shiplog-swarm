//! Ambient credential isolation for tests that drive the `shiplog` binary.
//!
//! Provider credentials are read from the environment, so a developer's own
//! shell can decide what a test observes. With `GH_TOKEN` exported, shiplog
//! prefers it over the `GITHUB_TOKEN` a test set, and the setup readiness
//! tests reported the wrong source. Tests that assert on a credential-free
//! environment have the mirror-image problem: they pass on CI and quietly stop
//! proving anything on a machine that has a token.
//!
//! Clear every credential up front, then let each test opt back in to exactly
//! the ones it is about.

/// Every environment variable shiplog reads a provider credential from.
///
/// Keep this in step with the lookups in `apps/shiplog/src/github_auth.rs` and
/// the source ingest adapters.
pub const AMBIENT_CREDENTIAL_ENV_VARS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "JIRA_TOKEN",
    "LINEAR_API_KEY",
    "SHIPLOG_REDACT_KEY",
    "SHIPLOG_LLM_API_KEY",
];

/// Keep test commands away from the developer's normal `gh` configuration.
const EMPTY_GH_CONFIG_DIR: &str = ".shiplog-test-gh-config";

/// Replaces `gh` in Windows debug builds of shiplog. No such command exists,
/// so every call fails as it does when `gh` is signed out.
const SIGNED_OUT_GH_COMMAND: &str = "shiplog-test-signed-out-gh";

/// Remove every ambient provider credential from `command`.
///
/// shiplog falls back to a logged-in `gh` CLI, so clearing variables alone
/// would let a test query GitHub as the developer running it. An empty
/// `GH_CONFIG_DIR` is not enough: `gh auth token` can still read the system
/// credential store, which shiplog asks when `gh auth status` times out.
///
/// Call this while building the command. A later `.env(key, value)` still
/// wins, so a test that needs a specific credential sets it as usual.
pub fn clear_ambient_credentials(
    command: &mut std::process::Command,
) -> &mut std::process::Command {
    for key in AMBIENT_CREDENTIAL_ENV_VARS {
        command.env_remove(key);
    }
    command.env("GH_CONFIG_DIR", EMPTY_GH_CONFIG_DIR);
    command.env("SHIPLOG_TEST_GH_COMMAND", SIGNED_OUT_GH_COMMAND);
    // Only Windows debug builds use the scripted helper. Point the normal
    // command search at a non-directory for Shiplog itself. An empty PATH
    // can search the working directory. Installer shells still need tools.
    if std::path::Path::new(command.get_program()).file_stem() == Some("shiplog".as_ref()) {
        command.env("PATH", if cfg!(windows) { "NUL" } else { "/dev/null" });
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use std::process::Command;

    /// `GH_TOKEN` is the one that regressed: shiplog prefers it over
    /// `GITHUB_TOKEN`, so leaving it ambient silently overrode what tests set.
    #[test]
    fn covers_both_github_token_variables() -> Result<()> {
        for key in ["GH_TOKEN", "GITHUB_TOKEN"] {
            ensure!(AMBIENT_CREDENTIAL_ENV_VARS.contains(&key), "missing {key}");
        }
        Ok(())
    }

    #[test]
    fn clearing_hides_a_logged_in_gh_account() -> Result<()> {
        for binary in ["shiplog", "shiplog.exe"] {
            let mut command = Command::new(binary);
            command.env("PATH", "developer-bin");
            clear_ambient_credentials(&mut command);
            for (name, expected) in [
                ("GH_CONFIG_DIR", EMPTY_GH_CONFIG_DIR),
                ("SHIPLOG_TEST_GH_COMMAND", SIGNED_OUT_GH_COMMAND),
                ("PATH", if cfg!(windows) { "NUL" } else { "/dev/null" }),
            ] {
                ensure!(
                    command
                        .get_envs()
                        .any(|(key, value)| key == name && value == Some(expected.as_ref())),
                    "{binary} must isolate {name}"
                );
            }
            command.env("PATH", "fixture-bin");
            ensure!(
                command
                    .get_envs()
                    .any(|(key, value)| key == "PATH" && value == Some("fixture-bin".as_ref())),
                "tests must be able to supply their own gh"
            );
        }
        Ok(())
    }

    #[test]
    fn shell_fixtures_keep_their_tools() -> Result<()> {
        for program in ["bash", "powershell"] {
            let mut command = Command::new(program);
            command.env("PATH", "installer-tools");
            clear_ambient_credentials(&mut command);
            ensure!(
                command
                    .get_envs()
                    .any(|(key, value)| key == "PATH" && value == Some("installer-tools".as_ref())),
                "{program} must still find installer tools"
            );
        }
        Ok(())
    }

    #[test]
    fn clearing_beats_an_exported_credential_and_yields_to_an_explicit_one() -> Result<()> {
        let mut command = Command::new("shiplog");
        command.env("GH_TOKEN", "ambient");
        clear_ambient_credentials(&mut command);
        command.env("GITHUB_TOKEN", "chosen-by-the-test");

        let envs: Vec<_> = command.get_envs().collect();
        let gh_token = envs.iter().find(|(key, _)| *key == "GH_TOKEN");
        let github_token = envs.iter().find(|(key, _)| *key == "GITHUB_TOKEN");

        ensure!(
            gh_token.map(|(_, value)| *value) == Some(None),
            "an ambient GH_TOKEN must be removed, not carried through"
        );
        ensure!(
            github_token.and_then(|(_, value)| *value) == Some("chosen-by-the-test".as_ref()),
            "a credential set after clearing must survive"
        );
        Ok(())
    }
}
