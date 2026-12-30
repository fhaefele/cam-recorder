# Record a session

Use the [installation with camera support](../README.md) and a
[session file](configuration.md) for this setup. The examples call it
`session.toml`. Check the recording directory and the number of frames to keep
before and after each trigger.

## Identify the cameras and check the session

Let other recordings and searches finish. Close any vendor tool using the
frame grabber. Even `list` and `check` open the board, stop pulses and reset
output routes. Outputs may briefly go high before they are grounded.
An exposure below 121 µs can change to 121 µs. Make sure connected
equipment can tolerate these changes before you start.

For the board and camera identities and ports, run

```sh
cam-recorder list --identities
```

Match the board and camera IDs to the session. Camera numbers in the list
refer to CXP connectors. The identity scan skips camera settings and
capabilities. Use `cam-recorder list --verbose` for trigger capabilities and
routes. If either command fails, treat any inventory it prints as diagnostic
information only.

```sh
cam-recorder check --config session.toml
```

Look for **READY**. If the check refuses the session, correct the reported
settings, hardware mismatch, memory shortage, disk space or directory access,
then repeat the check. Add `--verbose` to see individual comparisons.
The check reads each selected camera's transfer clock and samples the
high reference on Front GPI1. The maximum frame rate may be an estimate.
Startup also checks the applied settings, front GPIO and, when enabled, the keyboard.

If `check` reports that `AcquisitionFrameRateEnable` is on, the camera's
current maximum may include that limit. If this prevents startup, turn off
the limit in the camera settings, close the camera tool and repeat `check`.
Both commands check the rate before `record` can turn off the limit during
setup. Only a fresh reading can confirm the rate with the limit off.

**Physical behavior remains unverified by these checks.** Confirm wiring,
pulse timing and output levels on your setup. The recorder requires a high
reference on Front GPI1 for acknowledgement, even for keyboard requests.

## Start and request a recording

```sh
cam-recorder record --config session.toml
```

Note the **Run directory** and check the displayed trigger inputs. Wait for
**Ready for a Recording Trigger** before starting the experiment.

An internal **Frame Trigger** requests an exposure. The board can also send
it to Front GPO0. A **Recording Trigger** requests the configured window of
frames from all cameras.

- By default, press **Ctrl+R** in the recorder's foreground terminal.
  It must support the Kitty keyboard protocol.
- With `recording.front_gpio_enabled`, use the configured edge on Front GPI0.
  Start at the inactive level and allow for the configured debounce interval.
  An already active input at startup makes no request.
- With both inputs disabled, no recording can be requested.

Look for **Recording Trigger accepted**. That is when the recorder requests
an acknowledgement pulse on Front GPO1. Check the final result separately.
A declined trigger saves nothing. Read the reason and wait for readiness or
correct the fault. A new request selects a different window of frames.

## Watch Live

