"""V1, the chosen Candidate N variant, with the refinements settled for #599.

Python 3.10+, standard library only. Reads no repository file and no
credential. It extends `candidate_n.py` without editing it: `plan` and `runs`
below replace candidate_n's module functions, so candidate_n's fixtures, audit
and enumeration run them unchanged. With every new flag off it reproduces
`run_v1_pairs.py` exactly (checked by `--reproduce`).

New, each behind a `V1Policy` flag:

- `fresh_blind`: whether a brand-new key (untracked, keychain empty) can be
  saved while `credentials.yaml` is unreadable. `"k-first"` is K := v, then
  **S +migrated +superseded**, deleting the keychain entry again on any
  failure before that commit. `"s-first"` is S +migrated +superseded, then
  **K := v**, removing both marks again on a keychain failure. The undo can
  itself fail or crash. `None` refuses the save, as V1 does. FINAL refuses:
  see the design document for both measurements.
- `unknown_outcome`: a keychain write that reports an error but has landed.
  With `readback`, the backend reads the key back after a keychain error at a
  commit point: a confirmed write continues the operation, and a failed
  readback reports `commit_unknown`. Without it, the error is reported as a
  failure. Before a commit point the error is handled as a refusal, from the
  landed state.
- `delete_590`: delete is exactly #590's, in every mode and with the keychain
  unavailable: **S +deleted +superseded** (removing `migrated`), F −entry,
  S −superseded only if the file write succeeded, then the keychain delete,
  whose failure is a warning. A load or `get` finishes a `superseded` mark on
  a deleted key the same way #590 does.
- `deleted_commit_masks`: saving a deleted key with the file readable stages
  K := v, commits with **S −deleted +migrated +superseded**, then cleans the
  file entry and drops `superseded`, as the file-unreadable row does. Without
  it, the file cleanup comes before the commit and its refusal refuses the
  save.

Also checked, outside the enumeration:
- A partly locked keychain: another key's keychain read fails. `get` is per
  key; a load fails over the whole store, so in fallback mode it reads this key
  with the keychain unavailable, and in pure mode it returns an error. Over
  every reachable state it counts where `get` returns a value and such a load
  does not, by state shape. Two different values cannot occur: the read rule
  with the keychain unavailable only serves the file entry an untracked key's
  `get` also serves. The check asserts it.
- The marks a refused keychain write leaves behind never read a value other
  than the state before them did. This is asserted; availability differences
  are listed.

Run:
    python -I -B candidate_v1.py --reproduce   # V1 baseline, about 1 minute
    python -I -B candidate_v1.py               # six policies, about 30 minutes
"""
from __future__ import annotations

import argparse
import json
from collections import Counter
from dataclasses import dataclass, replace
from functools import lru_cache
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import candidate_n as cn  # noqa: E402
from model import Stores, M, T, U, VIEWS, S_BOTH, key  # noqa: E402

SAFETY = ("stale-value", "wrong-value", "resurrection", "committed-copy-lost",
          "failed-save-value", "uncommitted-save-value")


@dataclass(frozen=True)
class V1Policy(cn.Policy):
    fresh_blind: str | None = None  # None (refuse), "k-first" or "s-first"
    unknown_outcome: bool = False
    readback: bool = True
    delete_590: bool = False
    deleted_commit_masks: bool = False


V1 = V1Policy("V1", ("k-first", "k-only", "s-first", "refuse"), False, True)
FINAL = V1Policy("V1 final", V1.blind, False, True, unknown_outcome=True,
                 readback=True, delete_590=True, deleted_commit_masks=True)

_base_plan = cn.plan
S_UNBOTH = cn.state("-migrated -superseded", remove=M | U)
S_TOMBSTONE = cn.state("+deleted +superseded -migrated", T | U, M)


def fresh(s, op, env, mode, cfg):
    """The brand-new-key row: untracked, keychain empty, file unreadable."""
    k_on, f_on = env
    return (getattr(cfg, "fresh_blind", None) is not None and op == "save" and k_on
            and not f_on and cn.authority(s) == "untracked" and s.k is None)


