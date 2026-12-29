"""Prints the licences of everything built into Bolt TV.

usage: licences.py <target>...
"""

import json
import pathlib
import subprocess
import sys

NAMES = ("licen", "copying", "notice", "copyright", "unlicense")


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    for target in sys.argv[1:]:
        command += ["--filter-platform", target]
    packages = json.loads(subprocess.check_output(command, encoding="utf-8"))["packages"]
    print("Bolt TV includes the following software.")
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if package["source"] is None:
            continue  # Bolt TV itself.
        print(f"\n{'=' * 78}\n{package['name']} {package['version']}")
        print(f"Licence: {package['license'] or 'see below'}")
        if package["repository"]:
            print(package["repository"])
        folder = pathlib.Path(package["manifest_path"]).parent
        for file in sorted(folder.iterdir()):
            if file.is_file() and file.name.lower().startswith(NAMES):
                print(f"\n--- {file.name}\n")
                print(file.read_text(encoding="utf-8", errors="replace").strip())


main()
