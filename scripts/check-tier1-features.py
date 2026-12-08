"""Fail a Tier-1 compile if Cargo resolved a different target or lost a backend."""

import subprocess
import sys


def main(os_name, features, *required):
    target = {
        "linux": "x86_64-unknown-linux-gnu",
        "windows": "x86_64-pc-windows-msvc",
        "macos": "aarch64-apple-darwin",
    }[os_name]
    # Both the tree and cargo check explicitly target the native toolchain.
    cfg = subprocess.check_output(["rustc", "-vV"], text=True)
    if f"host: {target}" not in cfg.splitlines():
        raise SystemExit(f"{features} requires a native {target} build")

    tree = subprocess.check_output(
        [
            "cargo", "tree", "--locked", "-p", "audio-graph", "--no-default-features",
            "--features", features, "--target", target, "--edges", "normal,build",
            "--prefix", "none", "--format", "{p}|{f}",
        ],
        text=True,
    )
    resolved = set()
    for line in tree.splitlines():
        package, _, active = line.removesuffix(" (*)").partition("|")
        name = package.split()[0]
        resolved.update(f"{name}/{feature}" for feature in active.split(","))
    missing = set(required) - resolved
    if not required or missing:
        raise SystemExit(f"{target} {features}: missing backend requirements {sorted(missing)}")
    print(f"{target} {features}: resolved {', '.join(required)}")


if __name__ == "__main__":
    main(*sys.argv[1:])
