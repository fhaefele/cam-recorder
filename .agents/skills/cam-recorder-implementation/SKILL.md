---
name: cam-recorder-implementation
description: Implement a scoped cam-recorder Rust change, migration task or confirmed review fix. Coordinate integration, checks and handoff to independent review. Use for code changes, not standalone triage.
---

# Deliver one testable change

Identify your role. A delegated implementer owns the assigned worktree and interfaces. The coordinator owns integration and any authorized GitHub operations. A solo agent performs both roles and reports which checks were independent.

## Establish the boundary

- Start from the assigned base commit. Check the worktree, existing edits, dependencies and relevant callers. For an ambiguous issue, use [issue review](../cam-recorder-issue-review/SKILL.md).
- Agree the observable result and failure case. State which interfaces, files, recording formats or configuration fields may change. Escalate a cross-owner change to the coordinator before editing the other owner's files.
- Select an acceptance test whose expected result comes from an observable contract, independent fixture or trusted reader. For a defect, show that the test exposes the fault on the base when safe. Prefer synthetic frames with distinct values per camera, frame and row.

## Implement and test

Keep operator commands thin. Put shared decisions in the component that owns the state. Preserve the SDK-free offline build. Before adding a dependency, check feature flags, licensing and whether it would pull hardware requirements into the viewer.

Follow a frame through acquisition, retention and final release. Bound queues and memory under a stalled consumer. Make the owner of cancellation and actual cleanup explicit. At FFI boundaries establish lifetime, length, alignment, synchronization and teardown obligations. Handle errors without unwinding through native callbacks.

Keep these recorder rules wherever the change touches them.

- Acknowledge a Recording Trigger only after its segment boundary is committed. Reject it when capacity or output state prevents acceptance.
- Treat complete, valid and published as separate states of a recording. Check the owned temporary file before and after marking it complete, never replace an existing file, and keep recoverable data after an interruption or a full disk.
- A slow or disconnected viewer never stops acquisition. Drain outstanding recordings before tuning. Read applied settings back and rebuild the frame history before rearming.

Exercise the affected production path, including an error after partial progress. Check file and event compatibility in both directions where applicable. Use [documentation](../cam-recorder-docs/SKILL.md) for a changed contract and [simplification](../cam-recorder-deslop/SKILL.md) when the patch introduced avoidable complexity.

Use the project's declared checks. For a Cargo workspace with a lockfile, a starting point for the portable configuration is

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

Check the workspace and feature selection before running these commands. Adapt them when SDK crates require a separate build. Never enable every hardware feature or run ignored trials by default. If a target is missing or skipped, say so. Use [hardware testing](../cam-recorder-hardware-test/SKILL.md) for live runs.

## Hand back or integrate

An implementer returns the base and head, changed interfaces, test commands, outcomes, skipped cases and risks. Commit distinct changes separately. Leave the tracker, pushes and rig to the coordinator.

The coordinator checks the combined change against the actual target branch. Run affected integration tests after resolving overlaps. Request [independent review](../cam-recorder-pr-review/SKILL.md) on a fixed revision. Route substantiated findings back with a failure example. Recheck the changed paths and expand review when a fix affects shared assumptions.

For authorized PR work, use [PR creation](../cam-recorder-pr-create/SKILL.md). Keep work in draft during iteration. Verify required checks on the latest head and distinguish runner outages from failures in the patch. Report any qualification still outstanding. Stop at the agreed delivery boundary. Merge only when the run's assignment grants it, and only under the conditions it sets.

[Workflow provenance](../NOTICE)
