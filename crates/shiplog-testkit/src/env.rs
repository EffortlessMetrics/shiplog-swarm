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

/// `gh` configuration directory for test commands: relative to the command's
/// working directory and never created, so `gh` finds no logged-in account.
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
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `GH_TOKEN` is the one that regressed: shiplog prefers it over
    /// `GITHUB_TOKEN`, so leaving it ambient silently overrode what tests set.
    #[test]
    fn covers_both_github_token_variables() {
        assert!(AMBIENT_CREDENTIAL_ENV_VARS.contains(&"GH_TOKEN"));
        assert!(AMBIENT_CREDENTIAL_ENV_VARS.contains(&"GITHUB_TOKEN"));
    }

    #[test]
    fn clearing_hides_a_logged_in_gh_account() {
        let mut command = std::process::Command::new(env!("CARGO"));
        clear_ambient_credentials(&mut command);

        assert!(
            command.get_envs().any(|(key, value)| key == "GH_CONFIG_DIR"
                && value == Some(EMPTY_GH_CONFIG_DIR.as_ref())),
            "gh must not see the developer's own configuration"
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "SHIPLOG_TEST_GH_COMMAND"
                    && value == Some(SIGNED_OUT_GH_COMMAND.as_ref())),
            "the real gh must not run"
        );
    }

    #[test]
    fn clearing_beats_an_exported_credential_and_yields_to_an_explicit_one() {
        let mut command = std::process::Command::new(env!("CARGO"));
        command.env("GH_TOKEN", "ambient");
        clear_ambient_credentials(&mut command);
        command.env("GITHUB_TOKEN", "chosen-by-the-test");

        let envs: Vec<_> = command.get_envs().collect();
        let gh_token = envs.iter().find(|(key, _)| *key == "GH_TOKEN");
        let github_token = envs.iter().find(|(key, _)| *key == "GITHUB_TOKEN");

        assert_eq!(
            gh_token.map(|(_, value)| *value),
            Some(None),
            "an ambient GH_TOKEN must be removed, not carried through"
        );
        assert_eq!(
            github_token.and_then(|(_, value)| *value),
            Some("chosen-by-the-test".as_ref()),
            "a credential set after clearing must survive"
        );
    }
}
