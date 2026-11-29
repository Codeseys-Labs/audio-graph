"""Candidate N, one-key fault and compatibility model. Python 3.10+.

Imports only synthetic store/atom primitives and the pinned #590 model from
model.py in this scratch folder. Does not access the checkout or credentials.
"""
from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass, replace
from functools import lru_cache
from itertools import product
import json
from pathlib import Path

from model import (Stores, M, T, U, VIEWS, OPS, F_CLEAR, S_SUP, S_MIG,
                   S_BOTH, S_UNSUP, encode, key, file, state, old_run)

HEALTHY = True, True
ABSENT = "absent"
UNAVAILABLE = "unavailable"
S_DEMOTE = state("-migrated", remove=M)
S_FINISH = state("-superseded +migrated", M, U)
S_RELEASE = state("-deleted +migrated", M, T)
S_RELEASE_SUP = state("-deleted +migrated +superseded", M | U, T)


@dataclass(frozen=True)
class Policy:
    name: str
    blind: tuple  # DEL, SUP, migrated, untracked
    demote_on_load: bool = True
    read_migrated_blind: bool = True


N = Policy("N-refuse", ("refuse",) * 4)
REPAIRED = Policy("N-repaired", ("k-first", "k-only", "refuse", "refuse"), False, False)


def authority(s):
    if s.has(T):
        return "deleted"
    if s.has(U):
        return "superseded"
    if s.has(M):
        return "migrated"
    return "untracked"


def shape(s):
    a = authority(s)
    if a == "migrated":
        return "E" if s.f is not None and s.f != s.k else "D"
    if a == "deleted":
        return "DEL"
    if a == "superseded":
        return "SUP"
    if s.f is not None:
        return "B" if s.k is None else "C equal" if s.f == s.k else "Cprime"
    return "A" if s.k is None else "C absent"


def token(v):
    return ABSENT if v is None else v


@lru_cache(None)
def read(s, env, mode, cfg):
    k_on, f_on = env
    if mode == "pure" and not k_on:
        return UNAVAILABLE
    a = authority(s)
    if a == "deleted":
        return ABSENT
    if a == "superseded":
        return token(s.k) if k_on else UNAVAILABLE
    if a == "migrated":
        if not k_on or (not f_on and not cfg.read_migrated_blind):
            return UNAVAILABLE
        if f_on and s.f is not None and s.f != s.k:
            return s.f
        return token(s.k)
    if not f_on:
        return UNAVAILABLE
    if s.f is not None:
        return s.f
    return token(s.k) if k_on else ABSENT


def old_read(s, env, mode, api):
    """Pre-housekeeping #590 projection, differing for get and load."""
    k_on, f_on = env
    if not k_on:
        if mode == "pure" or not f_on:
            return UNAVAILABLE
        return ABSENT if s.has(T | M) else token(s.f)
    if s.has(T):
        return ABSENT
    if s.has(U) or not f_on:
        return token(s.k)
    if s.has(M):
        if s.f is not None and (s.k is not None or api == "load"):
            return s.f
        return token(s.k)
    return token(s.k if s.k is not None else s.f)


def fixtures():
    yield "A", Stores(), None
    yield "B", Stores(f=1), 1
    yield "C absent", Stores(k=1), 1
    yield "C equal", Stores(k=1, f=1), 1
    yield "Cprime", Stores(k=1, f=2), 2
    yield "D absent", Stores(k=1, s=M), 1
    yield "D equal", Stores(k=1, f=1, s=M), 1
    yield "D empty", Stores(s=M), None
    yield "E", Stores(k=1, f=2, s=M), 2
    yield "E native empty", Stores(f=2, s=M), 2
    for k, f, m in product((None, 1), (None, 1, 2), (0, M)):
        yield "SUP", Stores(k, f, s=U | m), k
    for k, f, flags in product((None, 1), (None, 1, 2), (0, M, U, M | U)):
        yield "DEL", Stores(k, f, s=T | flags), None


