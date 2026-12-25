"""Check local documentation links offline."""

import argparse
from html import unescape
import os
from pathlib import Path
import re
import subprocess
import unittest
from urllib.parse import unquote, urlsplit


ROOT = Path(__file__).resolve().parents[1]
SKIP = {".git", "vendor", "node_modules", "target", "dist", "build", "__pycache__",
        "playwright-report", "test-results", "blob-report"}
MARKDOWN = {".md", ".markdown", ".mdx", ".mdown", ".mkd"}
# Match the destination, so a linked image checks both the image and its link.
LINK = re.compile(r"""]\(\s*<?([^\s)>]+)>?|\b(?:href|src)\s*=\s*["']([^"']+)["']""", re.I)


def files(root, tracked_only=False):
    git = root / ".git"
    if root.is_symlink() or git.is_symlink():
        raise SystemExit("Refusing a symlinked root or .git")
    allowed = directories = None
    if git.is_dir() or git.is_file():
        command = ["git", "ls-files", "-z", "--cached"]
        if not tracked_only:
            command.extend(["--others", "--exclude-standard"])
        names = subprocess.check_output(command, cwd=root)
        allowed = {Path(os.fsdecode(name)) for name in names.split(b"\0") if name}
        directories = {parent for path in allowed for parent in path.parents}
    elif tracked_only:
        raise SystemExit("--tracked-only requires a Git checkout")

    # Walk real directories even for Git. A tracked parent can now be a symlink.
    def walk(directory):
        with os.scandir(root / directory) as entries:
            for entry in entries:
                path = directory / entry.name
                if entry.is_dir(follow_symlinks=False):
                    if entry.name not in SKIP and (directories is None or path in directories):
                        yield from walk(path)
                elif entry.is_file(follow_symlinks=False):
                    if allowed is None or path in allowed:
                        yield path

    yield from walk(Path())


def scan(path):
    anchors, links = set(), []
    fence = None
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if fence:
            marker = line.strip()
            if marker.startswith(fence) and not marker.strip(fence[0]):
                fence = None
            continue
        if match := re.match(r" {0,3}(`{3,}|~{3,})", line):
            fence = match[1]
            continue
        if match := re.match(r" {0,3}#{1,6}\s+(.+)", line):
            # GitHub keeps hyphens and underscores, and numbers repeated headings.
            base = re.sub(r"[^\w -]", "", match[1].strip().lower()).replace(" ", "-")
            slug = base
            suffix = 0
            while slug in anchors:
                suffix += 1
                slug = f"{base}-{suffix}"
            anchors.add(slug)
        for markdown, html in LINK.findall(re.sub(r"`[^`]*`", "", line)):
            links.append((number, markdown or html))
    return anchors, links


def check(root, tracked_only=False):
    inventory = set(files(root, tracked_only))
    docs = {p: scan(root / p) for p in sorted(inventory) if p.suffix.lower() in MARKDOWN}
    if not docs:
        yield f"No Markdown files found in {root}"
    for source, (_, links) in docs.items():
        for number, link in links:
            url = urlsplit(unescape(link))
            if url.scheme or url.netloc:
                continue
            target = source
            if url.path:
                base = Path() if url.path.startswith("/") else source.parent
                target = Path(os.path.normpath(base / unquote(url.path.lstrip("/"))))
            where = f"{source}:{number}: {link}"
            if target not in inventory:
                yield f"{where} (missing file)"
            elif url.fragment and target in docs and unquote(url.fragment) not in docs[target][0]:
                yield f"{where} (missing heading)"


class DocumentationTests(unittest.TestCase):
    def test_local_links(self):
        errors = list(check(ROOT))
        if errors:
            self.fail("\n".join(errors))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tracked-only", action="store_true",
                        help="Use only tracked paths and their working-tree contents")
    args = parser.parse_args()
    failures = list(check(ROOT, args.tracked_only))
    if failures:
        raise SystemExit("\n".join(failures))
