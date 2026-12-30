# Maintaining cam-recorder

Start with the [project overview](../README.md). For a behaviour change, check
the [session settings](configuration.md), [operator workflow](operation.md)
and [recording evidence](recordings.md) that a user will rely on.

## Follow a recording through the workspace

- `crates/recorder` runs the commands. Its `Cameras` trait lets the command tests
  substitute simulated cameras while exercising the real argument handling,
  terminal, files and exit codes.
- `camera-supervisor` runs one camera process at a time. A separate keeper holds
  the locked device across a crash because the board can still write to memory.
  A timeout alone cannot prove that the process exited or an output went low.
  Check the previous process, cleanup and device identity before recovery.
- `camera-protocol` carries commands and reports. Change its protocol version
  whenever message bytes or meanings change. Keep the initial greeting layout
  stable so mismatched programs can reject each other. Image pixels travel in
  shared memory managed by `images`. A slot stays reserved until its last reader
  releases it. Preview may skip updates to avoid delaying acquisition.
- `session` orders requests, faults and writer results in one loop. A Frame
  Trigger requests an exposure. A Recording Trigger selects a window of frames.
  Reserve the name and drain pending groups before committing the boundary
  in `segments`. Only then may the recorder order an acknowledgement.
- `writer` compares the temporary HDF5 file with the retained images. Later
  counter evidence may still change the verdict before the selector permits
  publication. Check the session log too, since a later fault can contradict
  a published file. Completion and validity are separate findings.

## Keep control of the board

Use the [supervisor](../crates/camera-supervisor/src/lib.rs) for hardware
access. Each discovery, acquisition or cleanup gets a fresh process. The
vendor library can crash on a second open in the same process. Never kill
all holders of the device together. The keeper must outlive a failed
camera process and retain the lock through cleanup.

