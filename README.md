# cam-recorder

Record synchronized high-speed video from two to four CoaXPress cameras.
The recorder keeps a rolling history. An accepted Recording Trigger selects
frames on both sides of a boundary that the recorder commits after the
request. Each recording has one HDF5 file covering all cameras.
Keep the session log alongside the files. A later fault can change whether
you can trust a recording.

| I want to | Start here |
| --- | --- |
| Check the setup, record and stop safely | [Operator guide](docs/operation.md) |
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

For a development build, use [install.sh](install.sh) from the checkout.
It needs `curl`, `tar`, `sha256sum`, `timeout` and an authenticated GitHub CLI for the
`main` channel. The newest successful build must still have its archive.
The `stable` channel requires a published release.

From the directory of a trusted, unpacked Linux archive, you can instead
install directly. For inspection and playback only, run

```sh
./cam-recorder-install install . --no-cameras
```

For recording, use an imaWorx CXP-12 Quad with the Basler Framegrabber
SDK 5.11 and its driver. Install Rust with rustup, a C compiler and
libclang. If necessary, point `BASLER_FG_SDK_DIR` at the SDK directory.
The installer builds the camera program locally for the selected version.
From a checkout, install the development build with

```sh
sh install.sh --channel main --cameras
```

The installer creates commands in `~/.local/bin` by default. Put that
directory on your search path. Check which version is active, especially
if a Python installation also provides `cam-recorder`.

```sh
cam-recorder --version
cam-recorder self status
cam-recorder record --help
```

Before opening any hardware, read the [operator guide](docs/operation.md).
Even listing cameras changes board outputs. Verify wiring, pulse timing
and sustained recording performance on your equipment before an experiment.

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
