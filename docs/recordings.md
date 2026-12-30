# Reading a recording

Keep the session directory together. Each recording file covers one accepted
Recording Trigger. The session log `runtime.jsonl` can report a later fault
that changes what you can conclude from that file.

## Convert a recording from Video schema 1

The optional [conversion skill](../.agents/skills/cam-recorder-convert/SKILL.md)
makes verified schema 4 copies of trusted, complete schema 1 recordings.
Install just that skill in your project with the [skills CLI](https://github.com/vercel-labs/skills).

```sh
npx skills add fhaefele/cam-recorder --skill cam-recorder-convert
```

Ask your agent to use `cam-recorder-convert` on a clip or one run directory.
Choose a new destination outside the original run. Keep the originals and
the session log. Conversion needs Linux, Python 3.11 or later, h5py, NumPy
and the Rust recorder for offline inspection. The recorder and viewer
themselves need no Python installation.

## Check the session and the file

Both `cam-recorder` and `cam-recorder-viewer` provide `inspect` without
cameras. Substitute the original session directory and filename.

```sh
cam-recorder-viewer inspect session/ --json
cam-recorder-viewer inspect session/take-000001.h5 --json
cam-recorder-viewer inspect session/take-000001.h5 --effective-toml
```

Omit `--json` for text. Use `--effective-toml` on a single file to print its
embedded settings when available. Reports and settings can contain private
identifiers and paths.

1. In the session report, check both `outcome` and `has_errors`. They
   answer different questions. Review `errors` and `warnings` even if the
   session is complete. Match `requests` by `event_id`.
   A `complete` session accounts for every accepted request as `valid`.
   An `explained` session can include invalid recordings. A `doubtful`
   request can have a file marked valid. Read `reason` and investigate any
   `inconsistent` result. An `unknown` outcome leaves results provisional.
   Check again after shutdown.
2. In the file report, check `errors`, `warnings` and `camera_list_complete`.
   Require all three flags below for a complete, valid recording. Missing
   or null values leave the corresponding questions open.
3. Check that the samples you need are readable. Inspection checks metadata
   and locates image chunks. It skips pixel values and image checksums.
   Even an invalid or unpublished recording can give exit status zero.

| File report field | What true means |
| --- | --- |
| `published` | The file has a final name and `completion_state` is `complete`. |
| `recording.capture_complete` | The capture reached the end of the requested window, possibly with losses. |
| `recording.valid` | The recorder reports no loss or other invalidating failure. |

**Never use a temporary `*.incomplete.h5` file as evidence.** The writer can
mark it `complete` before publication. The standalone viewer skips
temporary files in directory scans but can show images when given a file
directly. A [damaged index](https://github.com/fhaefele/cam-recorder/issues/78)
can hide images whose bytes are still present. Preserve the original file
and log. Reading an image alone cannot confirm its position or timing.

## Trace a Recording Trigger

In `runtime.jsonl`, follow the full `event_id` of an accepted `request`.
It names the intended final file even if saving fails. Events from several
requests can overlap. In the [synthetic log](../crates/events/tests/session.jsonl),
start with `clip-000001.h5`. Its settings revision is 0.

1. Its `decision` is `accepted`. The next two requests are refused and
   have empty IDs. Read their `rejection_reason` separately.
2. The `acknowledgement` phases `command-issued` and `completed` report
   the recorder's commands to Front GPO1. Check `failure` on both and look
   for `low-failed`. The second recording shows how a failure can persist
   even with a `completed` event. If the output state is uncertain, follow
   the [output precautions](operation.md#recover-or-stop).
3. `capture-complete` gives `frame_counts` by camera. Here it arrives
   before acknowledgement completes. Check the `frame-loss` event with
   `phase` set to `segment-summary` even for a complete capture. Review
   `losses` and any `losses_omitted` count.
4. `writer-start` names the destination. For the first recording,
   `writer-complete` reports publication at `path` with `valid` true.
   The fourth has a valid capture summary but ends in `writer-failure`.
5. Compare the results with `summary` in the log's `shutdown-complete`
   event. Of four accepted requests, only one counted as `saved_valid`.
   [Check the session and the file](#check-the-session-and-the-file)
   before using any images.

The third capture ended early. Its `segment-incomplete` event arrives in
acquisition 2 during recovery. Use `capture_acquisition_index` (1) to
identify the acquisition that supplied the images and `configuration_revision`
(1) to find the [stored settings](#find-the-data-in-hdf5). The current
session TOML may have changed since capture.

## Measure recording delays

Use `runtime.jsonl` from the same run. Older logs can lack these optional
fields. Missing measurements are unknown. Read durations in nanoseconds
except for `write_duration_seconds`.

- `startup.writer_helpers_per_worker` gives the helper budget per writer.
  Individual stages in `writer-complete.timing` report how many helpers
  actually started.
- `camera-timing.delivery` describes up to 256 recent fully delivered groups from this
  acquisition. For each group, `slot` measures getting a destination,
  `copy` measures copying the images and `backlog` measures the time from
  arrival at the recorder until the session takes the group. Each reports
  the median, 99th percentile, maximum and count over one frame period
  (`late`). Windows can overlap. A late group alone does not establish loss.
- `camera-timing.preview` gives a client count and cumulative Live counters.
  The count includes paused pages. Divide the change in `encoded_groups` by the change in `elapsed_ns` in
  seconds to estimate the preview rate. `encode_ns` covers preparation of
  published groups. `image_responses` counts replies selected for delivery.
  The browser can still discard a reply. Live can drop groups while the
  recorder retains every frame.
- For a saved clip, `writer-complete.timing.worker_started_ns` is a host
  timestamp. `queue_wait_ns` starts at dispatch to the worker queue.
  `initial_store_ns` covers the first write through verification and sync.
  Look inside that interval at `image_stage_ns`, `verify_incomplete_ns`,
  `verify_complete_ns` and `sync_ns`. Compression work sums elapsed time
  across helpers and overlaps chunk writes. Adding `compression_work_ns`
  and `chunk_write_ns` can therefore exceed the image stage's wall time.
  A changed verdict can add `rewrite_ns`. The remaining time is split into
  `publication_wait_ns` and `publication_ns`, which includes making the
  final name durable.

## Find the data in HDF5

The reader supports `/Video` with attributes `source = "cam-recorder"` and
`cam_recorder_schema_version = 4`, including older recordings with that
layout. It refuses unversioned layouts. The JSON `report_format_version`
is separate. Older files can lack the embedded TOML or some timing evidence.

| Under `/Video` | Contents |
| --- | --- |
| `recording` | Completion and validity attributes, `failure_cause`, text `losses` and JSON entries in `evidence`. Read any omission notices. |
| `recording/configuration` | `fps`, window lengths, `configuration_revision`, `requested_configuration_json`, `resolved_configuration_json` (applied settings), their digests and `effective-session.toml`. |
| `recording/recording_trigger` | Accepted request, decision, boundary and acknowledgement details. Pair `boundary_camera_id` and `boundary_frame_id` by row. |
| `recording/rejected_triggers` | Refusals during the recording. Check `omitted_count` and `limit` before counting them. |
| `Camera_N` | One configured slot, such as `Camera_3` for `camera3`. Slots can have gaps. Use the `id` attribute to match the physical camera. |

Within each camera group, `images` has shape `[stored images, height, width]`.
The Rust writer stores Mono8 as unsigned bytes and Mono10 or Mono12
right-aligned in little-endian unsigned 16-bit samples. Image chunks span one
image's full width and up to 256 rows. They use shuffle, gzip and Fletcher32.
In `settings`, `roi` is `[x, y, width, height]` and `image_shape` is
`[height, width]`. Check exposure, gain and axis reversal there. The Player
rotates the view for the configured orientation. Stored pixels stay in camera
order.

The camera's `frame_id` and `timestamp_ns` have one row per stored image.
`observations` also includes failed frames. Walk its rows in order and advance
the image index only for status `accepted`. For example, the statuses
`accepted, dropped, accepted` map to image 0, no image and image 1.
Decode `status` and clock names as zero-based codes into the corresponding
`*_dictionary` byte dataset. Each UTF-8 entry starts with its byte length as a
little-endian unsigned 32-bit integer. Check `*_available` before using IDs,
device times or ticks.

## Place frames and assess coverage

A Frame Trigger requests an exposure. A Recording Trigger selects a window.
Let `P` be `pre_trigger_frames` and `Q` be `post_trigger_frames`.
Positions run from `-P` through `Q - 1`. Position zero is the first group
after the boundary and counts toward `Q`. In a lossless window it has
zero-based image index `P`. Never align cameras by stored row after a loss.

- `recording/recording_trigger` records request detection, decision and
  boundary commitment separately. The `trigger_timestamp_ns` attribute of
  `recording` is the latest host receipt in the boundary group, the last
  complete group before commitment. Check `acknowledgement_failure` before
  using the acknowledgement times. When a switch report is missing, the
  recorder writes zero for both times of that switch. Even a successful
  command records software timing only. Verify electrical edges separately.
- The Rust writer uses host monotonic nanoseconds for image `timestamp_ns`
  and trigger times. Check `clock_source` in older files. In `observations`,
  `received_timestamp_ns` is `-1` when missing and `timestamp_ns` can then
  be a placeholder to preserve order.
  `device_timestamp_ns` measures DMA transfer on a separate clock. Neither
  clock measures physical exposure time or gives a UTC date.
- Read `frame_id` with its `source`. The current writer records SDK DMA
  numbers. They can stay consecutive across a missed pulse. Scope comparisons
  to one camera and acquisition. Match the file's `event_id` to an entry
  in `requests` in the session report. Use that entry's
  `capture_acquisition_index` and `configuration_revision` even if writing
  finished after a restart.
- `timing` summarizes cadence and gaps. In the Rust writer, `accounting`
  derives `expected_input_pulses` and `generated_camera_triggers` from
  observations. These fields provide no independent pulse count.

A transport counter rise can cast doubt on an earlier recording. A reading
reported late can predate the final image. Session inspection checks whether
prior samples cover the last image across all cameras. For dated coverage it
requires `sampled_at_ns` strictly after `last_received_ns` for each loss
counter. Older logs can have only event times.

## View the images

```sh
cam-recorder-viewer session/take-000001.h5 session/take-000002.h5
cam-recorder-viewer --directory session/ --watch
```

Pass one or more files in the order you want them listed. Or scan a
directory for `.h5` and `.hdf5` files. Add `--watch` to pick up new files
and `--recursive` to include subdirectories. Press **Ctrl+C** in the
viewer terminal to stop the server.

For another device, add `--no-browser` and use the printed port with an
[SSH tunnel](operation.md#view-over-ssh) or the
[optional HTTPS gateway](operation.md#share-over-https). The gateway opens
the standalone Player directly after sign-in. When sharing a recorder,
choose **Player** in Live if available. Both HTTPS roles choose recordings
in their own tabs without changing the local selection. After an interrupted
read, check the displayed position and select the desired position again.
If Player cannot open the recording, choose it again from the list or use
**Try again** if shown. After a server restart, reload and confirm the
recording.

Choose a recording in the bottom bar. With focus away from the controls,
press **Space** to play or pause. **Left** and **Right** pause and step one
position. Hold **Shift** to step ten. **FPS** controls playback speed and
defaults to 30 regardless of the capture rate.

Single-camera playback shows frames in recorded order relative to the
trigger. With multiple cameras, **Align by frame timestamps** estimates
common pulses from transfer times. Keep the matching session log beside
the recording for camera settings used in alignment. A delay of one
period can mimic a missed pulse. Keep missing, uncertain and
unreadable positions distinct. Neither view verifies physical synchronization.
Use the HDF5 samples for measurements.

See the [project overview](../README.md), [configuration](configuration.md)
and [operating instructions](operation.md).
