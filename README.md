<h1 align="center">cam-recorder</h1>

<p align="center">
  High-speed CoaXPress recording and browser playback in Rust.
</p>

<p align="center">
  <a href="#try-the-viewer">Quick start</a> ·
  <a href="#install-on-linux">Install</a> ·
  <a href="docs/operation.md">Record</a> ·
  <a href="docs/configuration.md">Configure</a>
</p>

![Illustration of a drop hitting water across five frames. Positions −2 and −1 precede the recording boundary. Positions 0, +1 and +2 follow it.](docs/recording-window.svg)

Record **one to four cameras** with a shared Frame Trigger. By default, press
<kbd>Ctrl</kbd>+<kbd>R</kbd> to request a clip, or configure a GPIO edge.
The recorder keeps a rolling history, so you can save the moments leading
up to an event. In the example above, each camera contributes two frames
before the boundary and three starting at frame zero.

Each saved clip is one HDF5 file. Keep the run directory together with
`runtime.jsonl`. A later fault can affect the validity of an earlier clip.

> [!IMPORTANT]
> Before relying on the recorder for an experiment, review the
> [two-camera trials](https://github.com/fhaefele/cam-recorder/issues/25).
> A camera has [missed triggers under load](https://github.com/fhaefele/cam-recorder/issues/14).
> Sustained loss-free capture at the highest rate, [exposure alignment and
> four-camera operation](https://github.com/fhaefele/cam-recorder/issues/26)
> still need physical verification.

## Try the viewer

Open the bundled five-frame example on **Linux, macOS or Windows**.
The standalone viewer needs no camera, driver, Basler SDK or Python.
Run this from the checkout root with the [pinned Rust toolchain](rust-toolchain.toml).

```sh
cargo run --locked -p cam-recorder-viewer -- crates/recording/tests/data/valid.h5
```

If the browser doesn’t open, visit the printed address on the same computer.
Use <kbd>←</kbd> and <kbd>→</kbd> to step through the frames. Press
<kbd>Ctrl</kbd>+<kbd>C</kbd> in the terminal to stop the viewer.

<details>
<summary>Inspect the example from the terminal</summary>

```sh
cargo run --locked -p cam-recorder-viewer -- inspect crates/recording/tests/data/valid.h5
```

Look for `pre/post 2/3 frames` and five stored frames per camera.
Inspection checks metadata. Use playback to check the images you need.

</details>

## Install on Linux

On **Linux x86-64**, run [install.sh](install.sh) from the root of your checkout
as the user who will run the recorder. The `main` channel downloads the newest
successful build while its archive is available. You need `curl`, `tar`,
`sha256sum`, `timeout` and the [GitHub CLI](https://cli.github.com/).
Sign in with `gh auth login`.

### Inspection and playback only

This installation needs no Rust toolchain, SDK or driver.

```sh
sh install.sh --channel main --no-cameras
```

### Recording with cameras

Install these prerequisites before running the installer.

- **[Basler Framegrabber SDK](https://docs.baslerweb.com/frame-grabbers/installing-the-framegrabber-sdk)
  5.11.10 or later** with the menable driver, development headers, libraries
  and `gpioTool`. The recorder uses the SDK directly. You don't need pylon.
- **A C compiler and libclang.** On Ubuntu, install `build-essential` and `libclang-dev`.
- **Rust via [rustup](https://rustup.rs/).** Keep the build tools installed.
  Each update builds a matching camera helper locally, which can take several minutes.

```sh
sh install.sh --channel main --cameras
```

<details>
<summary>Choose an SDK installation or troubleshoot a build</summary>

The installer selects the newest complete, supported `FramegrabberSDK<version>`
under `/opt/Basler`. To select one explicitly, export `BASLER_FG_SDK_DIR` with
its absolute path before installing or updating. An invalid override blocks
the build. With multiple SDKs or a custom location, keep the same variable
exported in each shell where you run `list`, `check` or `record`. The camera
helper looks up `gpioTool` again when it checks board outputs.

Read the first error above the installer summary.

- **SDK missing or too old.** Check the selected directory for
  `include/basler_fg.h`, `include/siso_genicam.h`, `lib64/libfglib5.so`,
  `lib64/libsiso_genicam.so` and executable `bin/impl/gpioTool`.
- **Cargo missing or wrong version.** Put rustup's `~/.cargo/bin` first on
  `PATH`. Allow rustup to download the version pinned in the selected build's
  [toolchain file](rust-toolchain.toml).
- **C compiler or linker missing.** Check `cc --version` and install the C build tools.
- **Bindgen cannot find libclang.** Install the development package. For a
  custom location, set `LIBCLANG_PATH` to the directory containing the shared library.

</details>

### Verify the installation

Put `~/.local/bin` on your `PATH` and check which recorder is active,
especially if a Python installation also provides `cam-recorder`.
These commands leave the board closed.

```sh
cam-recorder --version
cam-recorder self status
cam-recorder record --help
```

For camera support, look for `cameras: used here`. Compare the SDK version
used to build the helper with the version and path detected in this shell.

<details>
<summary>Enable shell completion</summary>

Add `--completion bash` to either install command and start a new shell.
Choose `bash`, `zsh` or `fish`, or pass a comma-separated list such as
`--completion bash,zsh`. To enable both commands in the current Bash session, run

```bash
source <(cam-recorder self completion bash)
source <(cam-recorder-viewer self completion bash)
```

For all supported shells, including PowerShell, run
`cam-recorder-viewer self completion --help`.

</details>

<details>
<summary>Install from an archive, update or roll back</summary>

Keep the previous archive. To install from a trusted, unpacked Linux archive,
run `./cam-recorder-install install .` in its directory. Add `--no-cameras`
for inspection and playback only.

Between sessions, run `cam-recorder self update` to follow the installed
channel. If a local installation has no channel, specify `--channel main`.
Once releases are available, `--channel stable` selects the latest release
without the GitHub CLI.

To roll back, install the earlier archive and check `cam-recorder self status`
again. Rebuilding the camera helper may require network access and the
earlier Rust toolchain. On macOS and Windows, replace the standalone viewer
with the desired build.

</details>

## Work with a session

> [!WARNING]
> Even `list` and `check` open the board, stop pulses and reset output routes.
> Outputs can briefly go high. Read the [hardware precautions](docs/operation.md#identify-the-cameras-and-check-the-session)
> before connecting to the board.

| Task | Guide |
| --- | --- |
| Configure a recording | [Two-camera example](docs/configuration.md#minimal-two-camera-session) · [Capacity and writers](docs/configuration.md#capacity-and-writers) |
| Capture a clip | [Request a recording](docs/operation.md#start-and-request-a-recording) · [Stop safely](docs/operation.md#recover-or-stop) |
| Watch in a browser | [Live](docs/operation.md#watch-live) · [SSH](docs/operation.md#view-over-ssh) · [HTTPS](docs/operation.md#share-over-https) |
| Review a run | [Check the session and file](docs/recordings.md#check-the-session-and-the-file) · [Player](docs/recordings.md#view-the-images) |
| Compare writer settings offline | [Simulate a session](docs/operation.md#simulate-a-recording-session-offline) · [Measure delays](docs/recordings.md#measure-recording-delays) |

[Maintainer guide](docs/maintenance.md) · [MIT or Apache-2.0](LICENSE)
