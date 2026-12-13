# Agent rules

## Ticket tracking
- When a PR fully satisfies an issue's acceptance criteria, include `Closes #N` (or `Closes owner/repo#N` for cross-repository issues) in its description. For partial work use `Refs #N` and update the issue with merged evidence and remaining work. Verify completed issues close after merge; close manually with evidence if automatic closure did not occur. Review parent milestones when subtasks finish; never close incomplete work merely to improve metrics.


## Review and merge policy
- Automatic DeepSeek review is mandatory for routine same-repository PRs. Open completed changes ready for review; use drafts only for incomplete work or outstanding specialized validation. Verify a successful `DeepSeek review` status for the exact current head and address valid findings and unresolved review threads. Retry operational failures with `deepseek-retry` (remove and reapply if already present); do not bypass failures without explicit owner authorization for the specific PR.
- Enable GitHub auto-merge on every eligible ready PR as soon as the applicable specialized checks not enforced by GitHub have passed, provided branch protection requires DeepSeek review and applicable regression checks. Verify auto-merge was enabled; report any rejection. If required gates are not configured or cannot be verified, do not rely on auto-merge: verify all applicable regressions and the current review before merging. Never merge on stale, skipped, missing, or failed required results.
- Keep the review trigger unprivileged and the trusted default-branch reviewer on GitHub-hosted runners with the `deepseek` environment. Do not execute candidate code in the privileged job or expose its secrets.