def offline(s, v):
    put = file(f":=v{v}", f=v)
    a = authority(s)
    if a == "deleted":
        return (put, state("-deleted -migrated -superseded", remove=T | M | U)), 2
    if a == "superseded":
        return (put, state("-superseded -migrated", remove=U | M)), 2
    if a == "migrated":
        return (S_DEMOTE, put), 2
    return (put,), 1


def blind_plan(a, v, cfg):
    policy = cfg.blind[("deleted", "superseded", "migrated", "untracked").index(a)]
    if policy == "refuse":
        return (), None, "refused"
    protection = S_RELEASE_SUP if a == "deleted" else S_SUP
    if policy == "s-first":
        return (protection, key(v)), 2, "ack"
    if policy == "k-first":
        return (key(v), protection), 1 if a == "superseded" else 2, "ack"
    if policy == "k-first-native-commit":
        return (key(v), protection), 1, "ack"
    assert policy == "k-only" and a == "superseded"
    return (key(v),), 1, "ack"


@lru_cache(None)
def plan(s, op, v, env, mode, cfg):
    k_on, f_on = env
    if not k_on and mode == "pure":
        return (), None, "refused" if op in ("save", "delete") else "read"
    a = authority(s)
    if op == "delete":
        if k_on:
            return (state("+deleted +superseded", T | U), F_CLEAR, key(None)), 1, "ack"
        return (state("+deleted", T), F_CLEAR), 1, "ack"
    if op == "save":
        if not k_on:
            # F read/modify/write preserves the rest of the file.
            if not f_on:
                return (), None, "refused"
            atoms, commit = offline(s, v)
            return atoms, commit, "ack"
        if not f_on:
            return blind_plan(a, v, cfg)
        native = key(v)
        if a == "deleted":
            return (native, F_CLEAR, S_RELEASE), 3, "ack"
        if a == "superseded":
            return (native, F_CLEAR, S_FINISH), 1, "ack"
        if a == "migrated" and shape(s) == "D":
            return (S_SUP, native, F_CLEAR, S_UNSUP), 2, "ack"
        if a == "migrated":
            return (S_DEMOTE, native, S_BOTH, F_CLEAR, S_UNSUP), 3, "ack"
        if s.f is not None:
            return (native, S_BOTH, F_CLEAR, S_UNSUP), 2, "ack"
        return (S_MIG, native), 2, "ack"

    if not k_on or not f_on:
        return (), None, "read"
    if a == "superseded" and s.k is not None:
        return (F_CLEAR, S_FINISH), None, "read"
    if op == "get":
        return (), None, "read"
    if a == "untracked" and s.f is not None and s.k is None:
        return (key(s.f), S_MIG), None, "read"
    if shape(s) in ("C absent", "C equal"):
        return (S_MIG,), None, "read"
    if shape(s) == "E" and cfg.demote_on_load:
        return (S_DEMOTE,), None, "read"
    return (), None, "read"


@dataclass(frozen=True)
class Event:
    name: str
    s: Stores
    env: tuple
    fault: int = 0
    commit: bool = False


@dataclass(frozen=True)
class Run:
    status: str
    end: Stores
    env: tuple
    committed: bool
    trace: tuple
    faults: int
    interrupted: bool


@lru_cache(None)
def switches(s, before, after):
    out = []
    for i, (left, right) in enumerate(zip(before, after)):
        if left != right:
            before = tuple(right if j == i else bit for j, bit in enumerate(before))
            label = ("K unlock" if right else "K lock") if i == 0 else (
                "F readable" if right else "F becomes unreadable")
            out.append(Event(label, s, before, 1))
    return tuple(out)


def merit(path):
    return sum(event.fault for event in path), len(path)


