"""V1 with interrupted-first pairs: which fixtures carry safety findings?"""
import sys
from collections import Counter

sys.path.insert(0, sys.argv[1])
import candidate_n as cn  # noqa: E402

SAFETY = ("stale-value", "wrong-value", "resurrection", "committed-copy-lost",
          "failed-save-value", "uncommitted-save-value")
cfg = cn.Policy("V1", ("k-first", "k-only", "s-first", "refuse"), False, True)
audit = cn.Audit(cfg)
cn.enumerate_new(audit, pairs=True)
rep = audit.report()
print("cases:", {k: v for k, v in rep["counts"].items() if "case" in k.lower() or "run" in k.lower()})
print("safety events:", rep["safety_events"])
by = Counter()
non_e = []
for f in rep["smallest_by_rule_and_shape"]:
    if f["kind"] in SAFETY:
        by[(f["fixture"].split()[0], f["kind"], min(f["faults"], 3))] += 1
        expected_from_override = "E" in f["fixture"] or "E" in str(f.get("reason", ""))
        if not f["fixture"].startswith("E") and f["faults"] <= 2:
            non_e.append(f)
for k, v in sorted(by.items()):
    print("  ", k, v)
print("non-E fixtures with <=2 faults:", len(non_e))
for f in non_e[:12]:
    print("   ", f["faults"], f["kind"], "|", f["fixture"], "|", f["operation"], "| expected", f["expected"],
          "actual", f["actual"], "| view", f["view"], "|", f["reason"])
    print("      trace:", f["trace"])
