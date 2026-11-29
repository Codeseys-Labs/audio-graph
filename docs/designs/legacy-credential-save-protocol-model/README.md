# Executable model for the legacy credential save and unlock protocol (#598)

These scripts are the oracle the design table in
[`../legacy-credential-save-protocol.md`](../legacy-credential-save-protocol.md)
is checked against before any Rust is written. They model one key across the
three stores (keychain K, `credentials.yaml` F, `credentials-state.yaml` S) with
abstract version tokens. They read no repository file, no OS credential and no
real configuration directory. Python 3.10 or later, standard library only.

| File | What it is |
|---|---|
| `model.py` | The table as first proposed in PR #599 at `967a829`, plus a model of the build at PR #590's level. Found the counterexamples recorded on #598. |
| `candidate_n.py` | "Candidate N": no new on-disk field. A key that is not `migrated`, `superseded` or `deleted` is one for which the file may be authoritative. Policies are parameters. |
| `candidate_n_order.md` | The per-state write order that `candidate_n.py`'s `REPAIRED` policy passes. |
| `run_variants.py`, `run_v1_pairs.py` | Drivers for further policies, including V1 (below). |
| `candidate_v1.py` | V1 with the refinements settled for #599 (policy `FINAL`): #590's delete, a keychain read back after an error at a commit point, the deleted-key save committing with `superseded`, and the measured brand-new-key variants. Also checks a partly locked keychain and the marks a refused keychain write leaves. Extends `candidate_n.py` without editing it. |

## What is checked

Every starting state, every operation (save, delete, load, `get`), with the
keychain available or not and the file readable or not. Each run is repeated
with a refusal at each write and a crash after each write, with lock and
readability changes at every cut, and again as the first of two operations.

Reads have three results: a value, `absent`, or `unavailable`.

- **Safety** (must not happen): a read returns a value older than the committed
  one, or the value of a save that reported failure, or the committed value is
  in no store.
- **Availability** (listed and judged): a read changes between a value and
  `unavailable` or `absent` without a commit, or an operation is refused that
  the previous build accepts.

A fault is one crash, one refused write, one keychain lock or unlock, or one
change in the file's readability.

## Results so far

| Policy | Cases | Safety findings |
|---|---|---|
| Table as proposed (`model.py`) | 256,792 | many, from one fault upward |
| `REPAIRED` (`candidate_n.py`) | 11,710 single, 951,621 paired | 0 |
| V1 (`run_v1_pairs.py`) | 11,930 single, 981,757 paired | only from state E |
| Final (`candidate_v1.py`) | 20,334 single, 2,586,409 paired | only from state E |

`REPAIRED` reaches zero by making every `migrated` key unavailable while the
file is unreadable. V1 keeps the previous build's behaviour there (the keychain
value is served) and lets a `migrated` key be saved with the file unreadable.
Its only findings start from state E: a `migrated` key whose file entry was
edited by hand to differ from the keychain. While the file is unreadable that
override is not honoured. The previous build behaves the same way.

Neither policy makes a promise for an older build writing the same files.

## Running

```
python -B candidate_n.py --quick
python -I -B run_variants.py .
python -I -B run_v1_pairs.py .
python -I -B candidate_v1.py --reproduce
python -I -B candidate_v1.py
```

`run_v1_pairs.py` and `--reproduce` take about a minute each. `candidate_v1.py` runs six policies in about 30 minutes; `--quick` skips the pairs. The design document lists its results.
