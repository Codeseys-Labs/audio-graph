#!/usr/bin/env python3
"""Show whether AudioGraph's real per-user folders changed across a test run.

    python scripts/real-folder-fingerprint.py > before.txt
    ...run the tests...
    python scripts/real-folder-fingerprint.py > after.txt
    diff before.txt after.txt

Compares entries by name, kind, size and modification time. Opens no file and
prints one digest per folder, never a name or a path. Close the app first: its
own writes count as changes. On Unix run from the real HOME and XDG profile.
Windows uses the OS profile and roaming known folders.
"""

import hashlib
import os
import pathlib
import stat
import sys


def windows_folder(csidl):
    import ctypes
    from ctypes import wintypes

    get_folder = ctypes.WinDLL("shell32").SHGetFolderPathW
    get_folder.argtypes = [
        wintypes.HWND,
        ctypes.c_int,
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPWSTR,
    ]
    get_folder.restype = ctypes.c_long
    path = ctypes.create_unicode_buffer(wintypes.MAX_PATH)
    # CSIDL_FLAG_DONT_VERIFY returns the current location without creating it.
    result = get_folder(None, csidl | 0x4000, None, 0, path)
    if result != 0 or not path.value:
        raise RuntimeError("Could not resolve a Windows profile folder")
    return pathlib.Path(path.value)


def roots():
    if sys.platform == "win32":
        home = windows_folder(0x0028)  # CSIDL_PROFILE
        # Roaming AppData can expand %USERPROFILE% in the folder setting.
        # Use the registered profile even if the caller supplied a decoy.
        os.environ["USERPROFILE"] = str(home)
        config = data = windows_folder(0x001A)  # CSIDL_APPDATA
    else:
        home = pathlib.Path.home()
        if sys.platform == "darwin":
            config = data = home / "Library" / "Application Support"
        else:
            config = xdg_folder("XDG_CONFIG_HOME", home / ".config")
            data = xdg_folder("XDG_DATA_HOME", home / ".local/share")
    yield "session data", [home / ".audiograph"]
    yield "credentials and logs", [config / "audio-graph"]
    yield "settings", [config / "com.rsac.audiograph"]
    yield "models", [data / "com.rsac.audiograph"]
    # Identifiers only tests use, and what an empty identifier resolves to.
    tests = set()
    for base in {config, data}:
        try:
            names = os.listdir(base)
        except FileNotFoundError:
            continue
        for name in names:
            match_name = name.casefold() if sys.platform == "win32" else name
            if match_name.startswith("com.audiograph."):
                tests.add(base / name)
    bare = [config / "config.yaml", data / "settings.json", data / "models"]
    yield "test identifiers", sorted(tests) + bare


def xdg_folder(name, fallback):
    path = pathlib.Path(os.environ.get(name, ""))
    return path if path.is_absolute() else fallback


def entries(path, relative, *, root=False):
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        yield (relative, "absent")
        return
    # Compare nested links by their own metadata. A redirected root needs
    # explicit handling so it cannot produce an incomplete comparison.
    attributes = getattr(info, "st_file_attributes", 0)
    is_link = stat.S_ISLNK(info.st_mode) or attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
    if root and is_link:
        raise RuntimeError("A fingerprint root is a symlink or reparse point")
    folder = stat.S_ISDIR(info.st_mode) and not is_link
    # A folder's size says nothing. Its time says an entry came or went.
    yield (relative, stat.S_IFMT(info.st_mode), 0 if folder else info.st_size, info.st_mtime_ns)
    if folder:
        for name in sorted(os.listdir(path)):
            yield from entries(os.path.join(path, name), f"{relative}/{name}")


for label, paths in roots():
    digest = hashlib.sha256()
    for path in paths:
        for entry in entries(path, path.name, root=True):
            digest.update(repr(entry).encode("utf-8", "surrogateescape"))
    print(f"{label}: {digest.hexdigest()}")
