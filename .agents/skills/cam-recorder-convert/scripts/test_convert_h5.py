"""Small invented recordings for the offline conversion skill."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import h5py
import numpy as np

import convert_h5


def synthetic(path: Path, *, empty=False):
    """Two cameras, three frames, a padded last strip and optional rejections."""
    with h5py.File(path, "x") as clip:
        video = clip.create_group("Video")
        video.attrs.update(source=np.bytes_("cam-recorder"), cam_recorder_schema_version=1)
        recording = video.create_group("recording")
        recording.attrs.update(
            valid=True,
            capture_complete=True,
            trigger_timestamp_ns=12345,
            completion_state=np.bytes_("complete"),
            trigger_frame_index=1,
            failure_cause=np.bytes_(""),
        )
        for key in ("losses", "evidence"):
            recording[key] = np.empty(0, "S1")
        config = recording.create_group("configuration")
        applied = {
            "schema_version": 2,
            **{
                f"camera{i}": {"hardware_id": f"test-{i}", "orientation_degrees": 0} for i in [1, 2]
            },
        }
        encoded = json.dumps(applied).encode()
        config.attrs.update(
            fps=100.0,
            pre_trigger_frames=1,
            post_trigger_frames=2,
            resolved_configuration_json=np.bytes_(encoded),
            configuration_sha256=np.bytes_(hashlib.sha256(encoded).hexdigest()),
        )
        config["effective-session.toml"] = np.bytes_("schema_version = 2\n")
        rejection = recording.create_group("rejected_triggers")
        n = 0 if empty else 3
        rejection["timestamp_ns"] = np.arange(n, dtype="i8")
        rejection["decision_timestamp_ns"] = np.arange(n, dtype="i8") + 10
        rejection["source"] = np.array([b"keyboard"] * n, "S8")
        rejection["reason"] = np.array([b"writer_busy"] * n, "S11")
        rejection["configured_input"] = np.array(["å".encode(), b"", "å".encode()][:n], "S2")
        rejection["acknowledgement_route_startup_json"] = np.array([b"{}"] * n, "S2")
        rejection["acknowledgement_route_startup_validated"] = np.zeros(n, bool)
        for i in (1, 2):
            camera = video.create_group(f"Camera_{i}")
            camera.attrs.update(
                id=np.bytes_(f"test-{i}"),
                expected_observations=3,
                pre_trigger_observations=1,
                post_trigger_observations=2,
                available_frames=3,
            )
            settings = camera.create_group("settings")
            settings.attrs.update(
                pixel_format=np.bytes_("Mono8"),
                bit_depth=8,
                roi=[0, 0, 8, 257],
                image_shape=[257, 8],
                gain_db=0.0,
                gamma=1.0,
                black_level=0.0,
                exposure_time_us=50.0,
                reverse_horizontal=False,
                reverse_vertical=False,
            )
            timing = camera.create_group("timing")
            timing.attrs.update(
                observed_frames=3,
                configured_rate_hz=100.0,
                drift_ppm=0.0,
                clock_source=np.bytes_("host-monotonic"),
                frame_id_gaps=0,
                nonmonotonic_timestamps=0,
                stall_count=0,
                longest_interval_ns=10_000_000,
                drift_ns=0,
                interval_stddev_ns=0.0,
                sustained_drift=False,
            )
            frames = (np.arange(3 * 257 * 8).reshape(3, 257, 8) * 7 + i).astype("u1")
            camera.create_dataset(
                "images",
                data=frames,
                chunks=(1, 256, 8),
                compression="gzip",
                compression_opts=4,
                shuffle=True,
                fletcher32=True,
            )
            camera["frame_id"] = np.arange(3, dtype="u8") + 100 * i
            camera["frame_id"].attrs["source"] = np.bytes_("gentl-delivery-counter")
            times = np.arange(3, dtype="i8") * 10_000_000 + i
            camera["timestamp_ns"] = times
            obs = camera.create_group("observations")
            obs["frame_id"] = camera["frame_id"][:].astype("i8")
            obs["timestamp_ns"] = times
            obs["received_timestamp_ns"] = times
            for key in ("device_timestamp_ns", "raw_ticks"):
                obs[key] = np.zeros(3, "u8")
            for key in ("device_timestamp_available", "raw_ticks_available"):
                obs[key] = np.zeros(3, bool)
            obs["tick_frequency_hz"] = np.full(3, np.nan)
            for key, text in {
                "status": b"accepted",
                "source": b"cxp_framegrabber",
                "clock_source": b"host-monotonic",
                "device_clock_source": b"",
                "device_clock_reason": b"unused",
            }.items():
                obs[key] = np.array([text] * 3)


class SignificantBits(unittest.TestCase):
    def test_right_aligned_pixels(self):
        for bits in (10, 12):
            with self.subTest(bits=bits), tempfile.TemporaryDirectory() as work:
                source = Path(work) / "clip.h5"
                synthetic(source)
                with h5py.File(source, "r+") as data:
                    for i in [1, 2]:
                        camera = data[f"Video/Camera_{i}"]
                        camera["settings"].attrs.update(
                            bit_depth=bits, pixel_format=np.bytes_(f"Mono{bits}")
                        )
                        shape = camera["images"].shape
                        del camera["images"]
                        camera.create_dataset(
                            "images", data=np.full(shape, (1 << bits) - 1, dtype="<u2"),
                            chunks=(1, 256, 8), compression="gzip", shuffle=True, fletcher32=True,
                        )
                convert_h5.convert(source, Path(work) / "ok.h5")
                with h5py.File(source, "r+") as data:
                    data["Video/Camera_2/images"][-1, -1, -1] = 1 << bits
                with self.assertRaisesRegex(ValueError, "bit depth"):
                    convert_h5.convert(source, Path(work) / "bad.h5")


class Conversion(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.old = Path(directory.name) / "old.h5"
        self.new = self.old.with_name("new.h5")
        synthetic(self.old)

    def test_round_trip(self):
        original = self.old.read_bytes()
        convert_h5.convert(self.old, self.new)
        self.assertEqual(self.old.read_bytes(), original)
        with h5py.File(self.old) as source, h5py.File(self.new) as target:
            video = target["Video"]
            self.assertEqual(video.attrs["cam_recorder_schema_version"], 4)
            self.assertNotIn("trigger_frame_index", video["recording"].attrs)
            rejected = video["recording/rejected_triggers"]
            self.assertEqual(rejected.attrs["omitted_count"], 0)
            self.assertEqual(rejected.attrs["limit"], b"")
            self.assertEqual(rejected["configured_input"][:].tolist(), [0, 1, 0])
            self.assertEqual(
                rejected["configured_input_dictionary"][:].tobytes(), b"\x02\0\0\0\xc3\xa5\0\0\0\0"
            )
            for i in (1, 2):
                camera = video[f"Camera_{i}"]
                self.assertNotIn("available_frames", camera.attrs)
                old = source[camera.name]
                np.testing.assert_array_equal(camera["images"][:], old["images"][:])
                obs = camera["observations"]
                self.assertTrue(obs["frame_id_available"][:].all())
                self.assertEqual(obs["frame_id"].dtype, np.dtype("<u8"))
                for key in ("frame_id", "timestamp_ns"):
                    self.assertEqual(camera[key].id, obs[key].id)
                    np.testing.assert_array_equal(obs[key][:], old["observations/" + key][:])
                self.assertTrue(np.isnan(obs["tick_frequency_hz"][:]).all())

    def test_empty_rejections(self):
        other = self.old.with_name("empty.h5")
        synthetic(other, empty=True)
        convert_h5.convert(other, self.new)
        with h5py.File(self.new) as file:
            group = file["Video/recording/rejected_triggers"]
            self.assertEqual(group["configured_input_dictionary"].shape, (0,))

    def test_refuses_overwrite_including_source(self):
        self.new.write_bytes(b"untouched")
        for path in (self.old, self.new):
            original = path.read_bytes()
            with self.assertRaises(FileExistsError):
                convert_h5.convert(self.old, path)
            self.assertEqual(path.read_bytes(), original)

    def test_refuses_missing_or_contradictory_evidence(self):
        for index, change in enumerate(
            (
                lambda v: v.attrs.modify("cam_recorder_schema_version", 4),
                lambda v: v["recording"].attrs.modify("valid", False),
                lambda v: v["recording"].attrs.modify("capture_complete", False),
                lambda v: v["recording"].attrs.modify("trigger_frame_index", 2),
                lambda v: v["Camera_1"].attrs.modify("available_frames", 2),
                lambda v: v["Camera_1/observations/frame_id"].__setitem__(1, -1),
                lambda v: v["Camera_1/observations/frame_id"].__setitem__(1, 999),
                lambda v: v["Camera_1/observations/timestamp_ns"].__setitem__(1, 3),
                lambda v: v["Camera_1/observations/status"].__setitem__(0, b"lost"),
                lambda v: v.__setitem__("alias", v["Camera_1"]),
                lambda v: v.__setitem__("external", h5py.ExternalLink("other.h5", "/")),
            )
        ):
            with self.subTest(case=index):
                source = self.old.with_name(f"bad-{index}.h5")
                synthetic(source)
                with h5py.File(source, "r+") as clip:
                    change(clip["Video"])
                with self.assertRaises(ValueError):
                    convert_h5.convert(source, self.new)
                self.assertFalse(self.new.exists())

    def test_bad_source_checksum_is_not_repaired(self):
        with h5py.File(self.old, "r+") as source:
            images = source["Video/Camera_1/images"]
            offset = (1, 0, 0)
            mask, data = images.id.read_direct_chunk(offset)
            images.id.write_direct_chunk(offset, data[:-1] + bytes([data[-1] ^ 1]), mask)
        with self.assertRaises(OSError):
            convert_h5.convert(self.old, self.new)

    def test_detects_changed_metadata_when_reopening_the_copy(self):
        write = convert_h5.write

        def changed(layout, output):
            write(layout, output)
            output["Video/Camera_2/observations/received_timestamp_ns"][0] = 77

        with (
            patch.object(convert_h5, "write", changed),
            self.assertRaisesRegex(ValueError, "metadata read-back mismatch"),
        ):
            convert_h5.convert(self.old, self.new)

    def test_detects_a_changed_pixel_when_reopening_the_copy(self):
        write = convert_h5.write

        def changed(layout, output):
            write(layout, output)
            output["Video/Camera_2/images"][2, 256, 0] = 99

        with (
            patch.object(convert_h5, "write", changed),
            self.assertRaisesRegex(ValueError, "image read-back mismatch"),
        ):
            convert_h5.convert(self.old, self.new)


if __name__ == "__main__":
    unittest.main()
