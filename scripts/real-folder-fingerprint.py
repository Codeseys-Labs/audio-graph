#!/usr/bin/env python3
"""Show whether AudioGraph's real per-user folders changed across a test run.

    python scripts/real-folder-fingerprint.py > before.txt
    ...run the tests...
    python scripts/real-folder-fingerprint.py > after.txt
    diff before.txt after.txt

Compares entries by name, kind, size and modification time. Opens no file and
prints one digest per folder, never a name or a path. Close the app first: its
own writes count as changes. Run it from a shell whose profile variables
(APPDATA, USERPROFILE, HOME, XDG_*) are the real ones.
"""

import hashlib
import os
import pathlib
import stat
import sys


def roots():
    home = pathlib.Path.home()
    if sys.platform == "win32":
        config = data = pathlib.Path(os.environ["APPDATA"])
    elif sys.platform == "darwin":
        config = data = home / "Library" / "Application Support"
    else:
        config = pathlib.Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
        data = pathlib.Path(os.environ.get("XDG_DATA_HOME") or home / ".local/share")
    yield "session data", [home / ".audiograph"]
    yield "credentials and logs", [config / "audio-graph"]
    yield "settings", [config / "com.rsac.audiograph"]
    yield "models", [data / "com.rsac.audiograph"]
    # Identifiers only tests use, and what an empty identifier resolves to.
    tests = {p for base in (config, data) for p in base.glob("com.audiograph.*")}
    bare = [config / "config.yaml", data / "settings.json", data / "models"]
    yield "test identifiers", sorted(tests) + bare


def entries(path, relative):
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        yield (relative, "absent")
        return
    folder = stat.S_ISDIR(info.st_mode)
    # A folder's size says nothing. Its time says an entry came or went.
    yield (relative, folder, 0 if folder else info.st_size, info.st_mtime_ns)
    if folder:
        for name in sorted(os.listdir(path)):
            yield from entries(os.path.join(path, name), f"{relative}/{name}")


for label, paths in roots():
    digest = hashlib.sha256()
    for path in paths:
        for entry in entries(path, path.name):
            digest.update(repr(entry).encode("utf-8", "surrogateescape"))
    print(f"{label}: {digest.hexdigest()}")
