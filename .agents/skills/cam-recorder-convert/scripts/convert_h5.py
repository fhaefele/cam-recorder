"""Offline Video 1 to 4 conversion for trusted, complete cam-recorder clips.

Write only in a fresh staging directory. A failed operation may leave an
unverified output there. Run the current Rust inspect on every result before
publishing. No input metadata is inferred from filenames or another session.
"""

from __future__ import annotations

import math
import os
import re
import stat
from dataclasses import dataclass, field
from pathlib import Path

import h5py
import numpy as np


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


@dataclass
class Layout:
    """Hold bounded metadata in memory, leaving images on the source handle."""

    groups: list[str] = field(default_factory=list)
    attributes: dict[str, dict[str, np.ndarray]] = field(default_factory=dict)
    columns: dict[str, np.ndarray] = field(default_factory=dict)
    images: dict[str, h5py.Dataset] = field(default_factory=dict)
    links: dict[str, str] = field(default_factory=dict)


def inventory(source):
    layout = Layout()
    seen = set()
    budget = 64 << 20

    def metadata(value):
        nonlocal budget
        dtype = value.dtype
        require(dtype.kind in "Sbiuf" and value.shape is not None, "unsupported metadata")
        size = math.prod(value.shape) * dtype.itemsize
        require(size <= min(budget, 4 << 20), "oversized metadata")
        budget -= size
        if isinstance(value, h5py.Dataset):
            require(
                value.chunks is None and value.id.get_storage_size() == size,
                "missing or noncontiguous metadata",
            )
            return np.asarray(value[()], dtype=dtype)
        result = np.empty(value.shape, dtype=dtype)
        value.read(result)
        return result

    def visit(item):
        address = h5py.h5o.get_info(item.id).addr
        require(address not in seen and len(seen) < 2048, "alias, cycle or excessive objects")
        seen.add(address)
        path = item.name
        require(len(item.attrs) <= 128 and path.count("/") <= 8, "excessive structure")
        layout.attributes[path] = {k: metadata(item.attrs.get_id(k)) for k in item.attrs}
        if isinstance(item, h5py.Group):
            layout.groups.append(path)
            for name in item:
                require(
                    isinstance(item.get(name, getlink=True), h5py.HardLink),
                    "external or symbolic link",
                )
                visit(item[name])
            return
        require(
            isinstance(item, h5py.Dataset) and not item.is_virtual and not item.external,
            "unsupported object or external storage",
        )
        if re.fullmatch(r"/Video/Camera_[1-9][0-9]?/images", path):
            layout.images[path] = item
        else:
            layout.columns[path] = metadata(item)

    visit(source)
    return layout


def dictionary(layout, path):
    values = layout.columns[path]
    require(values.dtype.kind == "S", "expected fixed-width text")
    entries = {}
    codes = np.empty(values.size, dtype="<u4")
    packed = bytearray()
    for i, value in enumerate(values):
        text = bytes(value)
        text.decode("utf-8")
        require(b"\0" not in text, "embedded NUL in text")
        if text not in entries:
            entries[text] = len(entries)
            packed.extend(len(text).to_bytes(4, "little"))
            packed.extend(text)
        codes[i] = entries[text]
    if entries:
        require(max(1, max(map(len, entries))) == values.dtype.itemsize, "unexpected text padding")
    require(len(packed) <= 4 << 20, "oversized dictionary")
    layout.columns[path] = codes
    layout.columns[path + "_dictionary"] = np.frombuffer(packed, dtype="u1")


def rows(layout, group, expected):
    names = {path.rsplit("/", 1)[1] for path in layout.columns if path.rsplit("/", 1)[0] == group}
    require(names == set(expected), "unexpected or missing columns")
    count = layout.columns[group + "/" + expected[0]].shape
    require(len(count) == 1 and count[0] <= 100_000, "unsupported column size")
    for name in expected:
        require(layout.columns[group + "/" + name].shape == count, "different row counts")
    return count[0]


