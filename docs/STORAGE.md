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

Rust unit-test builds substitute process-owned temporary home, config and data directories and use the file credential backend by default. An explicit override must resolve inside the process's temporary tree or a fixture handed to its child.

## Isolated desktop profile

Set `AUDIOGRAPH_PROFILE_DIR` to an absolute directory to isolate a run. This takes precedence over `AUDIOGRAPH_DATA_DIR`. An empty value fails with `storage_root/profile_dir_empty` and a relative value fails with `storage_root/profile_dir_relative`, before startup opens a writer. Packaged WDIO runs allocate a fresh temporary profile. The `wdio-e2e` binary requires the override. Its build configuration gives it a separate single-instance identity so it can launch alongside the desktop app.

| Inside the profile | Contents |
| --- | --- |
| `data/` | Session artifacts, recovery and layout marker |
| `data/logs/` | Active and archived logs |
| `credentials/` | Isolated file credential backend, including any plaintext test credentials. Profile mode bypasses the desktop keychain. |
| `settings/` | `config.yaml` |
| `app-data/` | Managed `models/` and legacy `settings.json` |
| `webview/` | WebView2 user data on Windows and WebKitGTK data and cache on Linux |

On Windows, a conflicting `WEBVIEW2_USER_DATA_FOLDER` fails startup with `storage_root/webview_profile_conflict`. WDIO clears that inherited variable. On macOS, WKWebView provides a nonpersistent website data store for the isolated window. Its browsing state lasts only for the run. [Tauri webview options](https://docs.rs/tauri/2.11.5/tauri/webview/struct.WebviewWindowBuilder.html#method.incognito)

### Read-only install mode

A real-provider run of the `wdio-e2e` build can use the install's own settings and saved keys without changing them. It sets `AUDIOGRAPH_E2E_READ_INSTALL=read-only` together with a profile. The decision is made once at startup, before the crash hook and the logger, and a later change of the environment does not change it. The repository's own end-to-end configuration removes the variable, and no CI workflow sets it. [Panel decision](reviews/2026-12-07-panel-real-provider-runs-under-profile-isolation.md)

| Situation | Startup result |
| --- | --- |
| Unset | Unchanged behaviour |
| Set in a build without `wdio-e2e` | `storage_root/read_install_requires_e2e_build` |
| Set to anything but `read-only` | `storage_root/read_install_invalid` |
| Set without a valid profile | The profile codes above |
| Set while `CI` or `GITHUB_ACTIONS` is set | `storage_root/read_install_in_ci` |
| The install has no canonical `config.yaml` | `storage_root/install_settings_missing` |
| The install's `config.yaml` cannot be read or parsed | `storage_root/install_settings_unreadable` |
| The install's `config.yaml` carries a credential inline | `storage_root/install_settings_inline_credentials` |
| The install's `config.yaml` selects AWS Transcribe or AWS Bedrock with the default credential chain or a named AWS profile | `storage_root/install_settings_machine_credentials` |
| The profile already holds a `settings/config.yaml` | `storage_root/read_install_profile_has_settings` |

While the mode is on, the app reads each allowed key once from the OS keychain under service `audio-graph`. It also reads the install's `credentials-state.yaml`, and a key marked deleted there reads as missing. It never opens `credentials.yaml`, so a key saved only in that legacy file reads as missing. To fix that, save the key once in the desktop app's Settings. That works only when the desktop app saves to the OS keychain: its default, or `keychain_with_file_fallback` while the keychain accepts the save. With `AUDIO_GRAPH_CREDENTIAL_BACKEND=file` a save goes to `credentials.yaml`, and the mode still reads the key as missing. The app reads the install's canonical `config.yaml` in the `com.rsac.audiograph` settings folder. It never reads the legacy `settings.json`. Usage reporting is off in that copy. The profile's own `settings/config.yaml` is never read in the mode, and startup refuses a profile that holds one: such a file would choose the endpoints the saved keys go to.

Every credential save, set and delete is refused with `credential/access_denied` before any store is called. Every settings write, including `save_settings_cmd` and the usage-reporting toggle, is refused with `storage_root/read_install_write_refused`. A command that takes an endpoint or a base URL from its caller does not use a saved key; without a key typed in the same request it returns `credential/audience_not_allowed` and sends nothing. A command that calls a provider's own fixed URL still uses that provider's saved key. Nothing is written to the install or the keychain, and the profile's `credentials/` folder stays empty.

The mode uses no credential that belongs to the machine instead of the app's store. AWS with the default credential chain or a named profile is refused with `credential/store_unsupported` before the AWS SDK is asked for credentials, and the AWS profile list comes back empty without opening the shared AWS files. Gemini through Vertex AI, which signs in with application default credentials or a service-account file, is refused with `invalid_configuration` when a Gemini session starts. With AWS access keys the SDK may still read the machine's shared AWS configuration for settings other than credentials.

To compare real storage around a run, use `python scripts/real-folder-fingerprint.py --snapshot before.json`, then `--compare before.json` after the process exits. Store the snapshot outside the compared directories. A mismatch exits with status 1 and names the affected group. The script reads entry metadata only. `--self-test` checks additions, edits and removals in temporary fixtures.

## Credentials

The desktop backend stores each allowed credential in the OS keychain under service **`audio-graph`** and account **`provider:<key>`**. For example, `provider:openai_api_key` names one entry. The entry's value is the secret. Keep plaintext secrets out of `config.yaml`, logs, screenshots and documentation.

The credential directory holds `credentials.yaml` for legacy import or explicit file storage, and `credentials-state.yaml` records migration state. `AUDIO_GRAPH_CREDENTIAL_BACKEND=file` explicitly selects plaintext file storage. `keychain_with_file_fallback` selects the keychain with file fallback. The default desktop mode uses the OS keychain. [Credential backend and entry construction](../src-tauri/src/credentials/mod.rs) · [ADR-0056](adr/0056-pause-credential-v2-with-a-dated-default.md)

## Layout marker and freeze policy

At startup AudioGraph reads `<session data root>/layout.json` before starting writers. An absent marker means layout 1. An explicit layout-1 marker is a regular JSON file such as `{"version":1}`, at most 4096 bytes. The reader never creates or rewrites it. An unsupported version (including a newer one), malformed or unreadable content, or a linked marker refuses startup with **`storage_root/layout_marker_refused`**. Builds predating the reader, including `v0.1.0-rc.1`, do not enforce this guard. [Marker reader](../src-tauri/src/layout_marker.rs)

Layout 1 freezes the identifiers **`.audiograph`**, **`audio-graph`** and **`com.rsac.audiograph`** in their roles above. ADR-0055 calls for a migrate-or-freeze decision before the first non-rc release. Preparing that release, a second installation with real data, resumed credential v2 work, or a maintainer request to move or sync a profile reopens the question. If none occurs by **2027-03-01**, the decision closes as **“frozen at layout 1.”** Any migration requires a separate ADR with the target tree and a procedure that preserves existing data. [ADR-0055](adr/0055-decide-the-on-disk-layout-before-the-first-release.md)

Before building a stable release, the release workflow checks the tagged commit for a new numbered ADR in `docs/adr/`. Record the outcome in its front matter with `status: accepted`, `supersedes: ADR-0055`, and either `layout-decision: migrate` or `layout-decision: freeze`. Prerelease tags and manual dry runs can proceed while the question is open. [Release gate](../scripts/check-release-layout-adr.py) · [Release workflow](../.github/workflows/release.yml)

**2026-12-06 — speaker-resolved graph reads (#735):** A materialized node with
`speaker_origin` displays the current user-confirmed group name only when
all spans of that origin agree on a group; otherwise it displays its
anonymous label. Linked active nodes in one confirmed group display as the
canonical origin's node (the earliest graph-order node if absent); edges
follow the representative, newly collapsed self-edges disappear, existing
self-edges remain, and duplicate folded relations keep the first edge id.
The live saved-graph view refreshes on speaker revisions independent of
Graph patches, as do reads after Stop, historical review, and session
export. Resolution is a view: materialized files, patch logs, and reducer
state retain stored names and bytes. Untied nodes and origin-free older
graphs are unchanged. See [panel Question A](reviews/2026-12-06-panel-goal-6-designs.md#question-a-how-does-a-speaker-rename-reach-the-saved-graph-735).
