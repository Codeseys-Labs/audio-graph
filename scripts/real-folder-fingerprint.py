#!/usr/bin/env python3
"""Show whether AudioGraph's real per-user folders changed across a test run.

    python scripts/real-folder-fingerprint.py --snapshot before.json
    ...run the tests...
    python scripts/real-folder-fingerprint.py --compare before.json
    python scripts/real-folder-fingerprint.py --self-test

Compares entries by name, kind, size and modification time. Opens no file and
prints one digest per folder, never a name or a path. Close the app first: its
own writes count as changes. On Unix run from the real HOME and XDG profile.
Windows uses the OS profile, roaming and local known folders.
"""

import argparse
import hashlib
import json
import os
import pathlib
import stat
import sys
import tempfile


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


def system_folders():
    if sys.platform == "win32":
        home = windows_folder(0x0028)  # CSIDL_PROFILE
        # Roaming AppData can expand %USERPROFILE% in the folder setting.
        # Use the registered profile even if the caller supplied a decoy.
        os.environ["USERPROFILE"] = str(home)
        config = data = windows_folder(0x001A)  # CSIDL_APPDATA
        local = windows_folder(0x001C)  # CSIDL_LOCAL_APPDATA (WebView2)
    else:
        home = pathlib.Path.home()
        if sys.platform == "darwin":
            config = data = home / "Library" / "Application Support"
        else:
            config = xdg_folder("XDG_CONFIG_HOME", home / ".config")
            data = xdg_folder("XDG_DATA_HOME", home / ".local/share")
        local = data
    return home, config, data, local


def roots(home, config, data, local):
    yield "session data", [home / ".audiograph"]
    yield "credentials and logs", [config / "audio-graph"]
    yield "settings", [config / "com.rsac.audiograph"]
    yield "models", [data / "com.rsac.audiograph"]
    yield "local app data", [local / "com.rsac.audiograph"]
    # Identifiers only tests use, and what an empty identifier resolves to.
    tests = set()
    for base in {config, data, local}:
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
    yield (relative, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)
    if folder:
        for name in sorted(os.listdir(path)):
            yield from entries(os.path.join(path, name), f"{relative}/{name}")


def fingerprint(folders):
    result = {}
    for label, paths in roots(*folders):
        digest = hashlib.sha256()
        for path in paths:
            for entry in entries(path, str(path), root=True):
                digest.update(repr(entry).encode("utf-8", "surrogateescape"))
        result[label] = digest.hexdigest()
    return result


def snapshot(path, folders):
    path.write_text(json.dumps(fingerprint(folders)), encoding="utf-8")


def compare(path, folders):
    baseline = json.loads(path.read_text(encoding="utf-8"))
    current = fingerprint(folders)
    changed = [label for label in current if baseline.get(label) != current[label]]
    if changed or baseline.keys() != current.keys():
        print("AudioGraph storage changed in: " + ", ".join(changed), file=sys.stderr)
        return 1
    return 0


def self_test():
    with tempfile.TemporaryDirectory() as temp:
        home = pathlib.Path(temp)
        folders = (home, home / "config", home / "data", home / "local")
        baseline = home / "before.json"

        snapshot(baseline, folders)
        if compare(baseline, folders) != 0:
            raise RuntimeError("Unchanged fixture failed comparison")
        for path in (
            home / ".audiograph",
            folders[1] / "audio-graph",
            folders[1] / "com.rsac.audiograph",
            folders[1] / "com.audiograph.canary",
            folders[2] / "com.rsac.audiograph" / "models",
            folders[3] / "com.rsac.audiograph" / "EBWebView",
        ):
            snapshot(baseline, folders)
            path.mkdir(parents=True)
            planted = path / "canary"
            planted.write_bytes(b"x")
            if compare(baseline, folders) != 1:
                raise RuntimeError("Planted addition passed comparison")
            snapshot(baseline, folders)
            planted.write_bytes(b"changed")
            if compare(baseline, folders) != 1:
                raise RuntimeError("Planted modification passed comparison")
            snapshot(baseline, folders)
            planted.unlink()
            if compare(baseline, folders) != 1:
                raise RuntimeError("Planted removal passed comparison")
    print("Clean fixture passed; all planted additions, edits and removals were detected.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--snapshot", type=pathlib.Path)
    action.add_argument("--compare", type=pathlib.Path)
    action.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    folders = system_folders()
    if args.snapshot:
        snapshot(args.snapshot, folders)
    elif args.compare:
        return compare(args.compare, folders)
    else:
        for label, digest in fingerprint(folders).items():
            print(f"{label}: {digest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