@lru_cache(None)
def runs(s, op, v, start_env, mode, cfg, inject=True, vary=True):
    atoms, commit, status = plan(s, op, v, start_env, mode, cfg)
    endpoints = {}
    seen = {}
    candidates = VIEWS if vary else (start_env,)

    def output(now, env, outcome, done, path, interrupted):
        entry = (now, env, outcome, done, interrupted)
        score = merit(path)
        if entry not in endpoints or score < merit(endpoints[entry].trace):
            endpoints[entry] = Run(outcome, now, env, done, path, score[0], interrupted)

    def walk(now, env, todo, commit_at, done, path, route, budget, interrupted):
        fingerprint = (now, env, todo, commit_at, done, route, budget, interrupted)
        score = merit(path)
        if fingerprint in seen and seen[fingerprint] <= score:
            return
        seen[fingerprint] = score
        if not todo:
            output(now, env, status, done, path, interrupted)
            return
        atom = todo[0]
        is_k = atom.label.startswith("K")
        is_f = atom.label.startswith("F")
        for at in candidates:
            prefix = path + switches(now, env, at)
            blocked = (is_k and not at[0]) or (is_f and not at[1])
            # A readable file with no entry needs no atomic F write.
            if not blocked and is_f and atom == F_CLEAR and now.f is None:
                walk(now, at, todo[1:], None if commit_at is None else commit_at - 1,
                     done, prefix, route, budget, interrupted)
                continue
            if blocked:
                causes = ((" blocked by outage", 0),)
            elif inject and budget:
                causes = (("", 0), (" refused", 1))
            else:
                causes = (("", 0),)
            for cause, fault in causes:
                if cause:
                    failed = prefix + (Event(atom.label + cause, now, at, fault),)
                    if is_k and op == "save" and mode == "fallback" and not route:
                        if not at[1]:
                            output(now, at, "refused", done, failed, True)
                            continue
                        retry, commit = offline(now, v)
                        # K refusal selects fallback. The ensuing F or S write
                        # can independently fail, as in R3b.
                        walk(now, at, retry, commit, done, failed, True, budget, True)
                    elif op == "delete" and is_f and len(todo) > 1:
                        walk(now, at, todo[1:], None, done, failed, route,
                             budget and not fault, True)
                    else:
                        outcome = "ack" if done else "read" if status == "read" else "refused"
                        output(now, at, outcome, done, failed, True)
                    continue
                updated = atom.apply(now)
                landed = commit_at == 1
                written = prefix + (Event(atom.label, updated, at, commit=landed),)
                if inject:
                    cut = written + (Event("crash", updated, at, 1),)
                    output(updated, at, "crash", done or landed, cut, True)
                elif vary:
                    output(updated, at, "observation-cut", done or landed, written, interrupted)
                walk(updated, at, todo[1:], None if commit_at is None else commit_at - 1,
                     done or landed, written, route, budget, interrupted)

    walk(s, start_env, atoms, commit, False, (), False, True, status == "refused")
    return tuple(endpoints.values())


def action(s, op, v, env, mode, cfg):
    """Single operation with a fixed environment and no injected fault."""
    options = runs(s, op, v, env, mode, cfg, False, False)
    assert len(options) == 1, options
    return options[0]


def serialize(events):
    return [{"event": e.name, "fault": e.fault, "commit": e.commit,
             "environment": list(e.env), **encode(e.s)} for e in events]


