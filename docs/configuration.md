# Session configuration

Use a regular UTF-8 TOML file without a byte order mark. The file, resolved
JSON and effective TOML must each fit in 4 MiB. Start with `schema_version = 2`.
Unknown keys are errors.

## Minimal two-camera session

```toml
schema_version = 2

[hardware]
board_serial = "synthetic-board"
frame_rate_hz = 125
pulse_width_us = 12

[camera]
roi = [16, 32, 800, 600]

[camera1]
hardware_id = "synthetic-1"

[camera2]
hardware_id = "synthetic-2"

[recording]
directory = "recordings"
pre_trigger_frames = 40
post_trigger_frames = 85
```

At 125 Hz this gives 40 pre-trigger and 85 post-trigger frames per camera,
one second in total. The default Recording Trigger is Ctrl+R.

Read the [operating guide](operation.md) before replacing the synthetic IDs
with serials from `list`. **Use an idle board.** Both `list` and `check` open
the frame grabber, stop pulses, set outputs to ground and reset trigger
settings. An exposure below 121 µs can become 121 µs.

## Values and units

Use finite numbers, signed 64-bit integers for integer fields, `true` or
`false` for switches and nonempty strings for text. Write bare numbers in
the listed units or quote a decimal with a case-sensitive suffix, as in
`"2.5 ms"`. Quoted quantities allow up to 128 characters, optional spaces or
tabs before the suffix, no exponent and no outer whitespace.

| Quantity | Accepted suffixes |
| --- | --- |
| Rate | `Hz`, `fps` |
| Time | `ns`, `us`, `µs`, `ms`, `s` |
| Recording window | `frames` or any time unit |
| Gain and orientation | `dB` for gain, `deg` for orientation |
| Preview dimensions and CPU share | `px` for dimensions, `%` for CPU |
| Preview memory | `B`, `KiB`, `MiB`, `GiB` |

Integer quantities must convert exactly. Only window durations round to the
nearest frame at the declared rate, with halves rounded up. At 125 Hz,
`"20 ms"` gives 3 frames. Hardware readback preserves the frame counts.

## Frame Triggers in `[hardware]`

A Frame Trigger requests an exposure from every camera. The supported setup
uses one imaWorx CXP-12 Quad board and one to four a2A2448-210cm cameras.

| Key | Default | Meaning and limits |
| --- | --- | --- |
| `board_serial` | Required | Board serial. The last word is lowercased and an optional `sn_` prefix removed. |
| `frame_rate_hz` | Required | Positive rate in Hz for all cameras. |
| `pulse_width_us` | Required | Positive Frame Trigger pulse width in µs. |
| `frame_trigger_output_enabled` | `false` | Export Frame Triggers on Front GPO0. |
| `frame_trigger_source` | `"internal"` | Only supported source. |
| `applet` | `"Acq_QuadCXP12Area"` | Only supported applet. |

Keep each exposure and the pulse width below the frame period
(`1,000,000 / frame_rate_hz` µs), allowing for rounding. The rate limit is
the lowest acquisition or transfer rate reported by any camera divided by
1.005. Bandwidth, memory and disk can limit it further. `check` may estimate
rates for changed settings. `record` checks the applied settings at startup.

## Camera settings

Choose one to four tables from `[camera1]` through `[camera4]`. Each needs
a unique `hardware_id` string that matches the camera serial exactly,
regardless of connector. Settings in a numbered table override those in
the optional `[camera]` table one key at a time. An `roi` override replaces
all four entries.
Set `pixel_format` only in `[camera]`.

To record with one camera, keep only its numbered table and the shared
settings. You can keep its original number. Every configured camera must
be present. A missing camera stops startup even if the others are available.

| Key | Default | Meaning and limits |
| --- | --- | --- |
| `roi` | Required per camera or inherited | Four bare pixel integers `[x, y, width, height]`. Offsets start at zero. Sizes must be positive. |
| `pixel_format` | `"Mono8"` | One format for all cameras, `"Mono8"`, `"Mono10"` or `"Mono12"`. |
| `exposure_time_us` | `1000` | Positive exposure in µs. |
| `gain_db` | `0` | Nonnegative gain in dB. |
| `black_level` | `0` | Finite number in camera levels. The available range depends on the format. |
| `gamma` | `1` | Positive ratio. |
| `reverse_horizontal`, `reverse_vertical` | `false` each | Reverse the image in the camera. This changes stored pixels. |
| `orientation_degrees` | `0` | Clockwise display rotation of 0, 90, 180 or 270 degrees. Stored samples stay unrotated. |

Use the camera's allowed steps and ranges. Each offset plus its size must
fit the available image. Binning left on by another program can reduce it.

## Recording Triggers in `[recording]`

A Recording Trigger selects the frames to keep. The recorder reserves a
filename and drains queued images before committing the boundary at the last
complete group. This can be later than the keypress or input edge. The next
group supplies the Trigger Frame.

