"""Run with python3 -B scripts/test_ci.py, without fetching or building crates."""

import contextlib
import io
import itertools
import json
import subprocess
import unittest
from unittest.mock import patch

import ci


def package(name, **dependencies):
    return {
        "name": "cam-recorder-" + name,
        "manifest_path": f"/repo/crates/{name}/Cargo.toml",
        "dependencies": [
            {"path": f"/repo/crates/{dep}", "kind": kind, "rename": "alias"}
            for dep, kind in dependencies.items()
        ],
    }


METADATA = {
    "workspace_root": "/repo",
    "packages": [
        package("future"),
        package("events", future="build"),
        package("playback", events="dev"),
        package("viewer", playback=None),
        package("preview"),
        package("remote", preview="dev"),
        package("recording"),
        package("writer", recording=None),
        package("timing"),
        package("install"),
        {"name": "cam-recorder", "manifest_path": "/repo/crates/recorder/Cargo.toml",
         "dependencies": []},
    ],
}


class Selection(unittest.TestCase):
    def setUp(self):
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def test_build_dev_and_transitive_users(self):
        result = ci.select(["crates/future/build.rs"], METADATA)
        self.assertEqual(result, ci.plan(ci.packages("future events playback viewer")))
        self.assertTrue(result["playback"])
        self.assertFalse(result["preview"])
        self.assertEqual(result["archive"], "all")
        self.assertEqual(result["viewer"], "-p cam-recorder-events -p cam-recorder-playback -p cam-recorder-viewer")

    def test_musl_writer_follows_its_dependencies(self):
        for path in ("crates/writer/src/lib.rs", "crates/recording/src/images.rs", "scripts/archive.cmake"):
            self.assertTrue(ci.select([path], METADATA)["writer"], path)
        self.assertFalse(ci.select(["crates/preview/src/lib.rs"], METADATA)["writer"])

    def test_shared_browser_driver(self):
        path = "crates/playback/tests/player/chromium.rs"
        self.assertTrue(ci.select([path], METADATA)["preview"])
        self.assertFalse(ci.select(["crates/playback/page/main.js"], METADATA)["preview"])

    def test_remote_browser(self):
        for path in ("crates/remote/src/main.rs", "crates/preview/page/connection.js",
                     "crates/playback/tests/player/chromium.rs"):
            self.assertTrue(ci.select([path], METADATA)["remote"], path)
        self.assertFalse(ci.select(["crates/writer/src/lib.rs"], METADATA)["remote"])
        self.assertTrue(ci.plan()["remote"])

    def test_other_inputs(self):
        for path in ("install.sh", "scripts/check-archive.sh"):
            self.assertIn("cam-recorder-install", ci.select([path], METADATA)["viewer"])
        self.assertEqual(ci.select(["scripts/build-archive.sh"], METADATA), ci.plan(set(), archives="all"))
        self.assertEqual(ci.select(["deny.toml"], METADATA), ci.plan(set(), dependencies=True))
        self.assertEqual(ci.select([".agents/skills/cam-recorder-docs/SKILL.md"], METADATA), ci.plan(set()))
        self.assertEqual(ci.select(["crates/recorder/src/main.rs"], METADATA)["archive"], "linux")

    def test_all_groups_are_disjoint_and_cover_new_members(self):
        all_names = ci.CAMERAS | ci.REPORTS | ci.packages("future playback preview")
        for plan in [ci.plan(), ci.plan(all_names)]:
            selected = []
            for group in plan["workspace"]:
                args = group["args"].split()
                if args[0] == "--workspace":
                    self.assertEqual(args[1::2], ["--exclude"] * len(args[2::2]))
                    selected.extend(all_names.difference(args[2::2]))
                else:
                    self.assertEqual(args[::2], ["-p"] * len(args[1::2]))
                    selected.extend(args[1::2])
            self.assertCountEqual(selected, all_names)

    def test_ambiguity_runs_everything(self):
        for path in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml",
                     ".github/workflows/ci.yml", "scripts/ci.py", "crates/removed/lib.rs",
                     "LICENSE", "unknown"):
            self.assertEqual(ci.select(["crates/timing/a", path], METADATA), ci.plan(), path)

    @patch("ci.subprocess.check_output")
    def test_pushes_releases_and_errors(self, output):
        for event in ["push", "workflow_call"]:
            self.assertEqual(ci.choose(event, "", ""), ci.plan())
        output.assert_not_called()
        for error in (subprocess.CalledProcessError(1, "git"), [b"file\0", b"bad metadata"]):
            output.side_effect = error
            self.assertEqual(ci.choose("pull_request", "base", "head"), ci.plan())

    @patch("ci.subprocess.check_output")
    def test_move_across_crates(self, output):
        output.side_effect = [b"crates/timing/old name\0crates/preview/new\nname\0",
                              json.dumps(METADATA)]
        chosen = ci.choose("pull_request", "base", "head")
        self.assertEqual(chosen, ci.plan(ci.packages("timing preview remote")))
        command = output.call_args_list[0].args[0]
        self.assertIn("base...head", command)
        self.assertIn("--no-renames", command)

    def test_ci_accepts_exactly_the_planned_results(self):
        jobs = ("workspace", "writer", "viewer", "archive", "dependencies")
        for plan in (ci.plan(), ci.plan(set()), ci.plan(ci.packages("timing"))):
            selection = {"outputs": {"plan": json.dumps(plan)}}
            expected = ("success",) + tuple("success" if plan[j] else "skipped" for j in jobs)
            for results in itertools.product(("success", "skipped", "failure", "cancelled"), repeat=len(jobs) + 1):
                needs = {"select": dict(selection, result=results[0])}
                needs.update({j: {"result": r} for j, r in zip(jobs, results[1:])})
                self.assertEqual(ci.passed(needs), results == expected, results)


if __name__ == "__main__":
    unittest.main()