class Audit:
    def __init__(self, cfg):
        self.cfg = cfg
        self.count = Counter()
        self.findings = {}
        self.histogram = Counter()

    def flag(self, kind, stage, fault_path, *, label, op, expected, actual, why, env,
             condition=None):
        faults, length = merit(fault_path)
        rule = (stage, kind, condition or f"{label}/{op}/{why}")
        self.count[f"{stage}/{kind}"] += 1
        self.histogram[(stage, kind, faults)] += 1
        if rule not in self.findings or (faults, length) < self.findings[rule][0]:
            self.findings[rule] = ((faults, length), {
                "stage": stage, "kind": kind, "fixture": label, "operation": op,
                "reason": why, "expected": token(expected), "actual": actual,
                "faults": faults, "view": list(env), "trace": serialize(fault_path),
            })

    def check_read(self, s, env, mode, expected, failed, active, path, label, op,
                   stage, why, override=None):
        value = read(s, env, mode, self.cfg) if override is None else override
        self.count[f"{stage}/read-projections"] += 1
        if not isinstance(value, int) or value == expected:
            return
        if value in failed:
            kind = "failed-save-value"
        elif value == active:
            kind = "uncommitted-save-value"
        elif expected is None:
            kind = "resurrection"
        elif value < expected:
            kind = "stale-value"
        else:
            kind = "wrong-value"
        self.flag(kind, stage, path, label=label, op=op, expected=expected,
                  actual=value, why=why, env=env)

    def check_availability(self, before, after, prior_view, view, mode, expected,
                           label, op, stage, name, path):
        previous = read(before, prior_view, mode, self.cfg)
        current = read(after, view, mode, self.cfg)
        if isinstance(previous, int) == isinstance(current, int):
            return
        environment_only = before == after and prior_view != view
        identical = (
            all(
                isinstance(old_read(before, prior_view, mode, api), int)
                == isinstance(previous, int)
                and isinstance(old_read(after, view, mode, api), int)
                == isinstance(current, int)
                for api in ("get", "load")
            ) if environment_only else op == "load" and name == S_MIG.label
        )
        why = ("environment " if environment_only else "write ") + name
        self.flag("availability-shift-master" if identical else "availability-shift-new",
                  stage, path, label=label, op=op, expected=expected, actual=[previous, current],
                  why=why, env=view)

    def evaluate(self, start, env, op, v, run, expected, failed, label, mode, stage,
                 prefix):
        saved = expected
        s, view = start, env
        path = prefix
        failed_at_end = (run.status == "refused" and op == "save")
        active = v if op == "save" else None
        self.check_read(s, view, mode, saved, failed, active, path, label, op, stage,
                        "operation entry")
        for event in run.trace:
            if event.commit:
                saved = v if op == "save" else None
                active = None
            path += (event,)
            if not event.commit:
                if s != event.s:
                    for alternative in VIEWS:
                        probe_history = path + switches(event.s, event.env, alternative)
                        self.check_availability(s, event.s, alternative, alternative,
                                                mode, saved, label, op, stage, event.name, probe_history)
                elif view != event.env:
                    self.check_availability(s, event.s, view, event.env, mode, saved,
                                            label, op, stage, event.name, path)
            s, view = event.s, event.env
            if saved is not None and saved not in (s.k, s.f):
                self.flag("committed-copy-lost", stage, path, label=label, op=op,
                          expected=saved, actual=encode(s), why=event.name, env=view)
            self.check_read(s, view, mode, saved, failed, active, path, label, op, stage, event.name)
        if failed_at_end:
            failed = failed | {v}
        if run.status == "refused" and op in ("save", "delete"):
            # Exact same-environment comparison. A forced provider outage is
            # already represented by env; injected failures carry a medium.
            blocked = "".join(sorted({event.name[0] for event in run.trace
                                      if event.name.endswith(" refused")}))
            stationary = all(event.env == env for event in run.trace)
            if stationary:
                old = old_run(start, "old-set" if op == "save" else "old-delete",
                              v, *env, mode, blocked)
                if old.status in ("ok", "warning"):
                    self.flag("availability-refusal-new", stage, path, label=label, op=op,
                              expected=saved, actual="refused", why="old build acknowledges", env=view)
        for target in VIEWS:
            changes = switches(s, view, target)
            changed_view = view
            full = path
            for change in changes:
                full += (change,)
                self.check_availability(s, s, changed_view, change.env, mode, saved,
                                        label, op, stage, change.name, full)
                changed_view = change.env
            self.check_read(s, target, mode, saved, failed, active, full, label, op, stage,
                            "after " + run.status)
            # Both get and load have this same projection on same and fresh
            # instances. Their actual housekeeping is exercised as operations.
            self.count[f"{stage}/api-instance-observations"] += 4
        return saved, failed, path

    def safety_events(self):
        return sum(value for key, value in self.count.items()
                   if key.split("/")[-1] in ("stale-value", "wrong-value", "resurrection",
                       "committed-copy-lost", "failed-save-value", "uncommitted-save-value"))

    def report(self):
        ordered = sorted(self.findings.items(), key=lambda item: (item[1][0], item[0]))
        return {"policy": self.cfg.__dict__, "counts": dict(sorted(self.count.items())),
                "safety_events": self.safety_events(),
                "fault_histogram": {"/".join(map(str, k)): v
                                    for k, v in sorted(self.histogram.items())},
                "smallest_by_rule_and_shape": [x[1][1] for x in ordered]}