| Key | Default | Meaning and limits |
| --- | --- | --- |
| `directory` | Required | Parent of run directories. Relative paths start beside the resolved session file. No leading `~` or NUL. |
| `filename` | `"cam-<timestamp>-<recording:06>"` | Filename template without extension. |
| `pre_trigger_frames` | Required | Integer ≥ 0. Last frames through the boundary. |
| `post_trigger_frames` | Required | Integer ≥ 1, including the Trigger Frame. Both counts together may be at most 100,000 per camera. |
| `boundary_timeout_ms` | `1000` | Positive time in ms for filename reservation and draining together. A timeout rejects the request. |
| `recording_capacity` | `1` | Positive integer limit on outstanding recordings. More slots need more memory and disk. |
| `writer_workers` | `1` | Integer from 1 to `recording_capacity` for simultaneous writers. |
| `gzip_compression_level` | `1` | Integer from 0 to 9. All levels are lossless and include checksums. |
| `auto_recovery` | `true` | Try a fresh acquisition after recoverable faults once outputs are safe. Incomplete recordings stay incomplete. |
| `keyboard_enabled` | `true` | Listen on a foreground terminal supporting the Kitty keyboard protocol. |
| `keyboard_binding` | `"Ctrl+R"` | `Ctrl+` and one ASCII letter, case-insensitive. Ctrl+C is reserved for stopping. |
| `front_gpio_enabled` | `false` | Listen for Recording Triggers on Front GPI0. |
| `front_gpio_active_edge` | `"rising"` | `"rising"` or `"falling"`. |
| `front_gpio_debounce_ms` | `1` | Nonnegative time in ms for a new input level to remain stable. |
| `acknowledgement_board_index` | `0` | Nonnegative integer. The single supported board requires 0. |
| `acknowledgement_pulse_ms` | `1` | Requested Front GPO1 pulse length, at least 1 ms. Rounded nanoseconds must fit an unsigned 64-bit integer. |

Enable at least one input to request recordings. An already active GPI0 at
startup must first return to inactive. A pulse between samples can be missed.
Sampling gaps under 10 ms can pass without warning.

**Front GPO1 acknowledges acceptance** after the boundary is committed,
even for keyboard requests. Check [recording validity](recordings.md)
separately. Front GPIO bank 0 must be set to `se,pu,ni` with a high
reference on Front GPI1. `check` leaves wiring, physical pulse timing,
acknowledgement and terminal support unverified. Verify the signals on
your setup. Treat unknown outputs as potentially active.

### Capacity and writers

Start with one slot and one writer. If a second request must be accepted
while the previous recording is still saving, increase `recording_capacity`.
For example, two slots with one writer let two recordings remain outstanding
while their files are written in turn. Two writers can save both files
concurrently and need additional memory. A spare slot alone does not mean
the recorder is ready. Wait for the pre-trigger history and the readiness
message. Run `check` again after changing either limit.

### Image compression

After upgrading, session files that omit `gzip_compression_level` use level 1.
This favours faster saving and can produce larger files. Level 0 stores the
image data without compressing it. Check disk space for the full run.

To keep the previous default and reproduce the same configuration hash,
set `gzip_compression_level = 4` under `[recording]`. Explicit levels stay
in effect. Existing recordings need no conversion.

### Filename tags

Time tags use UTC. Use `<timestamp>`, `<compact_timestamp>`, `<date>`,
`<time>`, `<year>`, `<month>`, `<day>` and `<unix>` (seconds). Other tags are
`<run>`, `<recording>`, `<fps>`, `<cameras>`, `<pixel_format>`, `<width>` and
`<height>`. Each dimension used must agree across cameras. Only the recording
number accepts zero padding, from 1 to 32 digits as in `<recording:06>`.

Use 1–256 UTF-8 bytes for the template and at most 237 for its longest
possible expansion. The parser rejects control characters, path separators and
`<>:"|?*` outside tags. The result cannot end in a space, dot or `.h5`,
contain `.incomplete` or use a reserved device name such as `CON`.

## Live preview in `[preview]`

This table is optional. Its image limits leave recorded frames unchanged. The recorder
can continue if preview is unavailable.

| Key | Default | Meaning and limits |
| --- | --- | --- |
| `enabled` | `true` | Serve Live on the loopback interface. Disabling Live also disables the embedded Player. |
| `port` | `8765` | Integer 0–65535. Use 0 to choose a free port automatically. |
| `max_width`, `max_height` | `640`, `480` | Overview sizes before display rotation, in whole pixels. Width 1–1920 and height 1–1080. |
| `frame_rate_hz` | `30` | Preview rate limit, integer 1–30 Hz. |
| `worker_cpu_percent` | `100` | Integer 10–200. The image worker uses one thread, so values above 100 have the same effect as 100. |
| `worker_memory_mib` | `512` | Image worker memory budget, integer 256–1024 MiB. |

[Back to the project overview](../README.md)
