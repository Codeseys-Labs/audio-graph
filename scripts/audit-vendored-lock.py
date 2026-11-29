#!/usr/bin/env python3
"""Print src-tauri/Cargo.lock with the vendored crate's registry lines restored.

`cargo audit` skips a package whose lock entry has no registry source, so an
advisory against the vendored windows-native-keyring-store would go unreported.
CI audits this copy as well. It is for auditing only: Cargo never reads it.
"""

import sys
from pathlib import Path

ENTRY = '[[package]]\nname = "windows-native-keyring-store"\nversion = "1.1.0"\n'
# What Cargo.lock recorded before the crate was vendored (VENDORED.md).
REGISTRY = (
    'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    'checksum = "063426e76fdec7438d56bb777f67e318a84a25c707b07e575cb8b78e10c028f8"\n'
)


def restore(lock):
    if lock.count(ENTRY) != 1 or ENTRY + "source = " in lock:
        raise SystemExit("Cargo.lock does not hold exactly one vendored windows-native-keyring-store 1.1.0 entry")
    return lock.replace(ENTRY, ENTRY + REGISTRY)


if __name__ == "__main__":
    lock = Path(__file__).resolve().parents[1] / "src-tauri" / "Cargo.lock"
    sys.stdout.buffer.write(restore(lock.read_text(encoding="utf-8")).encode("utf-8"))
