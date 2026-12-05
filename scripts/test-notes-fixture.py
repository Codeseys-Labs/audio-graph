"""Offline checks; no synthesis or application launch."""
import copy
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("notes_fixture", Path(__file__).with_name("notes-fixture.py"))
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


class ScheduleTests(unittest.TestCase):
    def test_fixed_schedule(self):
        slots = fixture.schedule()
        self.assertEqual(len(slots), 136)
        self.assertEqual(fixture.validate_slots(slots)[0], [[6, 4, 6], [6, 4, 6]])
        self.assertEqual(fixture.validate_slots(slots)[1], [884, 884])
        for minute in range(0, fixture.TOTAL, 60):
            self.assertEqual({s["role"] for s in slots if minute <= s["start"] < minute + 60}, {0, 1})
        for s in slots:
            if s["commitment"]:
                self.assertTrue(all(s["end"] <= start or s["start"] >= end for start, end in fixture.EMPTY))

    def test_empty_bands_refused(self):
        for at in (2, 467, 722):
            slots = copy.deepcopy(fixture.schedule())
            next(s for s in slots if s["start"] == at)["commitment"] = True
            with self.assertRaisesRegex(ValueError, "commitment_in_empty_band"):
                fixture.validate_slots(slots)

    def test_insufficient_commitments_refused(self):
        slots = copy.deepcopy(fixture.schedule())
        next(s for s in slots if s["start"] == 542)["commitment"] = False
        with self.assertRaisesRegex(ValueError, "commitments_below_minimum"):
            fixture.validate_slots(slots)

    def test_unbalanced_or_overlong_refused(self):
        slots = copy.deepcopy(fixture.schedule())
        for s in slots:
            if s["role"] == 0:
                s["end"] = s["start"] + 1
        with self.assertRaisesRegex(ValueError, "unbalanced_speech"):
            fixture.validate_slots(slots)
        slots = copy.deepcopy(fixture.schedule())
        slots[0]["end"] += 1
        with self.assertRaisesRegex(ValueError, "slot_duration"):
            fixture.validate_slots(slots)

    def test_role_match_uses_distinct_private_phrase_counts(self):
        authored = [{"role": 0, "text": "one two three four five six seven eight nine"},
                    {"role": 1, "text": "red orange yellow green blue purple white black gray"}]
        rows = [{"speaker_id": "a", "end_time": 10, "text": authored[0]["text"]},
                {"speaker_id": "b", "end_time": 20, "text": authored[1]["text"]}]
        self.assertEqual(fixture.role_matches(rows, authored, ["b", "a"], 30), ([1, 0], [[0, 6], [6, 0]]))
        with self.assertRaisesRegex(ValueError, "role_mapping_ambiguous"):
            fixture.role_matches(rows, authored, ["a", "b"], 15)


if __name__ == "__main__":
    unittest.main()
