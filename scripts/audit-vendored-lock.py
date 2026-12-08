#!/usr/bin/env python3
"""Print src-tauri/Cargo.lock with the vendored crates' registry lines restored.

`cargo audit` skips a package whose lock entry has no registry source, so an
advisory against a vendored crate would go unreported.
CI audits this copy as well. It is for auditing only: Cargo never reads it.
"""

import sys
from pathlib import Path

# Original registry checksums from the corresponding VENDORED.md files.
VENDORED = (
    ("windows-native-keyring-store", "1.1.0", "063426e76fdec7438d56bb777f67e318a84a25c707b07e575cb8b78e10c028f8"),
    ("sentry", "0.48.4", "82719d9cd9d2686541dc49875f7944ab71348edfcc6a5686414b22ea0b6d9b29"),
)


def restore(lock):
    for name, version, checksum in VENDORED:
        entry = f'[[package]]\nname = "{name}"\nversion = "{version}"\n'
        if lock.count(entry) != 1 or entry + "source = " in lock:
            raise SystemExit(f"Cargo.lock does not hold exactly one vendored {name} {version} entry")
        registry = 'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
        lock = lock.replace(entry, entry + registry + f'checksum = "{checksum}"\n')
    return lock


if __name__ == "__main__":
    lock = Path(__file__).resolve().parents[1] / "src-tauri" / "Cargo.lock"
    sys.stdout.buffer.write(restore(lock.read_text(encoding="utf-8")).encode("utf-8"))