@lru_cache(None)
def plan(s, op, v, env, mode, cfg):
    k_on, f_on = env
    if fresh(s, op, env, mode, cfg):
        if cfg.fresh_blind == "k-first":
            return (key(v), S_BOTH), 2, "ack"
        return (S_BOTH, key(v)), 2, "ack"
    if getattr(cfg, "delete_590", False):
        if op == "delete":
            return (S_TOMBSTONE, cn.F_CLEAR, cn.S_UNSUP, key(None)), 1, "ack"
        if op in ("load", "get") and k_on and f_on and s.has(T) and s.has(U):
            return (cn.F_CLEAR, cn.S_UNSUP), None, "read"
    if (getattr(cfg, "deleted_commit_masks", False) and op == "save" and k_on and f_on
            and cn.authority(s) == "deleted"):
        # As with the file unreadable: the commit masks any leftover entry,
        # so the file cleanup moves after it.
        return (key(v), cn.S_RELEASE_SUP, cn.F_CLEAR, cn.S_UNSUP), 2, "ack"
    return _base_plan(s, op, v, env, mode, cfg)


@lru_cache(None)
def runs(s, op, v, start_env, mode, cfg, inject=True, vary=True):
    """candidate_n.runs, plus compensation and unknown-outcome writes."""
    atoms, commit, status = plan(s, op, v, start_env, mode, cfg)
    undo = None
    if fresh(s, op, start_env, mode, cfg):
        undo = (key(None),) if cfg.fresh_blind == "k-first" else (S_UNBOTH,)
    unknown = getattr(cfg, "unknown_outcome", False)
    endpoints = {}
    seen = {}
    candidates = VIEWS if vary else (start_env,)
    Event, Run = cn.Event, cn.Run

    def output(now, env, outcome, done, path, interrupted):
        entry = (now, env, outcome, done, interrupted)
        score = cn.merit(path)
        if entry not in endpoints or score < cn.merit(endpoints[entry].trace):
            endpoints[entry] = Run(outcome, now, env, done, path, score[0], interrupted)

    def refused(now, at, atom, todo, done, failed, route, budget, fault, is_k, is_f, final):
        """What follows a write that did not land, or whose landing is unknown
        before the commit point."""
        if undo and not route and not done and now != s:
            # Undo the write that landed before the failure; the undo can fail.
            walk(now, at, undo, None, done, failed, True, budget, True, "refused")
        elif is_k and op == "save" and mode == "fallback" and not route:
            if not at[1]:
                output(now, at, "refused", done, failed, True)
                return
            retry, retry_commit = cn.offline(now, v)
            walk(now, at, retry, retry_commit, done, failed, True, budget, True, final)
        elif op == "delete" and len(todo) > 1 and (is_f or atom == cn.S_UNSUP):
            # #590: a failed file cleanup keeps `superseded`; either failure
            # still goes on to the keychain delete.
            after = todo[1:]
            if is_f and after[0] == cn.S_UNSUP:
                after = after[1:]
            walk(now, at, after, None, done, failed, route, budget and not fault, True, final)
        else:
            outcome = "ack" if done else "read" if status == "read" else "refused"
            if final == "refused" and not done:
                outcome = "refused"
            output(now, at, outcome, done, failed, True)

    def walk(now, env, todo, commit_at, done, path, route, budget, interrupted, final):
        fingerprint = (now, env, todo, commit_at, done, route, budget, interrupted, final)
        score = cn.merit(path)
        if fingerprint in seen and seen[fingerprint] <= score:
            return
        seen[fingerprint] = score
        if not todo:
            output(now, env, final, done, path, interrupted)
            return
        atom = todo[0]
        is_k = atom.label.startswith("K")
        is_f = atom.label.startswith("F")
        rest = None if commit_at is None else commit_at - 1
        for at in candidates:
            prefix = path + cn.switches(now, env, at)
            blocked = (is_k and not at[0]) or (is_f and not at[1])
            if not blocked and is_f and atom == cn.F_CLEAR and now.f is None:
                walk(now, at, todo[1:], rest, done, prefix, route, budget, interrupted, final)
                continue
            if blocked:
                causes = ((" blocked by outage", 0),)
            elif inject and budget:
                # The unknown outcome's label ends in " refused" so the audit's
                # comparison with #590 gives the old build the same K error.
                causes = (("", 0), (" refused", 1)) + (
                    ((" landed, reported refused", 1),) if unknown and is_k else ())
            else:
                causes = (("", 0),)
            for cause, fault in causes:
                if cause == " landed, reported refused":
                    landed = atom.apply(now)
                    at_commit = commit_at == 1
                    confirmed = at_commit and cfg.readback
                    event = Event(atom.label + cause, landed, at, fault, commit=confirmed)
                    errored = prefix + (event,)
                    if confirmed:
                        # Read back: confirmed, the operation continues.
                        walk(landed, at, todo[1:], rest, True,
                             errored + (Event("K readback confirms", landed, at),),
                             route, False, True, final)
                        # The readback fails: report commit_unknown.
                        output(landed, at, "unknown", True,
                               errored + (Event("K readback refused", landed, at, 1),), True)
                    else:
                        refused(landed, at, atom, todo, done, errored, route, budget, fault,
                                is_k, is_f, final)
                    continue
                if cause:
                    failed = prefix + (Event(atom.label + cause, now, at, fault),)
                    if (cause == " refused" and unknown and cfg.readback and is_k
                            and commit_at == 1):
                        # The readback after a refusal can fail too.
                        output(now, at, "unknown", done,
                               failed + (Event("K readback refused", now, at, 1),), True)
                    refused(now, at, atom, todo, done, failed, route, budget, fault,
                            is_k, is_f, final)
                    continue
                updated = atom.apply(now)
                landed = commit_at == 1
                written = prefix + (Event(atom.label, updated, at, commit=landed),)
                if inject:
                    cut = written + (Event("crash", updated, at, 1),)
                    output(updated, at, "crash", done or landed, cut, True)
                elif vary:
                    output(updated, at, "observation-cut", done or landed, written, interrupted)
                walk(updated, at, todo[1:], rest, done or landed, written, route, budget,
                     interrupted, final)

    walk(s, start_env, atoms, commit, False, (), False, True, status == "refused", status)
    return tuple(endpoints.values())


