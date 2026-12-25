---
name: cam-recorder-docs
description: Check or improve cam-recorder operator guidance, CLI examples, configuration and file-format documentation, rustdoc or agent procedures. Use when a reader needs a verified answer or the contract changed.
---

# Document a decision the reader must make

Identify the reader, their task and the mistake an inaccurate statement could cause. Check the relevant revision and the actual implementation or approved design. Separate planned, available, tested and physically qualified behaviour. If existing text already answers the question, point to it.

Choose the closest existing owner for the fact.

| Reader | What belongs there |
| --- | --- |
| Operator | How to select and check a session, interpret refusal, capture, stop safely and find data. Use current command help and synthetic TOML values. |
| Analyst | Which artifacts can be inspected or played, how to interpret completion, validity, clocks and loss, and what historical formats support. |
| Rust caller | Ownership, input limits, ordering, cancellation, errors and cleanup. Document unchecked assumptions at the unsafe boundary. |
| Maintainer or agent | Which decision or procedure applies, its evidence and its stop condition. Keep temporary progress in the tracking system. |

Use the same names for the same events. A Frame Trigger requests an exposure. A Recording Trigger selects retained frames. A skipped preview update does not establish a dropped acquisition frame. A complete file can carry an invalid recording. A metadata inspection does not verify image contents.

Keep the change within the requested scope. Prefer a correction or pointer to duplicate instructions. Check examples against the actual parser and version, links from their containing file and relevant doctests if available. Use a fixture for offline examples. Route live validation through [hardware testing](../cam-recorder-hardware-test/SKILL.md).

For agent workflow edits, follow one real task through its links from a separate checkout. Check that the instructions work without machine-specific paths, outside skill collections or private access. Report what you verified and any missing evidence.
