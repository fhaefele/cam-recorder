# /// script
# requires-python = ">=3.12"
# dependencies = ["h5py==3.16.0", "numpy==2.5.1"]
# ///
"""Writes the recordings of this directory with the HDF5 C library.

    uv run make_run_fixtures.py

They are those of the reader's tests, but with one pixel format for both
cameras. No session can have two, and a run holds the settings of its session.
"""

import sys
from pathlib import Path

HERE = Path(__file__).parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(HERE.parents[2] / "recording/tests/data"))

import make_fixtures as reader  # noqa: E402

reader.CAMERAS = tuple((slot, identity, 12, *rest) for slot, identity, _, *rest in reader.CAMERAS)

if __name__ == "__main__":
    reader.write(HERE / "valid.h5")
    reader.write(HERE / "dropped-frame.h5", dropped=(1, 3))
    reader.write(HERE / "unfinished.incomplete.h5", kept=3)