cn.plan = plan
cn.runs = runs


def partly_locked_check(frontiers):
    """`get` (this key readable) against a load that fails over the whole
    store because another key is locked."""
    checked = 0
    differ = Counter()
    states = {s for s in (fx[1] for fx in cn.fixtures())}
    states |= {refer[0] for refer in frontiers}
    for s in states:
        for f_on in (True, False):
            for mode in ("fallback", "pure"):
                get = cn.read(s, (True, f_on), mode, FINAL)
                load = (cn.read(s, (False, f_on), mode, FINAL) if mode == "fallback"
                        else cn.UNAVAILABLE)
                checked += 1
                assert not (isinstance(get, int) and isinstance(load, int) and get != load)
                if get != load:
                    kind = lambda x: "value" if isinstance(x, int) else x  # noqa: E731
                    differ[(mode, "file readable" if f_on else "file unreadable",
                            cn.shape(s), kind(get), kind(load))] += 1
    return {"states": len(states), "checked": checked, "value_disagreements": 0,
            "get / load differences": {" | ".join(k): n for k, n in sorted(differ.items())}}


def classified_equivalence():
    """A mark left behind by a refused keychain write never reads a value the
    state before it would not, in any view or mode. Asserted; the availability
    differences are returned."""
    pairs = [("D + superseded", Stores(k, f, s=M), Stores(k, f, s=M | U))
             for k, f in ((1, None), (1, 1), (None, None))]
    pairs += [
        ("A + migrated", Stores(), Stores(s=M)),
        ("C + migrated", Stores(k=1), Stores(k=1, s=M)),
        ("E - migrated", Stores(k=1, f=2, s=M), Stores(k=1, f=2)),
        ("E empty - migrated", Stores(f=2, s=M), Stores(f=2)),
    ]
    result = {}
    for name, before, after in pairs:
        rows = []
        for env in VIEWS:
            for mode in ("fallback", "pure"):
                rows.append((env, mode, cn.read(before, env, mode, FINAL),
                             cn.read(after, env, mode, FINAL)))
        for env, mode, b, a in rows:
            assert not (isinstance(b, int) and isinstance(a, int) and b != a), (name, env, mode)
        result[f"{name} K={before.k} F={before.f}"] = {
            "availability_differences": [(list(e), m, b, a) for e, m, b, a in rows if b != a]}
    return result


