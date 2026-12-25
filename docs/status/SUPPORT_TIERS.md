# Support tiers

This file maps product and governance claims to proof commands.

## Tier definitions

| Tier | Meaning |
|---|---|
| Stable | User-facing claim is supported by required proof. |
| Stabilizing | Works for documented paths but is still maturing. |
| Experimental | Available for exploration; broad claims are not allowed. |
| Advisory | Informational only and not branch-protection blocking. |
| Not supported | Explicitly outside current support claims. |

## Claim map

| Surface | Tier | Claim | Proof command | Notes |
|---|---|---|---|---|
| Document artifact links | Stabilizing | Proposal/spec/ADR/plan artifacts are linked by policy ledger. | `cargo xtask check-doc-artifacts` | Dedicated checker validates files, IDs, kinds, statuses, and linked artifact refs; `CI / Policy gates` runs it. |
| Goal manifests | Stabilizing | Codex execution state and archived goal receipts link work to proposal/spec/plan proof. | `cargo xtask check-goals` | Dedicated checker validates `.codex/goals/active.toml`, `.codex/goals/archive/*.toml`, work-item status, refs, blockers, and proof commands; `CI / Policy gates` runs it. |
| Support-tier claim map | Stabilizing | Product and governance claims map to recognized proof commands. | `cargo xtask check-support-tiers` | Dedicated checker validates tier names, required proof commands, and xtask proof refs; `CI / Policy gates` runs it. |
| Repo contract report | Stabilizing | Humans and agents can inspect the current source-of-truth graph, recommended next slice, source/swarm topology, local and remote branch hygiene, PR/issue queue hygiene, latest routed CI health, latest promotion PR traceability, branch-protection contract, and promotion receipt freshness from generated JSON and Markdown. | `cargo xtask repo-contract-report` | See [report evidence and limitations](../xtask.md#cargo-xtask-repo-contract-report). The report distinguishes product changes from approved governance, bounds active transitions to the recorded commits and flags unknown source protection. It reads repository and branch state without changing it. |
| Source branch-protection observation | Stabilizing | Agents can see whether `EffortlessMetrics/shiplog/main` currently has a legacy branch-protection contract or active repository ruleset. | `cargo xtask repo-contract-report` | Observational only; it does not configure protection or replace synthetic guard-event proof. |
| PR body generator | Stabilizing | Agents can draft source-of-truth work-item PR bodies from the selected active-goal work item and linked plan without recreating that context by hand. | `cargo xtask pr-body --work-item promotion-cadence --output target/source-of-truth/pr-body.md` | Writes `target/source-of-truth/pr-body.md`; derived work-item draft only, not a generic body for arbitrary local diffs; no GitHub API calls or PR creation. |
| Promotion body generator | Stabilizing | Agents can draft source promotion PR bodies with the swarm head, complete bounded included-PR receipts, proof slots, and merge-commit boundary. | `cargo xtask promotion-body --output target/source-of-truth/promotion-body.md` | See [promotion body inputs](../xtask.md#cargo-xtask-promotion-body). Explicit receipts override inference. Otherwise the draft supplements pending receipts from history and flags history-only lists for review. Drafting never edits GitHub or publishes a release. |
| Closeout generator | Stabilizing | Agents can generate closeout and archived-goal drafts from the active goal manifest. | `cargo xtask closeout --goal shiplog-swarm-control-plane --handoff-output target/source-of-truth/closeout.md --archive-output target/source-of-truth/active-goal-archive.toml` | Writes reviewable drafts under `target/source-of-truth/`; derived artifacts only, no GitHub API calls. |
| Shiplog swarm control plane | Stabilizing | Normal development targets `EffortlessMetrics/shiplog-swarm`, source promotion uses merge commits into `EffortlessMetrics/shiplog`, and release authority remains on source. | `cargo xtask check-goals` | Active goal links current swarm promotion work to accepted `SHIPLOG-PROP-0010`, `SHIPLOG-SPEC-0011`, `SHIPLOG-ADR-0011`, and `plans/shiplog-swarm/implementation-plan.md`. |
| Workflow self-hosted admission | Stabilizing | Non-routed `shiplog-swarm` workflows only select self-hosted runners for non-PR events or same-repo pull requests. | `cargo xtask check-workflows` | Workflow policy rejects repo-name-only self-hosted selectors so fork PRs fall back to GitHub-hosted runners unless a dedicated routed workflow applies stricter admission. |
| Package boundary | Stable | Published crate surface is policy-ledger controlled. | `cargo xtask package-boundary` | Guardrail against durable unpublished production crates. |
| Policy ledgers | Stable | Policy files parse and are schema-audited. | `cargo xtask check-policy-ledgers` | First-class policy-ledger proof command; delegates to the schema/header audit used by CI. |
