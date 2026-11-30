# Legacy credential save and unlock protocol

Status: design for #598, documentation only. Redrawn after the design review on #598, then corrected once after two reviews of the redraw on #599. No code yet: the implementation is a later run on #598. This document is the table the code will be written to and the test plan that will hold it. Every order below has been run through the executable model in [`legacy-credential-save-protocol-model/`](legacy-credential-save-protocol-model/), policy `FINAL` in `candidate_v1.py`. What the model does not check is listed under Model results.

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

Rule 4's last clause differs from the wording on #598 ("else the keychain's value"). With the keychain unavailable, an untracked key that is not in the file reads absent, not unavailable. Otherwise every key never saved (state A) would read unavailable whenever the keychain locks. In `keychain_with_file_fallback` mode #590 behaves the same way and shows the keychain-unavailable notice. In `os_keychain` mode the clause never applies: master returns the keychain's error for every key and shows no notice, and so does this design. The model encodes this clause.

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

With both stores unavailable in fallback mode, a load fails with the file's code, as master does. `get` returns the per-key result instead:
- absent for a deleted key;
- the keychain's code for a migrated or superseded key;
- the file's code for an untracked key.

#590's `get` returns the file's error for every key there, deleted ones included (listed under Changes against #590).

How a load reports a key that reads unavailable: the value is left out of the snapshot and its source is `error`, which the frontend already labels ("Credential store error"). That needs a change to `CredentialSnapshot::source_for` (see Definitions the code needs). The snapshot carries the reason as on #590: `legacy_file_warning` when the file is unreadable, `keychain_unavailable` when the keychain is. `get` returns the unavailable store's error.

## Two classes of finding

- **Safety (never allowed):** a read returns a value older than the committed one; or the value of a save that reported failure; or the value of a save that has not committed. Also, the committed value being in no store.
- **Availability (listed and judged):** a read changes between a value and unavailable or absent without a commit, or an operation is refused that #590 accepts.

`commit_unknown` is neither success nor failure: **the outcome is indeterminate**. It is returned as an error. Until the next save or delete settles it, a read may return the previous value or the new one, and the previous value may no longer exist: a keychain overwrite that landed before its read back failed has already replaced it, and no write order avoids that for a single-store overwrite. The test oracle accepts either value after `commit_unknown`, including across a crash. State E is the exception, where a third value can appear (see The accepted residual).

The model also records reads that return **absent while a committed value exists and the keychain is available**. It lists them separately: they hide the user's key. The final design has them only from state E.

## Save

Each arrow is one single-store write. **Bold** marks the commit point. A failure before the commit point reports failure. A failure after it reports success; which steps after it can add a warning, and with which code, is set out under "The post-commit warning contract".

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

`superseded` keeps a leftover file entry from being served once the file is readable again. When the keychain holds a value, the next load's housekeeping removes the entry and the mark. With an empty keychain (D empty or E empty, saved with the keychain write then refused) the mark stays until the next save or delete.

### Keychain unavailable, `keychain_with_file_fallback` mode

| State | Order |
|---|---|
| DEL | F := v → **S −deleted −migrated −superseded** |
| SUP | F := v → **S −superseded −migrated** |
| Migrated | S −migrated → **F := v** |
| Untracked | **F := v** |

The F write is a read-modify-write that keeps every other entry. With the file unreadable, or in `os_keychain` mode, the save is refused with nothing written: the keychain's code in `os_keychain` mode, the file's code otherwise.

### A keychain write that fails

The design distinguishes two kinds of keychain failure:
- **Known to have been blocked:** the keychain reported that it was locked (`locked`), or could not be reached before any request was sent: no session bus, no provider, no default keychain. The write was not made.
- **Attempted, outcome unknown:** any other error from a write call, including a timeout or a lost reply, which `store_unavailable` also covers. A keychain can report an error for a write that landed. The implementation's error mapping must keep the two kinds apart; the closed code alone does not.

What happens next depends on where the write sits:
- **Before the commit point** (B, C equal, C′, E and DEL), the keychain write is masked either way: by the file entry in B, C equal and C′, and in E once `S −migrated` has made it C′; by the tombstone in DEL. The design does not read back here. In `keychain_with_file_fallback` mode with the file readable, the save continues as the keychain-unavailable row for the state the stores are now in: the marks already written, not the starting state. Otherwise the save reports the keychain's error.
- **At the commit point** (A, C, D, SUP, and the file-unreadable SUP and migrated rows):
  - A write known to have been blocked is handled as a refusal before the commit point, with no read back.
  - Any other error is followed by a read back. If the key holds v, the write landed and the operation continues as if it had succeeded. If it does not, the write did not land and is handled as a refusal. If the read back fails, the save returns `commit_unknown` as an error, not as a warning. That code already has copy in both languages and recovery action `reconcile`. Reads then return the previous value or v until the next save or delete; outside state E, never a third value.

