# Legacy credential save and unlock protocol

Status: proposal for review (#598). No code yet. This document is the table the code will be written to, and the test that will hold it.

Scope: `DefaultCredentialBackend` in `src-tauri/src/credentials/mod.rs`, in `os_keychain` and `keychain_with_file_fallback` modes. File-only mode (`credentials_yaml`) has one store and is out of scope. The credential v2 runtime (`service.rs`, `runtime.rs`, `adapters/`) is untouched.

## Stores

- **K: the OS keychain.** One value per key and nothing else. It may be unavailable (locked or no backend) or refuse a single write.
- **F: `credentials.yaml`.** Values, written by temp file and rename, so one write replaces the whole file at once.
- **S: `credentials-state.yaml`.** The sets `migrated_keys`, `deleted_keys` and `superseded_keys`, written the same way.

No write spans two stores, so any change to more than one store is a sequence of single-store writes.

## The rule

For every key state and every operation, exactly one write is the **commit point**:
- Every step before it is invisible to reads.
- No step after it can change what reads return.
- A reported success means the commit point landed.
- A reported failure means it did not, and reads are what they were.

Two consequences decide the order:
- **When K is authoritative,** the keychain write is observable. Whatever stops a later file value from overriding it must be durable before that write.
- **When F is authoritative,** the keychain write is invisible until authority moves. The write that moves authority is the commit point. If it fails, the save fails with reads unchanged.

## Why a fallback save's claim must live in `credentials.yaml`

A save while the keychain is unavailable writes F. After the unlock, that value must beat K's older copy, which master gets wrong (R1 in #598). The question is where the record "F is newer for this key" lives.

**If the claim lives in S, no order of the two writes works for every state:**
- *F first, then the S claim.* For an untracked key, the F write is visible at once, so it is the commit point. But the claim is not durable yet. A crash between the two writes, followed by an unlock, serves K's stale copy.
- *S claim first, then F.* A crash between the two writes leaves a claim over F's previous value. For a migrated key that value was masked before, so a step before the commit point changed reads.

**So the claim goes into F:** a top-level list `file_newer_keys` in `credentials.yaml`. The value and its claim then land in one rename, and that rename is the commit point. An older build ignores the field and drops it on its next rewrite, so after a downgrade that key behaves as it does on master.

## Key states and the read rule

States are classified from S, F and K. They are listed in read precedence, first match wins.

| State | S | F | K | Reads, keychain available | Reads, keychain unavailable (fallback mode) |
|---|---|---|---|---|---|
| **DEL** deleted | `deleted` | any | any | nothing | nothing |
| **H** file-newer | any but `deleted` | `w`, claimed | any | `w` | `w` |
| **SUP** superseded | `superseded` | stale or absent | `v` or absent | `v` if K holds it, else F's entry (**D2**) | nothing (K authoritative, unavailable) |
| **E** hand-edited | `migrated` | `w` non-empty, `w` ≠ `v` | `v` | `w` (BUG 7fc5 override, as on master) | nothing |
| **D** migrated | `migrated` | absent or `= v` | `v` | `v` | nothing |
| **C** untracked keychain | none | absent or `= k` | `k` | `k` | F's entry if any |
| **C′** untracked, differing file | none | `w` ≠ `k` | `k` | `w` (**D1**) | `w` |
| **B** legacy file | none | `w` | absent | `w` (import candidate) | `w` |
| **A** empty | none | absent | absent | nothing | nothing |

**Unreadable F.** The F column is unknown, and keys are read from K as on master, with `legacy_file_warning`. For keys that S's hint lists as claimed (**D3**), the read is "missing", not K's possibly stale copy.

**Pure keychain mode with the keychain unavailable:** every read and write fails, and nothing changes.

## Save `v`

### Keychain available (both keychain modes)

| From | Authoritative before | Writes, in order | Commit point | Authoritative after |
|---|---|---|---|---|
| A | — | 1. S +`superseded` · 2. K := `v` · 3. S +`migrated` | 2 | K |
| B | F | 1. S +`superseded` (reads still F: K is absent, **D2**) · 2. K := `v` · 3. F −entry · 4. S +`migrated` | 2 | K |
| C | K | 1. S +`superseded` · 2. K := `v` · 3. F −entry · 4. S +`migrated` | 2 | K |
| D | K | 1. S +`superseded` · 2. K := `v` · 3. F −entry (no-op) · 4. S +`migrated` | 2 | K |
| SUP | K, or F when K is absent | 1. K := `v` · 2. F −entry | 1 | K |
| E, C′ | F (override) | 1. K := `v` (invisible: F overrides) · 2. S +`migrated` +`superseded` · 3. F −entry | 2 | K |
| H | F (claim) | 1. K := `v` (invisible: the claim outranks K) · 2. F −entry −claim, one write · 3. S +`migrated` +`superseded` | 2 | K |
| DEL | none | 1. K := `v` (invisible) · 2. F −entry −claim (invisible) · 3. S −`deleted` +`migrated` +`superseded` | 3 | K |
| F unreadable, key not in the D3 hint | K | as D: 1. S +`superseded` · 2. K := `v` · (F cleanup deferred) | 2 | K |
| F unreadable, key in the D3 hint | unknown, F may claim | none: **fail** before any write | — | unchanged |

A failure before the commit point fails the save. Reads are unchanged, and any invisible keychain write is overwritten by the next promotion or save. A failure after the commit point is bookkeeping: S's `superseded` mark masks F, and later loads finish the cleanup.

If the keychain refuses step K := `v`, the earlier protection write (S +`superseded`) is read-invisible under D2.
- In fallback mode the save then continues as the matching "keychain unavailable" row below, and its F write is the commit point.
- In pure keychain mode the save fails with reads unchanged.

### Keychain unavailable (`keychain_with_file_fallback`)

| From | Writes, in order | Commit point | Authoritative after |
|---|---|---|---|
| A, B, C, C′, D, E, SUP, H | 1. F := `v` +claim, one write · 2. S hint +key (D3) | 1 | F (H) |
| DEL | 1. F := `v` +claim (invisible: the tombstone outranks) · 2. S −`deleted` · 3. S hint +key | 2 | F (H) |

An unwritable F fails the save at step 1 with nothing changed.

## Delete

| From | Writes, in order | Commit point | After |
|---|---|---|---|
| any, keychain available | 1. S +`deleted` +`superseded` · 2. F −entry −claim · 3. K delete | 1 | DEL |
| any, keychain unavailable (fallback) | 1. S +`deleted` · 2. F −entry −claim | 1 | DEL. K's copy stays hidden by the tombstone. |

This is #590's tombstone-first delete, plus removing the claim.

## Load

Reads follow the table. Every side effect is a step after an already-true read, and each is read-invisible:

| State | Read | Side effects, in order |
|---|---|---|
| B | `w` | Import: K := `w` (same value) · S +`migrated` |
| H, keychain available | `w` | Promote: K := `w` (invisible) · F −claim, value kept as the recovery copy · S +`migrated`. After that the key is D with F = `v`, so reads are unchanged. |
| SUP, K holds `v` | `v` | F −entry · S −`superseded` |
| C, C′ | as the table | S +`migrated`, which on master flips C′ from `k` to `w`. Under D1 it is already `w`. |
| others | as the table | none |

With the keychain unavailable, a load writes nothing.

## `get`

Same read rule as a load. It never promotes and never imports. It only finishes a `superseded` cleanup, which is read-invisible.

## Decisions for review

- **D1. Untracked keychain value with a differing file entry (C′).** Master serves K on `get` and on the first load, then F from the second load on, once `mark_present_keys` has marked the key migrated. The proposal is to serve F from the first read, matching master's steady state and its hand-edit rule. The alternative, K always, would also need the load to record `superseded` instead of `migrated`, and that deletes a possibly hand-edited file value.
- **D2. `superseded` reads K when K holds a value, else F's entry, and cleanup deletes the entry only once K holds a value.** Master reads K unconditionally. The change is what lets the protection write come first in rows A–D without changing reads. A healthy store never has `superseded` with an empty K, so the golden is unaffected.
- **D3. A state-file hint, `file_newer_hint`, mirrors the claimed keys.** It is only bookkeeping, written after the F commit. It makes an unreadable F mask those keys as missing instead of serving a stale K, and it makes a keychain save of such a key fail instead of being overridden after a repair. A crash between the F commit and the hint, followed later by F becoming unreadable, still serves the stale K. That is a double fault, recorded as residual.
- **D4. Downgrade.** An older build drops `file_newer_keys` and `file_newer_hint` on its next rewrite, and the key behaves as on master.

## The test that holds it

A model-based exhaustive test, in the shape of the v2 store's `every_failure_sequence_of_an_activation_commit_keeps_what_it_met` and `target_set_pending_intent_gates_followup_after_every_post_intent_cut` in `service.rs`.

**Reference model.** The read rule above is written once as a pure function of (S, F, K). It predicts every `get` and every load.

**Harness.**
- A fake keychain plus real temp-dir F and S, behind one write counter.
- For a budget `n`: writes 1 to `n−1` succeed. Write `n` either fails, which is a *failure*, or stops the run, which is a *crash*: the backend is dropped and a fresh one is opened over the same stores.
- The keychain can be switched available or unavailable, and F readable or unreadable, between steps.

**Matrix.** Every product of:
- 9 states: A, B, C, C′, D, E, SUP, DEL, H;
- 4 operations: save, delete, load, `get`;
- keychain available or unavailable;
- F readable or unreadable;
- outcome: no fault, a failure at write `i`, or a crash after write `i`, for every `i` the operation performs.

After each case, read with `get` and with a load: on the same instance, on a fresh instance, after an unlock, and after a relock.

**Assertions.**
1. A reported success is never undone: every later read returns the saved value, or nothing after a delete.
2. A reported failure leaves both reads unchanged.
3. No read returns a value older than the one returned before the operation. Values carry a version tag, so "older" is decidable.
4. No value is lost from both stores: the newest value any read has returned is still in K or F, until a reported delete.

**Named regressions** from #598: R1 (stale copy after unlock, with and without a delete), R2 (save undone by promotion), R3a (failure after the keychain write), R3b (commit step hiding the current value).

## Order of work

1. This table is reviewed.
2. The test and the reference model land first. They fail against master on R1 and on the rows the table changes.
3. The code follows, one row group at a time. The healthy-store golden from #590 must still match.
