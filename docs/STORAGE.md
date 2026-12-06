# Desktop storage (layout 1)

## Default locations

| Root and contents | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Session data — `sessions.json`, `transcripts/`, `graphs/`, `notes/` and other session artifacts | `<home>/.audiograph` | `<home>/.audiograph` | `<home>/.audiograph` |
| Credential files and default `logs/` | `<roaming app data>/audio-graph` | `~/Library/Application Support/audio-graph` | `<config>/audio-graph` |
| App settings — `config.yaml` | `<roaming app data>/com.rsac.audiograph` | `~/Library/Application Support/com.rsac.audiograph` | `<config>/com.rsac.audiograph` |
| App data — managed `models/` and legacy `settings.json` | `<roaming app data>/com.rsac.audiograph` | `~/Library/Application Support/com.rsac.audiograph` | `<data>/com.rsac.audiograph` |

Windows uses the OS roaming known folder for both settings and managed models. Its fourth distinct folder, `<local app data>/com.rsac.audiograph`, holds the webview profile. On Linux, `<config>` and `<data>` use absolute `XDG_CONFIG_HOME` and `XDG_DATA_HOME` values respectively, with defaults of `~/.config` and `~/.local/share`. Tauri also uses `<data>/com.rsac.audiograph` for the default Linux webview data directory. On macOS, WebKit manages the webview store. [Root resolvers](../src-tauri/src/storage_roots.rs) · [Packaged app configuration](../src-tauri/tauri.conf.json)

When the OS cannot supply the per-user app data folder, model resolution returns `storage_root/data_unavailable` before any directory is created. [Model manager](../src-tauri/src/models/mod.rs)

## Session data override and test isolation

An absolute `AUDIOGRAPH_DATA_DIR` selects the session data root itself. The session index and layout marker live directly under it, and logs go to `<override>/logs`. Unset uses the defaults above. An empty value returns `storage_root/data_dir_empty`. A relative value, including `.` or a literal `~/store`, returns `storage_root/data_dir_relative`. The credential files, native keychain, settings, models and webview retain their normal locations.

Rust unit-test builds substitute process-owned temporary home, config and data directories and use the file credential backend by default. An explicit data override must resolve inside the process's temporary tree or a fixture handed to its child. Setting the variable to an arbitrary temporary directory is insufficient. Packaged end-to-end runs use the production resolver. A profile override covering every root and the webview is Step 6 of [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639).

## Credentials

The desktop backend stores each allowed credential in the OS keychain under service **`audio-graph`** and account **`provider:<key>`**. For example, `provider:openai_api_key` names one entry. The entry's value is the secret. Keep plaintext secrets out of `config.yaml`, logs, screenshots and documentation.

The credential directory holds `credentials.yaml` for legacy import or explicit file storage, and `credentials-state.yaml` records migration state. `AUDIO_GRAPH_CREDENTIAL_BACKEND=file` explicitly selects plaintext file storage. `keychain_with_file_fallback` selects the keychain with file fallback. The default desktop mode uses the OS keychain. [Credential backend and entry construction](../src-tauri/src/credentials/mod.rs) · [ADR-0056](adr/0056-pause-credential-v2-with-a-dated-default.md)

## Layout marker and freeze policy

At startup AudioGraph reads `<session data root>/layout.json` before starting writers. An absent marker means layout 1. An explicit layout-1 marker is a regular JSON file such as `{"version":1}`, at most 4096 bytes. The reader never creates or rewrites it. An unsupported version (including a newer one), malformed or unreadable content, or a linked marker refuses startup with **`storage_root/layout_marker_refused`**. Builds predating the reader, including `v0.1.0-rc.1`, do not enforce this guard. [Marker reader](../src-tauri/src/layout_marker.rs)

Layout 1 freezes the identifiers **`.audiograph`**, **`audio-graph`** and **`com.rsac.audiograph`** in their roles above. ADR-0055 calls for a migrate-or-freeze decision before the first non-rc release. Preparing that release, a second installation with real data, resumed credential v2 work, or a maintainer request to move or sync a profile reopens the question. If none occurs by **2027-03-01**, the decision closes as **“frozen at layout 1.”** Any migration requires a separate ADR with the target tree and a procedure that preserves existing data. [ADR-0055](adr/0055-decide-the-on-disk-layout-before-the-first-release.md)