The model follows the same split. A write that landed but reported an error before the commit point goes down the refusal path. An outage-blocked write at a commit point goes straight to refusal.

The model shows why the read back is needed: without it, a keychain write that lands and reports an error is a safety finding from one fault in six states (see Model results). The read back is new behaviour on a live save path. Master reports the keychain's error whether or not the write landed. It is proposed here for acceptance on review.

### Marks a refused keychain write leaves behind

The table has no rollback step. A rollback is one more write that can fail. The marks left behind are classified. The model asserts that each reads no value other than the state before it did; where availability differs, it is listed here:
- **D plus `superseded`** (from `S +superseded`), with a keychain value: reads the keychain's value in every view and mode, as D does. The next load's housekeeping turns it back into D.
- **D empty plus `superseded`:** reads absent, as D empty does. It stays marked after a load, because housekeeping needs a keychain value to finish with.
- **A plus `migrated`** (D empty, from `S +migrated`): never reads a value, as A never does. Two availability differences: with the file unreadable it reads absent instead of unavailable; with the keychain unavailable in fallback mode it reads unavailable instead of absent. Absent is A's committed state.
- **C plus `migrated`** (D, from a refused C save): reads the keychain's value, which is C's. With the file unreadable it now reads that value instead of unavailable. With the keychain unavailable it reads unavailable instead of absent.
- **E after `S −migrated`** is C′: it reads the file's value, which is E's committed value. With the file unreadable it reads unavailable instead of the keychain's value; with the keychain unavailable it reads the file's value instead of unavailable.
- **E empty after `S −migrated`** is B, before the keychain write lands: the file's value with the file readable. With the file unreadable it reads unavailable where E empty read absent; with the keychain unavailable, the file's value instead of unavailable.

In fallback mode with the file readable, the keychain refusal goes on to the fallback row, whose commit removes these marks.