def check_images(images, frames):
    require(images.ndim == 3 and images.dtype in ("u1", "<u2"), "unsupported grayscale data")
    count, height, width = images.shape
    require(
        count == frames and 0 < height * width * images.dtype.itemsize <= 32 << 20,
        "wrong image count or dimensions",
    )
    require(images.chunks == (1, min(height, 256), width), "unsupported image strips")
    filters = images.id.get_create_plist()
    order = [filters.get_filter(i)[0] for i in range(filters.get_nfilters())]
    require(
        order == [h5py.h5z.FILTER_SHUFFLE, h5py.h5z.FILTER_DEFLATE, h5py.h5z.FILTER_FLETCHER32],
        "unsupported or unchecked image filters",
    )
    require(
        images.id.get_num_chunks() == frames * math.ceil(height / images.chunks[1]),
        "unwritten image strips",
    )


def integer(value):
    require(value.shape == () and value.dtype.kind == "i", "expected a signed integer")
    return value.item()


def upgrade(layout):
    video = layout.attributes["/Video"]
    version = "cam_recorder_schema_version"
    require(
        video["source"] == b"cam-recorder" and integer(video[version]) == 1,
        "expected Video schema 1",
    )
    video[version] = np.int64(4)
    root = "/Video/recording"
    recording = layout.attributes[root]
    require(
        recording["completion_state"] == b"complete" and recording["failure_cause"] == b"",
        "incomplete publication",
    )
    for key in ("capture_complete", "valid"):
        require(
            recording[key].dtype.kind == "b" and recording[key].item() is True,
            "capture is incomplete or invalid",
        )
    for key in ("losses", "evidence"):
        require(layout.columns[root + "/" + key].shape == (0,), "loss or failure evidence")
    config = layout.attributes[root + "/configuration"]
    pre, post = (integer(config[k + "_trigger_frames"]) for k in ("pre", "post"))
    frames = pre + post
    require(0 <= pre < frames <= 100_000, "invalid recording window")
    require(
        integer(recording.pop("trigger_frame_index")) == pre, "trigger position contradicts window"
    )

    rejected = root + "/rejected_triggers"
    text = ("configured_input", "acknowledgement_route_startup_json")
    rows(
        layout,
        rejected,
        (
            *text,
            "timestamp_ns",
            "decision_timestamp_ns",
            "reason",
            "source",
            "acknowledgement_route_startup_validated",
        ),
    )
    for name in text:
        dictionary(layout, rejected + "/" + name)
    # Schema 1 stored unbounded rejection history. Every row must fit, none is dropped.
    require(not layout.attributes[rejected], "unexpected rejection history attributes")
    layout.attributes[rejected] = {"omitted_count": np.int64(0), "limit": np.bytes_(b"")}

    cameras = {p for p in layout.groups if p.startswith("/Video/Camera_") and p.count("/") == 2}
    require(
        1 <= len(cameras) <= 16 and {p + "/images" for p in cameras} == set(layout.images),
        "missing camera images",
    )
    for camera in cameras:
        upgrade_camera(layout, camera, pre, post)


def upgrade_camera(layout, camera, pre, post):
    frames = pre + post
    check_images(layout.images[camera + "/images"], frames)
    counts = {
        "expected_observations": frames,
        "available_frames": frames,
        "pre_trigger_observations": pre,
        "post_trigger_observations": post,
    }
    for key, value in counts.items():
        require(
            integer(layout.attributes[camera].pop(key)) == value, "derived count contradicts window"
        )
    obs = camera + "/observations"
    text = ("status", "source", "clock_source", "device_clock_source", "device_clock_reason")
    count = rows(
        layout,
        obs,
        (
            *text,
            "frame_id",
            "timestamp_ns",
            "device_timestamp_ns",
            "device_timestamp_available",
            "raw_ticks",
            "raw_ticks_available",
            "tick_frequency_hz",
            "received_timestamp_ns",
        ),
    )
    require(
        count == frames and np.all(layout.columns[obs + "/status"] == b"accepted"),
        "missing or rejected observation",
    )
    for name in text:
        dictionary(layout, obs + "/" + name)
    for column in ("/frame_id", "/timestamp_ns"):
        observed = layout.columns.pop(obs + column)
        stored = layout.columns[camera + column]
        require(
            observed.dtype == "<i8" and not layout.attributes[obs + column],
            "unexpected observation column",
        )
        if column == "/frame_id":
            available = observed >= 0
            require(stored.dtype == "<u8" and available.all(), "missing frame ID")
            observed = observed.astype("<u8")
            layout.columns[obs + "/frame_id_available"] = available
            require(np.all(observed[1:] == observed[:-1] + 1), "frame ID gap")
            require(
                layout.attributes[camera + column].get("source") is not None,
                "missing frame ID provenance",
            )
        else:
            require(
                stored.dtype == "<i8" and np.all(observed[1:] > observed[:-1]),
                "nonincreasing timestamps",
            )
        require(np.array_equal(observed, stored), "observations disagree with images")
        layout.links[obs + column] = camera + column


