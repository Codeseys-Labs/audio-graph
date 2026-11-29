"""Executable one-key model of audio-graph #599 at 967a829.

Atoms promise all-or-nothing effects. Nonnegative integers stand for version
tokens. No repository, OS credential, or real config access. Run with Python 3.10+.
"""
from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass, replace
from functools import lru_cache
from itertools import product
import json
from pathlib import Path

OPS = ("save", "delete", "load", "get")
BITS = (True, False)
VIEWS = tuple(product(BITS, BITS))  # K available, F readable
M, T, U, I = 1, 2, 4, 8  # migrated, deleted, superseded, hint


@dataclass(frozen=True)
class Stores:
    k: int | None = None
    f: int | None = None
    claim: bool = False
    s: int = 0

    def has(self, flag):
        return bool(self.s & flag)


@dataclass(frozen=True)
class Atom:
    label: str
    delta: tuple = ()
    add: int = 0
    remove: int = 0

    def apply(self, stores):
        return replace(stores, **dict(self.delta),
                       s=(stores.s | self.add) & ~self.remove)


def key(value):
    return Atom("K delete" if value is None else f"K:=v{value}", (("k", value),))


def file(label, **delta):
    return Atom(f"F {label}", tuple(delta.items()))


def state(label, add=0, remove=0):
    return Atom(f"S {label}", add=add, remove=remove)


F_CLEAR = file("-entry", f=None)
F_BOTH = file("-entry -claim", f=None, claim=False)
F_UNCLAIM = file("-claim, keep entry", claim=False)
S_SUP = state("+superseded", U)
S_MIG = state("+migrated", M)
S_BOTH = state("+migrated +superseded", M | U)
S_HINT = state("+hint", I)
S_UNSUP = state("-superseded", remove=U)


@dataclass(frozen=True)
class Run:
    end: Stores
    status: str
    committed: bool
    trace: tuple  # (write, availability-at-write, fate, resulting stores, commit)
    result: int | str | None = None

    @property
    def interrupted(self):
        return (self.status in ("crash", "failure")
                or any(event[2] == "injected failure" for event in self.trace))


def row(stores):
    k, f = stores.k, stores.f
    if stores.has(T):
        return "DEL"
    if stores.claim and f is not None:
        return "H"
    if stores.has(U):
        # D2 is phrased as a flag rule. Independently flag the table's omitted
        # equal-copy shape, which this extension still reads deterministically.
        return "SUP"
    if stores.has(M):
        if k is None:
            return "unclassified"
        return "D" if f in (None, k) else "E"
    if k is not None:
        return "C" if f in (None, k) else "Cprime"
    return "A" if f is None else "B"


def gaps(stores):
    if row(stores) == "unclassified":
        yield "migrated without K"
    if row(stores) == "SUP" and stores.f is not None and stores.f == stores.k:
        yield "SUP equal-copy shape absent from F column"
    if stores.claim and stores.f is None:
        yield "dangling F claim with no entry"
    if stores.has(I) and (not stores.claim or stores.f is None):
        yield "hint with no live claim"
    if row(stores) == "H" and not stores.has(I):
        yield "live claim without hint"


@lru_cache(None)
def read(stores, available, readable, mode="fallback", variant="literal"):
    """Pure projection for both reads. The model compares credential tokens."""
    if not available and mode == "pure":
        return "K unavailable"
    label = row(stores)
    if label == "DEL":
        return None
    if not readable:
        if variant == "fail_closed" or stores.has(I):
            return None
        return stores.k if available else "F unreadable"
    if label == "unclassified":
        return "unclassified"
    if label == "SUP":
        return (stores.k if stores.k is not None else stores.f) if available else None
    if label in ("E", "D") and not available:
        return None
    if label in ("H", "E", "Cprime", "B"):
        return stores.f
    if label == "C" and not available:
        return stores.f
    return stores.k


def offline_save(stores, value):
    write = file(f":=v{value} +claim", f=value, claim=True)
    if stores.has(T):
        return (write, state("-deleted", remove=T), S_HINT), 2
    return (write, S_HINT), 1


