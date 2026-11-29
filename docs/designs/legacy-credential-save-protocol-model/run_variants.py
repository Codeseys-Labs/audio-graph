"""Driver: run extra Candidate N policies through the reviewer's model.

Usage: python -I -B run_variants.py <model_dir> [--pairs]
Only imports the synthetic model; touches no checkout and no credential.
"""
import json
import sys
from collections import Counter

model_dir = sys.argv[1]
pairs = "--pairs" in sys.argv
sys.path.insert(0, model_dir)
import candidate_n as cn  # noqa: E402

SAFETY = ("stale-value", "wrong-value", "resurrection", "committed-copy-lost",
          "failed-save-value", "uncommitted-save-value")

POLICIES = [
    # Reviewer's repaired order, for reference.
    cn.REPAIRED,
    # Keep master's read for migrated keys when F is unreadable.
    cn.Policy("V1 migrated-reads-K, migrated blind save S-first, untracked refuse",
              ("k-first", "k-only", "s-first", "refuse"), False, True),
    cn.Policy("V2 migrated-reads-K, migrated blind save refuse, untracked refuse",
              ("k-first", "k-only", "refuse", "refuse"), False, True),
    cn.Policy("V3 migrated-reads-K, migrated S-first, untracked K-first",
              ("k-first", "k-only", "s-first", "k-first"), False, True),
]

for cfg in POLICIES:
    audit = cn.Audit(cfg)
    cn.enumerate_new(audit, pairs=pairs)
    rep = audit.report()
    by_fault = Counter()
    for key, n in audit.histogram.items():
        stage, kind, faults = key
        if kind in SAFETY:
            by_fault[min(faults, 3)] += n
    print("=" * 100)
    print(cfg.name)
    print("  safety events:", rep["safety_events"],
          " by faults (3 = 3+):", dict(sorted(by_fault.items())))
    shown = 0
    for f in rep["smallest_by_rule_and_shape"]:
        if f["kind"] in SAFETY and f["faults"] <= 2:
            shown += 1
            if shown <= 14:
                trace = " | ".join(
                    str(e.get("event", e.get("write", e.get("label", ""))))
                    if isinstance(e, dict) else str(e) for e in f["trace"])
                print(f"  [{f['faults']}f] {f['kind']:<24} {f['fixture']:<14} {f['operation']:<7} "
                      f"expected={f['expected']} actual={f['actual']} view={f['view']}  why={f['reason']}")
    print("  distinct <=2-fault safety rules:", shown)
