"""Offline checks; no synthesis or application launch."""
import copy
import importlib.util
import json
from pathlib import Path
from tempfile import TemporaryDirectory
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

    def test_discussion_undertaking_forms_refused(self):
        original = fixture.DIALOGUE.read_text(encoding="utf-8-sig").splitlines()
        forms = ("I'm going to finish it.", "I’m going to finish it.",
                 "We will finish it.", "I'll finish it.", "I’ll finish it.",
                 "Let me finish it.", "We are going to finish it.",
                 "We're going to finish it.", "We'll finish it.",
                 "I shall finish it.", "We shall finish it.", "Let us finish it.")
        with TemporaryDirectory() as tmp:
            p = Path(tmp) / "dialogue.txt"
            for form in forms:
                with self.subTest(form=form):
                    mutant = original.copy()
                    base, kind, _, b = mutant[1].split("|")
                    mutant[1] = "|".join((base, kind, form, b))
                    p.write_text("\n".join(mutant), encoding="utf-8")
                    with self.assertRaisesRegex(ValueError, "commitment_marker_mismatch"):
                        fixture.schedule(p)

    def test_clock_fit_and_band_margins(self):
        clock = fixture.fit_clock([(t, 3.0 + .968 * t) for t in range(0, 1501, 100)])
        self.assertAlmostEqual(clock["slope"], .968)
        self.assertAlmostEqual(clock["intercept_s"], 3.0)
        boundary = fixture.fit_boundary(493.0, 3.0, (455, 515), clock)
        self.assertAlmostEqual(boundary["fixture_position_s"], 477.32)
        self.assertAlmostEqual(boundary["margin_from_start_s"], 22.32)
        self.assertAlmostEqual(boundary["margin_to_end_s"], 37.68)
        # Raw elapsed time within a band is insufficient if fitted audio is outside.
        with self.assertRaisesRegex(ValueError, "boundary_outside_empty_band"):
            fixture.fit_boundary(455.0, 3.0, (455, 515), clock)
        with self.assertRaisesRegex(ValueError, "boundary_margin_insufficient"):
            fixture.fit_boundary(470.0, 3.0, (455, 515), {**clock, "max_residual_s": 2.0})
        with self.assertRaisesRegex(ValueError, "clock_fit_insufficient"):
            fixture.fit_clock([(0, 3), (100, 99.8)])

    def test_outer_bands_guard_only_the_edge_that_has_speech_beyond_it(self):
        # Numbers of the 2026-12-05 fixture run that was refused: capture began
        # 3.2 s into the fixture and one sentence cut by Stop left a 3.4 s residual.
        clock = {"slope": .967, "intercept_s": 3.2, "max_residual_s": 3.4}
        opening, closing = fixture.EMPTY[0], (fixture.WINDOWS[-1][1], fixture.TOTAL)
        with self.assertRaisesRegex(ValueError, "boundary_margin_insufficient"):
            fixture.fit_boundary(0.0, 0.0, opening, clock)
        start = fixture.fit_boundary(0.0, 0.0, opening, clock, speech_before=False)
        self.assertAlmostEqual(start["margin_from_start_s"], 3.2)
        # The edge towards the first commitment window still needs its margin.
        with self.assertRaisesRegex(ValueError, "boundary_margin_insufficient"):
            fixture.fit_boundary(25.0, 0.0, opening, clock, speech_before=False)
        # Stop near the end of the fixture is fine; Stop just after the last window is not.
        late_stop = (fixture.TOTAL - 1 - clock["intercept_s"]) / clock["slope"]
        self.assertAlmostEqual(fixture.fit_boundary(late_stop, 0.0, closing, clock, speech_after=False)["margin_to_end_s"], 1.0)
        with self.assertRaisesRegex(ValueError, "boundary_margin_insufficient"):
            fixture.fit_boundary(late_stop, 0.0, closing, clock)
        early_stop = (closing[0] + 2 - clock["intercept_s"]) / clock["slope"]
        with self.assertRaisesRegex(ValueError, "boundary_margin_insufficient"):
            fixture.fit_boundary(early_stop, 0.0, closing, clock, speech_after=False)
        # A position outside the band is refused whichever edges are guarded.
        with self.assertRaisesRegex(ValueError, "boundary_outside_empty_band"):
            fixture.fit_boundary(-10.0, 0.0, opening, clock, speech_before=False)

    def test_verify_distinguishes_dialogue_and_fixture_mismatch(self):
        with TemporaryDirectory() as tmp:
            kit = Path(tmp)
            audio = kit / "audio"
            audio.mkdir()
            (audio / "notes-fixture.mp3").write_bytes(b"not an audio file")
            meta = audio / "notes-fixture-metadata.json"
            data = {"version": 1, "duration": fixture.TOTAL, "dialogue_sha256": "different", "sha256": "different"}
            meta.write_text(json.dumps(data), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "dialogue_differs_from_build"):
                fixture.verify(kit)
            data["dialogue_sha256"] = fixture.digest(fixture.DIALOGUE)
            meta.write_text(json.dumps(data), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "hash_mismatch"):
                fixture.verify(kit)

    def test_coverage_refuses_a_run_that_is_not_a_full_reconnect(self):
        verify = fixture.verify
        fixture.verify = lambda kit: None
        self.addCleanup(setattr, fixture, "verify", verify)
        with TemporaryDirectory() as tmp:
            kit, run = Path(tmp) / "kit", Path(tmp) / "run"
            for directory in (kit / "audio", run / "evidence", run / "private"):
                directory.mkdir(parents=True)
            (kit / "audio" / "notes-fixture-metadata.json").write_text(json.dumps({"sha256": "same"}), encoding="utf-8")

            def summary(mode):
                data = {"run": {"mode": mode, "audio_fixture_sha256": "same"}}
                (run / "evidence" / "summary.json").write_text(json.dumps(data), encoding="utf-8")

            for mode in ("reconnect-smoke", "long", None):
                with self.subTest(mode=mode):
                    summary(mode)
                    with self.assertRaisesRegex(ValueError, "^run_not_full_reconnect$"):
                        fixture.coverage(kit, run)
            # A full run gets past it and stops only at the evidence missing here.
            summary("reconnect")
            with self.assertRaises(OSError):
                fixture.coverage(kit, run)
            self.assertEqual(list((run / "private").iterdir()), [])
            self.assertFalse((run / "evidence" / "fixture-corpus.json").exists())

    def test_instrument_refusal_preserves_both_files(self):
        driver = b'function closeAppNormally(): string {\n  Wait-Process -Id $id -Timeout 30\n}\nrecord("appClose", { result: closeAppNormally() });\n'
        good_scan = b'const levels: Record<string, number> = {};\n  bump(levels, level);\nprojectionProblemsBefore, projectionProblemsAfter }\n'
        with TemporaryDirectory() as tmp:
            kit = Path(tmp)
            p = kit / "session.e2e.ts"
            log = kit / "logscan.ts"
            for malformed in (None, b"unexpected", good_scan.replace(b"projectionProblemsAfter", b"different")):
                with self.subTest(malformed=malformed):
                    p.write_bytes(driver)
                    if malformed is None:
                        log.unlink(missing_ok=True)
                    else:
                        log.write_bytes(malformed)
                    with self.assertRaises((OSError, ValueError)):
                        fixture.instrument(kit)
                    self.assertEqual(p.read_bytes(), driver)
                    if malformed is None:
                        self.assertFalse(log.exists())
                    else:
                        self.assertEqual(log.read_bytes(), malformed)
            log.write_bytes(good_scan)
            self.assertTrue(fixture.instrument(kit)["grader_unchanged"])
            self.assertIn(b"300", p.read_bytes())
            self.assertIn(b"closeTail", log.read_bytes())


    def test_final_event_rule_matches_the_app(self):
        for event in ({"is_final": True}, {"end_of_turn": True}, {"stability": "final"},
                      {"is_final": False, "end_of_turn": False, "stability": "final"}):
            self.assertTrue(fixture.is_final_event(event), event)
        for event in ({}, {"is_final": False}, {"stability": "interim"},
                      {"is_final": False, "end_of_turn": False, "stability": "stable"}):
            self.assertFalse(fixture.is_final_event(event), event)


if __name__ == "__main__":
    unittest.main()