@lru_cache(None)
def plan(stores, op, value, available, readable, mode, variant):
    if not available and mode == "pure":
        return (), None, "failure"
    label = row(stores)
    if op == "delete":
        if available:
            return (state("+deleted +superseded", T | U), F_BOTH, key(None)), 1, "ok"
        return (state("+deleted", T), F_BOTH), 1, "ok"
    if op == "save":
        if not available:
            return (*offline_save(stores, value), "ok")
        set_k = key(value)
        if not readable:
            if stores.has(I) or variant in ("refuse_blind", "combined"):
                return (), None, "failure"
            return (S_SUP, set_k), 2, "ok"
        if label == "unclassified":
            return (), None, "undefined"
        if label == "A":
            return (S_SUP, set_k, S_MIG), 2, "ok"
        if label in ("B", "C") and stores.f is not None and variant in ("reorder", "combined"):
            return (set_k, S_BOTH, F_CLEAR), 2, "ok"
        if label in ("B", "C", "D"):
            return (S_SUP, set_k, F_CLEAR, S_MIG), 2, "ok"
        if label == "SUP":
            return (set_k, F_CLEAR), 1, "ok"
        if label in ("E", "Cprime"):
            return (set_k, S_BOTH, F_CLEAR), 2, "ok"
        if label == "H":
            return (set_k, F_BOTH, S_BOTH), 2, "ok"
        return (set_k, F_BOTH, state("-deleted +migrated +superseded", M | U, T)), 3, "ok"

    if not available or not readable:
        projection = read(stores, available, readable, mode, variant)
        return (), None, "failure" if projection == "F unreadable" else "read"
    if label == "unclassified":
        return (), None, "undefined"
    if label == "SUP" and stores.k is not None:
        return (F_CLEAR, S_UNSUP), None, "read"
    if op == "get" or variant in ("no_read_migration", "combined"):
        return (), None, "read"
    if label == "B":
        return (key(stores.f), S_MIG), None, "read"
    if label == "H":
        return (key(stores.f), F_UNCLAIM, S_MIG), None, "read"
    if label in ("C", "Cprime"):
        return (S_MIG,), None, "read"
    return (), None, "read"


@lru_cache(None)
def runs(stores, op, value, start_k, readable, mode="fallback", variant="literal",
         enumerate_faults=True):
    atoms, cp, status = plan(stores, op, value, start_k, readable, mode, variant)
    result = read(stores, start_k, readable, mode, variant) if op in ("load", "get") else None
    outputs = []

    def finish(current, outcome, committed, trace):
        run = Run(current, outcome, committed, trace, result)
        if run not in outputs:
            outputs.append(run)

    def execute(current, steps, commit, trace, committed=False, index=0, fault=False,
                k_at_last=start_k):
        if index == len(steps):
            finish(current, status, committed, trace)
            return
        atom = steps[index]
        is_key = atom.label.startswith("K")
        is_file = atom.label.startswith("F")
        # The only atoms whose success depends on keychain availability are K atoms.
        # All endpoints are probed under both availability settings independently.
        choices = (k_at_last, not k_at_last) if is_key and enumerate_faults else (k_at_last,)
        for available in choices:
            causes = (["locked"] if is_key and not available else
                      ["F unreadable/write-rejected"] if is_file and not readable else
                      [None, "injected failure"] if enumerate_faults and not fault else [None])
            for cause in causes:
                if cause:
                    path = trace + ((atom.label, available, cause, current, False),)
                    if is_key and op == "save" and mode == "fallback":
                        fallback, fallback_commit = offline_save(current, value)
                        # A refusal is also the branch selector. Exercise a
                        # separately failing F/S write or crash in that branch.
                        execute(current, fallback, fallback_commit, path, committed,
                                fault=False, k_at_last=available)
                    else:
                        outcome = "ok" if committed else "read" if status == "read" else "failure"
                        # Delete's independent K cleanup can be attempted even after F fails.
                        if op == "delete" and is_file and index + 1 < len(steps):
                            execute(current, steps, commit, path, committed, index + 1,
                                    fault or cause == "injected failure", available)
                        else:
                            finish(current, outcome, committed, path)
                    continue
                changed = atom.apply(current)
                landed = index + 1 == commit
                path = trace + ((atom.label, available, "landed", changed, landed),)
                if enumerate_faults and not fault:
                    finish(changed, "crash", committed or landed, path)
                execute(changed, steps, commit, path, committed or landed, index + 1,
                        fault, available)

    execute(stores, atoms, cp, ())
    return tuple(outputs)