Keep the driver's `FG_TIMEOUT` disabled. Its expiry can hang the computer
with menable 5.6.0. Use software deadlines for image waits. The
[frame grabber library](https://github.com/fhaefele/basler-framegrabber-rs#before-opening-the-board)
checks the driver setting before acquisition. Test changes to timeouts
and cleanup with simulated cameras first.

## Keep the viewer portable

Only the `framegrabber` helper enables the Basler SDK through its `sdk` feature.
The default build refuses camera access. The Linux installer builds that helper
locally from the recorder's exact commit using the installed SDK. Keep the SDK
and the linked helper out of distributed archives.

The viewer shares inspection and playback code with the recorder. Its
`recording` reader uses `rust-hdf5`. The writer builds the HDF5 C library via
`hdf5-metno-sys`. Both versions are pinned in [Cargo.toml](../Cargo.toml).
Review dependency and [lockfile](../Cargo.lock) changes together, including the
Git revision of `basler-framegrabber`. Check the licence and advisory results in
[CI](../.github/workflows/ci.yml). For reader upgrades, compare reports, decoded
images and expected refusals across the [fixtures](../crates/recording/tests/data/)
before and after the change. Metadata inspection alone cannot verify pixel values.

## Build and test without cameras

Run from the checkout root with the [pinned Rust toolchain](../rust-toolchain.toml).
Cargo needs the locked sources, including Git dependencies. With the toolchain
and sources cached, add `--offline` beside `--locked` to prevent Cargo downloads.
The viewer runs on Linux, macOS and Windows.

```sh
cargo build --locked -p cam-recorder-viewer
cargo test --locked -p cam-recorder-recording -p cam-recorder-viewer
```

Use Linux with a C compiler and CMake for the recorder. The simulated commands
also need GNU `timeout`. Run the checks affected by the change.

```sh
cargo build --locked -p cam-recorder
cargo test --locked -p cam-recorder-simulated --test commands
cargo test --locked -p cam-recorder-install
```

Simulations exercise software ordering and failure handling. They cannot
establish physical trigger alignment, output levels, sustained throughput or
driver behaviour after a crash. Record those claims only with separate
measurements on the relevant equipment.

## Compare two-camera timings

Follow the [board precautions](#keep-control-of-the-board) and
[session checks](operation.md#identify-the-cameras-and-check-the-session).
Alternate the baseline and candidate release builds on the same quiet machine.
Keep each build with its matching camera helper. Use the same cameras, SDK,
storage and CPU placement throughout. Run the same number of trials per
build and label each build's first measured launch separately.

1. Set both cameras to 2448 × 2048 Mono8 at 60 Hz with 4000 µs exposure
   and 4 µs Frame Trigger pulses. Disable forwarding to Front GPO0,
   the front trigger input and automatic recovery. Use keyboard triggers,
   1 ms acknowledgements, 120 frames before and 120 after each trigger,
   one recording slot and one writer. Set `gzip_compression_level = 4`
   explicitly to match the reference runs. Enable Live with the default
   overview limits of 640 × 480 pixels and 30 Hz.
2. Use an external monotonic clock. Time `list --json` from launch to exit.
   Time `record --json --config session.toml` from launch to the first
   observed `armed` state. Read the stream continuously. At `preview-ready`,
   connect one local Live client in **Fit** mode. Log receipt times for
   complete PNG pairs and request the next pair 40 ms after each arrival.
3. From first Armed, send **Ctrl+R** at 5.00 and 9.25 seconds. At 20 seconds
   send **Ctrl+C** once and time it through process exit. For idle shutdown,
   match each accepted request by `event_id` to a `capacity-released` event
   before `shutdown-requested` in `runtime.jsonl`. Verify PNG pairs arrived
   before the first keypress and continued through the last save.
4. In that log, require exactly two keyboard `request` events with
   `detected_ns` values 4.25 s apart (±55 ms). The first decision must be
   `accepted`, the second `accepted` or `writer_busy`. Compare only runs
   with matching decisions. Report refusals, link warnings, failures and
   reasons for exclusions.
5. Check exit status, [recordings and counters](recordings.md), stopped
   Frame Triggers and low acknowledgement. Stop trials if outputs are
   uncertain.

For a separate stop during saving, monitor `runtime.jsonl` for `writer-start`
with the second request's `event_id`. The JSON status stream omits this event.
Move the single **Ctrl+C** to about 150 ms after that start. If the event
doesn't arrive in time, keep the 20-second stop and exclude the trial from
this comparison. Wait for exit. Require PNG pairs only through the stop.
Verify `shutdown-requested` falls between the second recording's
`writer-start` and `writer-complete` in the log.

Report the count, minimum, median and maximum per build. Compare with
the reference times of **2.30 s** for listing,
**5.30 s** to Armed and **0.58 s** for idle shutdown. Keep both revisions,
applied settings, timings and logs. If a slowdown repeats, switch back to
the baseline and repeat the same trial to check for drift.

### Locate a delay within a run

For a separate diagnostic run on Linux, build both release programs with
`RUSTFLAGS="--cfg cam_recorder_timing"`. Before launch, bind an abstract Unix
datagram socket with a unique name. Set `CAM_RECORDER_TIMING` in the
recorder's environment to that name without the leading null byte. Keep the
receiver draining through exit. Normal builds ignore this setting.

Each datagram is a tab-separated line with start and end times in
`CLOCK_MONOTONIC` nanoseconds, operation, DMA channel or `-`, and result
(`ok`, `error` or `-` for an interval without a result). For example,
`helper-first-image-timeout` means the wait expired even when the call
returned normally. A busy receiver can lose samples. Exclude missing or
ambiguous intervals and check the run log for the actual outcome.

Compare intervals on the same timeline as the run log. Channel starts and
stops can overlap. Each `channel-stop` includes the camera and DMA stop
operations and channel bookkeeping. Use the intervals inside
`helper-stop-acquisition` for normal shutdown. Cleanup can call stop again
inside `helper-abandon-capture`. Keep writer and publication times separate.
If `recorder-mlock` reports an error, the pool normally falls back to
resident pages without locking them.
`recorder-unmap` measures removal of a mapping. The backing file can still
be open. `helper-pulses-off` measures the software operation. Measuring the
last electrical edge requires an external instrument.

## Verify archives, updates and rollback

1. Check the [archive workflow](../.github/workflows/archive.yml) for the target.
   It starts the unpacked viewer on each platform. Linux also ships the recorder
   and installer. Check the manifest commit, file checksums and licences.
   Checksums detect damage. Establish the source of the archive separately.
2. On Linux, check the [archive test](../scripts/check-archive.sh) with two
   distinct builds. CI runs it without network access in a disposable container.
   It checks for SDK references and private build paths, installs the first
   archive, switches to the second and reinstalls the first. At each step,
   installer status must identify the expected commit and every installed
   command must answer `--version`.
3. Check the [installer tests](../crates/install/src/tests/) for damaged archives
   and interrupted changes. Before the `current` link switches, refusal must
   leave the old version usable. After interruption, verify which version is
   active. Keep a trusted copy of the earlier archive for rollback because an
   update can remove the previous version directory.