def begin(s, env, committed):
    origin = Event("starting stores", s, HEALTHY, commit=False)
    assert committed is None or committed in (s.k, s.f)
    return (origin,) + switches(s, HEALTHY, env)


def enumerate_new(audit, pairs=True):
    frontiers = {}
    for (label, s, committed), op, env, mode in product(
        fixtures(), OPS, VIEWS, ("fallback", "pure")
    ):
        prefix = begin(s, env, committed)
        for first in runs(s, op, 3, env, mode, audit.cfg):
            audit.count["single/cases"] += 1
            after, failed, history = audit.evaluate(
                s, env, op, 3, first, committed, frozenset(), label, mode, "single", prefix)
            if first.end != s:
                refer = (first.end, first.env, mode, after, failed)
                if refer not in frontiers or merit(history) < merit(frontiers[refer][1]):
                    frontiers[refer] = label, history
            if not pairs or not first.interrupted:
                continue
            for second_op, second_env in product(OPS, VIEWS):
                fork = history + switches(first.end, first.env, second_env)
                for second in runs(first.end, second_op, 4, second_env, mode, audit.cfg, False):
                    audit.count["pair/cases"] += 1
                    if second.status == "observation-cut":
                        audit.count["pair/prefix-cases"] += 1
                    audit.evaluate(first.end, second_env, second_op, 4, second, after, failed,
                                   label, mode, "pair", fork)
    return frontiers


def blind_trials():
    results = {}
    for idx, a in enumerate(("deleted", "superseded", "migrated", "untracked")):
        for order in ("k-first", "k-first-native-commit", "s-first", "refuse"):
            if a in ("deleted", "superseded") and order == "k-first-native-commit":
                continue
            if a == "superseded" and order == "refuse":
                variants = ("refuse", "k-only")
            else:
                variants = (order,)
            for variant, old_projection in product(variants, (True, False)):
                blind = list(N.blind)
                blind[idx] = variant
                name = f"{a}/{variant}/" + ("N-reads" if old_projection else "guarded-reads")
                audit = Audit(Policy(name, tuple(blind), True, old_projection))
                for (label, s, committed), mode in product(fixtures(), ("fallback", "pure")):
                    if authority(s) != a:
                        continue
                    env = True, False
                    prefix = begin(s, env, committed)
                    for run in runs(s, "save", 3, env, mode, audit.cfg):
                        audit.count["blind/cases"] += 1
                        audit.evaluate(s, env, "save", 3, run, committed, frozenset(),
                                       label, mode, "blind", prefix)
                report = audit.report()
                results[name] = report
    return results


def old_events(old, env):
    events = []
    injected = set()
    for writer, _, fate, s, _ in old.trace:
        medium = writer[0]
        independent = fate == "injected failure" and medium not in injected
        if independent:
            injected.add(medium)
        suffix = "" if fate == "landed" else " [" + fate + "]"
        events.append(Event(writer + suffix, s, env, int(independent)))
    events.append(Event("old " + old.status, old.end, env))
    return tuple(events)


def enumerate_old(audit, frontiers):
    operations = ("old-set", "old-bulk-save", "old-delete", "old-load")
    faults = ("", "K", "F", "S", "FS", "KS")
    audit.count["downgrade/frontiers"] = len(frontiers)
    for (s, last_env, mode, committed, earlier_failed), (fixture, prior) in frontiers.items():
        for op, env, blocked in product(operations, VIEWS, faults):
            audit.count["downgrade/cases"] += 1
            run = old_run(s, op, 4, *env, mode, blocked)
            history = prior + switches(s, last_env, env) + old_events(run, env)
            after = committed
            failed = earlier_failed
            if run.status in ("ok", "warning"):
                after = None if op == "old-delete" else 4
            if run.status == "failure" and op in ("old-set", "old-bulk-save"):
                failed = failed | {4}
            if after is not None and after not in (run.end.k, run.end.f):
                audit.flag("committed-copy-lost", "downgrade", history, label=fixture,
                           op=op, expected=after, actual=encode(run.end),
                           why="old " + run.status, env=env)
            if op == "old-load" and run.status == "read":
                audit.check_read(run.end, env, mode, after, failed, None, history,
                                 fixture, op, "old-build-own-read", "old load",
                                 override=token(run.result))
            for after_view in VIEWS:
                full = history + switches(run.end, env, after_view)
                audit.check_read(run.end, after_view, mode, after, failed, None, full,
                                 fixture, op, "downgrade", "after old " + run.status)
                audit.count["downgrade/api-instance-observations"] += 4