def fixtures():
    """Finite representatives of all value/flag variants listed in the table."""
    for hinted in (0, I):
        yield "A", Stores(s=hinted)
        yield "B", Stores(f=1, s=hinted)
        yield "C absent F", Stores(k=1, s=hinted)
        yield "C equal F", Stores(k=1, f=1, s=hinted)
        yield "Cprime older F", Stores(k=2, f=1, s=hinted)
        yield "Cprime newer F", Stores(k=1, f=2, s=hinted)
        yield "D absent F", Stores(k=1, s=M | hinted)
        yield "D equal F", Stores(k=1, f=1, s=M | hinted)
        yield "E older F", Stores(k=2, f=1, s=M | hinted)
        yield "E newer F", Stores(k=1, f=2, s=M | hinted)
        for k, f, migrated in product((None, 1), (None, 2), (0, M)):
            yield "SUP", Stores(k, f, s=U | migrated | hinted)
    for k, f, claimed, known, hinted in product(
        (None, 1), (None, 1, 2), BITS, (0, M, U, M | U), (0, I)
    ):
        if not claimed or f is not None:
            yield "DEL", Stores(k, f, claimed, T | known | hinted)
    for k, f, known, hinted in product(
        (None, 1, 2), (1, 2), (0, M, U, M | U), (0, I)
    ):
        yield "H", Stores(k, f, True, known | hinted)


def versions(stores):
    return {value for value in (stores.k, stores.f) if value is not None}


def encode(stores):
    return {"K": stores.k, "F": stores.f, "claim": stores.claim,
            "S": "".join(name for name, bit in (("M", M), ("T", T), ("U", U), ("I", I))
                         if stores.has(bit))}


def encode_run(run):
    return {"status": run.status, "committed": run.committed, "returned": run.result,
            "writes": [[label, available, fate, encode(stores), committed]
                       for label, available, fate, stores, committed in run.trace]}


