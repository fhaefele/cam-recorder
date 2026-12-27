# /// script
# requires-python = ">=3.12"
# dependencies = ["h5py==3.16.0", "numpy==2.5.1"]
# ///
"""Writes the recordings of this directory with the HDF5 C library.

    uv run make_fixtures.py

The reader is tested against files that no code of this repository wrote. Every
value differs per camera, frame, row and column. A sample is

    (1 + camera) * 616 + frame * 131 + row * 17 + column * 3

modulo the number of values of the pixel format, with everything counted from 0.
"""

import hashlib
import json
from pathlib import Path

import h5py
import numpy as np

RATE_HZ = 100
PERIOD_NS = 10_000_000
STORED_TYPE = {8: "u1", 12: "<u2"}
CAMERAS = (
    # slot, hardware ID, bits, rows, columns, orientation, first frame ID
    (1, "SYN-A", 8, 5, 7, 0, 1000),
    (3, "SYN-C", 12, 300, 4, 270, 2000),
)
DARK_CAMERAS = (
    (1, "SYN-A", 12, 2, 3, 0, 41),
    (2, "SYN-B", 12, 2, 3, 0, 91),
)


def text(value):
    return np.bytes_(value.encode())


def texts(values):
    encoded = [value.encode() for value in values]
    width = max(map(len, encoded), default=1)
    return np.array(encoded, dtype=h5py.string_dtype("utf-8", max(width, 1)))


def dictionary(group, name, values):
    entries = list(dict.fromkeys(values))
    packed = b"".join(len(e.encode()).to_bytes(4, "little") + e.encode() for e in entries)
    group[name] = np.array([entries.index(value) for value in values], "<u4")
    group[name + "_dictionary"] = np.frombuffer(packed, "u1")


def pixels(camera, frame, rows, columns, bits):
    row, column = np.mgrid[:rows, :columns]
    return ((1 + camera) * 616 + frame * 131 + row * 17 + column * 3) % (1 << bits)


def dark(camera, frame, rows, columns, bits):
    """So low that the bytes of a sample in the other order also make 12 bits."""
    return pixels(camera, frame, rows, columns, bits) % 15 + 1


