"""Choose Cargo packages and GitHub jobs for a pull request, and check their results."""

import json
import os
from pathlib import Path
import subprocess
import sys


def packages(names):
    return {"cam-recorder-" + name for name in names.split()}


CAMERAS = packages("camera-simulation timing segments tuning")
REPORTS = packages("events install run-report")
VIEWER = packages("viewer cli recording run-report model events install web display playback")
BROWSERS = packages("playback preview remote")
INSTALL = "cam-recorder-install"


def arguments(names, flag="-p"):
    return " ".join(f"{flag} {name}" for name in sorted(names))


def plan(affected=None, *, archives="", dependencies=False, installer_tests=False):
    """None means everything, even when Cargo could not describe the workspace."""
    if affected is None:
        rest = "--workspace " + arguments(CAMERAS | REPORTS, "--exclude")
        cameras, reports, viewer = CAMERAS, REPORTS, VIEWER
        browsers, archives, dependencies = BROWSERS, "all", True
    else:
        tests = affected | {INSTALL} if installer_tests else affected
        rest = arguments(tests - CAMERAS - REPORTS)
        cameras, reports = tests & CAMERAS, tests & REPORTS
        viewer, browsers = tests & VIEWER, tests & BROWSERS
        # The packager belongs to the installer and builds every archive.
        if affected & {INSTALL, "cam-recorder-viewer"}:
            archives = "all"
        elif "cam-recorder" in affected and not archives:
            archives = "linux"

    groups = {"workspace": rest, "cameras": arguments(cameras), "reports": arguments(reports)}
    linux = []
    for group, args in groups.items():
        if args:
            checks = args
            if affected is None:
                checks = "--workspace" if group == "workspace" else ""
            linux.append({"group": group, "args": args, "checks": checks})
    return {
        "workspace": linux,
        "writer": affected is None or "cam-recorder-writer" in affected,
        "viewer": arguments(viewer),
        "playback": "cam-recorder-playback" in browsers,
        "preview": "cam-recorder-preview" in browsers,
        "remote": "cam-recorder-remote" in browsers,
        "archive": archives,
        "dependencies": dependencies,
    }


def select(paths, metadata):
    root = Path(metadata["workspace_root"])
    members = metadata["packages"]
    owners = {Path(p["manifest_path"]).parent.relative_to(root): p["name"] for p in members}
    affected = set()
    installer_tests = False
    archives = ""
    dependencies = False
    for path in paths:
        file = Path(path)
        if path in ("install.sh", "scripts/check-archive.sh"):
            # These scripts are exercised by installer tests, not linked by its users.
            installer_tests = True
            if path == "scripts/check-archive.sh":
                archives = archives or "linux"
        elif path == "scripts/build-archive.sh":
            archives = "all"
        elif path == "deny.toml":
            dependencies = True
        elif path == "MIGRATION_PROMPT.md" or path.startswith(".agents/skills/"):
            continue
        else:
            owner = next((owners[p] for p in file.parents if p in owners), None)
            if not owner:
                print(f"All checks for {path!r}")
                return plan()
            affected.add(owner)
            dependencies |= file.name == "Cargo.toml"
        # Shared fixture files and CLI helpers already follow Cargo edges.
        # The live preview also imports the Player's test driver by path.
        if path == "crates/playback/tests/player/chromium.rs":
            affected.add("cam-recorder-preview")

    print("Directly changed:", sorted(affected))
    if installer_tests:
        print("Testing the installer because it exercises the changed script")
    # --no-deps lists all declared dependencies, including renamed, optional,
    # build, dev and target-specific ones. Match local paths, not aliases.
    users = {}
    for package in members:
        for dep in package["dependencies"]:
            if dep.get("path"):
                name = owners[Path(dep["path"]).relative_to(root)]
                users.setdefault(name, set()).add(package["name"])
    todo = list(affected)
    while todo:
        changed = todo.pop()
        for user in users.get(changed, set()) - affected:
            print(f"Also testing {user} because it uses {changed}")
            affected.add(user)
            todo.append(user)
    return plan(affected, archives=archives, dependencies=dependencies, installer_tests=installer_tests)


def choose(event, base, head):
    if event != "pull_request":
        print("All checks outside pull requests")
        return plan()
    if not base or not head:
        print("All checks because a revision is missing")
        return plan()
    try:
        # Keep both paths of a move, including a deletion from another crate.
        diff = subprocess.check_output(
            ["git", "diff", "--no-renames", "--name-only", "-z", f"{base}...{head}", "--"]
        )
        paths = diff.decode().split("\0")[:-1]
        if not paths:
            print("No changes identified, running all checks")
            return plan()
        print("Changes since the merge base:", paths)
        metadata = subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"]
        )
        return select(paths, json.loads(metadata))
    except Exception as error:
        print(f"Cannot determine affected crates, running everything: {error}")
        return plan()


def passed(needs):
    selection = needs["select"]
    if selection["result"] != "success":
        return False
    selected = json.loads(selection["outputs"]["plan"])
    jobs = {"workspace", "writer", "viewer", "archive", "dependencies"}
    if needs.keys() != jobs | {"select"}:
        return False
    for job in jobs:
        expected = "success" if selected[job] else "skipped"
        if needs[job]["result"] != expected:
            print(f"{job}: expected {expected}, got {needs[job]['result']}")
            return False
    return True


if __name__ == "__main__":
    if sys.argv[1] == "check":
        sys.exit(0 if passed(json.loads(os.environ["NEEDS"])) else 1)
    result = choose(os.environ["GITHUB_EVENT_NAME"], os.environ["BASE"], os.environ["HEAD_SHA"])
    print(json.dumps(result, indent=2))
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print("plan=" + json.dumps(result), file=out)
