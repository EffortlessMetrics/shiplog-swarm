//! Read the merge-control evidence for source main. Both callers consume
//! the same GitHub response shapes, independent of ruleset display names.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeSet;

const LEGACY_PATH: &str = "repos/EffortlessMetrics/shiplog/branches/main/protection";
const RULES_PATH: &str = "repos/EffortlessMetrics/shiplog/rules/branches/main";

pub(super) enum LegacyProtection {
    Present(Protection),
    Absent(String),
}

#[derive(Default)]
pub(super) struct Protection {
    pub(super) checks: BTreeSet<String>,
    pub(super) strict: Option<bool>,
    pub(super) enforce_admins: Option<bool>,
    pub(super) allow_force_pushes: Option<bool>,
    pub(super) allow_deletions: Option<bool>,
}

#[derive(Deserialize)]
struct LegacyResponse {
    required_status_checks: Option<RequiredStatusChecks>,
    enforce_admins: Option<Setting>,
    allow_force_pushes: Option<Setting>,
    allow_deletions: Option<Setting>,
}

#[derive(Deserialize)]
struct Setting {
    enabled: bool,
}

#[derive(Deserialize)]
struct RequiredStatusChecks {
    contexts: Option<Vec<String>>,
    checks: Option<Vec<RequiredCheck>>,
    strict: Option<bool>,
}

pub(super) fn legacy_protection(
    gh: impl Fn(&[&str]) -> Result<Vec<u8>>,
) -> Result<LegacyProtection> {
    let output = match gh(&["api", LEGACY_PATH]) {
        Ok(output) => output,
        Err(error) => {
            let detail = format!("{error:#}");
            // Never infer this result from a different endpoint's HTTP status.
            let absent = match detail.split_once("HTTP ") {
                Some((_, code)) => code.split(|c: char| !c.is_ascii_digit()).next() == Some("404"),
                None => detail.contains("Branch not protected"),
            };
            let note = format!("gh api {LEGACY_PATH} failed: {detail}");
            if absent {
                return Ok(LegacyProtection::Absent(note));
            }
            bail!("{note}");
        }
    };
    let legacy: LegacyResponse = serde_json::from_slice(&output)
        .with_context(|| format!("gh api {LEGACY_PATH} returned invalid protection data"))?;
    let mut protection = Protection {
        enforce_admins: legacy.enforce_admins.map(|setting| setting.enabled),
        allow_force_pushes: legacy.allow_force_pushes.map(|setting| setting.enabled),
        allow_deletions: legacy.allow_deletions.map(|setting| setting.enabled),
        ..Protection::default()
    };
    if let Some(required) = legacy.required_status_checks {
        ensure!(
            required.contexts.is_some() || required.checks.is_some(),
            "gh api {LEGACY_PATH} returned incomplete required checks"
        );
        protection.strict = required.strict;
        protection
            .checks
            .extend(required.contexts.into_iter().flatten());
        protection.checks.extend(
            required
                .checks
                .into_iter()
                .flatten()
                .map(|check| check.context),
        );
        ensure!(
            protection
                .checks
                .iter()
                .all(|context| !context.trim().is_empty()),
            "gh api {LEGACY_PATH} returned a blank required check"
        );
    } else {
        ensure!(
            protection.enforce_admins.is_some()
                || protection.allow_force_pushes.is_some()
                || protection.allow_deletions.is_some(),
            "gh api {LEGACY_PATH} returned no protection settings"
        );
    }
    Ok(LegacyProtection::Present(protection))
}

pub(super) struct ActiveRules {
    pub(super) ids: BTreeSet<u64>,
    pub(super) protection: Protection,
}

// GitHub returns the effective rules for this branch, including inherited
// rules. Fetch all pages before applying any decision or reporting settings.
pub(super) fn active_rules(gh: impl Fn(&[&str]) -> Result<Vec<u8>>) -> Result<ActiveRules> {
    let output = gh(&["api", RULES_PATH, "--paginate", "--slurp"])
        .with_context(|| format!("gh api {RULES_PATH} failed"))?;
    parse_active_rules(&output)
        .with_context(|| format!("gh api {RULES_PATH} returned invalid branch rule details"))
}

#[derive(Deserialize)]
struct EffectiveBranchRule {
    ruleset_id: u64,
    #[serde(flatten)]
    rule: BranchRule,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BranchRule {
    NonFastForward,
    Deletion,
    RequiredStatusChecks {
        parameters: StatusCheckParameters,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct StatusCheckParameters {
    strict_required_status_checks_policy: bool,
    required_status_checks: Vec<RequiredCheck>,
}

#[derive(Deserialize)]
struct RequiredCheck {
    context: String,
}

fn parse_active_rules(output: &[u8]) -> Result<ActiveRules> {
    // --paginate --slurp wraps each returned page in an outer array.
    // An empty page proves absence; no pages or a partial page do not.
    let pages: Vec<Vec<EffectiveBranchRule>> = serde_json::from_slice(output)?;
    if pages.is_empty() {
        bail!("no branch rules pages returned");
    }

    let mut rulesets = BTreeSet::new();
    let mut checks = BTreeSet::new();
    let mut strict = None;
    let mut allow_force_pushes = true;
    let mut allow_deletions = true;
    for entry in pages.into_iter().flatten() {
        rulesets.insert(entry.ruleset_id);
        match entry.rule {
            BranchRule::NonFastForward => allow_force_pushes = false,
            BranchRule::Deletion => allow_deletions = false,
            BranchRule::RequiredStatusChecks { parameters } => {
                strict = Some(
                    strict.unwrap_or(false) || parameters.strict_required_status_checks_policy,
                );
                for check in parameters.required_status_checks {
                    if check.context.trim().is_empty() {
                        bail!("ruleset {} has an empty required check", entry.ruleset_id);
                    }
                    checks.insert(check.context);
                }
            }
            BranchRule::Other => {}
        }
    }

    let protected = !rulesets.is_empty();
    Ok(ActiveRules {
        ids: rulesets,
        protection: Protection {
            checks,
            strict,
            enforce_admins: None,
            allow_force_pushes: protected.then_some(allow_force_pushes),
            allow_deletions: protected.then_some(allow_deletions),
        },
    })
}