**Open, for the implementation run (#598):** should a refused keychain write in the file-unreadable migrated row remove `superseded` again? Leaving it is what loses a state E override for good (see The accepted residual). Removing it is one more write that can fail. This document does not decide it.

## Delete

Exactly #590's `delete_with_warning`, in both modes and whether or not the keychain is available:

**S +deleted +superseded** (removing `migrated`) → F −entry → S −superseded, only if the file write succeeded → K delete.

- A file write failure keeps `superseded` and still goes on to the keychain delete. `clear_key` also fails when the file cannot be read, whether or not it holds an entry for the key.
- A keychain delete failure is a warning. In `os_keychain` mode it carries the keychain's code. In fallback mode it is `legacy_cleanup_required` if the file cleanup failed, even when the unreadable file had no entry for the key, and no warning otherwise.
- When the keychain delete succeeds, a failed file cleanup returns no warning.
- Only a failure to write the tombstone is an error, and then nothing has changed.

## The post-commit warning contract

Every step after a commit point either succeeds or leaves a mark that keeps reads correct and is finished by a later load or save. So no step after the commit point turns a committed save into a failure. #590 already ignores `finish_superseded`'s result and returns `Ok(None)`.

| Step after the commit point | On failure |
|---|---|
| `F −entry`, in every keychain-available row that has one | No warning. `superseded` keeps the leftover entry masked, and the next load with the keychain available removes it. |
| `S −superseded` in the same rows | No warning. The key reads the keychain's value either way, and the next load finishes it. |
| `S −superseded +migrated` in the SUP row | No warning. The key stays SUP and reads the keychain's value; the next load finishes it. |
| Fallback rows | None: their commit is their last step. |
| Delete | #590's warnings, unchanged (above). |

This matters beyond the backend: two wrappers turn any warning into `Err`. They are `DefaultCredentialBackend::set`, used by `save_typesafe_credential_from_reader`, and `set_credential`, used by `settings::persist_inline_credentials`. A committed save must not come back as a failure through them, and with no post-commit warning it cannot.

A state-file write blocked by a stale temp file that cannot be removed returns `legacy_cleanup_required` today, whose copy tells the user to remove legacy credentials. That is the wrong advice for a state-file problem. Before the commit point, the implementation reports the state file's own closed code from `io_error` instead.

## Load and `get`

Reads follow the rule above. Housekeeping writes happen only with the keychain available and the file readable. In that view they never change what a read returns. After a later lock or file change, a read can differ between a value and unavailable or absent, as with #590's housekeeping; the model counts these as availability.

The housekeeping a load does is chosen in the view it starts in. A later S write of the same load can land after the keychain has locked; the model reproduces this in a C equal load. It changes availability only: the key then reads unavailable, where C equal with the keychain locked reads the file's value.

| State | Load writes | `get` writes |
|---|---|---|
| SUP with a keychain value | F −entry → S −superseded +migrated | the same |
| DEL with `superseded` | F −entry → S −superseded (as #590) | the same |
| B | K := file value → S +migrated (import, as #590) | none |
| C, C equal | S +migrated | none |
| C′, E, E empty | none | none |
| anything else | none | none |

A load never promotes a file value into the keychain over an existing keychain value. It writes nothing for C′ or E. #590's load marks every non-deleted key present in the keychain `migrated` before reading the file. `mark_present_keys` runs after `clear_deleted_keys`, and runs even with the file unreadable. That turns C′ into E, and E's override wins on the next read. The new load does not do this.

#590 also runs `finish_superseded` for every `superseded` key, including one with an empty keychain. The new load writes nothing for SUP with an empty keychain.

### A partly locked keychain

`get` reads one key from the keychain. A load reads every key, and one key's error fails the keychain read for the whole store, as on master:
- in fallback mode, the load reads every key as if the keychain were unavailable and sets `keychain_unavailable`;
- in `os_keychain` mode, it returns the keychain's error.

So `get` can return a value that the same moment's load does not:
- in fallback mode, the load reports unavailable for a migrated or superseded key, and absent for an untracked keychain-only key (C), where `get` returns the keychain's value;
- in `os_keychain` mode, the load fails for every key.

Two different values cannot occur. With the keychain unavailable, a read serves only the file entry that an untracked key's `get` serves too. The model's check compares two projections of the same read function, so it cannot fail: it restates this rule and counts the differences above.

### The file unreadable and the keychain unavailable

- In fallback mode, the load fails with the file's code, as master does.
- In `os_keychain` mode, it fails with the keychain's code.
- `get` in fallback mode returns the per-key result: absent for a deleted key, the keychain's code for a migrated or superseded key, the file's code for an untracked key. In `os_keychain` mode it returns the keychain's error.

What the user sees today, and keeps seeing: the startup probe shows the Get-started fallback. With `corrupt_record` it shows the credential-file repair card, and with any other code the retry card. Nothing says the keychain is also unavailable. Missing copy is listed below; this PR adds no UI.

## States with no row in the first table

- **SUP with an empty keychain:** reads absent, or unavailable with the keychain unavailable. The file entry is ignored. It is reached by a crash between `S +superseded` and `K := v` in a D empty save, where absent is the committed state. Load writes nothing for it; a save takes the SUP row.
- **D empty:** reads absent, also with the file unreadable, and unavailable with the keychain unavailable. A save takes the D row.
- **E empty** (a hand edit after the keychain entry went away): reads the file's value with the file readable. With it unreadable, it reads absent, part of the accepted residual. A save takes the E row.
- **S unreadable:** every operation reads S before writing anything, and fails with S's code. Master reads the keychain before S, and in the fallback path `credentials.yaml` too. So with the keychain unavailable, master returns the keychain's or the file's code, not S's, and a master fallback save writes the file first and then returns `Err`. A master keychain-available save writes the keychain first and returns a warning. All of these change (listed below).
- **S unwritable:** a refused S write before or at the commit point refuses the save. After it, the save succeeds, under the post-commit warning contract.
- **A keychain write with an unknown outcome:** see "A keychain write that fails".
- **The first table's claim states** (a claim with no entry, a claim with `superseded`): gone with the claim.

## The accepted residual: state E

State E is a `migrated` key whose file entry was edited by hand to a non-empty value different from the keychain's. E empty is the same with no keychain value. While the file is unreadable:
- the override is not honoured: reads return the keychain's value, or absent for E empty;
- a save made then commits with `S +superseded`, `K := v`. The override is superseded and is not served after the file is repaired.

It is wider than a save that succeeds:
- **A failed save can lose the override for good.** The save writes `S +superseded`, then the keychain refuses, and the save reports failure. But `superseded` stays. Once the file is readable, the key reads the older keychain value, and the next healthy load deletes the file's override. Whether to remove `superseded` again on that refusal is the open decision under "Marks a refused keychain write leaves behind".
- **A third value can appear.** If, on the same path, the keychain write fails and its read back fails too, the save returns `commit_unknown`. Reads can then return the older keychain value: neither the override nor the requested value.

Master and #590 do not honour the override while the file is unreadable either. Every safety finding the model reports for the final design starts in E or E empty, and so does every "absent while a committed value exists" record. Tests pin the successful-save behaviour and the failed-save loss.

Refusing these saves, and reading these keys as unavailable, removes the residual. That is the model's `REPAIRED` policy. It takes every saved key away from a user whose leftover `credentials.yaml` is corrupt, and it was rejected on #598.

## A brand-new key while the file is unreadable: refused

Saving an untracked key whose keychain entry is empty, while the file is unreadable, is refused. Both orders proposed for it fail the bar of "no safety finding at one or two faults":
- **K := v, then S +migrated +superseded (commit), deleting the keychain entry on failure.** One safety finding at two faults: a read between the two writes, with the file readable again, returns the uncommitted value.
- **S +migrated +superseded, then K := v (commit), removing both marks on failure.** No safety finding at one or two faults, and two rules at three or more in pairs. It also hides the user's key.
  - In state B, where the unreadable file holds the committed value, a read after the first write returns absent: one fault.
  - After a crash between the two writes, or a refused keychain write whose undo also fails, the key reads absent once the file is readable again, until the next save. No load clears `superseded` while the keychain is empty.
  - In pairs, the hiding also occurs from A, D empty, DEL and SUP, where the first operation left the committed value in the file.

A user with a corrupt leftover `credentials.yaml` cannot add a new provider key until the file is repaired or removed. The refusal stands, and it may not ship without its message: see "Acceptance criteria" under "For the implementation (#598)".

Without that message, the user would see:
- the key listed as "Missing", with "Add the missing key" as the advice;
- then "The saved credential record is damaged." when they follow it;
- nothing naming the leftover file.

The intended way out, not built here, is an explicit action that sets the unreadable file aside, renaming it with a date. The file is then absent and saves work. It is the same idea as the leftover-file step proposed in #590's description.

## Changes against #590

### Values

- **C′ reads the file's value,** where #590 reads the keychain's. C′ is what a fallback save leaves after the keychain unlocks, so the fallback value wins from the first read (R1). #590 returns the keychain's value until a load has marked the key `migrated`, and the file's value after that.
- **E empty:** `get` returns the file's value as the load does. #590's `get` returns absent.
- **SUP with the keychain unavailable** reads unavailable. #590's fallback filter serves the leftover file entry, which is the value the keychain write superseded.
- **`get` with both stores unavailable,** in fallback mode, returns absent for a deleted key, where #590 returns the file's error for every key.
- **Errors with S unreadable** carry S's code. #590 returns the keychain's or the file's code when either fails first.

### Writes

- A load writes nothing for C′, E or E empty. #590 marks C′ and every other non-deleted keychain-present key `migrated`.
- A load writes nothing for SUP with an empty keychain. #590 runs `finish_superseded` on it.
- With S unreadable, a fallback save writes nothing. #590 writes the file and then returns `Err`.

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
- A fallback save of a `migrated` key removes `migrated` before its commit. A keychain-unavailable read can then see the file's current entry, or absent, slightly early. Never another value. With the keychain reachable and the file unreadable, the same step has the opposite effect: the key goes from the keychain's value to unavailable.
- An A or C save with the keychain available writes `S +migrated` first. A keychain-only value then becomes readable through an unreadable file before the commit. The value read is the current one.
- An E empty save with the file unreadable writes `S +superseded` first. If the file becomes readable again before the commit, the key goes from the file's value to absent.

Counts are in Model results. The model lists every case by state, operation and event.

## Statements about master, corrected

Master here is #590 (`a74114c`):
- **A `superseded`-only key with the keychain unavailable,** in fallback mode, reads the file's entry: `clear_tracked_keys` clears `migrated_keys` and `deleted_keys` only.
- **A delete in `os_keychain` mode with the keychain unavailable** still runs: it writes the tombstone, cleans the file entry and drops `superseded`, then returns the keychain's error as a warning (`Ok(Some(e))`).
- **A fallback delete with an unreadable file** returns `legacy_cleanup_required` when the keychain delete also fails, even if the file had no entry for the key: `clear_key` fails on the read. When the keychain delete succeeds, a failed file cleanup returns no warning.
- **`get` is per key.** The load fails over the whole store when one key's keychain read fails. In fallback mode it then serves the filtered file for every key. In `os_keychain` mode it returns the error.
- **With the file unreadable and the keychain unavailable,** the load returns an error: the file's in fallback mode, the keychain's in `os_keychain` mode. `get` in fallback mode returns the file's error for every key, deleted ones included.
- **With S unreadable,** master reads the keychain before S, and in the fallback path the file too, so with either unavailable the error is theirs, not S's. A fallback save writes the file before S fails and returns `Err`. A keychain-available save writes the keychain, then returns a warning.
- **A keychain-available save writes the keychain first,** then S (`+migrated +superseded`), then cleans the file. A failed S write is a warning unless the key was deleted. With the file unreadable, the save returns `Ok(None)` and leaves `superseded` set.
- **Every healthy load marks each non-deleted keychain-present key `migrated`** before reading the file. It also runs `finish_superseded` for every `superseded` key, even with an empty keychain.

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
- **Partly locked keychain:** 87 reachable states × file readable or not × both modes. That is 348 comparisons of `get` with a whole-store load. The comparison uses two projections of the same read function, so it cannot fail; it restates the rule and counts where the two differ: `get` returns the keychain's value and the load returns unavailable, or absent for C in fallback mode.
- **Leftover marks:** these are asserted. D plus `superseded` (keychain-only, equal and empty variants), A and C plus `migrated`, and E and E empty after `S −migrated` never read a value that differs from the one the state before them read. Their availability differences are the ones listed under "Marks a refused keychain write leaves behind".

### What the model does not check

- **Faults in the second operation.** Pairs inject faults into the first operation only; the second runs clean.
- **Things it does not model:**
  - S unreadable;
  - hand edits between operations;
  - whole-load errors;
  - returned codes, snapshot diagnostics and source labels.

  The healthy golden needs its own test.
- **Older builds.** `FINAL` does not run the older-build audit; only `candidate_n.py`'s policies do.
- **Pruning.** Each run keeps the shortest trace per end state and outcome, which has an effect on the counts. The model-side review on #599 measured it on the ten named fixtures, unpruned (the figures are that review's and were not re-measured here):
  - 10 more safety rules, all from E;
  - 3 more `os_keychain`-mode refusals, so the 39 new refusals above are an undercount.

  In B, C equal and C′, a successful keychain write followed by a refused S write is pruned in favour of a shorter trace with the same end state, though #590 acknowledges one and refuses the other. The published numbers are pruned.
- **Partly locked keychain:** the comparison above cannot fail, as described.

## For the implementation (#598)

### Acceptance criteria

The brand-new-key refusal ships only with its message:
- Settings shows the unreadable-file warning. Today only the startup notice does.
- A save refused because `credentials.yaml` is unreadable says that the leftover credential file must be repaired or removed before new keys can be added.
- The in-place save in Credential Health stops replacing every closed code with "Check the value and try again".

### Definitions the code needs

- **Readiness cache.** `save_credential_impl` bumps the provider credential epoch only on success. After `commit_unknown` the write may have landed and cached readiness is stale, so bump the epoch on every mutating attempt.
- **Source labels.** `CredentialSnapshot::source_for` returns `"missing"` for any absent key before it looks at the per-key source. Reporting `"error"` for an unavailable key needs that order changed, keeping `credentialSourceContract.test.ts` and `snapshot_source_and_present_count_stay_coherent` true. The labels:
  - C equal carries `os_keychain`, as on #590;
  - C′ carries `file_fallback` in fallback mode and `credentials_yaml` in `os_keychain` mode, #590's labels for a file value that was not imported.
- **Keychain failures.** The error mapping keeps "known to have been blocked" apart from "attempted, outcome unknown". The commit-point rule needs both, and one closed code can cover both.
- **Post-commit steps.** They follow the post-commit warning contract above. State-file failures report the state file's own code, never `legacy_cleanup_required`.

### Notes

- `finish_superseded` never adds `migrated`, so it cannot serve the SUP rows as it is.
- `F := v` and `F −entry` each read the file twice today. They become one read and one write.
- Trim the value before reading S, and before comparing it in the read back.
- Three existing tests pin #590's behaviour on rows this design changes:
  - `repaired_file_cannot_override_a_rotation_or_resurrect_a_deletion`;
  - `failed_state_write_returns_a_warning_when_cleanup_makes_the_save_visible`;
  - `unreadable_secondary_yaml_never_blocks_keychain_reads_or_writes`.

  They are rewritten in the same change as their rows, not deleted ahead of it.
- **Open decision:** whether a refused keychain write in the file-unreadable migrated row removes `superseded` again (see "Marks a refused keychain write leaves behind").

## Test plan

Tests come before code. On master they fail for R1 and for every row listed under Changes against #590.

- **Oracle.** It is built from the history of acknowledged outcomes, never from this table. Every save writes a fresh version token. The oracle tracks:
  - the committed token: the last save or delete reported as succeeded;
  - the tokens of saves reported as failed;
  - the token of a save that crashed or returned `commit_unknown`.

  A read is checked against that history. After `commit_unknown` either the previous or the new token is accepted, including across a crash, and the previous one may be gone.
- **Reads with the keychain unavailable** are judged per column: the committed value or unavailable, never another value. Absent is allowed only where the rule above gives it.
- **Every state × every operation × every view,** in both modes. Each run is repeated:
  - with a refusal at write i;
  - separately, with a crash after write i, as a fresh backend over the same stores;
  - with a lock, unlock or file readability change between any two writes.

  A crash after write i and a refusal of write i are different cases.
- **Pairs.** Every interrupted first operation is followed by every second operation in every view. Unlike the model, faults are also injected into the second operation.
- **Events:**
  - hand edits of `credentials.yaml` between operations (add, change, remove an entry);
  - S unreadable;
  - a partly locked keychain: one other key's read fails;
  - a keychain write that lands and reports an error, with and without a failing read back.
- **`get` and load agree** in every reachable state: never two different values. The availability differences are the listed ones only.
- **Named cases:**
  - R1, with and without the delete;
  - R2, R3a, R3b;
  - state E with the file unreadable: a successful save supersedes the override; a refused save leaves `superseded`, and the override is lost after the file is repaired (the residual, pinned);
  - a brand-new key with the file unreadable is refused with the file's code and writes nothing;
  - the corrected statements about master that the design keeps: the delete with the keychain unavailable, `get` against a partly locked load, and the error with both stores unavailable.
- **Golden.** `healthy_round_trip.golden` from #590 must match without re-recording.
- **Seams that do not exist yet.** The plan needs:
  - a crash after write i;
  - a refusal of write i when one operation makes two or three S writes;
  - a lock or readability change between two writes;
  - a keychain write that lands and reports an error, with or without a failing read back.

  `DefaultCredentialBackend` is generic over the keychain only; the file and state stores are concrete. The implementation adds a step hook or injectable stores for K, F and S. The exhaustive pair matrix runs in memory over those. Real temporary files are kept for the named cases, the atomic rename and the golden. Millions of pairs over real files are not practical.
- **Hygiene.** No test opens the OS keychain. Credentials live under the OS config directory, which `AUDIOGRAPH_DATA_DIR` does not isolate. The tests stay out of the real one by building every store on an explicit temporary path, never the default paths from `config_dir()`. Since #636 a test build also resolves `config_dir()` under a temporary folder and refuses an explicit path outside the OS temporary folder. The keychain is `FakeKeychainStore` or its replacement, with per-key failure injection.

## Copy and closed codes the UI lacks

These are not built here and are not acceptance criteria of #598. They are listed for the store and UI owners (#563):
- A key that reads unavailable shows the generic "Credential store error" source label. It does not say which store or what to do; the reason is only in the snapshot-level diagnostic.
- There is no closed way to say "the keychain is unavailable and `credentials.yaml` is unreadable". The load error carries the file's code, so the probe's repair card does not mention the keychain.
- State-file refusals show `legacy_cleanup_required`'s copy, which tells the user to remove legacy credentials.
- The startup notice says "Your system keychain is available" while untracked keys are hidden and new saves are refused.
- An unreadable file can also return `locked` or `store_unavailable`, not only `corrupt_record` or `access_denied`. The startup probe's repair card covers `corrupt_record` only.
- `commit_unknown`'s recovery action `reconcile` has no rendered recovery text.

## Order of work

1. This table is reviewed and merges as documentation.
2. On #598: the seams, then the exhaustive test and its oracle. They fail on master for R1 and the changed rows.
3. The code follows, one row group at a time, with the acceptance criteria above. The healthy-store golden from #590 must still match.
