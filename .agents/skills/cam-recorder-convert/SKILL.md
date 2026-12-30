---
name: cam-recorder-convert
description: Convert trusted, finished cam-recorder Video schema 1 HDF5 clips or a run directory to verified schema 4 copies for the Rust recorder and offline simulation. Use only for explicit offline conversion, never for recovery or live capture.
---

Use Linux, Python 3.11+ with h5py and NumPy, and the current Rust
`cam-recorder` executable. Choose a finished, trusted local run and a
new destination on disk outside it. Check free space for a second copy.
Do not start a batch when the user requested only a sample.

Use the installed skill directory to locate `scripts/convert.py`. Resolve
the recording and output paths from the user's working directory before
changing directories. If needed, create a Python virtual environment
outside the input directory and install `h5py>=3.8` and `numpy` there.
Run the command below with that interpreter and the actual paths.

```sh
python3 scripts/convert.py /path/to/run --output /path/to/converted --recorder /path/to/cam-recorder
```

A single HDF5 path converts just that clip. A directory selects its direct
recordings. The script refuses incomplete files, missing frames, reported
loss, ambiguous observations or unsupported layouts. It copies compressed
strips, converts observation and rejection columns, checks every decoded
image and verifies the result with Rust `inspect`. Read `conversion.json`
for warnings before using the copies. An interrupted or failed conversion
may leave a private staging directory. Never present those files as verified
or delete them without authorization. Keep the originals and their logs.

When present, the run's TOML is copied with the capacity key updated, and
request offsets including refusals are saved in nanoseconds and rounded
milliseconds. These are replay inputs. They cannot establish original run
integrity, replace the original log or reconstruct unsaved images. The
settings and clips can contain private paths and device identifiers.
Never launch a live recording with these settings.

Conversion alone does not establish simulator compatibility. Replay needs
Mono8 images with matching dimensions divisible by four, up to 2448 by
2048, and one to four contiguous camera slots starting at camera 1.

To replay a converted run, first check that the installed recorder offers
`cam-recorder debug simulate --help`. Use a fresh destination and check
that both settings and offsets exist and fit the simulator's limits.

```sh
cam-recorder debug simulate --session converted --output simulated \
  --triggers-ms "$(cat converted/triggers-ms.txt)"
```

For a single converted clip use `--config` with a current compatible
TOML and `--source` with the converted file. Simulated timestamps and
decisions belong to the new run.
