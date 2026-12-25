---
name: cam-recorder-hardware-test
description: Plan, conduct or evaluate a controlled Basler camera trial for cam-recorder, including GPIO, optical alignment, sustained recording and recovery. Use for retained hardware evidence as well as approved live trials.
---

# Evaluate one physical claim

First distinguish a proposed procedure, a review of retained evidence and an authorized live run. For a plan or evidence review, stay offline. A successful simulation, process exit or file inspection alone cannot establish physical behaviour.

## Define the trial

Record the build, SDK and driver versions, equipment, settings, duration, stimulus, expected result, failure conditions and recovery procedure. Use stable device identities privately. Establish the operator and scope from the current assignment. One operator owns the rig. Other agents may prepare tests or analyze copies of completed evidence.

| Claim | Decisive observation |
| --- | --- |
| Startup and shutdown | Count every fresh launch, failed readback, retry and cleanup result. Verify stopped Frame Triggers and the acknowledgement output state. |
| Recording Trigger | Compare keyboard and GPIO requests, accepted boundaries, rejections under load and measured acknowledgement edges. Count missed and spurious edges. |
| Frame matching | Keep the framegrabber's raw transfer timestamps, their frequency and the frame numbers for every frame. Compare them across cameras with the generated trigger count to find lost, extra or shifted frames. Equal frame numbers alone prove nothing. |
| Exposure alignment | Use a shared optical target visible in every camera. Decode corresponding exposures and record ambiguity. DMA clocks only describe transport. |
| Recording under load | Test the stated camera count, formats, ROIs, cadence, windows, preview and storage path. Record writer backlog, loss, rearm, CPU and peak memory through drain. |
| Recovery | For an authorized interruption, verify group failure, preservation of incomplete data, settings readback and fresh history before the next accepted request. |

## Run within the approved scope

1. To qualify a change, use the exact commit that passed review. Confirm rig identity, idle ownership, wiring assumptions and storage headroom. Run one trial at a time, and hold builds, tests and CI jobs on that machine until it ends. Never interrupt a recording you did not start. Resolve device, configuration or safety discrepancies before starting. Use a fresh private destination outside the checkout. Keep existing recordings intact.
2. Select the exact case. Identify how to stop it cleanly. Avoid broad ignored-test runs. Never bypass a failed GPIO readback. Do not infer consent for persistent configuration, new wiring, firmware writes, disruption or intentional fault injection.
3. On an unexpected fault, stop the trial safely, preserve diagnostics and check actual cleanup. If output state cannot be verified, report it as unknown and hold further acquisition until safe. Count failed attempts even when an approved rerun succeeds.
4. Reconcile requests, image counts, frame continuity, per-camera timing, configuration revisions and final states across logs and artifacts. Check decoded pixels against an independent source when available. Verify playback separately. Black frames cannot reveal swapped, repeated or misplaced image data, so prove pixel integrity with synthetic frames, or with a camera test pattern that can be set without saving it to the camera. Dark frames can also compress far better than real ones, so do not base file size or storage throughput on them. Record what the chosen measurement cannot establish.

Report the candidate, conditions, attempted and successful counts, failed cases, missing measurements and supported conclusion. Keep raw evidence and identities private. Share only cleared summaries. A two-camera trial leaves four-camera operation unqualified. A short run leaves sustained performance unqualified. Leave each unresolved claim open. A later change to a path the trial covered needs a new trial or a recorded reason why the evidence still applies.
