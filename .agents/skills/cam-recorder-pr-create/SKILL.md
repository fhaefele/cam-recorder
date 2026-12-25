---
name: cam-recorder-pr-create
description: Draft or update a cam-recorder pull request title and body from the actual changes, compatibility impact and test evidence. Publish only when the assignment includes GitHub writes.
---

# Describe what the operator can rely on

Find the target branch, merge base and proposed head. Read the resulting diff, commits, relevant acceptance examples and checks for that head. Look for an existing PR for this branch before opening another. If the branch contains unrelated work, identify the mismatch to the coordinator.

Write a title that names the changed outcome. In the body, answer the questions below in plain language. Omit sections with no bearing on the change.

- What can the operator do now, or what failure is prevented? Which public issue and acceptance cases does this cover?
- What changes at the boundary? Call out a changed TOML key, CLI outcome, file field, SDK requirement or recovery action. Explain any effect on older recordings and the standalone viewer.
- How was this checked? Give the revision, commands and observed results. State which tests used fixtures and which used cameras. For performance claims give comparable workloads, attempts, failures, the baseline, and the median, tail and worst case. Keep live, replay and synthetic results apart. Include remaining limits.
- What would block rollout? Explain the safe fallback or rollback where it matters. Link separate physical qualification work without automatically closing it.

Use a closing keyword only for a fully resolved issue. Remove internal links, private identifiers, raw captures and proprietary material. Check the rendered text against the final diff. Avoid agent or session footers.

For a draft-only request, return the text. When authorized to publish, use `gh pr create --draft` or `gh pr edit` with the explicit repository and a body file. Re-read the URL, head, state and body. If submission times out, check the branch on GitHub before retrying. Leave readiness and merge decisions to the coordinator.