def run_named(cfg):
    off = False, True
    blind = True, False
    mode = "fallback"
    report = {}

    def readings(s, order=VIEWS):
        return [read(s, env, mode, cfg) for env in order]

    def save_case(name, start, path):
        report[name] = {"start": encode(start), "before": readings(start),
                        "runs": [{"status": r.status, "committed": r.committed,
                                  "trace": serialize(r.trace),
                                  "reads": readings(r.end)} for r in path]}

    def select(s, op, v, env, predicate):
        return next(r for r in runs(s, op, v, env, mode, cfg, True, False) if predicate(r))

    start = Stores(k=1, s=M)
    for with_delete in (False, True):
        deletion = action(start, "delete", 9, off, mode, cfg) if with_delete else None
        base = deletion.end if deletion else start
        saved = action(base, "save", 2, off, mode, cfg)
        loaded = action(saved.end, "load", 9, HEALTHY, mode, cfg)
        assert read(saved.end, HEALTHY, mode, cfg) == 2
        assert read(loaded.end, off, mode, cfg) == 2
        assert read(loaded.end, blind, mode, cfg) == UNAVAILABLE
        save_case("R1 with delete" if deletion else "R1", start,
                  ([deletion] if deletion else []) + [saved, loaded])

    # #598's R2 starts with a real fallback value. Keep K's older token so
    # the current load is the differing/untracked case, not B import.
    fallback = action(start, "save", 2, off, mode, cfg)
    failed = select(fallback.end, "save", 3, HEALTHY,
                    lambda r: r.status == "refused" and
                    r.trace[-1].name == "S +migrated +superseded refused")
    loaded = action(failed.end, "load", 9, HEALTHY, mode, cfg)
    assert read(loaded.end, HEALTHY, mode, cfg) == 2
    assert failed.end == loaded.end
    save_case("R2", start, [fallback, failed, loaded])

    for name, base, env in (
        ("migrated native only, F unreadable", Stores(k=1, s=M), blind),
        ("fresh, F unreadable", Stores(), blind),
        ("SUP, F unwritable", Stores(k=1, f=2, s=M | U), HEALTHY),
        ("untracked file only, S unwritable", Stores(f=1), HEALTHY),
        ("untracked differing, S unwritable", Stores(k=1, f=2), HEALTHY),
        ("untracked native only, S unwritable", Stores(k=1), HEALTHY),
    ):
        if name.startswith("SUP"):
            test = select(base, "save", 3, env, lambda r: r.status == "ack"
                          and r.trace[-1].name == "F -entry refused")
            assert read(test.end, env, mode, cfg) == 3
        elif not env[1]:
            test = action(base, "save", 3, env, mode, cfg)
            assert test.status == "refused" and test.end == base
        else:
            test = select(base, "save", 3, env,
                          lambda r: r.status == "refused" and r.trace[-1].name.startswith("S "))
            assert read(test.end, env, mode, cfg) == read(base, env, mode, cfg)
        save_case("R3a " + name, base, [test])

    for k in (None, 1):
        base = Stores(k=k, f=2)
        staged = select(base, "save", 3, HEALTHY,
                        lambda r: r.status == "crash" and r.trace[-2].name == "K:=v3")
        failed = select(base, "save", 3, HEALTHY, lambda r: r.status == "refused"
                        and [e.name for e in r.trace] == ["K:=v3 refused", "F :=v3 refused"])
        for run in (staged, failed):
            assert read(run.end, HEALTHY, mode, cfg) == read(run.end, off, mode, cfg) == 2
            assert read(run.end, blind, mode, cfg) == UNAVAILABLE
        save_case(f"R3b K={k}", base, [staged, failed])
    return report