class Audit:
    def __init__(self, variant, log=None):
        self.variant = variant
        self.log = log
        self.counts = Counter()
        self.witnesses = {}
        self.events = 0
        self.cases_with_findings = 0
        self.current = None
        self.case_has_finding = False

    def start(self, case):
        self.current = case
        self.case_has_finding = False

    def flag(self, kind, **details):
        self.events += 1
        if not self.case_has_finding:
            self.cases_with_findings += 1
            self.case_has_finding = True
        key = f"{self.current['stage']}/{kind}"
        self.counts[key] += 1
        size = (sum(len(run.trace) for run in self.current["runs"]),
                sum(len(run.trace) for run in self.current["runs"][:-1]))
        record = None
        if key not in self.witnesses or size < self.witnesses[key][0] or self.log:
            record = {**self.current, **details, "kind": kind,
                      "start": encode(self.current["start"]),
                      "runs": [encode_run(run) for run in self.current["runs"]]}
        if key not in self.witnesses or size < self.witnesses[key][0]:
            self.witnesses[key] = size, record
        if self.log:
            self.log.write(json.dumps(record) + "\n")

    def cross(self, stores, op, value, run, current_f, mode):
        before = {env: read(stores, *env, mode, self.variant) for env in VIEWS}
        at_commit = before
        for index, (write, _, fate, after, landed) in enumerate(run.trace, 1):
            if fate != "landed":
                continue
            after_views = {env: read(after, *env, mode, self.variant) for env in VIEWS}
            if landed:
                at_commit = after_views
                continue
            kind = ("postcommit-change" if at_commit is not before else
                    "read-housekeeping-change" if op in ("get", "load") else "precommit-change")
            for env in VIEWS:
                if after_views[env] != at_commit[env]:
                    self.flag(kind, step=index, write=write, view=env, before=at_commit[env],
                              after=after_views[env], same_F=env[1] == current_f)

        if (run.status == "ok" and not run.committed
                or run.status == "failure" and run.committed):
            self.flag("status-commit-disagree")
        if op in ("get", "load") and run.status == "read":
            self.counts["reads-without-write-commit"] += 1

        # Each API/instance probe starts at the identical cut, so a get probe
        # cannot mutate away the evidence for a subsequent load probe.
        for env in VIEWS:
            projection = read(run.end, *env, mode, self.variant)
            for api in ("get", "load"):
                probe = runs(run.end, api, value, *env, mode, self.variant, False)[0]
                for instance in ("same", "fresh"):
                    self.counts["observations"] += 1
                    assert probe.result == projection, (run, env, api, instance)
                # Probe housekeeping is audited as an actual operation in pairs.
            if run.status == "failure" and projection != before[env]:
                self.flag("failure-changed-read", view=env, before=before[env],
                          after=projection, same_F=env[1] == current_f)
            if isinstance(projection, int) and isinstance(before[env], int) and projection < before[env]:
                self.flag("read-older-matched-view", view=env, before=before[env], after=projection,
                          same_F=env[1] == current_f)
            if run.committed and op in ("save", "delete"):
                expected = value if op == "save" else None
                minimum_status = "success" if run.status == "ok" else "committed-cut"
                if projection != expected:
                    kind = "stale" if isinstance(projection, int) else "unavailable"
                    self.flag(f"{minimum_status}-{op}-{kind}", view=env, expected=expected,
                              after=projection, same_F=env[1] == current_f)
                if env[1] == current_f and type(projection) is int and op == "save" and projection < value:
                    self.flag("committed-save-stale-same-F", view=env, expected=value, after=projection)

        start_observed = before[self.current["envs"][-1]]
        if isinstance(start_observed, int):
            if run.status != "ok" or op != "delete":
                if start_observed not in versions(run.end):
                    self.flag("literal-loss-of-last-read-value", lost=start_observed)
            if not (run.committed and op in ("save", "delete")) and start_observed not in versions(run.end):
                self.flag("lost-without-replacement-commit", lost=start_observed)
            for env in VIEWS:
                projection = read(run.end, *env, mode, self.variant)
                if (isinstance(projection, int) and projection < start_observed
                        and before[env] != projection):
                    self.flag("read-older-than-start-observation", view=env, before=start_observed,
                              control=before[env], after=projection, same_F=env[1] == current_f)
        if not (run.committed and op in ("save", "delete")):
            for prior_env, observed in before.items():
                if (prior_env != self.current["envs"][-1] and isinstance(observed, int)
                        and observed not in versions(run.end)):
                    self.flag("lost-prior-read-after-environment-change", prior_view=prior_env,
                              lost=observed)

        for gap in gaps(run.end):
            self.counts[f"{self.current['stage']}/shape/{gap}"] += 1
            if gap not in set(gaps(stores)):
                self.flag(f"new-shape/{gap}", after=encode(run.end))

    def summary(self):
        shape_events = sum(count for key, count in self.counts.items() if "/new-shape/" in key)
        return {"variant": self.variant, "events": self.events,
                "assertion_events": self.events - shape_events, "new_shape_events": shape_events,
                "cases_with_findings_or_new_shapes": self.cases_with_findings,
                "counts": dict(sorted(self.counts.items())),
                "smallest": {key: val[1] for key, val in sorted(self.witnesses.items())}}


def case(stage, name, stores, mode, envs, ops, chain):
    return {"stage": stage, "fixture": name, "start": stores, "mode": mode,
            "envs": envs, "ops": ops, "runs": chain}


