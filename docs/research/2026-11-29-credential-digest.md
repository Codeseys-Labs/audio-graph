# Credential work: factual digest (Codeseys-Labs/audio-graph, master `fd2bb8dc`)

> **About this file.** A fact file given to the decision panel of 2026-11-29
> ([decision record](../reviews/2026-11-29-panel-storage-and-credential-decisions.md)).
> Written by Claude Sonnet 5.5 (high effort) at commit `fd2bb8dc`.
>
> It was written by reading source code, the repository's documents and the
> GitHub issue record. No test or app was run and no user config or keychain
> was opened.
>
> **How to read its evidence.** Each row names its source: a `path:line`, an
> issue comment (`521 28T18:24` is a comment on #521 of 2026-11-28 18:24Z), or
> an ADR line. "Seen in code", "not checked" and "inference" are marked where
> they apply. For the owed items, open status comes from the issue record; only
> B2, E2, G1, G3, G6, G7 and H1 were also checked in code.
>
> It is kept as the panel read it, with one session identifier removed. One
> correction found later: `keyring` 4.1.1 is the manifest requirement; the lock
> resolves 4.1.4. The open decision it describes in section 4 has since been
> settled (D5 in the decision record).

Read-only. No tests or app run; no user config or keychain opened. Paths are under `src-tauri/src/` unless they start with `docs/` or `src-tauri/`; `mod.rs` = `credentials/mod.rs`.
`521 28T18:24` = issue #521, comment of 2026-11-28 18:24Z (all dates 2026-11, UTC). "Design" = `docs/designs/legacy-credential-save-protocol.md`.
Issue states: #521 #598 #546 #541 #416 #601 #127 #152 #157 #209 #210 are all OPEN.

## 1. What runs today

| Fact | Detail | Source |
|---|---|---|
| Backend on all three OSes | `DefaultCredentialBackend` (legacy, "v1") | `mod.rs:896-903`, `1756-1762` |
| Keychain | `keyring` 4.1.1: Windows Credential Manager, macOS Keychain, Linux Secret Service. Service `audio-graph`, account `provider:<key>`; 24 allowed keys | `src-tauri/Cargo.toml:424`, `src-tauri/Cargo.lock:5836-5844`, `mod.rs:421-446`, `1173-1182` |
| Files | `<config>/audio-graph/credentials.yaml` and `credentials-state.yaml` (`migrated_keys`, `deleted_keys`, `superseded_keys`). `<config>` = `dirs::config_dir()`: normally `%APPDATA%`, `~/Library/Application Support`, `$XDG_CONFIG_HOME` or `~/.config` | `mod.rs:573-586`, `810-825` |
| Modes: **three**, chosen only by env var `AUDIO_GRAPH_CREDENTIAL_BACKEND` | default `os_keychain`; opt-in `keychain_with_file_fallback` (README: "for recovery testing"); opt-in file-only `file`/`credentials_yaml`/`file_fallback`. No UI setting found. The #598 design covers the first two | `mod.rs:1672-1716`, `README.md:136`, Design l.5 |
| Even in default mode the file matters | untracked file values are imported to the keychain; a differing file value overrides a `migrated` key | `mod.rs:1367-1402`, `1439-1498` |
| Reads are whole-store and can write | every load reads all keys, marks present keys, imports, finishes cleanup | `mod.rs:56-69`, `1322-1418` |
| Per-key `get` in production | only the TypeSafe stdin saver (an example binary) | `mod.rs:1981-2030`, `src-tauri/examples/save_typesafe_credential.rs:2` |
| Key at moment of need (1): cache | secrets hydrated into `AppState.app_settings` at startup, settings load/save, after key save/delete. AWS secret and session token are not hydrated | `lib.rs:600-621`, `commands.rs:8679`, `8727`, `13379`, `settings/mod.rs:1741` |
| Key at moment of need (2): fresh load | chat/card streams, transcribe start, readiness, endpoint probes, decision engine, AWS refresh call `load_credentials`/`try_load_credentials` | `commands.rs:3724`, `5050`, `7847`, `15099`, `15543+`; `decision/mod.rs:144,169`; `aws_util/mod.rs:234,309,440` |
| Writers | `save_credential_cmd` → `set_with_warning`; `delete_credential_cmd` → `delete_with_warning`; inline-settings migration → `set_credential` | `commands.rs:13331`, `13355`; `settings/mod.rs:1630-1636`, `2150` |

**Reachability of `credentials/` (32 `.rs` files, 49,302 lines, plus one golden file)**

| Part | Reachable from production? | Evidence |
|---|---|---|
| `mod.rs` (about 2,045 non-test lines of 5,104) | **Yes** | call sites above |
| `adapters/`, `domain.rs`, `service.rs`, `runtime.rs`, `filesystem_policy*` | **No** (compiled in, dormant) | `rg` finds no reference to these modules outside `credentials/`; `state.rs` never mentions credentials; `mod.rs` does not use them; modules carry `#[allow(dead_code)]` (`mod.rs:30-42`) |
| Production `CredentialRuntimeBackend` impl | **None exists** | every `impl` is in test code (`runtime.rs:1874+`, `adapters/native_keyring.rs:4493`) |
| `NativeKeyringCredentialStore::open` | no production caller; would refuse every root if called | `adapters/native_keyring.rs:80-93`, `authority_journal.rs:221-259`, `filesystem_policy.rs:156-157` |
| `fake.rs`, `test_support.rs` | test builds only | `mod.rs:35-36`, `43-44` |

## 2. Credential v2 (#521 and ADRs)

**Meant to replace** the monolithic store and migration with a typed backend-owned secret service: no plaintext readback to the UI, atomic per-set save/replace/delete, content-free errors, deterministic migration, delete cannot resurrect (#127 body).
**Problem as the ADRs give it:** native calls block past UI deadlines and cannot be cancelled; a timed-out replace may still commit and be overtaken; querying the store for status can block or prompt; a late-caught panic can leak private data (ADR-0052 l.11-16). The v1 Linux facade can unlock implicitly (ADR-0053 l.11-15). Source scans meant to enforce no-prompt were bypassed (ADR-0054 l.16-24).

### Built (line counts; "test" = test files and `#[cfg(test)] mod` blocks, approximate)

| Component | Total | Non-test | Test |
|---|---|---|---|
| `service.rs` | 8,126 | 2,947 | 5,179 |
| Linux Secret Service client, recovery, crypto (+ tests) | 5,527 | 1,956 | 3,571 |
| Native store + entry boundary (`native_keyring.rs`, `keyring_entry.rs`) | 5,503 | 1,051 | 4,452 |
| Filesystem policy and three OS detectors | 5,219 | 2,586 | 2,633 |
| Authority journal, held directory, macOS ACL FFI | 5,071 | 2,495 | 2,576 |
| `runtime.rs` (worker, admission, events) | 4,695 | 1,555 | 3,140 |
| Interaction gate (`native_interaction.rs`, includes platform policy) | 2,714 | 1,563 | 1,151 |
| macOS Keychain FFI + explicit recovery | 2,216 | 889 | 1,327 |
| Windows Credential Manager FFI + explicit recovery | 2,096 | 473 | 1,623 |
| `domain.rs` | 1,830 | 1,070 | 760 |
| `fake.rs`, `test_support.rs`, `adapters/mod.rs` | 1,201 | 23 | 1,178 |
| **v2 total** | **44,198** | **~16,600** | **~27,600** |

Closed since #521 was filed (per its comments): original items 1, 3-6, 8, 9 (PR #537); lease and stage correctness (#553, #583); held roots, POSIX rename, parent barriers, repair (#570); refusal scope and external-commit signal (#573).

### Owed before enablement: 42 items

**D** = design decision open (11). **S** = design settled or fix described, not built (27). **U** = built but unproven (4). **H** = needs real hardware, a person, or a packaged/signed build.
Open status is from the issue record (no later comment records a fix); only B2, E2, G1, G3, G6, G7, H1 were also checked in code.

| ID | Item | Kind | Source |
|---|---|---|---|
| | **Windows protection (5)** | | |
| A1 | In-place repair cannot make a root exclusive (old handles keep access); 3 options | D | 521 28T18:24 #1; ADR-0052 l.134-142 |
| A2 | A journal with a widened DACL is read as-is until next publication; 3 options | D | 521 28T19:09 |
| A3 | Repair changes children that have no recorded refusal of their own | S | 521 28T18:24 #2 |
| A4 | Retried repair after partial ownership change can report `Unchanged` and skip reopen | S | 521 28T18:24 #3 |
| A5 | User-facing explanation for a refused owner (Windows repair built; Unix refusal stands) | S | 521 28T06:52 #6, 28T11:58 |
| | **Filesystem qualification (4)** | | |
| B1 | Ancestor chain not qualified (another principal could steer root resolution) | D | 521 28T16:53; ADR-0052 l.132 |
| B2 | Both evidence-profile tables empty and no OS release probe, so production refuses every root | S, H | `filesystem_policy.rs:156-157`; `authority_journal.rs:221-230`; #210 |
| B3 | Power-loss survival of the rename: no Windows contract; unqualified on both platforms | U, H | 521 28T11:58, 28T13:00 |
| B4 | Windows detector cannot identify arbitrary third-party sync folders | D | 521 28T06:01 #3 |
| | **Lock identity (0)**: original item 3 and the moved-namespace split are recorded fixed | | 521 28T05:27, 28T15:46 |
| | **Journal durability and rollback (8)** | | |
| C1 | Rollback floor is in memory; a restarted process accepts an older journal | D | 521 28T09:54; ADR-0052 l.64-67 |
| C2 | Same-epoch restore that drops a pending activation is undetectable; needs a journal-format change | D | 521 28T13:00, 28T13:19 |
| C3 | Observed activations lost across a same-epoch reopen | S | 521 28T18:24 #4 |
| C4 | Recovery returns `Missing` after repair refreshes the cache | S | 521 28T18:24 #5 |
| C5 | Definite journal failure after a native change (and readback contention) stays `CommitUnknown`, no reconciliation | D | 521 28T15:46 |
| C6 | Set-scoped staging refusal keeps the reservation; writes to other sets are refused | S | 521 28T17:22 #4, 28T22:40 #4 |
| C7 | Journal-publication contention maps to `Unavailable` | S | 521 28T20:13 #5 |
| C8 | Separate authority failures from active-entry lookup failures in the lease read | S | 521 28T17:22 |
| | **Two-service interleavings and runtime (4)** | | |
| D1 | Stalled settings call names no operation; stalled until restart | S | 521 28T19:52 |
| D2 | `events_since` misses interior external-only gaps | D | 521 28T13:19, 28T20:13 #5 |
| D3 | Recovery's second session does not check the stage | S | 521 28T22:40 #2 |
| D4 | `commit_active_activation` does not mark stalled on `StalledWorker` | S | 521 28T22:40 #3 |
| | **Settings port (3)** | | |
| E1 | Fencing-generation durability unspecified (restart, restore, older build) | D | 521 28T22:40 #1 |
| E2 | Production settings-activation port (#161); only an `Unsupported` stub | S | `service.rs:293` |
| E3 | Restore opaque settings-authority identity binding before migration | S | #521 body (composition) |
| | **Composition into the app (5)** | | |
| F1 | Explicit recovery reachable only from an explicit user command | S | #521 body; #157 comment 28T03:47 |
| F2 | Quiesce v1 or route it through the same gate before claiming no-prompt | S | #521 body |
| F3 | Windows recovery `Ready` on a missing marker must never authorize init or import | S | #521 body |
| F4 | Fresh-install "nothing configured" answer (moved to #209) | S | 521 28T10:29, 28T11:58 |
| F5 | macOS entitlement statuses give "repair permissions" advice a user cannot follow | D | 521 29T07:02 |
| | **Linux adapter (8)** | | |
| G1 | Sealed change A: move into `credential-native` crate (crate absent); macOS check unverified | S | ADR-0054 rollout 2; 152 28T15:15 |
| G2 | Sealed change B: leaf gate, typed send, lint, delete bypassable scans | S | ADR-0054 rollout 3; 152 28T14:48 |
| G3 | Linux `KeyringBoundary` and outcome mapping; factory returns `Unsupported` | S | `adapters/native_interaction.rs:456-460`; 152 28T13:26 #3 |
| G4 | Positive worker-thread marker | S | ADR-0053 l.250-257 |
| G5 | Linux "still locked" marked set-scoped, with a test | S | 152 28T13:26 #5 |
| G6 | Arm the factory (separate authorized gate change + digest) | S | ADR-0054 rollout 5 |
| G7 | No Linux journal root or root qualification: both return `Unsupported` (seen in code; no issue comment I read lists it) | D | `authority_journal.rs:215-218`, `257-261` |
| G8 | Real daemon owner lookup and real desktop prompt never exercised (#153) | U, H | 153 28T13:26 |
| | **Import of legacy keys (2)** | | |
| H1 | Typed legacy native-locator import/cleanup port (#159). v2 uses namespace `com.codeseys.audiograph.credentials`, not `audio-graph` | S | #521 body; `adapters/keyring_entry.rs:12` |
| H2 | Explicit migration of keychain, YAML, state, inline settings (#160) | S | #160 body |
| | **Packaged evidence (2)** | | |
| I1 | Packaged no-prompt evidence, Windows and macOS (locked, unlock, cancel) | U, H | #521 body; 521 28T06:01 |
| I2 | Full packaged vertical on three OSes, incl. Windows journal/authority pairing across upgrade and reinstall | U, H | #210 body |
| | **Tests (1)** | | |
| T1 | Two-service schedule test coverage; what #583's fix round left out is not recorded | S | 521 28T22:40 #5 |

**Need hardware, a person or a signed build (an agent cannot provide):** B2 evidence manifests, B3 power loss, G8 real Linux desktop (GNOME Keyring prompt), I1, I2. Release signing is optional in CI and `signingIdentity` is null (`.github/workflows/release.yml:14-17`, `src-tauri/tauri.conf.json:35`); whether signing secrets exist was not checked.
Not counted: optional file-v2 qualification (521 28T06:01); consumer-cutover issues not raised in #521 (section 5).

## 3. Legacy backend defects

| Issue | What a user sees | How often (issue's evidence) | Design | Size as stated | v2: removes or inherits |
|---|---|---|---|---|---|
| **#598** save/unlock protocol | R1: after a key is saved while the keychain is unavailable, the old key returns on unlock (first load); the next load shows the new one | Fallback mode only (opt-in). No field report. R2/R3 were in unmerged #590 rounds | Yes, merged (#599); one open decision, no code | Test seams, exhaustive test and oracle, code in 7 row groups, 3 wrapper changes, 3 UI acceptance criteria, 3 tests rewritten (598 29T07:18). No estimate. Also changes default-mode behaviour (Design l.260-291) | Removes: no live override or fallback in v2 (ADR-0052 l.183-187). Importer must still read the same three stores (#160) |
| Same, carried by #598 | `was_deleted` stays false when the state read fails; load and `get` can disagree | No field report | In #598's scope | Part of #598 | as above |
| **#546** remainder (5) | (1) plain `delete` reports partial delete as failure; (2) delete (and save) shows failure after commit when LLM client sync fails; (3) plaintext entry stays on disk while keychain unavailable; (4) lost/rolled-back state file re-exposes a deleted copy; (5) no next step for a broken leftover file | (1) no production caller; (3) fallback mode; (4) needs a partial delete first. No field report. Original two defects fixed by #590 | No design (5: proposal only) | Not stated | (1),(3),(4),(5) go with the backend. (2) is in `commands.rs` (`13370-13397`), outside the store: not removed unless #162 rewrites it |
| **#416** YAML shadows keychain | Repeating 401s; plaintext key on disk | **Only one with a field report** (one session, identifier omitted: warning logged, did not fire). App saves now clear the file entry (PR #94, `mod.rs:937-963`, `1610`); hand edits still override, with a warning and `file_override` label | None; 3 fix directions, incl. "keychain wins" | P3; not stated | Removes (YAML import-only). Note: #598 design **keeps** the hand-edit override (Design l.42) |
| **#601** Express Setup presence | Keychain locks while Express Setup is open: saved keys vanish, no notice | Fallback mode only (`mod.rs:1409-1416`). "Read, not run"; no field report. Still present (`src/components/ExpressSetup.tsx:386-388`) | None; "wanted" list with 2 choices to make | Not stated | Superseded: #204 moves Express Setup to v2 status |
| **#541** error codes | Windows only now: Credential Manager failures show as `internal`, no recovery action | Needs a keychain failure. No field report. Linux, macOS, files fixed by #603 | 3 options; recommendation "leave it"; user has not decided | Not stated; option 2 "risky" | Removes (v2 has its own Windows adapter). v2 has F5's macOS wording problem |

## 4. The open decision on #598

**State:** keychain reachable; `credentials.yaml` unreadable (e.g. corrupt); the key is `migrated` (normally lives in the keychain). A save first marks the key `superseded` in the state file ("ignore the YAML for this key"), then writes the keychain, which is the commit. The keychain write is **refused** (or fails and a read-back shows it did not land). The save reports failure. Should it then remove the `superseded` mark?
(Design, "Save → Keychain available, file unreadable"; "A keychain write that fails"; "Marks a refused keychain write leaves behind"; "The accepted residual: state E"; "For the implementation → Notes".)

| Choice | Costs |
|---|---|
| **Leave the mark** (what the table currently does; it has no rollback steps) | If the user had hand-edited the YAML to a different value ("state E"), that edit is lost although the save "failed": after the file is repaired the key reads the older keychain value and the next healthy load deletes the edit. Without a hand edit the document records no difference in values read. The model pins this loss |
| **Remove the mark** | One more state-file write on the failure path that can itself fail (leaving the first outcome), and a first exception to the no-rollback rule |

To be decided before the file-unreadable row group is coded; run the model's `named()` E cases against the choice (598 29T07:18).

**Four unresolved notes from the last design review** (598 29T07:25):
1. The test oracle allows only old or new value after `commit_unknown`; in state E a third (older keychain) value can appear.
2. `get` with both stores unavailable changes the error code for migrated and superseded keys too; only the deleted-key change is listed.
3. The C′ source label: the document calls `file_fallback`/`credentials_yaml` "#590's labels", but #590's first load shows `os_keychain`. Choose deliberately.
4. `DefaultCredentialBackend::delete` also turns a warning into an error; the post-commit warning contract covers saves only (see #546).

## 5. Dependencies

| Chain / relation | Source |
|---|---|
| #521 gates **enabling** native operations; a dormant runtime may be composed in `AppState` (#157) first | #157 comment 28T03:47 |
| #158 → #159; #157 + #159 → #160 → #203 | issue "Blocked by" lines |
| #157, #158, #161 → #162 → #204 (also #161), #205 | same |
| #157 → #163/#164/#165 → #166 → #167 → #206 (also #205), #208 (also #162, #205); #162+#204+#205 → #207 | same |
| #167, #203-#208 → #209 → #210 (also #160, #162, #153, #154) → #211 (v1 retirement; also #209) | #209, #210, #211 bodies |
| Linux: #152 → #153 → #210; order inside #152: change A → B → boundary + marker → arm | ADR-0054 rollout |
| C1 and C2 must both be decided before #209 | 521 28T09:54, 28T13:19 |
| Rollback to v1 is exercised before any v2-only mutation; v1 stays until #211 | #209, #211 bodies |
| Shared by legacy and v2: closed error codes and recovery actions (IPC contract), crash-redaction scope, `fs_util`; macOS and Linux error tables are mirrored from v2 into v1 | `mod.rs:46`, `87-129`, `264-304`; 521 28T06:01 |
| Not shared: storage namespace, files, save protocol, runtime, tests. #598 design leaves v2 untouched | Design l.5 |
| Thrown away at cutover: #598 backend code, #541 Windows, #546 (1,3,4,5), #416 precedence change, #601 caller fix | ADR-0052 l.183-187; #204, #211 bodies |
| May outlive it: #546 (2); knowledge of the three-store states for #160; UI copy (reuse not established) | inference from rows above |
| #563 is merged, so "`src/store/` is owned by #563" no longer holds work back | `gh pr view 563`; 546 29T04:26, #601 "Rules" |

## 6. Decisions already recorded (say so before reopening)

| Decision | Source |
|---|---|
| One dedicated backend worker; cached content-free status; only explicit diagnose/unlock/repair is interactive; no fallback to v1 or plaintext; v2 migration explicit, YAML import-only | ADR-0052 |
| Linux v2: own client on zbus 6 (supersedes the fork plan); factory stays `Unsupported` until qualified; that is a gate, **not** a permanent v1 carve-out | 152 28T05:19; ADR-0053 |
| KWallet interactive recovery and KeePassXC unsupported; daemon must own `org.gnome.keyring` | ADR-0053 l.185-192, 295-308 |
| Prompt rule enforced by a crate boundary, not more scanning (unanimous) | 152 28T14:58; ADR-0054 |
| Rustix pins moved to `=1.1.5`; `zbus::block_on` for the sync worker | 152 28T07:19-07:23 |
| #598: **V1** chosen (zero-finding candidate rejected: it hides every saved key when a leftover YAML is corrupt); one accepted residual (state E); no new on-disk field; brand-new key with unreadable file is refused, shipping only with its message | 598 29T04:25, 29T05:57, 29T07:18 |
| #546 and #541 rank below the v2 cutover (#209); "do it where v1 stays reachable" | #546, #541 bodies |
| v2 scope tradeoff: PR #573 merged dormant with two known interleavings (later addressed in #583) | 521 28T20:13, 28T21:14 |
| ADR-0019 not ratified unchanged; ADR-0052 narrows it (ADR-0019 still "proposed") | 127 27T20:27; `docs/adr/0019-*.md` |

## 7. Unknowns that would change the order

| Unknown | Why it matters |
|---|---|
| Does anyone run `keychain_with_file_fallback`? It is env-var only | R1 (#598's headline) and #601 occur only there |
| Is #598 still wanted at full size, given v1 is to be replaced? No comment weighs its cost against v2 | largest legacy item, discarded at cutover |
| No schedule or effort estimate for v2 cutover; about 20 open issues in its chain | decides how long v1 defects stay live on every OS |
| Are test machines, a Linux desktop, power-loss rigs and signing identities available? | B2 blocks any v2 operation on Windows and macOS; I1/I2 block v1 retirement |
| Is the read-back-after-keychain-error behaviour accepted? The design proposes it "for acceptance"; the plan includes it; no explicit acceptance seen | changes a live save path |
| Is the #416 field case a hand edit or a pre-#94 leftover? Not stated | decides whether anything beyond precedence is broken |
| #127 cites `docs/adr/0035-backend-owned-credential-service.md` and a threat model; neither is on master | acceptance asks for an accepted threat model |
| A3, A4, C3-C8, D3, D4 were not re-verified against current code | some could already be fixed or differ |
| Pending user decisions: #541 Windows; A1, A2 options | blocks closing those |
