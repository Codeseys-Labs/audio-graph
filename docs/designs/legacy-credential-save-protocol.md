# Legacy credential save and unlock protocol

Status: proposal for review (#598), redrawn after the design review on #598. No code yet. This document is the table the code will be written to and the test plan that will hold it. Every order below has been run through the executable model in [`legacy-credential-save-protocol-model/`](legacy-credential-save-protocol-model/), policy `FINAL` in `candidate_v1.py`.

Scope: `DefaultCredentialBackend` in `src-tauri/src/credentials/mod.rs`, in `os_keychain` and `keychain_with_file_fallback` modes. File-only mode (`credentials_yaml`) has one store and is out of scope. The credential v2 runtime (`service.rs`, `runtime.rs`, `adapters/`) is untouched.

## Stores

- **K: the OS keychain.** One value per key. It may be unavailable (locked, or no backend), refuse one write, or report an error for a write that landed.
- **F: `credentials.yaml`.** Values, written by temp file and rename, so one write replaces the whole file.
- **S: `credentials-state.yaml`.** The sets `migrated_keys`, `deleted_keys` and `superseded_keys`, written the same way.

No write spans two stores. Every operation reads S first and fails, writing nothing, if S cannot be read.

No new on-disk field. The design uses #590's three sets only.

## Key states

A key is **deleted**, **superseded**, **migrated** or **untracked**, the first of these that S records. "Untracked" means the file may hold the key's authoritative value.

| State | S | K | F |
|---|---|---|---|
| A | untracked | empty | no entry |
| B | untracked | empty | entry |
| C | untracked | value | no entry |
| C equal | untracked | value | the same value |
| C′ | untracked | value | a different value |
| D | migrated | value | no entry |
| D equal | migrated | value | the same value |
| D empty | migrated | empty | no entry |
| E | migrated | value | a different non-empty value (a hand edit) |
| E empty | migrated | empty | an entry (a hand edit) |
| SUP | superseded | value or empty | anything |
| DEL | deleted | anything | anything |

## Reads

A read returns a value, **absent**, or **unavailable**. First match wins:

1. **Deleted:** absent.
2. **Superseded:** the keychain's value, absent if the keychain is empty. Unavailable if the keychain is unavailable. The file is never consulted.
3. **Migrated:** unavailable if the keychain is unavailable. Otherwise, the file's entry if the file is readable and holds a non-empty value different from the keychain's (the hand-edit override, as on master). Otherwise the keychain's value, also when the file is unreadable.
4. **Untracked:** unavailable if the file is unreadable. Otherwise the file's entry if it has one. Otherwise the keychain's value, or absent if the keychain is unavailable.

In `os_keychain` mode with the keychain unavailable, every read is unavailable and a load returns the keychain's error, as on master.

Rule 4's last clause differs from the wording on #598 ("else the keychain's value"). With the keychain unavailable, an untracked key that is not in the file reads absent, not unavailable. Otherwise every key never saved (state A) would read unavailable whenever the keychain locks. #590 behaves the same way and shows the keychain-unavailable notice. The model encodes this clause.

Reads per state and view, in `keychain_with_file_fallback` mode:

| State | K and F available | F unreadable | K unavailable | Both unavailable |
|---|---|---|---|---|
| A | absent | unavailable | absent | unavailable |
| B | file value | unavailable | file value | unavailable |
| C | keychain value | unavailable | absent | unavailable |
| C equal | the value | unavailable | the value | unavailable |
| C′ | file value | unavailable | file value | unavailable |
| D, D equal | keychain value | keychain value | unavailable | unavailable |
| D empty | absent | absent | unavailable | unavailable |
| E | file value | keychain value (residual, below) | unavailable | unavailable |
| E empty | file value | absent (residual) | unavailable | unavailable |
| SUP | keychain value or absent | keychain value or absent | unavailable | unavailable |
| DEL | absent | absent | absent | absent |

With both stores unavailable, a load fails with the file's code, as master does; `get` returns the result in the table.

How a load reports a key that reads unavailable: the value is left out of the snapshot and its source is `error`, which the frontend already labels ("Credential store error"). The snapshot carries the reason as on #590: `legacy_file_warning` when the file is unreadable, `keychain_unavailable` when the keychain is. `get` returns the unavailable store's error.

## Two classes of finding

- **Safety (never allowed):** a read returns a value older than the committed one; or the value of a save that reported failure; or the value of a save that has not committed. Also, the committed value being in no store. `commit_unknown` is a third outcome, neither success nor failure: it is returned as an error, but after it a read may return the old value or the new one.
- **Availability (listed and judged):** a read changes between a value and unavailable or absent without a commit, or an operation is refused that #590 accepts.

The model also records reads that return **absent while a committed value exists and the keychain is available**. It lists them separately: they hide the user's key. The final design has them only from state E.

## Save

Each arrow is one single-store write. **Bold** marks the commit point. A failure before the commit point reports failure. A failure after it reports success, with a warning where #590 gives one.

### Keychain available, file readable

| State | Order |
|---|---|
| DEL | K := v → **S −deleted +migrated +superseded** → F −entry → S −superseded |
| SUP | **K := v** → F −entry → S −superseded +migrated |
| D, D equal, D empty | S +superseded → **K := v** → F −entry → S −superseded |
| E, E empty | S −migrated → K := v → **S +migrated +superseded** → F −entry → S −superseded |
| A, C | S +migrated → **K := v** |
| B, C equal, C′ | K := v → **S +migrated +superseded** → F −entry → S −superseded |

A file with no entry for the key takes no F write. Each final state is the one #590 leaves: `migrated`, no `superseded`, no file entry. So the healthy-store golden holds.

### Keychain available, file unreadable

| State | Order |
|---|---|
| DEL | K := v → **S −deleted +migrated +superseded** |
| SUP | **K := v** |
| Migrated (D, D equal, D empty, E, E empty) | S +superseded → **K := v** |
| Untracked (A, B, C, C equal, C′) | Refused, nothing written. The error is the file's code. |

`superseded` keeps a leftover file entry from being served once the file is readable again. The next load's housekeeping removes it.

### Keychain unavailable, `keychain_with_file_fallback` mode

| State | Order |
|---|---|
| DEL | F := v → **S −deleted −migrated −superseded** |
| SUP | F := v → **S −superseded −migrated** |
| Migrated | S −migrated → **F := v** |
| Untracked | **F := v** |

The F write is a read-modify-write that keeps every other entry. With the file unreadable, or in `os_keychain` mode, the save is refused with nothing written: the keychain's code in `os_keychain` mode, the file's code otherwise.

### A keychain write that fails

- **Before the commit point** (B, C equal, C′, E and DEL), the keychain write is masked: by the file entry in B, C equal and C′, and in E once `S −migrated` has made it C′; by the tombstone in DEL. A refusal there, in `keychain_with_file_fallback` mode with the file readable, continues as the keychain-unavailable row for the state the stores are now in: the marks already written, not the starting state. Otherwise the save reports the keychain's error.
- **At the commit point** (A, C, D, SUP, and the file-unreadable SUP and migrated rows), the backend reads the key back after an error, because a keychain can report an error for a write that landed:
  - the key holds v: the write landed, and the operation continues as if it had succeeded;
  - the key does not hold v: the write did not land, and it is handled as a refusal before the commit point;
  - the read back fails: the save returns `commit_unknown` as an error, not as a warning, because the write may not have landed. The code already has copy in both languages and recovery action `reconcile`. Reads then return the old value or v, never a third. The next save or delete settles it.

The model shows why the read back is needed: without it, a keychain write that lands and reports an error is a safety finding from one fault in six states (see Model results). The read back is new behaviour on a live save path. Master reports the keychain's error whether or not the write landed. It is proposed here for acceptance on review.

### Marks a refused keychain write leaves behind

There is no rollback. A rollback is one more write that can fail. The marks left behind are already classified, and the model checks that they read the same as the state before them:
- **D plus `superseded`** (from `S +superseded`): reads the keychain's value in every view and mode, as D does. The next load's housekeeping turns it back into D.
- **A plus `migrated`** (D empty, from `S +migrated`): never reads a value, as A never does. Two availability differences: with the file unreadable it reads absent instead of unavailable; with the keychain unavailable in fallback mode it reads unavailable instead of absent. Absent is A's committed state.
- **E after `S −migrated`** is C′: it reads the file's value, which is E's committed value.

In fallback mode with the file readable, the keychain refusal goes on to the fallback row, whose commit removes these marks.

## Delete

Exactly #590's `delete_with_warning`, in both modes and whether or not the keychain is available:

**S +deleted +superseded** (removing `migrated`) → F −entry → S −superseded, only if the file write succeeded → K delete.

- A file write failure keeps `superseded` and still goes on to the keychain delete.
- A keychain delete failure is a warning: the keychain's code in `os_keychain` mode; in fallback mode, `legacy_cleanup_required` if the file entry is still there, or no warning.
- Only a failure to write the tombstone is an error, and then nothing has changed.

## Load and `get`

Reads follow the rule above. Housekeeping writes happen only with the keychain available and the file readable. In that view they never change what a read returns. After a later lock or file change, a read can differ between a value and unavailable or absent, as with #590's housekeeping; the model counts these as availability.

| State | Load writes | `get` writes |
|---|---|---|
| SUP with a keychain value | F −entry → S −superseded +migrated | the same |
| DEL with `superseded` | F −entry → S −superseded (as #590) | the same |
| B | K := file value → S +migrated (import, as #590) | none |
| C, C equal | S +migrated | none |
| C′, E, E empty | none | none |
| anything else | none | none |

A load never promotes a file value into the keychain over an existing keychain value. It writes nothing for C′ or E. #590's load marks every key present in the keychain `migrated` before reading the file (`mark_present_keys`), even with the file unreadable. That turns C′ into E and E's override wins on the next read. The new load does not.

### A partly locked keychain

`get` reads one key from the keychain. A load reads every key, and one key's error fails the keychain read for the whole store, as on master:
- in fallback mode, the load reads every key as if the keychain were unavailable and sets `keychain_unavailable`;
- in `os_keychain` mode, it returns the keychain's error.

So `get` can return a value that the same moment's load does not:
- in fallback mode, the load reports unavailable for a migrated or superseded key, and absent for an untracked keychain-only key (C), where `get` returns the keychain's value;
- in `os_keychain` mode, the load fails for every key.

Two different values cannot occur: with the keychain unavailable, a read serves only the file entry that an untracked key's `get` serves too. The model asserts this over every reachable state and counts the differences above.

### The file unreadable and the keychain unavailable

- In fallback mode, the load fails with the file's code, as master does.
- In `os_keychain` mode, it fails with the keychain's code.
- `get` in fallback mode returns the per-key result: absent for a deleted key, the unavailable store's error otherwise. In `os_keychain` mode it returns the keychain's error.

What the user sees today, and keeps seeing: the startup probe shows the Get-started fallback. With `corrupt_record` it shows the credential-file repair card, and with any other code the retry card. Nothing says the keychain is also unavailable. Missing copy is listed below; this PR adds no UI.

## States with no row in the first table

- **SUP with an empty keychain:** reads absent, or unavailable with the keychain unavailable. The file entry is ignored. It is reached by a crash between `S +superseded` and `K := v` in a D empty save, where absent is the committed state. Load writes nothing for it; a save takes the SUP row.
- **D empty:** reads absent, also with the file unreadable, and unavailable with the keychain unavailable. A save takes the D row.
- **E empty** (a hand edit after the keychain entry went away): reads the file's value with the file readable. With it unreadable, it reads absent, part of the accepted residual. A save takes the E row.
- **S unreadable:** every operation fails with S's code before writing anything. Load and `get` fail as on master. A save is refused where #590 writes the keychain first and returns a warning (listed below).
- **S unwritable:** a refused S write before or at the commit point refuses the save. After it, the save succeeds with a warning.
- **A keychain write with an unknown outcome:** see "A keychain write that fails".
- **The first table's claim states** (a claim with no entry, a claim with `superseded`): gone with the claim.

## The accepted residual: state E

State E is a `migrated` key whose file entry was edited by hand to a non-empty value different from the keychain's. E empty is the same with no keychain value. While the file is unreadable:
- the override is not honoured: reads return the keychain's value, or absent for E empty;
- a save made then commits with `S +superseded`, `K := v`. The override is superseded and is not served after the file is repaired.

Master and #590 behave the same way. Every safety finding the model reports for the final design starts in E or E empty, and so does every "absent while a committed value exists" record. A test pins both behaviours.

Refusing these saves, and reading these keys as unavailable, removes the residual. That is the model's `REPAIRED` policy. It takes every saved key away from a user whose leftover `credentials.yaml` is corrupt, and it was rejected on #598.

## A brand-new key while the file is unreadable: refused

Saving an untracked key whose keychain entry is empty, while the file is unreadable, is refused. Both orders proposed for it fail the bar of "no safety finding at one or two faults":
- **K := v, then S +migrated +superseded (commit), deleting the keychain entry on failure.** One safety finding at two faults: a read between the two writes, with the file readable again, returns the uncommitted value.
- **S +migrated +superseded, then K := v (commit), removing both marks on failure.** No safety finding at one or two faults, and two rules at three or more in pairs. It also hides the user's key.
  - In state B, where the unreadable file holds the committed value, a read after the first write returns absent: one fault.
  - After a crash between the two writes, or a refused keychain write whose undo also fails, the key reads absent once the file is readable again, until the next save. No load clears `superseded` while the keychain is empty.
  - In pairs, the hiding also occurs from A, D empty, DEL and SUP, where the first operation left the committed value in the file.

A user with a corrupt leftover `credentials.yaml` cannot add a new provider key until the file is repaired or removed. The save error is the file's code. Its copy is generic (listed below).

## Changes against #590

### Values

- **C′ reads the file's value,** where #590 reads the keychain's. C′ is what a fallback save leaves after the keychain unlocks, so the fallback value wins from the first read (R1). #590 returns the keychain's value until a load has marked the key `migrated`, and the file's value after that.
- **E empty:** `get` returns the file's value as the load does. #590's `get` returns absent.
- **SUP with the keychain unavailable** reads unavailable. #590's fallback filter serves the leftover file entry, which is the value the keychain write superseded.

### Availability

- An untracked key with the file unreadable reads unavailable, and a save is refused. #590 serves and saves through the keychain.
- A `superseded` key ignores the file while the keychain is unavailable (above).
- Migrated keys read unavailable with source `error` while the keychain is unavailable. #590 reports them absent and `missing`.
- A save is refused at a mandatory S write that #590 acknowledges with a warning:
  - `S +migrated` in A and C;
  - `S +superseded` in D;
  - `S −migrated` in E;
  - the `S +migrated +superseded` commit in B, C equal and C′;
  - S unreadable.
- A fallback save of a `migrated` key removes `migrated` before its commit. A keychain-unavailable read can then see the file's current entry, or absent, slightly early. Never another value.
- An A or C save with the keychain available writes `S +migrated` first. A keychain-only value then becomes readable through an unreadable file before the commit. The value read is the current one.

Counts are in Model results. The model lists every case by state, operation and event.

## Statements about master, corrected

Master here is #590 (`a74114c`):
- **A `superseded`-only key with the keychain unavailable,** in fallback mode, reads the file's entry: `clear_tracked_keys` clears `migrated_keys` and `deleted_keys` only.
- **A delete in `os_keychain` mode with the keychain unavailable** still runs: it writes the tombstone, cleans the file entry and drops `superseded`, then returns the keychain's error as a warning (`Ok(Some(e))`).
- **`get` is per key.** The load fails over the whole store when one key's keychain read fails. In fallback mode it then serves the filtered file for every key. In `os_keychain` mode it returns the error.
- **With the file unreadable and the keychain unavailable,** the load returns an error: the file's in fallback mode, the keychain's in `os_keychain` mode.
- **A keychain-available save writes the keychain first,** then S (`+migrated +superseded`), then cleans the file. A failed S write is a warning unless the key was deleted. With the file unreadable, the save returns `Ok(None)` and leaves `superseded` set.
- **Every healthy load marks each keychain-present key `migrated`** before reading the file.

## Older builds

No promise is made for an older build writing the same files, beyond what it already does on master. With no new field, there is nothing for it to misread or carry forward.

The model's zero-fault downgrade finding runs through the whole-store `CredentialBackend::save`. Production does not call it:
- `with_backend` in `mod.rs` is used only by load, `set_with_warning` and `delete_with_warning`;
- `DefaultCredentialBackend` overrides `set` and `delete`, so the trait defaults that call `save` are never reached for it;
- the public whole-store wrapper was removed (NOTE cred-review m2);
- `DefaultCredentialBackend::save` and `KeychainCredentialBackend::save` are called only from tests.

The remaining downgrade findings are the old writer's own defects: R1, and failures reported after the only copy was overwritten.

## Model results

`python -I -B candidate_v1.py` in the model folder runs every policy below in about 30 minutes. `--reproduce` reruns V1 as decided on #598 with every new flag off; its counts match `run_v1_pairs.py`.

Each policy is run from 46 starting states: the table's ten named states, plus every SUP combination of keychain value, file entry and `migrated` (12), and every DEL combination with `migrated` and `superseded` (24). It covers every operation, both modes and every view. Each run is repeated:
- with a refusal at each write;
- with a crash after each write;
- with a keychain write that lands and reports an error;
- with a lock, unlock or file readability change at every cut.

Each interrupted run is then followed by every second operation in every view. "Events" counts every failing check; "rules" counts distinct findings by stage, kind, state, operation and step. "Outside E" counts safety rules whose first operation does not start in E or E empty.

| Policy | Single cases | Paired cases | Safety events at 1 / 2 / 3+ faults | Safety rules outside E |
|---|---|---|---|---|
| V1 as decided on #598 | 11,930 | 981,757 | 128 / 704 / 14,382 | 0 |
| V1 with #590's delete | 18,406 | 2,261,463 | 148 / 768 / 16,614 | 0 |
| **Final** (`FINAL`) | **20,334** | **2,586,409** | **170 / 776 / 18,166** | **0** |
| Final, but a deleted key's save cleans the file before its commit | 19,950 | 2,478,505 | 170 / 776 / 18,166 | 0, with 55 new refusals instead of 39 |
| Final, without the read back | 20,542 | 2,622,395 | 2,360 / 10,244 / 177,962 | 465: 96 from one fault, in A, C, D, D equal, D empty and SUP |
| Final, plus a brand-new key saved K first | 20,418 | 2,603,330 | 170 / 786 / 20,354 | 42, the first at two faults |
| Final, plus a brand-new key saved S first | 20,434 | 2,606,702 | 170 / 776 / 18,586 | 2, at three faults or more. It also hides a committed value in A, B, D empty, DEL and SUP, from one fault in B |

For the final policy:
- **Safety rules:** 9 at one fault, 18 at two and 63 at three or more, all from E or E empty.
- **Hiding a committed value** (absent with the keychain available): 9 / 18 / 13 rules, all from E or E empty.
- **Availability in single runs:**
  - 39 refusals that #590 acknowledges;
  - 2,528 changes between a value and unavailable or absent that #590 does not make;
  - 12,589 that #590 makes too.

  By state they are the classes listed under Changes against #590.

Named reproductions under the final policy:

| Case | Result |
|---|---|
| R1: fallback save `v2` of a `migrated` key, unlock, read, load | The first read and every later read return `v2`. After the load: `v2`, or unavailable where a store is |
| R1 with a delete before the fallback save | The same |
| R2: fallback save `v2`, then a keychain-available save `v3` refused at `S +migrated +superseded`, then load | `v2` |
| R3a: migrated keychain-only key saved with the file unreadable | Acknowledged; reads `v3` |
| R3a: superseded key saved with the file cleanup refused | Acknowledged; reads `v3` |
| R3a: untracked key (file only, differing, keychain only) saved with S unwritable | Refused; reads unchanged |
| R3b: keychain-available save of C′ or B, crash after `K := v3`, or K and F both refused | Reads stay `v2`, or unavailable with the file unreadable |
| Brand-new key with the file unreadable | Refused, nothing written |
| Keychain error at the commit point in A and D | Read back confirms: acknowledged, reads `v3`. Read back fails: `commit_unknown`; reads the old value or `v3` |

Outside the enumeration:
- **Partly locked keychain:** 87 reachable states × file readable or not × both modes. That is 348 checks of `get` against a whole-store load, with no case of two different values. Where they differ, `get` returns the keychain's value and the load returns unavailable, or absent for C in fallback mode.
- **Leftover marks:** D plus `superseded`, with keychain-only, equal and empty variants, and A plus `migrated` read the same as before the mark wherever either read is a value.

## Test plan

Tests come before code. On master they fail for R1 and for every row listed under Changes against #590.

- **Oracle.** It is built from the history of acknowledged outcomes, never from this table. Every save writes a fresh version token. The oracle tracks:
  - the committed token: the last save or delete reported as succeeded;
  - the tokens of saves reported as failed;
  - the token of a save that crashed or returned `commit_unknown`.
  A read is checked against that history.
- **Reads with the keychain unavailable** are judged per column: the committed value or unavailable, never another value. Absent is allowed only where the rule above gives it.
- **Every state × every operation × every view,** in both modes. Each run is repeated:
  - with a refusal at write i;
  - separately, with a crash after write i, as a fresh backend over the same files;
  - with a lock, unlock or file readability change between any two writes.
  A crash after write i and a refusal of write i are different cases.
- **Pairs.** Every interrupted first operation is followed by every second operation in every view.
- **Events:**
  - hand edits of `credentials.yaml` between operations (add, change, remove an entry);
  - S unreadable;
  - a partly locked keychain: one other key's read fails;
  - a keychain write that lands and reports an error, with and without a failing read back.
- **`get` and load agree** in every reachable state: never two different values. The availability differences are the listed ones only.
- **Named cases:**
  - R1, with and without the delete;
  - R2, R3a, R3b;
  - state E with the file unreadable: reads serve the keychain value, then a save supersedes the override (the residual, pinned);
  - a brand-new key with the file unreadable is refused with the file's code and writes nothing;
  - the corrected statements about master that the design keeps: the delete with the keychain unavailable, `get` against a partly locked load, and the error with both stores unavailable.
- **Golden.** `healthy_round_trip.golden` from #590 must match without re-recording.
- **Hygiene.** No test opens the OS keychain or touches the real data or config directories. Every test sets `AUDIOGRAPH_DATA_DIR` to a fresh temporary directory and uses `FakeKeychainStore` with per-key failure injection.

## Copy and closed codes the UI lacks

Not built in this PR; listed for the store and UI owners (#563):
- Settings ignores `legacy_file_warning`. Only the App's startup notice shows it.
- A key that reads unavailable shows the generic "Credential store error" source label. It does not say which store or what to do; the reason is only in the snapshot-level diagnostic.
- There is no closed way to say "the keychain is unavailable and `credentials.yaml` is unreadable". The load error carries the file's code, so the probe's repair card does not mention the keychain.
- A save refused because `credentials.yaml` is unreadable shows the generic `corrupt_record` or `access_denied` text. It does not name the file or say that new keys can be added once it is repaired or removed.

## Order of work

1. This table is reviewed.
2. The exhaustive test and its oracle land. They fail on master for R1 and the changed rows.
3. The code follows, one row group at a time. The healthy-store golden from #590 must still match.