def enumerate_new(audit, with_pairs):
    for (name, stores), op, env, mode in product(fixtures(), OPS, VIEWS, ("fallback", "pure")):
        if op == OPS[0] and env == VIEWS[0] and mode == "fallback":
            correct = (name.split()[0] if name.startswith(("C", "D", "E"))
                       and name != "DEL" else name)
            assert row(stores) == correct, (name, stores)
        for first in runs(stores, op, 3, *env, mode, audit.variant):
            audit.counts["single_cases"] += 1
            audit.start(case("single", name, stores, mode, [env], [op], [first]))
            audit.cross(stores, op, 3, first, env[1], mode)
            if not with_pairs or not first.interrupted:
                continue
            for op2, env2 in product(OPS, VIEWS):
                # The second operation is allowed to complete or encounter its
                # natural environmental error. All cuts are covered in op 1.
                second = runs(first.end, op2, 4, *env2, mode, audit.variant, False)[0]
                audit.counts["pair_cases"] += 1
                audit.start(case("pair", name, stores, mode, [env, env2], [op, op2], [first, second]))
                audit.cross(first.end, op2, 4, second, env2[1], mode)
                for view in VIEWS:
                    after = read(second.end, *view, mode, audit.variant)
                    before_second = read(first.end, *view, mode, audit.variant)
                    if first.committed and op == "save" and not second.committed:
                        if isinstance(after, int) and after < 3 and after != before_second:
                            audit.flag("follow-up-undid-committed-save", view=view,
                                       before=before_second, after=after)
                    if first.committed and op == "delete" and not second.committed and isinstance(after, int):
                        audit.flag("follow-up-resurrected-delete", view=view, after=after)
                if (first.committed and op == "save" and not second.committed
                        and 3 in versions(first.end) and 3 not in versions(second.end)):
                    audit.flag("follow-up-erased-committed-token", lost=3)


def old_run(stores, op, value, available, readable, mode, blocked):
    """PR #590 one-key projection. Claim and hint are preserved as unknown YAML."""
    trace = []

    def perform(atom):
        nonlocal stores
        medium = atom.label[0]
        why = ("locked" if medium == "K" and not available else
               "F unreadable/write-rejected" if medium == "F" and not readable else
               "injected failure" if medium in blocked else "landed")
        if why == "landed":
            stores = atom.apply(stores)
        trace.append((atom.label, available, why, stores, False))
        return why == "landed"

    def old_clear():
        # clear_key loads the file before checking if the entry is present.
        return (readable and stores.f is None) or perform(F_CLEAR)

    def finish_superseded():
        if not old_clear():
            return False
        perform(S_UNSUP)
        return True

    def out(status, result=None):
        return Run(stores, status, status in ("ok", "warning"), tuple(trace), result)

    if op == "old-delete":
        # #590 tries for a durable tombstone even if a native delete will be refused.
        if not perform(state("mark_deleted +superseded", T | U, M)):
            return out("failure")
        file_cleared = finish_superseded()
        key_deleted = perform(key(None))
        warning = not key_deleted and (mode == "pure" or not file_cleared)
        return out("warning" if warning else "ok")

    if op in ("old-set", "old-bulk-save"):
        if perform(key(value)):
            if op == "old-bulk-save":
                return out("ok" if perform(state("mark_store_snapshot", M, T)) else "failure")
            was_deleted = stores.has(T)
            if perform(state("mark_migrated +superseded", M | U, T)):
                finish_superseded()
                # set_with_warning returns Ok(None) even if finish_superseded fails.
                return out("ok")
            if was_deleted:
                return out("failure")
            old_clear()
            return out("warning")
        if mode == "pure":
            return out("failure")
        if not perform(file(f":=v{value}, preserve unknown", f=value)):
            return out("failure")
        return out("ok" if perform(state("clear fallback known flags", remove=M | T | U))
                   else "failure")

    if not available:
        if mode == "pure" or not readable:
            return out("failure")
        return out("read", None if stores.has(M | T) else stores.f)
    snapshot = stores
    native = None if snapshot.has(T) else snapshot.k
    if native is not None:
        perform(state("mark_present_keys", M, T))
    if not readable:
        return out("read", native)
    visible_f = snapshot.f
    if snapshot.has(U):
        finish_superseded()
        visible_f = None
    if not snapshot.has(M | T) and native is None and visible_f is not None:
        if perform(key(visible_f)):
            perform(state("mark_imported_keys", M, T))
        native = visible_f
    if snapshot.has(M) and not snapshot.has(T) and visible_f is not None:
        native = visible_f
    return out("read", native)