def configuration(pre, post):
    session = {
        "schema_version": 2,
        "hardware": {"applet": "Acq_QuadCXP12Area", "board_serial": "SYN-BOARD", "frame_rate_hz": 100.0},
        "recording": {"pre_trigger_frames": pre, "post_trigger_frames": post},
    }
    for slot, identity, _, rows, columns, orientation, _ in CAMERAS:
        session[f"camera{slot}"] = {
            "hardware_id": identity,
            "orientation_degrees": orientation,
            "roi": [16, 8, columns, rows],
        }
    return json.dumps(session, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def full_header(parent, name):
    """A group whose header has every optional field: times, limits and the order of its attributes."""
    properties = h5py.h5p.create(h5py.h5p.GROUP_CREATE)
    properties.set_obj_track_times(True)
    properties.set_attr_phase_change(9, 5)
    order = h5py.h5p.CRT_ORDER_TRACKED | h5py.h5p.CRT_ORDER_INDEXED
    properties.set_attr_creation_order(order)
    properties.set_link_creation_order(order)
    return h5py.Group(h5py.h5g.create(parent.id, name.encode(), gcpl=properties))


def write(path, pre=2, post=3, kept=5, dropped=None, libver="earliest", ordered=False, bare=False):
    """`dropped` is the camera index and position of a frame that the transport reported as lost.

    The Python recorder writes the earliest version of HDF5. The latest one stores groups, headers and the
    index of the chunks in another way. `ordered` files also store in which order everything was created.
    A `bare` recording has dark images and nothing that says anything about them a second time: no
    observations, trigger, applied settings or counters."""
    cameras, sample = (DARK_CAMERAS, dark) if bare else (CAMERAS, pixels)
    h5py.get_config().track_order = ordered
    complete = kept == pre + post
    with h5py.File(path, "w", libver=libver) as file:
        video = file.create_group("Video")
        video.attrs["source"] = text("cam-recorder")
        video.attrs["cam_recorder_schema_version"] = 4

        recording = video.create_group("recording")
        cause = "" if complete else "stopped by the operator"
        recording.attrs["completion_state"] = text("complete" if complete else "incomplete")
        recording.attrs["trigger_timestamp_ns"] = 7_015_000_000
        recording.attrs["valid"] = complete and dropped is None
        recording.attrs["capture_complete"] = complete
        recording.attrs["failure_cause"] = text(cause)
        losses, evidence = [cause] if cause else [], []
        if dropped is not None:
            camera, position = dropped
            identity, first = CAMERAS[camera][1], CAMERAS[camera][6]
            evidence.append(json.dumps({
                "kind": "dropped_frame", "source": "framegrabber_sdk", "camera_id": identity,
                "expected_position": position, "frame_id": first + position, "reported_by_transport": True,
            }, sort_keys=True))
            losses.append(f"kind=dropped_frame; source=framegrabber_sdk; camera={identity}; "
                          f"expected_position={position}; frame_id={first + position}; reported_by_transport=True")
        recording["losses"] = texts(losses)
        recording["evidence"] = texts(evidence)

        settings = recording.create_group("configuration")
        settings.attrs["fps"] = float(RATE_HZ)
        settings.attrs["pre_trigger_frames"] = pre
        settings.attrs["post_trigger_frames"] = post
        if not bare:
            settings.attrs["configuration_revision"] = 6
            applied = configuration(pre, post)
            for prefix, value in (("resolved", applied), ("requested", applied.replace("100.0", "100.5"))):
                digest = "configuration_sha256" if prefix == "resolved" else "requested_configuration_sha256"
                settings.attrs[f"{prefix}_configuration_json"] = text(value)
                settings.attrs[digest] = text(hashlib.sha256(value.encode()).hexdigest())
            settings["effective-session.toml"] = text('schema_version = 2\n# måling\n[camera1]\nhardware_id = "SYN-A"\n')

            trigger = recording.create_group("recording_trigger")
            for name, value in {
                "event_id": "/synthetic/clip.h5", "request_source": "keyboard", "configured_input": "Ctrl+R",
                "decision": "accepted", "acknowledgement_route_startup_json": '{"line":"GPO1"}',
                "acknowledgement_failure": "",
            }.items():
                trigger.attrs[name] = text(value)
            trigger.attrs["acknowledgement_route_startup_validated"] = True
            for index, name in enumerate((
                "request_detected_ns", "decision_timestamp_ns", "boundary_committed_ns", "acknowledgement_high_started_ns",
                "acknowledgement_high_completed_ns", "acknowledgement_low_started_ns", "acknowledgement_low_completed_ns",
            )):
                trigger.attrs[name] = 7_015_000_100 + index
            trigger["boundary_camera_id"] = texts([camera[1] for camera in CAMERAS])
            trigger["boundary_frame_id"] = np.array([camera[6] + pre - 1 for camera in CAMERAS], "<u8")

        rejected = recording.create_group("rejected_triggers")
        rejected.attrs["omitted_count"] = 0
        rejected.attrs["limit"] = text("")
        rejected["timestamp_ns"] = np.array([6_000_000_000, 6_000_000_500], "<i8")
        rejected["decision_timestamp_ns"] = np.array([6_000_000_100, -1], "<i8")
        rejected["reason"] = texts(["not_armed", "writer_busy"])
        rejected["source"] = texts(["keyboard", "front-gpi0"])
        dictionary(rejected, "configured_input", ["Ctrl+R", "rising"])
        dictionary(rejected, "acknowledgement_route_startup_json", ['{"line":"GPO1"}', ""])
        rejected["acknowledgement_route_startup_validated"] = np.array([True, False])

        for index, (slot, identity, bits, rows, columns, _, first) in enumerate(cameras):
            create_group = full_header if ordered else h5py.Group.create_group
            camera = create_group(video, f"Camera_{slot}")
            camera.attrs["id"] = text(identity)
            observed, source = (0, "unknown") if bare else (kept, "sdk-dma-number")
            accepted = np.array([dropped != (index, position) for position in range(kept)], bool)
            stored = np.flatnonzero(accepted)
            images = camera.create_dataset(
                "images", (len(stored), rows, columns), STORED_TYPE[bits], chunks=(1, min(256, rows), columns),
                compression="gzip", compression_opts=4, shuffle=True, fletcher32=True,
            )
            for row, frame in enumerate(stored):
                images[row] = sample(index, frame, rows, columns, bits)

            attributes = camera.create_group("settings").attrs
            attributes["roi"] = np.array([16, 8, columns, rows], "<i8")
            attributes["image_shape"] = np.array([rows, columns], "<i8")
            attributes["pixel_format"] = text(f"Mono{bits}")
            attributes["bit_depth"] = bits
            for name, value in (("exposure_time_us", 1000.0 + index), ("gain_db", 1.5), ("black_level", 0.25), ("gamma", 1.0)):
                attributes[name] = value
            attributes["reverse_horizontal"] = index == 1
            attributes["reverse_vertical"] = False

            attributes = camera.create_group("timing").attrs
            for name in ("frame_id_gaps", "nonmonotonic_timestamps", "drift_ns", "stall_count"):
                attributes[name] = 0
            attributes["observed_frames"] = observed
            attributes["longest_interval_ns"] = PERIOD_NS
            attributes["clock_source"] = text("sdk-dma-transfer")
            for name, value in (("configured_rate_hz", 100.0), ("interval_stddev_ns", 0.0), ("drift_ppm", 0.0)):
                attributes[name] = value
            attributes["sustained_drift"] = False

            if not bare:
                attributes = camera.create_group("accounting").attrs
                attributes["source"] = text("framegrabber_sdk")
                for name, value in {
                    "accepted_frames": len(stored), "transport_events": kept - len(stored),
                    "camera_dropped_frame_count": kept - len(stored), "camera_frame_corrupt_count": 0,
                    "incomplete_frame_count": 0, "expected_input_pulses": kept, "generated_camera_triggers": kept,
                    "trigger_count_tolerance": 0,
                }.items():
                    attributes[name] = value

            seen = camera.create_group("observations")
            received = 7_000_000_000 + np.arange(kept, dtype="<i8") * PERIOD_NS + index * 300
            ticks = received.astype("<u8") + 40
            seen["frame_id"] = first + np.arange(observed, dtype="<u8")
            seen["frame_id"].attrs["source"] = text(source)
            seen["frame_id_available"] = np.ones(observed, bool)
            seen["timestamp_ns"] = received[:observed]
            seen["received_timestamp_ns"] = received[:observed] + 5
            seen["device_timestamp_ns"] = ticks[:observed]
            seen["device_timestamp_available"] = np.ones(observed, bool)
            seen["raw_ticks"] = ticks[:observed]
            seen["raw_ticks_available"] = np.ones(observed, bool)
            seen["tick_frequency_hz"] = np.full(observed, 1e9, "<f8")
            dictionary(seen, "status", ["accepted" if good else "dropped" for good in accepted[:observed]])
            dictionary(seen, "source", ["framegrabber_sdk"] * observed)
            dictionary(seen, "clock_source", ["host-monotonic"] * observed)
            dictionary(seen, "device_clock_source", ["sdk-dma-transfer"] * observed)
            dictionary(seen, "device_clock_reason", ["synthetic"] * observed)
            if accepted.all() and observed:
                camera["frame_id"] = seen["frame_id"]
                camera["timestamp_ns"] = seen["timestamp_ns"]
            else:
                camera["frame_id"] = first + stored.astype("<u8")
                camera["frame_id"].attrs["source"] = text(source)
                camera["timestamp_ns"] = received[accepted]


if __name__ == "__main__":
    here = Path(__file__).parent
    write(here / "valid.h5")
    write(here / "valid-latest.h5", libver="latest")
    write(here / "valid-ordered.h5", libver="latest", ordered=True)
    write(here / "dropped-frame.h5", dropped=(1, 3))
    write(here / "unfinished.incomplete.h5", kept=3)
    write(here / "bare.h5", pre=1, post=2, kept=3, bare=True)
