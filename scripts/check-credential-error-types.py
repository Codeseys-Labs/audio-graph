#!/usr/bin/env python3
"""Check that the error types the legacy credential backend downcasts are
the copies keyring's platform stores box.

`native_error` in src-tauri/src/credentials/mod.rs recovers keyring's boxed
platform errors with `downcast_ref`, which matches one exact type. If Cargo
resolves the app's pinned copy and the store's copy to different packages,
for example after the store moves to a new major release, the downcast fails
without a compile error and every such error becomes the fallback code. The
mapping tests cannot notice: they build each error from the app's own copy.
"""

import json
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
)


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


def main():
    manifest = Path(__file__).resolve().parents[1] / "src-tauri" / "Cargo.toml"
    failures = []
    for target in sorted({edge[0] for edge in EDGES}):
        raw = subprocess.check_output(
            [
                "cargo", "metadata", "--locked", "--format-version", "1",
                "--filter-platform", target, "--manifest-path", str(manifest),
            ]
        )
        failures += check(json.loads(raw), target)
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    sys.exit(main())