def enumerate_old(audit):
    # Unique physical frontiers, retaining one reproducible way to reach each.
    frontier = {}
    for (name, start), op, env, mode in product(fixtures(), OPS, VIEWS, ("fallback", "pure")):
        for new in runs(start, op, 3, *env, mode, audit.variant):
            if new.end == start:
                continue
            token = 3 if op == "save" and new.committed else None
            fingerprint = (new.end, mode, token)
            score = len(new.trace)
            if fingerprint not in frontier or frontier[fingerprint][0] > score:
                frontier[fingerprint] = score, (name, start, op, env, new)
    audit.counts["downgrade_frontiers"] = len(frontier)
    old_ops = ("old-set", "old-bulk-save", "old-delete", "old-load")
    for (post_new, mode, token), (_, sequence) in frontier.items():
        name, start, op, env, new = sequence
        for old_op, old_env, blocked in product(old_ops, VIEWS, ("", "F", "K", "S", "FS")):
            old = old_run(post_new, old_op, 4, *old_env, mode, blocked)
            audit.counts["downgrade_cases"] += 1
            audit.start(case("downgrade", name, start, mode, [env, old_env], [op, old_op], [new, old]))
            if old.status in ("ok", "warning") and old_op in ("old-set", "old-bulk-save"):
                for view in VIEWS:
                    after = read(old.end, *view, mode, audit.variant)
                    if isinstance(after, int) and after < 4:
                        audit.flag("older-than-old-build-acknowledged-save", view=view,
                                   expected=4, after=after, old_write_faults=blocked,
                                   old_operation_environment=old_env)
                        audit.counts["old-save-stale-by-api-and-fault/" + old_op + "/" +
                                     (blocked or "none")] += 1
            if old_op == "old-load" and token is not None and token not in versions(old.end):
                audit.flag("old-load-erased-new-committed-token", lost=token, old_write_faults=blocked)
            for gap in set(gaps(old.end)) - set(gaps(post_new)):
                audit.flag("new-shape/" + gap, after=encode(old.end))


