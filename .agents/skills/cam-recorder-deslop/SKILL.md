---
name: cam-recorder-deslop
description: Simplify an existing cam-recorder implementation or patch within the requested scope while preserving timing, ownership, failure behaviour and compatibility. Use for explicit simplification or concrete complexity found during implementation.
---

# Simplify the change without losing a guarantee

Identify the specific diff or component and its callers. Name what a proposed deletion protects before removing it. Trace a successful case, a saturated queue and a failure after partial progress when relevant.

- Let one component own each state transition. Prefer an exhaustive enum over combinations of flags with impossible states. Keep an explicit distinction between draining, failed and ready.
- Consolidate repeated policy such as validation and capacity accounting. Preserve independence where two implementations check each other. In particular, keep the final reader's sample reconstruction and frame placement independent of the writer.
- Remove forwarding layers that add no decision, lifetime or isolation boundary. Keep boundaries that protect acquisition from slow clients, isolate a vendor failure or allow offline operation without the SDK.
- Review allocations and copies against retained-image ownership. Never return storage to DMA while a writer or verifier still needs it. Keep bounds, timeouts, error evidence and the reasoning behind unsafe operations.
- Remove speculative settings and unused paths within scope. Treat a changed file layout, rejection reason, public API or recovery policy as a separate behaviour decision.

Run the smallest before-and-after checks that could expose a regression. For hot paths compare equivalent workloads, including tail behaviour and loss. Report the simpler ownership or control flow, retained safeguards and any consequential change deferred.

[Workflow provenance](../NOTICE)