def write(layout, target):
    for path in layout.groups:
        if path != "/":
            target.create_group(path)
    for path, data in layout.columns.items():
        target.create_dataset(path, data=data)
    for path, images in layout.images.items():
        copied = target.create_dataset(
            path,
            images.shape,
            images.dtype,
            chunks=images.chunks,
            shuffle=True,
            compression="gzip",
            compression_opts=images.compression_opts,
            fletcher32=True,
        )
        for region in images.iter_chunks():
            offset = tuple(axis.start for axis in region)
            mask, data = images.id.read_direct_chunk(offset)
            require(mask == 0, "image strip bypassed a filter")
            copied.id.write_direct_chunk(offset, data)
    for path, values in layout.attributes.items():
        for key, value in values.items():
            target[path].attrs.create(key, value)
    for path, original in layout.links.items():
        target[path] = target[original]


def same(expected, actual):
    expected = np.asarray(expected)
    require(
        expected.shape == actual.shape
        and expected.dtype == actual.dtype
        and expected.tobytes() == actual.tobytes(),
        "metadata read-back mismatch",
    )


def verify(layout, target):
    for path, values in layout.attributes.items():
        if path not in layout.links:
            attrs = target[path].attrs
            require(set(attrs) == set(values), "attribute list changed")
            for key, value in values.items():
                same(value, np.asarray(attrs[key], dtype=attrs.get_id(key).dtype))
    for path, expected in layout.columns.items():
        dataset = target[path]
        same(expected, np.asarray(dataset[()], dtype=dataset.dtype))
    for path, original in layout.links.items():
        require(target[path].id == target[original].id, "wrong shared frame evidence")
    for path, images in layout.images.items():
        copied = target[path]
        check_images(copied, len(images))
        require(
            images.shape == copied.shape
            and images.dtype == copied.dtype
            and images.compression_opts == copied.compression_opts,
            "image layout changed",
        )
        settings = layout.attributes[path.removesuffix("/images") + "/settings"]
        bits = integer(settings["bit_depth"])
        require(
            bits in (8, 10, 12)
            and settings["pixel_format"] == f"Mono{bits}".encode()
            and images.dtype == ("u1" if bits == 8 else "<u2"),
            "inconsistent pixel format",
        )
        # Normal reads decode gzip and validate Fletcher32 independently on both files.
        for index in range(len(images)):
            frame = images[index]
            if bits != 8:
                require(int(frame.max()) < 1 << bits, "sample exceeds declared bit depth")
            require(np.array_equal(frame, copied[index]), "image read-back mismatch")


def convert(source: Path, destination: Path) -> None:
    """Convert one trusted clip into a new file, leaving publication to the caller."""
    require(
        stat.S_ISREG(source.lstat().st_mode) and ".incomplete" not in source.stem.lower(),
        "expected a regular, published source file",
    )
    with source.open("rb") as original, h5py.File(original, "r") as clip:
        before = os.fstat(original.fileno())
        layout = inventory(clip)
        upgrade(layout)
        with destination.open("x+b") as output:
            with h5py.File(output, "w", libver="earliest") as target:
                write(layout, target)
            output.flush()
            os.fsync(output.fileno())
            with h5py.File(output, "r") as saved:
                verify(layout, saved)
            require(
                os.path.samestat(destination.lstat(), os.fstat(output.fileno())),
                "destination changed while converting",
            )
        after = source.lstat()
        require(
            os.path.samestat(before, after)
            and before.st_size == after.st_size
            and before.st_mtime_ns == after.st_mtime_ns
            and before.st_ctime_ns == after.st_ctime_ns,
            "source changed while converting",
        )
