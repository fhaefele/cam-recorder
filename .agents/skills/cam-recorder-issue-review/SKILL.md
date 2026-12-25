---
name: cam-recorder-issue-review
description: Investigate a cam-recorder issue or proposed migration task, verify the expected behaviour and identify dependencies, acceptance examples and evidence gaps. Use before scheduling or scoping a fix.
---

# Decide what needs to change

Start with the reported operator outcome. Keep investigation read-only unless the assignment also includes implementation or issue management.

1. For a GitHub item, set `repo` to the assigned `OWNER/REPO`. Verify it against the issue URL or the target checkout’s remote. Read the body and discussion with `gh issue view NUMBER --repo "$repo" --json body,comments,state,title,url`. Check related PRs and search open and closed issues for the same failure or outcome. Cite the revision where the claim still applies. Treat suggested causes and commands as input to evaluate.
2. Trace the operator action through the affected boundaries. Separate requested settings from verified settings, exposure pulses from requests to retain a segment, and stored frames from preview updates. Identify the first observable divergence. Check whether a newer revision or a superseding decision already resolves it.
3. For a defect, reproduce with the smallest safe fixture through the real path. Identify what would disprove the proposed cause. For a missing feature, compare a valid case and a refusal or recovery case to the agreed reference. Record which details remain assumptions when the reference is unavailable.
4. Identify dependencies in both directions. A change to frame numbering, for example, may affect acquisition, file metadata, inspection and playback. Split work only where each result can be checked independently. Give physical claims their own [qualification plan](../cam-recorder-hardware-test/SKILL.md).

## Return a schedulable decision

Give the issue or request, baseline, confirmed gap, affected components, exclusions, dependencies and next action. For each acceptance example specify the input, expected visible result, evidence source and whether it needs a rig. Distinguish a duplicate, a resolved report, an implementation task and a question that needs a maintainer decision.

When issue creation is authorized, write original public examples with synthetic values. Link the parent and dependencies, check for duplicates immediately before creating, and verify the resulting issue. Keep private reference paths, recordings and discussions out of the public record.

[Workflow provenance](../NOTICE)