class HiddenAudit(cn.Audit):
    """Also records a read that returns `absent` with the keychain available
    while a committed value exists. candidate_n counts every non-value as an
    availability result; this one hides the user's key, so it is listed."""

    def check_read(self, s, env, mode, expected, failed, active, path, label, op,
                   stage, why, override=None):
        super().check_read(s, env, mode, expected, failed, active, path, label, op,
                           stage, why, override)
        value = cn.read(s, env, mode, self.cfg) if override is None else override
        if value == cn.ABSENT and expected is not None and env[0]:
            self.flag("committed-value-hidden", stage, path, label=label, op=op,
                      expected=expected, actual=value, why=why, env=env)


def audit(cfg, pairs=True):
    run = HiddenAudit(cfg)
    frontiers = cn.enumerate_new(run, pairs=pairs)
    report = run.report()
    hidden = Counter()
    for finding in report["smallest_by_rule_and_shape"]:
        if finding["kind"] == "committed-value-hidden":
            origin = "E" if finding["fixture"].startswith("E") else finding["fixture"]
            hidden[(origin, min(finding["faults"], 3))] += 1
    events_by_fault = Counter()
    for (stage, kind, faults), n in run.histogram.items():
        if kind in SAFETY:
            events_by_fault[min(faults, 3)] += n
    distinct = Counter()
    non_e = []
    for finding in report["smallest_by_rule_and_shape"]:
        if finding["kind"] in SAFETY:
            origin = "E" if finding["fixture"].startswith("E") else "not E"
            distinct[(origin, min(finding["faults"], 3))] += 1
            if origin == "not E":
                non_e.append(finding)
    counts = report["counts"]
    return {
        "policy": cfg.name,
        "single cases": counts.get("single/cases", 0),
        "pair cases": counts.get("pair/cases", 0),
        "safety events": report["safety_events"],
        "safety events by faults (3 = 3+)": dict(sorted(events_by_fault.items())),
        "distinct safety rules by origin and faults": {
            f"{o}/{f}": n for (o, f), n in sorted(distinct.items())},
        "non-E safety rules": [
            {k: x[k] for k in ("faults", "kind", "fixture", "operation", "expected",
                               "actual", "view", "reason")} for x in non_e[:10]],
        "availability": {k.split("/", 1)[1]: v for k, v in counts.items()
                         if "availability" in k and k.startswith("single/")},
        "hidden committed value, distinct rules by fixture and faults": {
            f"{o}/{f}": n for (o, f), n in sorted(hidden.items())},
    }, frontiers


