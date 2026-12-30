"""Convert trusted schema 1 recordings into a fresh private directory on Linux."""

import argparse
import ctypes
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib

from convert_h5 import convert, require


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def publish(staging, output):
    # A directory appearing after preflight must not be replaced, even if empty.
    libc = ctypes.CDLL(None, use_errno=True)
    rename = libc.renameat2
    rename.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
    rename.restype = ctypes.c_int
    if rename(-100, os.fsencode(staging), -100, os.fsencode(output), 1):
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err), output)
    sync_directory(output.parent)


def identity(path):
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode), "expected regular file without links")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def unique(pairs):
    row = dict(pairs)
    require(len(row) == len(pairs), "duplicate log field")
    return row


def requests(log):
    # Carry offsets, including refused requests. Never invent log envelopes or outcomes.
    require(log.stat().st_size <= 128 << 20, "runtime log exceeds 128 MiB")
    times = []
    with log.open("rb") as stream:
        while line := stream.readline(4 << 20):
            require(line.endswith(b"\n"), "oversized or truncated runtime event")
            event = json.loads(line, object_pairs_hook=unique)
            require(isinstance(event, dict) and isinstance(event.get("event"), str),
                    "missing event name")
            if event["event"] != "request":
                continue
            t = event["detected_ns"]
            require(type(t) is int and 0 <= t < 2**64, "invalid detection clock")
            times.append(t)
            require(len(times) <= 4096, "too many requests for one simulation")
    require(times, "the log has no requests")
    # Decisions may finish in a different order than detection.
    times.sort()
    return [t - times[0] for t in times]


def settings(path):
    require(path.stat().st_size <= 1 << 20, "oversized configuration")
    raw = path.read_text(encoding="utf-8")
    config = tomllib.loads(raw)
    require(config.get("schema_version") == 2, "expected session schema 2")
    recording = config["recording"]
    if "boost_mode" in recording:
        require("recording_capacity" not in recording and type(recording["boost_mode"]) is int,
                "ambiguous recording capacity")
        recording["recording_capacity"] = recording.pop("boost_mode")
        # Only rewrite an unambiguous single plain key. Prove the parsed result.
        import re
        raw, n = re.subn(r"(?m)^([ \t]*)boost_mode([ \t]*=)", r"\1recording_capacity\2", raw)
        require(n == 1 and tomllib.loads(raw) == config, "could not rename boost_mode safely")
    return raw


def save(path, text):
    with path.open("x", encoding="utf-8") as file:
        file.write(text)
        file.flush()
        os.fsync(file.fileno())


def inspect(recorder, path):
    result = subprocess.run([recorder, "inspect", path, "--json"], stdin=subprocess.DEVNULL,
                            capture_output=True, check=False)
    doc = json.loads(result.stdout)
    recording = doc.get("recording") or {}
    require(result.returncode == 0 and doc["errors"] == [] and doc["published"] is True
            and doc["camera_list_complete"] is True and recording.get("valid") is True
            and recording.get("capture_complete") is True,
            f"Rust inspect did not confirm the converted clip: {doc.get('errors', [])[:3]}")
    return doc["warnings"]


def run(source, output, recorder):
    require(not source.is_symlink(), "do not convert a link")
    source = source.resolve(strict=True)
    output = output.parent.resolve(strict=True) / output.name
    require(not os.path.lexists(output), "output must be a new directory")
    folder = source.is_dir()
    if folder:
        require(not output.is_relative_to(source), "keep the output outside the original run")
        clips = sorted(p for p in source.iterdir() if p.suffix.lower() in {".h5", ".hdf5"})
        config = source / "effective-session.toml"
        log = source / "runtime.jsonl"
        extras = [p for p in (config, log) if os.path.lexists(p)]
    else:
        if any(os.path.lexists(source.parent / name)
               for name in ("effective-session.toml", "runtime.jsonl")):
            require(not output.is_relative_to(source.parent),
                    "keep the output outside the original run")
        clips, extras = [source], []
    require(clips and all(p.suffix.lower() in {".h5", ".hdf5"}
                          and ".incomplete" not in p.stem.lower() for p in clips),
            "select a finished recording or a single run without incomplete files")
    states = {p: identity(p) for p in clips + extras}
    require(shutil.disk_usage(output.parent).free > sum(states[p][2] for p in clips) + (64 << 20),
            "insufficient space for verified copies")
    staging = Path(tempfile.mkdtemp(prefix=".converting-", dir=output.parent))
    print(f"Private staging directory {staging}", file=sys.stderr, flush=True)
    files = []
    if folder and config in extras:
        save(staging / "effective-session.toml", settings(config))
    if folder and log in extras:
        offsets = requests(log)
        save(staging / "request-offsets-ns.json", json.dumps(offsets) + "\n")
        save(staging / "triggers-ms.txt", ",".join(str((ns + 500_000) // 1_000_000)
                                                   for ns in offsets) + "\n")
    for i, original in enumerate(clips, 1):
        copy = staging / original.name
        convert(original, copy)
        warnings = inspect(recorder, copy)
        files.append({"file": copy.name, "bytes": copy.stat().st_size, "warnings": warnings})
        print(f"Verified clip {i}/{len(clips)}, {len(warnings)} warnings", flush=True)
    require(all(identity(p) == before for p, before in states.items()), "a source changed")
    if folder:
        require(sorted(p for p in source.iterdir() if p.suffix.lower() in {".h5", ".hdf5"}) == clips,
                "source recordings changed during conversion")
    save(staging / "conversion.json", json.dumps({"from_schema": 1, "to_schema": 4,
         "clips": files}, indent=2) + "\n")
    sync_directory(staging)
    publish(staging, output)
    print(f"Published {len(clips)} verified copies in {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="one clip or one finished run directory")
    parser.add_argument("--output", type=Path, required=True, help="new directory")
    parser.add_argument("--recorder", default="cam-recorder", help="Rust cam-recorder executable")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        run(args.source, args.output, args.recorder)
    except (OSError, ValueError, RuntimeError, KeyError, TypeError, AttributeError) as error:
        parser.exit(1, f"Conversion failed: {error}\n")


if __name__ == "__main__":
    main()