When preview is enabled, open the **Preview** URL printed by `record`.
The address works on the recorder computer. For another device, use
[SSH](#view-over-ssh) for the same access as a local browser or
[HTTPS](#share-over-https) for a viewer or operator sign-in.
Use **Grid** to see all cameras and **Focus** to check detail.
Live can skip updates or stop while recording continues.
Check the recording result for evidence of frame loss. Confirm orientation
and focus on an illuminated target before relying on the view. A preview
cannot establish that different cameras exposed at the same instant.

On the recorder computer or over SSH, choose **Pause images** in the
status bar to clear the images and stop requesting them in this tab.
The tab still occupies a Live slot and shows recorder status and warnings.
Other viewers keep receiving images, so the recorder still prepares any
images they need. Choose **Resume images** to see live frames and use the
display controls again.

Pausing images leaves recording and camera control unchanged. If you
[unlocked settings](#tune-cameras-in-live), new recordings remain paused
until you lock the settings again. You can still hand over control or
restore the applied view from **Settings**.

### View over SSH

Keep `record` running in its own foreground terminal on the camera host.
For a connection that might drop, use a persistent terminal session and
check that it passes Kitty key presses and releases. Send **Ctrl+R** and
**Ctrl+C** there.

On the viewing computer, open a separate terminal for the tunnel.
In the **SSH forwarding** command, use your SSH destination in place of
the suggested hostname or `<camera-host>`. You can choose a different
local port. For example, if the printed URL uses port 8765 and your SSH
destination is `camera-host`, forward local port 9000 with

```sh
ssh -N -L 127.0.0.1:9000:127.0.0.1:8765 camera-host
```

Leave the tunnel open and visit `http://127.0.0.1:9000/` locally. If port
9000 is busy, change it in both places. Keep both ends on loopback. The
same procedure works for the [standalone viewer](recordings.md#view-the-images)
using its printed port and keeping its process running.

Closing the browser or tunnel leaves the recorder running. Losing the
recorder terminal normally requests a stop. A process started with
`SIGHUP` ignored can keep running without keyboard input. Reconnect and
check whether the original session is still running before opening the
board again. Let pending saves finish, then [inspect the run](#find-and-verify-the-data)
for the original request. A second trigger would select a different window.

### Share over HTTPS

Use the optional `cam-recorder-remote` gateway to let someone watch from a
browser on the same trusted network. Run it on the **same Linux computer**
as the recorder or standalone Player. It connects to one local server over
loopback. The recorder and Player stay local by default. The gateway needs
no change to the session file.

#### Prepare the host

- Choose a specific IPv4 address on the host's Wi-Fi or Ethernet interface
  and an unused TCP port. The viewing device must be able to reach that
  address and port.
  A guest network, Wi-Fi client isolation or separation between wireless
  and wired networks can prevent this even on the same site. Ask the
  network administrator if unsure. Keep the service on the private network.
- Obtain a certificate that the viewing browser trusts. Its name must match
  the DNS name the browser uses, or it must cover the exact IPv4 address
  if you use that instead. The DNS name must resolve to the chosen address.
  Use a PEM certificate chain with the server certificate first and a
  matching PEM private key. Keep the private key and code files readable
  only by their owner. The gateway refuses group or other permissions.
- Build the separate executable from the matching source checkout with
  the [pinned Rust toolchain](../rust-toolchain.toml), a C compiler and
  CMake. The standard archive and installer omit it.

```sh
cargo build --locked --release -p cam-recorder-remote
install -Dm755 target/release/cam-recorder-remote "$HOME/.local/bin/cam-recorder-remote"
```

In a separate terminal, create a fresh private directory and generate a
viewer code with OpenSSL. Each code file holds 64 random lowercase hex
digits. Keep this terminal open for the gateway command.

```sh
umask 077
codes=$(mktemp -d "$HOME/.cam-recorder-codes.XXXXXXXX") &&
  openssl rand -hex 32 > "$codes/viewer"
```

#### Start and sign in

Start the recorder or [standalone Player](recordings.md#view-the-images)
first. Check the local page. In the gateway terminal, use its printed port
for `--local-port`. Replace the example address, name and certificate paths.
Give `--name` without a scheme or port.

```sh
"$HOME/.local/bin/cam-recorder-remote" \
  --local-port 8765 \
  --listen 192.0.2.10:8443 \
  --name camera.example \
  --certificate "$HOME/tls/chain.pem" \
  --key "$HOME/tls/key.pem" \
  --viewer-code "$codes/viewer"
```

The example enables viewing only. To allow remote tuning, generate a
distinct operator code with `openssl rand -hex 32 > "$codes/operator"`
before starting the gateway and append `--operator-code "$codes/operator"`
to the command. Give this code only to someone authorised to operate the
equipment. An operator can pause recording and change camera settings.

Open the printed **Remote viewer** URL on the viewing device. Resolve any
certificate warning before proceeding. Even read-only viewers can see
images, recordings, run and recording paths, filenames, camera metadata
and warnings available on that server. Keep both codes private. Send the
appropriate code only to authorised people and keep it out of URLs. On the
viewing device, paste the code into **Access code** and choose **Sign in**.

- **Read-only viewer** in Live means camera selection, zoom and pan stay
  in this tab. The viewer can see the shared adjustments and focus
  measurements. Camera settings and shared controls are unavailable.
- An operator uses the same [control handover](#tune-cameras-in-live)
  as a local tab. Use the [configured inputs](#start-and-request-a-recording)
  to request a recording. [Stop the recorder](#recover-or-stop) in its terminal.
- The limit of four Live pages includes local and remote viewers together.

In **Display**, **Quality in this tab** defaults to **Auto**. For a quick
first view, the gateway can send a JPEG at a quarter of the overview's
width and height. **Auto** adds detail when images arrive fast enough
and reduces it if delivery slows. Choose **Original** to use the local
stream quality. Use **1:1** for fine detail. Neither
choice changes recorded pixels.

Only whole 8-bit grayscale PNG overviews can be reduced. The original
packet must fit in 4 MiB and its images must total at most 4,194,304
decoded pixels across all cameras. Existing JPEGs, RGB overlays,
inspection and focus views keep their original quality.

#### Reconnect or stop sharing

Live retries after a connection loss and falls back to HTTPS requests
when the WebSocket stream is unavailable. Check the image age and wait for
fresh images. After a lost settings reply, [check the current revision](#tune-cameras-in-live)
before trying again. A frozen page cannot tell you whether recording stopped.

A disconnect leaves control with the operator's tab. Accepted operations
can still finish. New recordings stay paused while settings are unlocked.
To resume locally, open Live on the recorder computer and choose **Settings**
then **Take over**. If no tab has control, choose **Take control**. Wait
for any operation to finish and review the revision, camera state and
shared draft. If still unlocked, follow the [tuning steps](#tune-cameras-in-live)
to restore the applied view if needed and apply or discard pending changes.
With **Verified** cameras, choose **Lock**. Wait for **Locked** and the
terminal's **Ready for a Recording Trigger** before requesting a recording.

Press **Ctrl+C** in the **gateway terminal** to disconnect remote browsers.
The local server continues. The gateway also exits if the local server is
replaced or stays unreachable. After a restart, check the local URL and
start a new gateway for that server. Reload the page and sign in again.
Use fresh code files to retire old codes.

### Focus a lens in low light

1. Select the camera, open **Focus** and enable **Measure**. Choose a detail
   at the subject distance. Click outside the box to centre it there, or
   drag the box. Drag a corner to resize it.
   The arrow keys move the selected box. Hold Shift to resize instead.
2. Keep the scene, exposure, gain and light steady. The meter uses the
   original sensor values in the centre of the selection, up to 512 × 512
   pixels. The magnifier shows the centre of that area at 1×, 2× or 4×,
   even in Fit.
   A reduced preview can miss fine detail.
3. Turn the lens slowly through the sharpest point and a little beyond.
   The graph shows ten seconds of readings. The dashed line marks the best
   stable score since reset. A percentage appears only after a sustained
   rise and fall. Turn back towards 100% and check the magnifier. That
   percentage compares this detail with its best reading in this scene.
4. Choose **Reset peak** after moving the subject or changing the light.
   If no score appears, try a more textured target, increase the light or
   avoid clipped highlights. The view and meter can skip frames while the
   recorder is busy. Check the sample age before adjusting the lens.

For a visual cross-check, enable **Focus Peaking** in Live's **Display**
panel or the Player adjustments. Start with **Auto** sensitivity. Choose
**High** for faint detail or **Low** if noise is highlighted. Compare the
overlay with **Edges only**. Hold P to hide peaking temporarily in this
tab. In Live this affects the selected camera. The magnifier always shows
the detail without peaking. Clipping takes priority. Peaking uses 8-bit
display samples before contrast adjustments. Use **1:1** to judge fine
detail. Display choices leave the focus score and recorded pixels unchanged.

## Tune cameras in Live

**Unlock settings** pauses new recordings. Frame Triggers can continue.
With `hardware.frame_trigger_output_enabled = true`, Front GPO0 carries those
pulses. Before tuning, make sure connected equipment can tolerate pulses
stopping, restarting or changing rate. Full-sensor preview can lower the rate.

Open **Settings** and choose **Take control**. To hand control to another
tab, stage or undo local edits, choose **Release control** and let that tab
claim it. **Take over** transfers control directly. Check the current draft
and camera state after a handover.

While one tab has control, the other operator tabs follow its camera
selection, zoom and pan. With no controlling tab, any operator tab can
adjust the shared view. [Read-only viewers](#share-over-https) keep their
own framing. **Display** adjustments, the **Focus** region and **Low
bandwidth** are shared by all Live pages and leave recordings unchanged.

1. Choose **Unlock settings**. New Recording Triggers are refused while
   accepted recordings finish. Wait for **Unlocked**. Closing the panel or
   releasing control leaves recording paused.
2. Edit the frame rate, recording window or selected camera's settings.
   **Stage edits** moves local changes into the shared draft. **Undo local
   edits** drops changes in this tab. **Discard draft** returns the draft to
   the applied values.
3. To frame a readout region (ROI), stage or undo local edits. Apply or
   undo any axis reversal. Choose **Fit** and wait for a fresh image with
   verified settings. Choose **Show full sensor** to restart the cameras
   for framing. Wait for the selected camera's full
   image, then drag the region or enter sensor pixels. Stage or undo local
   edits and choose **Restore applied view** before applying or locking.
   The draft survives the restore. Preview images never enter recordings.
4. Choose **Apply** to test the draft on the cameras. Check **Last Apply**,
   the revision and any rounded values. A suggested change updates the draft.
   Apply it to check the new limits. For example, a shorter exposure can
   reveal that the connection is too slow for the chosen rate.
   On refusal the recorder may restore the previous settings. Check for
   **Verified** before relying on them.
   If **Unverified**, resolve the problem and apply again or stop the session.
5. To update the session file, choose **Save** and check the file status.
   Apply alone leaves the file unchanged. **Reload** reads tunable values
   from the file into the draft. Review them before applying. Save and Reload
   require an unlocked session with no pending edits. **Export** downloads
   the applied settings as `tuned-session.toml`, even with a pending draft.
6. With verified cameras and no pending edits, choose **Lock**. Wait for
   fresh pre-trigger images, **Locked** and the terminal's **Ready for a
   Recording Trigger** before requesting a recording.

If a reply is lost, **Retry identical request** resends the same operation
with its original ID. Check the revision and camera state before making
further changes. If another tab changed the settings, undo stale local
edits and review the current draft.

## Recover or stop

With `recording.auto_recovery` enabled, a recoverable acquisition fault pauses
new requests. Pending writes can continue. The recorder checks for safe
outputs before restarting acquisition and collecting a fresh pre-trigger
window. Tuning and recovery can both delay reopening the cameras. Wait for
readiness again. Recovery cannot restore missing frames.

Press **Ctrl+C** once to cancel recovery or finish the session. Let the recorder
finish accepted recordings and wait for the summary. During the final save,
another Ctrl+C asks for confirmation. To let saving finish, wait without
pressing Ctrl+C again. **Confirming abandons unfinished recordings and
fails the command.** To confirm, wait for the prompt and let at least
one second pass since the last Ctrl+C before pressing it again.

**If outputs may still be on**, treat the Frame Trigger on Front GPO0 and the
acknowledgement on Front GPO1 as potentially active. Switch off what they
control. Let any active recorder or search finish, resolve the fault and run
`cam-recorder list` until it succeeds without the warning. Check the session
again before recording.

## Find and verify the data

Look under `recording.directory`. A relative path starts at the session file's
directory. The run directory holds `runtime.jsonl`, `effective-session.toml`
and the recording files. A routine stop can remove an unused run directory.

After shutdown, compare the **accepted** and **saved valid** counts in the
summary. Keep `.incomplete.h5` files. Run `cam-recorder inspect` on the
run directory and check each request's state. A later fault in the session
log can cast doubt on an apparently valid file. Inspect individual files
for details. See [recordings](recordings.md) for how to interpret both reports.

## Simulate a recording session offline

Use `cam-recorder debug simulate` to compare writer settings with no
camera program, device or terminal. The command uses the recorder's
history, trigger decisions, writers, verification and file publication.
Allow space for real output files. Choose a **new directory** under an
existing parent for each trial. The simulator ignores the configured
recording directory.

To replay an existing run, point to the directory containing
`effective-session.toml`, `runtime.jsonl` and the finished recordings.

```sh
cam-recorder debug simulate --session run/ --output trial-one --writers 1 --capacity 4
cam-recorder debug simulate --session run/ --output trial-two --writers 2 --capacity 4
```

The simulator reads the current recorder formats. It looks only in that
directory, skips unfinished names and uses the player's filename order.
Use `--config` to replace the settings or repeat `--source` to replace
the image selection in command-line order. Use `--runtime` to replace
the log, or `--triggers-ms` to supply a schedule instead.

To build a trial from individual files or generate synthetic images,
omit `--session` and pass a session TOML.

```sh
cam-recorder debug simulate --config session.toml --output trial-three \
  --source take1.h5 --source take2.h5 --triggers-ms 0,3500,7000 --json
cam-recorder debug simulate --config session.toml --output synthetic
```

- Without source files the simulator generates images. Source clips must
  be complete, published and valid. Use one to four consecutive camera
  slots starting at camera 1, with matching camera identities and frame
  rate across files. The simulator accepts up to 256 clips with Mono8
  images of equal size, up to 2448 by 2048 in multiples of four.
- The configured frame rate drives a repeating sequence of synchronized
  image groups, including the time between requests. The simulator preloads
  up to 10 GiB of decoded images. Larger sets use a centered sample from
  each clip. Check `input.selection` for the start, selected group count
  and available groups per clip. The loop cannot reconstruct unsaved images.
- A log schedules every request, including refusals, relative to the first
  detection. Explicit offsets start at arming. Without a schedule, the
  simulator requests one recording at arming. Up to 4096 requests can
  span one hour. The simulator makes fresh decisions and keeps acquiring
  through the last write. Ctrl+C stops new requests and drains accepted work.
- Simulated cameras use new identities and timestamps. Requests follow the
  keyboard route. No external trigger, acknowledgement signal or physical
  link is tested. Preview follows the settings with live editing disabled.

Use `--json` for one final report. Compare `saved_valid`, `refusals`
and each writer's `detection_to_release_ns` at the same request intervals.
A successful simulation can include refusals. Check for `writer_busy`
before increasing capacity. More slots cannot shorten post-trigger capture
or the time to refill history. Inspect the new run's
[recording timings](recordings.md#measure-recording-delays) for individual
stages. The report keeps only the latest delivery and preview samples.

## Read results in a script

Use `--json` instead of `--verbose`. The `list` and `check` commands each print
one document. During `record`, read JSON Lines continuously. A slow reader
can miss status messages. Check for a final `finished` or `error` event and
its `exit_code`. If that event is missing, the stream alone cannot establish
the outcome. Consult stderr and the run directory. `stderr_incomplete`
warns of missing recorder diagnostics.

A line with `details_omitted` has been shortened. Treat missing fields as
unknown. If `event_id_sha256` is present, `event_id` shows only the end of
the identity. Match the digest against the SHA-256 of the full `event_id`
string in `runtime.jsonl` (UTF-8 without quotes or newline). See how to
[trace a request](recordings.md#trace-a-recording-trigger) in the log.

| Exit code | Meaning for the recorder |
| --- | --- |
| 0 | Command succeeded. Inspect the recordings separately. |
| 1 | Operation failed, resources unavailable or recording invalid or incomplete. |
| 2 | Invalid arguments or session configuration. |
| 3 | Discovery failed or hardware unavailable. |
| 130 | Interrupted before the command could do its work. |
