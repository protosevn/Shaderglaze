"""Collects the licences of the Rust crates that are part of the program.

Reads the output of `cargo metadata`, and writes to the folder given."""

import json
import pathlib
import shutil
import sys

target = pathlib.Path(sys.argv[1])
metadata = json.load(sys.stdin)
nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

# Only what ends up in the program, and not what tests or builds need.
used, waiting = set(), list(metadata["workspace_members"])
while waiting:
    package = waiting.pop()
    if package in used:
        continue
    used.add(package)
    for dependency in nodes[package]["deps"]:
        if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
            waiting.append(dependency["pkg"])

lines = []
for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
    if package["id"] not in used or package["source"] is None:
        continue
    name = f"{package['name']}-{package['version']}"
    lines.append(f"{name}: {package['license']} {package['repository'] or ''}\n")
    folder = pathlib.Path(package["manifest_path"]).parent
    for file in sorted(folder.iterdir()):
        known = file.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))
        if known and file.is_file():
            (target / "crates" / name).mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, target / "crates" / name / file.name)

(target / "crates.txt").write_text("".join(lines))
