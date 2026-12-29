# cam-recorder

Record high-speed video from one to four CoaXPress cameras with a shared
Frame Trigger. The recorder keeps a rolling history. Press Ctrl+R or send
a GPIO edge to request a clip with frames from before and after the trigger.
Each saved clip has one HDF5 file covering all cameras. Keep the session
log alongside the files. A later fault can change whether you can trust a
recording.

**Before using the Rust recorder for an experiment**, check the
[two-camera trials](https://github.com/fhaefele/cam-recorder/issues/25).
A camera has [missed triggers](https://github.com/fhaefele/cam-recorder/issues/14)
under load. Sustained loss-free operation at the highest rate,
[exposure alignment and four-camera operation](https://github.com/fhaefele/cam-recorder/issues/26)
still need physical verification.

| I want to | Start here |
| --- | --- |
| Check the setup, record and stop safely | [Operator guide](docs/operation.md) |
| View Live or Player from another device | [SSH tunnel](docs/operation.md#view-over-ssh) or [optional HTTPS gateway](docs/operation.md#share-over-https) |
| Write a session file or choose a recording window | [Configuration reference](docs/configuration.md) |
| Inspect a session, interpret timestamps or play a file | [Recording format and playback](docs/recordings.md) |
| Build, test or understand the recorder | [Maintainer guide](docs/maintenance.md) |

## Try the viewer without cameras

The standalone viewer runs on Linux, macOS and Windows. It needs no Python,
camera driver or Basler SDK. From a source checkout with the
[pinned Rust toolchain](rust-toolchain.toml), try the small example recording.

```sh
cargo run --locked -p cam-recorder-viewer -- inspect crates/recording/tests/data/valid.h5
cargo run --locked -p cam-recorder-viewer -- crates/recording/tests/data/valid.h5
```

Open the printed address on the same computer. Press Ctrl+C in the terminal
to stop the viewer. Inspection reads metadata. Use playback to check the
images you need.

## Install on Linux x86-64

Run [install.sh](install.sh) from the root of a source checkout as the user
who will run the recorder. You need `curl`, `tar` and `sha256sum`.
The development channel `main` also needs `timeout` and an authenticated
[GitHub CLI](https://cli.github.com/) (`gh auth login`). It downloads the
newest successful build while its archive is available. Once a release
has been published, use `--channel stable` for the latest release without
the GitHub CLI.

### Inspection and playback only

No Rust toolchain, SDK or driver is needed for this installation.

```sh
sh install.sh --channel main --no-cameras
```

If you already have a trusted Linux archive, you can instead run
`./cam-recorder-install install . --no-cameras` in its unpacked directory.

### Recording with cameras

1. Install the **[Basler Framegrabber SDK](https://docs.baslerweb.com/frame-grabbers/installing-the-framegrabber-sdk)
   5.11.10 or later** and its menable driver. Include the development headers,
   libraries and `gpioTool`. The recorder uses the standalone SDK directly.
   You do not need pylon.
2. Install a C compiler and libclang. On Ubuntu the packages are
   `build-essential` and `libclang-dev`.
3. Install Rust through [rustup](https://rustup.rs/). Keep the build tools
   installed. The installer downloads the matching source and builds a camera
   helper locally for each new version. This can take several minutes.

```sh
sh install.sh --channel main --cameras
```

By default the installer selects the newest complete, supported
`FramegrabberSDK<version>` under `/opt/Basler`. To select one explicitly,
export `BASLER_FG_SDK_DIR` with its absolute path before installing or
updating. An invalid override blocks the build. With a custom location
or multiple SDKs, keep the same variable exported in each shell where
you run `list`, `check` or `record`. The camera helper looks up `gpioTool`
again when it checks the board outputs.

### Check the installation without opening the board

The installer creates commands in `~/.local/bin` by default. Put that
directory on your search path. Check which version is active, especially
if a Python installation also provides `cam-recorder`.

```sh
cam-recorder --version
cam-recorder self status
cam-recorder record --help
```

For camera support, look for `cameras: used here`. Check the SDK version
used to build the camera program and the version and directory detected
in the current shell. If the build failed, check the first error above
the installer summary.

| Problem | What to check |
| --- | --- |
| SDK missing or too old | Check the selected directory for `include/basler_fg.h`, `include/siso_genicam.h`, `lib64/libfglib5.so`, `lib64/libsiso_genicam.so` and executable `bin/impl/gpioTool`. |
| Cargo missing or wrong version | Put rustup's `~/.cargo/bin` first on `PATH`. Allow rustup to download the version pinned in the selected build's `rust-toolchain.toml` ([current checkout](rust-toolchain.toml)). |
| C compiler or linker missing | Check `cc --version` and install the C build tools. |
| Bindgen cannot find libclang | Install the libclang development package. For a custom location set `LIBCLANG_PATH` to the directory containing the shared library. |

Compiler and libclang errors can surface during compilation. Read the
[operator guide](docs/operation.md) before opening hardware. Even listing
cameras changes board outputs.

### Enable shell completion

For Tab completion in both commands, add `--completion bash` to the Linux
install command and start a new shell. Choose `bash`, `zsh` or `fish`, or
give a comma-separated list such as `--completion bash,zsh`.

To load completion in the current Bash session yourself, run

```bash
source <(cam-recorder self completion bash)
source <(cam-recorder-viewer self completion bash)
```

Each command prints its own script. For the full list of supported shells,
including PowerShell, run `cam-recorder-viewer self completion --help`.

## Update or roll back

Keep the previous archive. Between sessions, use `cam-recorder self update`
to follow the installed channel. If status shows no channel after a local
installation, choose one with `--channel main` or `--channel stable`.

To roll back, unpack the earlier Linux archive and run
`./cam-recorder-install install .` from that directory. For camera support,
the installer may need network access and the earlier Rust toolchain to
rebuild the camera program. Check `cam-recorder self status` again. On macOS
and Windows, replace the standalone viewer with the desired build.

See the [licence](LICENSE) for the project and third-party terms.
