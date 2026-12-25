---
name: cam-recorder-pr-review
description: Independently review a cam-recorder pull request, local commit range or follow-up fixes for parity, integrity and operational risk. Also use to evaluate existing review comments without editing the author’s checkout.
---

# Review a fixed candidate

Read the task and acceptance cases before the implementation summary. For a remote PR, set `repo` to the assigned `OWNER/REPO` and verify it against the PR’s base repository. Use `gh pr view NUMBER --repo "$repo" --json url,baseRefOid,headRefOid,body,files,reviews,comments,statusCheckRollup`. For local work, obtain base and head from the coordinator. Record both IDs, inspect the merge-base diff and follow callers beyond changed lines. Check newer base changes for incompatible assumptions.

Keep the author's checkout untouched. Use Git object reads or an isolated worktree at the candidate for focused tests. Review does not authorize hardware access, privileged execution, public feedback or an approval vote.

## Start with the general review

In Claude Code, run the built-in `code-review` skill first, at `high` unless the brief names another level. Use the exact base-to-head commit range in the target checkout. Use a bare PR number only when the checkout’s default repository matches the PR’s base repository. Do not pass `--fix` or `--comment`, and never use `max` or `ultra`. Confirm that it covered the whole range and check its findings yourself before you report them. In other tools, skip this step and review the diff directly.

Then use the perspectives below for what a general review cannot know about this recorder. Start no agents beyond those `code-review` starts itself. Use the test results given in the brief or the PR. Run targeted checks to settle a finding, not whole suites.

## Choose the assigned perspective

**Behaviour and compatibility.** Derive expected output from the issue, decisions and independent examples. Exercise success, invalid input and interruption. Trace configuration through readback into the session evidence. Compare status codes, events, HDF5 fields and viewer behaviour where affected. Check old files and SDK-free use. Explain each permitted difference.

**Integrity and failure handling.** Trace who owns each resource when work fails halfway. Examine callback lifetimes, locks, pressure limits, queue saturation, group loss, rearming, cancellation, a crash inside the SDK during shutdown and output cleanup. Equal frame numbers do not prove that frames from two cameras belong together. Look for a check against transfer timestamps and trigger counts. Check that temporary files cannot be substituted or existing files overwritten. Challenge shared assumptions in tests and implementation. An encoder and a checker using the same frame mapping can agree on the wrong image. Try swapped sample bytes, reversed frames or a skipped chunk and check the result with an independent reader.

Use both perspectives in an unassigned review. Focus on the actual risk in the diff. Confirm that assertions exercise the production path. Separate simulated, replay and physical evidence. Check candidate identity, workload and missing results before accepting a speed or hardware claim.

## Resolve findings

Label each finding and lead with the most serious.

- **Important:** can lose, corrupt or mislabel a recording, break documented behaviour or compatibility, weaken failure handling, or leave a required acceptance case unmet.
- **Nit:** worth fixing, but no operator would notice. Report at most five.
- **Pre-existing:** a real defect that the change did not introduce.

The coordinator decides what is fixed, deferred or rejected. For each finding give location, triggering input or event sequence, expected and actual result, evidence and the smallest useful regression test. State precisely what is uncertain when evidence is missing. Avoid speculative cleanup requests.

For follow-ups, cover the range the brief names. If it names none, compare the previous reviewed head to the new head, revisit affected findings and invalidated assumptions, and recheck the full path for changes to ownership, recovery, timing or publication. Evaluate existing comments independently and explain any disagreement. Leave replies and thread resolution to the authorized coordinator.

Return **ready**, **changes required** or **insufficient evidence** for the assigned scope. Name the reviewed commit, checks actually performed, remaining gaps and whether the head moved. A clean software review cannot certify a hardware trial.

[Workflow provenance](../NOTICE)