def regression_report():
    on, off = (True, True), (False, True)

    def run(stores, op, v, env, outcome=None, variant="literal"):
        cases = runs(stores, op, v, *env, "fallback", variant, outcome is not None)
        if outcome is None:
            return cases[0]
        return next(item for item in cases if outcome(item))

    def show(stores):
        return [read(stores, *env) for env in (on, off, (True, False), (False, False))]

    def report(start, *sequence):
        return {"initial": encode(start), "before": show(start),
                "steps": [encode_run(item) for item in sequence], "after": show(sequence[-1].end)}

    def cut_at_f(item):
        return item.status == "crash" and item.trace[-1][0].startswith("F :=")

    start = Stores(k=1, s=M)
    result = {}
    r1 = run(start, "save", 2, off)
    assert read(r1.end, *on) == 2
    tombstone = run(start, "delete", 9, off)
    r1_del = run(tombstone.end, "save", 2, off)
    assert read(r1_del.end, *on) == 2
    result["R1"] = report(start, r1)
    result["R1 with delete"] = report(start, tombstone, r1_del)
    gap = run(start, "save", 2, off, cut_at_f)
    assert gap.committed and read(gap.end, True, False) == 1
    result["R1 variant cut before hint then F unreadable"] = report(start, gap)
    promotion = run(r1.end, "load", 9, on)
    assert read(promotion.end, *off) is None
    result["R1 variant successful save then load then relock"] = report(start, r1, promotion)

    r2 = run(r1.end, "save", 3, on,
             lambda item: item.status == "failure" and item.trace[-1][0] == F_BOTH.label)
    next_load = run(r2.end, "load", 9, on)
    assert next_load.result == 2 and 3 not in versions(next_load.end)
    result["R2 saves reports failure before later load overwrites staged value"] = report(
        start, r1, r2, next_load)

    for name, stores, env, expected_step in (
        ("migrated", Stores(k=1, f=0, s=M), (True, False), "S +superseded"),
        ("fresh", Stores(), (True, False), "S +superseded"),
        ("already-superseded", Stores(k=1, f=0, s=U), on, "F -entry"),
        ("untracked file only", Stores(f=1), on, "S +superseded"),
        ("untracked equal F", Stores(k=1, f=1), on, "S +superseded"),
        ("untracked differing F", Stores(k=1, f=2), on, "S +migrated +superseded"),
    ):
        fault = run(stores, "save", 3, env, lambda item: item.trace[-1][0] == expected_step
                    and item.trace[-1][2] == "injected failure"
                    and not any(e[2] == "locked" for e in item.trace))
        if name == "already-superseded":
            assert fault.status == "ok" and fault.committed and read(fault.end, *on) == 3
        else:
            assert fault.status == "failure" and not fault.committed
            assert read(stores, *env) == read(fault.end, *env)
        result["R3a " + name] = report(stores, fault)

    for native in (None, 1):
        stores = Stores(k=native, f=2, claim=True, s=I)
        k_stage = run(stores, "save", 3, on, lambda item: item.status == "crash"
                      and item.trace[-1][0] == "K:=v3")
        assert read(k_stage.end, *on) == read(k_stage.end, *off) == 2
        # Force a K refusal while reads remain available and an independent
        # F write refusal on the fallback path.
        k_refusal = run(stores, "save", 3, on, lambda item: item.status == "failure"
                        and item.trace[0][2] == "injected failure"
                        and item.trace[-1][2] == "injected failure")
        assert k_refusal.end == stores
        result[f"R3b with native {native}"] = report(stores, k_stage)
        result[f"R3b fallback also fails with native {native}"] = report(stores, k_refusal)
    return result


def repairs():
    def counts(variant, checks):
        total = Counter()
        for stores, op, value, env, accepts in checks:
            for outcome in runs(stores, op, value, *env, "fallback", variant):
                total["cases"] += 1
                total["violating_cases"] += not accepts(stores, outcome, variant)
        return dict(total)

    def stable(stores, run, variant, views):
        baseline = [read(stores, *view, "fallback", variant) for view in views]
        for _, _, fate, after, landed in run.trace:
            if landed:
                break
            if fate == "landed" and [read(after, *view, "fallback", variant) for view in views] != baseline:
                return False
        return True

    b_c = [(fixture, "save", 3, (True, True),
            lambda start, run, v: stable(start, run, v, ((True, True), (False, True))))
           for fixture in (Stores(f=1), Stores(k=1, f=1))]

    read_effects = [(fixture, "load", 3, (True, True),
                     lambda start, run, v: stable(start, run, v, VIEWS))
                    for fixture in (Stores(f=1), Stores(k=1, f=1), Stores(k=1, f=2),
                                    Stores(k=1, f=2, claim=True), Stores(k=1, f=2, claim=True, s=I | M))]

    blind = [(fixture, "save", 3, (True, False),
              lambda start, run, v: not run.committed or read(run.end, True, True, "fallback", v) == 3)
             for fixture in (Stores(k=1, s=T), Stores(k=1, f=2, claim=True))]

    hint_lag = [(Stores(k=1, s=M), "save", 3, (False, True),
                 lambda start, run, v: not run.committed or read(run.end, True, False, "fallback", v) != 1)]
    staged_key = [(fixture, "save", 3, (True, True),
                   lambda start, run, v: stable(start, run, v, ((True, False), (False, False))))
                  for fixture in (Stores(k=1, f=2), Stores(k=1, f=2, s=M),
                                  Stores(k=1, f=2, claim=True))]
    return {
        "B/C readable precommit: K -> S superseded -> F cleanup":
            {v: counts(v, b_c) for v in ("literal", "reorder")},
        "load read-invisibility: omit import, promotion and mark-present":
            {v: counts(v, read_effects) for v in ("literal", "no_read_migration")},
        "unreadable-F DEL or unhinted H: refuse blind save":
            {v: counts(v, blind) for v in ("literal", "refuse_blind")},
        "F commit, then F unreadable before hint: fail closed for all keys":
            {v: counts(v, hint_lag) for v in ("literal", "fail_closed")},
        "staged K under E/Cprime/H and F becomes unreadable: fail closed for all keys":
            {v: counts(v, staged_key) for v in ("literal", "fail_closed")},
    }


