"""Synchronize Anki releases locally and check the same files on tag builds."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import tomllib


VERSION = r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}"
IMAGE = r"ghcr\.io/primexz/anki:v"
PINS = {
    "README.md": [IMAGE],
    "deploy/README.md": [IMAGE, r"^tag=v"],
    "deploy/compose.yaml": [IMAGE],
    "site/src/components/Quickstart.astro": [IMAGE],
}


def release_text(version):
    """Replace only the workspace version, image tags and verification example."""
    manifest = Path("Cargo.toml").read_text()
    pattern = r'(?m)^(\[workspace\.package\]\s+version\s*=\s*")' + VERSION + r'(?=")'
    manifest, count = re.subn(pattern, rf'\g<1>{version}', manifest)
    if count != 1:
        raise ValueError("Expected a version in [workspace.package] in Cargo.toml")
    yield Path("Cargo.toml"), manifest
    for name, prefixes in PINS.items():
        text = Path(name).read_text()
        for prefix in prefixes:
            pattern = rf"(?m)({prefix}){VERSION}(?![\w.+-])"
            text, count = re.subn(pattern, rf"\g<1>{version}", text)
            if not count:
                raise ValueError(f"Missing release reference in {name}")
        yield Path(name), text


def check(version):
    for path, expected in release_text(version):
        if path.read_text() != expected:
            raise ValueError(f"{path} does not match v{version}")
    packages = tomllib.loads(Path("Cargo.lock").read_text())["package"]
    locked = {p["name"]: p["version"] for p in packages if "source" not in p}
    for path in Path("crates").glob("*/Cargo.toml"):
        package = tomllib.loads(path.read_text())["package"]
        if package["version"] != {"workspace": True} or locked.get(package["name"]) != version:
            raise ValueError(f"{path} or its Cargo.lock entry does not match v{version}")
    web = json.loads(Path("web/package.json").read_text())
    lock = json.loads(Path("web/package-lock.json").read_text())
    if not web["version"] == lock["version"] == lock["packages"][""]["version"] == version:
        raise ValueError(f"Web package and lockfile must both match v{version}")


def bump(version):
    changes = dict(release_text(version))
    paths = [*changes, Path("Cargo.lock"), Path("web/package.json"), Path("web/package-lock.json")]
    original = {path: path.read_bytes() for path in paths}
    try:
        for path, text in changes.items():
            if text != original[path].decode():
                path.write_text(text)
        subprocess.run(["cargo", "update", "--workspace"], check=True)
        subprocess.run(["npm", "version", version, "--no-git-tag-version",
                        "--ignore-scripts", "--allow-same-version"], cwd="web", check=True)
        check(version)
    except BaseException:
        for path, content in original.items():
            if not path.exists() or path.read_bytes() != content:
                path.write_bytes(content)
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["bump", "check"])
    parser.add_argument("version")
    args = parser.parse_args()
    prefix = "v" if args.action == "check" else ""
    if not re.fullmatch(prefix + VERSION, args.version):
        parser.error(f"Expected {prefix}MAJOR.MINOR.PATCH")
    try:
        version = args.version.removeprefix(prefix)
        if args.action == "bump":
            bump(version)
        else:
            check(version)
        print(f"Verified Anki v{version}")
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