def named(cfg):
    """#598's reproductions, each checked step by step under `cfg`."""
    off, blind, mode = (False, True), (True, False), "fallback"
    out = {}

    def select(s, op, v, env, predicate):
        return next(r for r in runs(s, op, v, env, mode, cfg, True, False) if predicate(r))

    def reads(s):
        return {f"K{'+' if e[0] else '-'} F{'+' if e[1] else '-'}": cn.read(s, e, mode, cfg)
                for e in VIEWS}

    start = Stores(k=1, s=M)
    for with_delete in (False, True):
        base = cn.action(start, "delete", 9, off, mode, cfg).end if with_delete else start
        saved = cn.action(base, "save", 2, off, mode, cfg)
        assert saved.status == "ack"
        first = cn.read(saved.end, cn.HEALTHY, mode, cfg)
        loaded = cn.action(saved.end, "load", 9, cn.HEALTHY, mode, cfg)
        assert first == 2 and cn.read(loaded.end, cn.HEALTHY, mode, cfg) == 2
        out["R1 with delete" if with_delete else "R1"] = {
            "first read after unlock": first, "after load": reads(loaded.end)}

    fallback = cn.action(start, "save", 2, off, mode, cfg)
    failed = select(fallback.end, "save", 3, cn.HEALTHY,
                    lambda r: r.status == "refused"
                    and r.trace[-1].name == "S +migrated +superseded refused")
    loaded = cn.action(failed.end, "load", 9, cn.HEALTHY, mode, cfg)
    assert cn.read(loaded.end, cn.HEALTHY, mode, cfg) == 2
    out["R2"] = {"failed save then load": reads(loaded.end)}

    for name, base, env in (
        ("migrated keychain only, file unreadable", Stores(k=1, s=M), blind),
        ("superseded, file unwritable", Stores(k=1, f=2, s=M | U), cn.HEALTHY),
        ("untracked file only, state unwritable", Stores(f=1), cn.HEALTHY),
        ("untracked differing, state unwritable", Stores(k=1, f=2), cn.HEALTHY),
        ("untracked keychain only, state unwritable", Stores(k=1), cn.HEALTHY),
    ):
        if name.startswith("superseded"):
            run = select(base, "save", 3, env, lambda r: r.status == "ack"
                         and r.trace[-1].name == "F -entry refused")
            assert cn.read(run.end, env, mode, cfg) == 3
        elif not env[1]:
            run = cn.action(base, "save", 3, env, mode, cfg)
            assert run.status == "ack" and cn.read(run.end, env, mode, cfg) == 3
        else:
            run = select(base, "save", 3, env, lambda r: r.status == "refused"
                         and r.trace[-1].name.startswith("S "))
            assert cn.read(run.end, env, mode, cfg) == cn.read(base, env, mode, cfg)
        out["R3a " + name] = {"status": run.status, "reads": reads(run.end)}

    for k in (None, 1):
        base = Stores(k=k, f=2)
        staged = select(base, "save", 3, cn.HEALTHY,
                        lambda r: r.status == "crash" and r.trace[-2].name == "K:=v3")
        both = select(base, "save", 3, cn.HEALTHY, lambda r: r.status == "refused"
                      and [e.name for e in r.trace] == ["K:=v3 refused", "F :=v3 refused"])
        for run in (staged, both):
            assert cn.read(run.end, cn.HEALTHY, mode, cfg) == cn.read(run.end, off, mode, cfg) == 2
            assert cn.read(run.end, blind, mode, cfg) == cn.UNAVAILABLE
        out[f"R3b K={k}"] = {"crash after K": reads(staged.end), "both refused": reads(both.end)}

    # A brand-new key with the file unreadable is refused and writes nothing.
    new = cn.action(Stores(), "save", 3, blind, mode, cfg)
    assert new.status == "refused" and new.end == Stores()
    out["fresh key, file unreadable"] = {"status": new.status, "reads": reads(new.end)}

    # A keychain write at the commit point whose outcome is unknown.
    for label, base in (("A", Stores()), ("D", Stores(k=1, s=M))):
        seen = {}
        for r in runs(base, "save", 3, cn.HEALTHY, mode, cfg, True, False):
            names = [e.name for e in r.trace]
            if any("readback" in n for n in names):
                seen[" | ".join(names)] = {"status": r.status, "reads": reads(r.end)}
        out[f"unknown keychain outcome at the commit point, {label}"] = seen
    return out


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--reproduce", action="store_true",
                      help="run V1 with every new flag off and compare with run_v1_pairs.py")
    args.add_argument("--quick", action="store_true", help="omit interrupted-first pairs")
    args.add_argument("--output", type=Path)
    options = args.parse_args()
    if options.reproduce:
        report, _ = audit(V1, pairs=not options.quick)
        print(json.dumps(report, indent=2))
        return
    results = {}
    for cfg in (replace(V1, name="V1 + #590 delete", delete_590=True),
                replace(FINAL, name="final, deleted save cleans the file before its commit",
                        deleted_commit_masks=False),
                replace(FINAL, name="final, unknown outcome without readback", readback=False),
                replace(FINAL, name="final + brand-new key, K first", fresh_blind="k-first"),
                replace(FINAL, name="final + brand-new key, S first", fresh_blind="s-first"),
                FINAL):
        report, frontiers = audit(cfg, pairs=not options.quick)
        results[cfg.name] = report
        print(json.dumps(report, indent=2))
    results["partly locked keychain"] = partly_locked_check(frontiers)
    results["refused keychain write leaves"] = classified_equivalence()
    results["named"] = named(FINAL)
    for name in ("partly locked keychain", "refused keychain write leaves", "named"):
        print(name, json.dumps(results[name], indent=2))
    if options.output:
        options.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