def downgrade_examples():
    initial = Stores(k=1, s=M)
    offline = runs(initial, "save", 2, False, True, enumerate_faults=False)[0]
    cases = {}
    for label, operation, readable, blocked in (
        ("ordinary keychain settings save", "old-set", True, ""),
        ("settings save with file cleanup refused", "old-set", True, "F"),
        ("bulk save with no fault", "old-bulk-save", True, ""),
        ("tombstone-first delete with no fault", "old-delete", True, ""),
        ("settings save with file unreadable", "old-set", False, ""),
    ):
        old = old_run(offline.end, operation, 3, True, readable, "fallback", blocked)
        cases[label] = {"first": encode_run(offline), "old": encode_run(old),
                        "new_reads": [read(old.end, *env) for env in VIEWS]}
    assert cases["ordinary keychain settings save"]["new_reads"][0] == 3
    assert cases["ordinary keychain settings save"]["new_reads"][1] is None
    assert cases["settings save with file cleanup refused"]["new_reads"][0] == 2
    assert cases["bulk save with no fault"]["new_reads"][0] == 2
    assert cases["tombstone-first delete with no fault"]["new_reads"][0] is None
    assert cases["settings save with file unreadable"]["new_reads"][0] == 2

    initial = Stores(k=1, s=U)
    offline = runs(initial, "save", 2, False, True, enumerate_faults=False)[0]
    old = old_run(offline.end, "old-load", 3, True, True, "fallback", "")
    assert old.result == 1 and 2 not in versions(old.end)
    cases["old load clears the only committed fallback value"] = {
        "first": encode_run(offline), "old": encode_run(old),
        "new_reads": [read(old.end, *env) for env in VIEWS]}
    return cases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary", type=Path, help="write counts and smallest traces as JSON")
    parser.add_argument("--events", type=Path, help="write every assertion/shape event as JSONL")
    args = parser.parse_args()
    log = args.events.open("w", encoding="utf-8") if args.events else None
    try:
        audit = Audit("literal", log)
        enumerate_new(audit, with_pairs=True)
        enumerate_old(audit)
        report = audit.summary()
        report["fixtures"] = sum(1 for _ in fixtures())
        report["matrix_cases"] = sum(audit.counts[key] for key in (
            "single_cases", "pair_cases", "downgrade_cases"))
        report["named_reproductions"] = regression_report()
        report["downgrade_examples"] = downgrade_examples()
        report["targeted_repair_checks"] = repairs()
        patch = Audit("combined")
        enumerate_new(patch, with_pairs=False)
        report["combined_changes_single_matrix"] = {
            "events": patch.events, "counts": dict(patch.counts)}
        if args.summary:
            args.summary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(json.dumps({key: val for key, val in report.items() if key not in (
            "smallest", "named_reproductions", "downgrade_examples",
            "combined_changes_single_matrix")}, indent=2))
    finally:
        if log:
            log.close()


if __name__ == "__main__":
    main()