def compatibility_examples():
    result = {}
    cfg = REPAIRED
    mode = "fallback"

    def example(label, start, prepare, env1, old_op, env2, blocked, expected, observed):
        new = action(start, prepare, 2, env1, mode, cfg)
        old = old_run(new.end, old_op, 3, *env2, mode, blocked)
        view = HEALTHY
        actual = read(old.end, view, mode, cfg)
        assert actual == observed, (label, new, old, actual)
        prefix = begin(start, env1, None) + new.trace + switches(new.end, new.env, env2)
        prefix += old_events(old, env2) + switches(old.end, env2, view)
        result[label] = {"new": new.status, "old": old.status, "expected": token(expected),
                         "new_read": actual, "faults": merit(prefix)[0],
                         "trace": serialize(prefix)}

    example("bulk save acknowledges but retains equal recovery file",
            Stores(f=1), "load", HEALTHY, "old-bulk-save", HEALTHY, "", 3, 1)
    example("bulk save fails S after overwriting only K",
            Stores(), "save", HEALTHY, "old-bulk-save", HEALTHY, "S", 2, 3)
    example("settings save warns after independent S and F refusals",
            Stores(f=1), "load", HEALTHY, "old-set", HEALTHY, "FS", 3, 1)
    example("old fallback save refuses S after F overwrote the acknowledged fallback value",
            Stores(), "save", (False, True), "old-set", (False, True), "S", 2, 3)
    example("old settings save leaves superseded protection after F refusal",
            Stores(f=1), "load", HEALTHY, "old-set", HEALTHY, "F", 3, 3)
    example("old delete tombstones before F refusal",
            Stores(f=1), "load", HEALTHY, "old-delete", HEALTHY, "F", None, ABSENT)
    return result


def rollback_examples():
    """Compensation feasibility, with audits of its independent crash cuts."""
    k, f = HEALTHY
    blind = k, not f
    before = Stores(k=1, s=M)
    migration = Policy("rollback-experiment", ("refuse", "refuse", "k-first", "refuse"))
    trace = begin(before, blind, 1)
    staged = key(2).apply(before)
    trace += (Event("K:=v2", staged, blind),)
    failed = trace + (Event("S +superseded refused", staged, blind, 1),)
    rolled = key(1).apply(staged)
    rejected = failed + (Event("K:=v1 rollback refused", staged, blind, 1),)
    reset = failed + (Event("K:=v1 rollback", rolled, blind),)
    crashes = trace + (Event("crash before S or rollback", staged, blind, 1),)
    assert read(rolled, blind, "fallback", migration) == 1
    assert read(staged, blind, "fallback", migration) == 2
    return {name: {"faults": merit(path)[0], "reads": read(
                path[-1].s, blind, "fallback", migration),
                "old_value_retained": 1 in (path[-1].s.k, path[-1].s.f),
                "trace": serialize(path)}
            for name, path in (("successful compensation", reset),
                               ("crash before compensation", crashes),
                               ("compensation separately refused", rejected))}


def summarize(label, data):
    brief = {key: value for key, value in data.items()
             if key not in ("smallest_by_rule_and_shape", "fault_histogram")}
    print(label, json.dumps(brief, sort_keys=True))


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--output", type=Path)
    args.add_argument("--skip-old", action="store_true")
    args.add_argument("--quick", action="store_true", help="omit interrupted-first pairs")
    options = args.parse_args()
    complete = {}
    for cfg in (N, replace(N, name="N-without-E-load-demotion", demote_on_load=False),
                REPAIRED, replace(REPAIRED, name="N-repaired-with-E-demotion", demote_on_load=True)):
        audit = Audit(cfg)
        frontier = enumerate_new(audit, pairs=not options.quick)
        if not options.skip_old and cfg in (N, REPAIRED):
            enumerate_old(audit, frontier)
        result = audit.report()
        complete[cfg.name] = result
        summarize(cfg.name, result)
    complete["blind_by_authority"] = blind_trials()
    complete["reproductions"] = {cfg.name: run_named(cfg) for cfg in (N, REPAIRED)}
    complete["downgrade_examples"] = compatibility_examples()
    complete["rollback_examples"] = rollback_examples()
    if options.output:
        options.output.write_text(json.dumps(complete, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()

