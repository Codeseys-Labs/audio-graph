#!/usr/bin/env python3
"""Check that the error types the legacy credential backend downcasts are
the copies keyring's platform stores box.

`native_error` in src-tauri/src/credentials/mod.rs recovers keyring's boxed
platform errors with `downcast_ref`, which matches one exact type. If Cargo
resolves the app's pinned copy and the store's copy to different packages,
for example after the store moves to a new major release, the downcast fails
without a compile error and every such error becomes the fallback code. The
mapping tests cannot notice: they build each error from the app's own copy.

On Windows that copy is the vendored windows-native-keyring-store, which adds
one re-export to the published 1.1.0 (#541). The check also fails if Cargo
stops resolving the vendored copy, or if its source is not the reviewed one.
"""

import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

APP = "audio-graph"

# (target, package that boxes or wraps the error, its dependency name,
#  the app's dependency name)
EDGES = (
    ("x86_64-unknown-linux-gnu", "zbus-secret-service-keyring-store", "secret_service", "secret_service"),
    ("x86_64-unknown-linux-gnu", "secret-service", "zbus", "zbus5"),
    ("aarch64-apple-darwin", "apple-native-keyring-store", "security_framework", "security_framework"),
    ("x86_64-pc-windows-msvc", "keyring", "windows_native_keyring_store", "windows_native_keyring_store"),
)

SRC_TAURI = Path(__file__).resolve().parents[1] / "src-tauri"
VENDORED = "windows-native-keyring-store"
VENDORED_DIR = SRC_TAURI / "vendor" / VENDORED

# SHA-256 of every Rust file in the vendored copy. A change here is a change to
# code that reads and writes saved keys: review it, and update VENDORED.md.
VENDORED_SHA256 = {
    "src/cred.rs": "64c7a692bf61a192f5e76962b2d47ef55a528a054a699682538189c004ed15df",
    "src/lib.rs": "cfc93d7c8e8804c87e4c160d534d19fc2fda4ea2061427ef27f385f1b62bc570",
    "src/store.rs": "ee47aa2b1a615dde2d566b0e7db4770986a24c7e29fcb724ecbaefde6c720098",
    "src/utils.rs": "87704f2a4c55e18630ae830bd96de3c031cd17a6f365ee1d22925dab120c607e",
}


def normal_edges(metadata, package, dependency):
    names = {entry["id"]: entry["name"] for entry in metadata["packages"]}
    return {
        dep["pkg"]
        for node in metadata["resolve"]["nodes"]
        if names[node["id"]] == package
        for dep in node["deps"]
        if dep["name"] == dependency and any(kind["kind"] is None for kind in dep["dep_kinds"])
    }


def label(metadata, ids):
    versions = {entry["id"]: f"{entry['name']} {entry['version']}" for entry in metadata["packages"]}
    return ", ".join(sorted(versions.get(pkg, pkg) for pkg in ids)) or "nothing"


def check(metadata, target):
    failures = []
    for edge_target, owner, owner_dependency, app_dependency in EDGES:
        if edge_target != target:
            continue
        ours = normal_edges(metadata, APP, app_dependency)
        theirs = normal_edges(metadata, owner, owner_dependency)
        if not ours or ours != theirs:
            failures.append(
                f"{target}: the app's `{app_dependency}` resolves to {label(metadata, ours)}, "
                f"but {owner} uses {label(metadata, theirs)}"
            )
        else:
            print(f"{target}: `{app_dependency}` is {owner}'s {label(metadata, ours)}")
    return failures


def check_vendored_package(metadata):
    packages = [entry for entry in metadata["packages"] if entry["name"] == VENDORED]
    if len(packages) != 1:
        return [f"{VENDORED}: {len(packages)} packages resolve, expected 1"]
    failures = []
    if packages[0]["source"] is not None:
        failures.append(f"{VENDORED}: resolves from {packages[0]['source']}, not the vendored copy")
    if Path(packages[0]["manifest_path"]).resolve() != VENDORED_DIR / "Cargo.toml":
        failures.append(f"{VENDORED}: its manifest is {packages[0]['manifest_path']}, not the vendored copy's")
    return failures


def check_vendored_lock(lock):
    entries = [
        entry
        for entry in lock.split("[[package]]")
        if f'name = "{VENDORED}"' in entry.splitlines()
    ]
    if len(entries) != 1:
        return [f"{VENDORED}: {len(entries)} Cargo.lock entries, expected 1"]
    if re.search(r"^(source|checksum) = ", entries[0], re.MULTILINE):
        return [f"{VENDORED}: its Cargo.lock entry names a registry"]
    return []


def check_vendored_source(directory):
    found = {
        path.relative_to(directory).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in directory.rglob("*.rs")
    }
    return [
        f"{VENDORED}: {name} has SHA-256 {found.get(name, 'none (missing)')}, "
        f"but {VENDORED_SHA256.get(name, 'no such file')} is recorded"
        for name in sorted(found.keys() | VENDORED_SHA256.keys())
        if found.get(name) != VENDORED_SHA256.get(name)
    ]


def main():
    manifest = SRC_TAURI / "Cargo.toml"
    failures = check_vendored_lock((SRC_TAURI / "Cargo.lock").read_text(encoding="utf-8"))
    failures += check_vendored_source(VENDORED_DIR)
    for target in sorted({edge[0] for edge in EDGES}):
        raw = subprocess.check_output(
            [
                "cargo", "metadata", "--locked", "--format-version", "1",
                "--filter-platform", target, "--manifest-path", str(manifest),
            ]
        )
        metadata = json.loads(raw)
        failures += check(metadata, target)
        if "windows" in target:
            failures += check_vendored_package(metadata)
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    sys.exit(main())
