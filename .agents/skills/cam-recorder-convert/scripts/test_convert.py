import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from convert import run, settings, requests, publish
from test_convert_h5 import synthetic


class TestRun(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "source"
        self.source.mkdir()
        self.dest = self.root / "new"
        self.clip = self.source / "take.h5"
        synthetic(self.clip)
        self.toml = self.source / "effective-session.toml"
        self.toml.write_text('schema_version=2\n[recording]\nboost_mode=4\n')
        self.log = self.source / "runtime.jsonl"
        self.log.write_text('{"event":"request","detected_ns":1100000,"decision":"writer_busy"}\n'
                            '{"event":"request","detected_ns":1,"decision":"accepted"}\n')

    def test_schedule_and_renamed_key_are_derived_without_changing_originals(self):
        before = {p: p.read_bytes() for p in self.source.iterdir()}
        with patch("convert.inspect", return_value=[]):
            run(self.source, self.dest, "unused")
        self.assertEqual((self.dest / "triggers-ms.txt").read_text(), "0,1\n")
        self.assertFalse((self.dest / self.log.name).exists())
        self.assertIn("recording_capacity=4", (self.dest / self.toml.name).read_text())
        self.assertEqual({p: p.read_bytes() for p in self.source.iterdir()}, before)
        self.assertEqual(0, os.stat(self.dest).st_mode & 0o077)

    def test_no_publication_on_failed_inspection(self):
        with self.assertRaises((ValueError, FileNotFoundError)):
            run(self.clip, self.dest, "/nonexistent/recorder")
        self.assertFalse(self.dest.exists())

    def test_no_overwrite_even_if_an_empty_directory_appears(self):
        self.dest.mkdir()
        with self.assertRaises(ValueError):
            run(self.clip, self.dest, "unused")
        staging = self.root / "staging"
        staging.mkdir()
        with self.assertRaises(FileExistsError):
            publish(staging, self.dest)
        self.assertTrue(staging.exists())

    def test_no_ambiguity(self):
        self.toml.write_text(self.toml.read_text() + 'recording_capacity=3\n')
        with self.assertRaises(ValueError):
            settings(self.toml)
        self.log.write_text('{"event":"request","detected_ns":0,"detected_ns":2}\n')
        with self.assertRaises(ValueError):
            requests(self.log)
        with self.assertRaises(ValueError):
            run(self.source, self.source / "nested", "unused")
        with self.assertRaisesRegex(ValueError, "outside"):
            run(self.clip, self.source / "nested", "unused")
