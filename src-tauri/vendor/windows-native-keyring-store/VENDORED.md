# Vendored windows-native-keyring-store

- **Upstream version:** `windows-native-keyring-store` 1.1.0 from crates.io.
- **Registry checksum**, as `src-tauri/Cargo.lock` recorded it before this copy:
  `063426e76fdec7438d56bb777f67e318a84a25c707b07e575cb8b78e10c028f8`
- **Licence:** MIT or Apache-2.0, as upstream. Both texts are beside this file.

## Why the copy exists

`keyring` uses this crate on Windows. Upstream keeps its Win32 error code in
`utils::PlatformError`, in a private module, so the app cannot read the code
without parsing message text
([#541](https://github.com/Codeseys-Labs/audio-graph/issues/541)). This copy
re-exports the type. `[patch.crates-io]` in `src-tauri/Cargo.toml` makes
`keyring` and the app use it.

## Difference from upstream

In `src/lib.rs`:

```diff
@@ -92,6 +92,5 @@
 pub use cred::CredPersist;
 pub mod store;
 pub use store::Store;
-#[cfg(test)]
-mod tests;
 mod utils;
+pub use utils::PlatformError;
```

Left out: `src/tests.rs` and `examples/`, which call the real Windows Credential
Manager and must not exist in this repository, and the files a build does not
use (`Cargo.toml.orig`, `Cargo.lock`, `README.md`, `.gitignore`,
`.cargo_vcs_info.json`). `Cargo.toml` still names the two examples and the
tests' development dependencies; Cargo builds and resolves neither for a
dependency.

Every other file here is byte for byte the published one, with its CRLF line
endings (`.gitattributes` keeps them). Target naming, encoding and persistence
of saved entries are therefore upstream's. To compare, extract the published
1.1.0 crate, check the archive's SHA-256 against the checksum above, and run
`diff -r` on the two folders.

## Guards

- `scripts/check-credential-error-types.py` fails if `keyring` and the app stop
  resolving this one copy, or if any Rust file here differs from its recorded
  SHA-256 or is not on the list.
- `cargo audit` skips a package that has no registry source. CI also audits a
  lock file in which this entry's registry lines are restored
  (`scripts/audit-vendored-lock.py`).

## When the copy goes away

When one of these is true:

- upstream exports the type in a release that `Cargo.lock` adopts;
- the legacy credential backend is retired.

Then delete this folder, the `[patch.crates-io]` entry and the two guards
above. In the first case the direct dependency and the mapping stay. In the
second they go as well: the published 1.1.0 does not export the type, so the
legacy backend's `downcast_ref` does not compile without this copy.

Removing credential v2 is **not** one of these. The legacy backend is what
uses this copy, so it is still needed while that backend runs. If v2 is
removed, only the test that pins this table to v2's goes with it.
