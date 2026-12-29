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
