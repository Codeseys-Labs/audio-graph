"""Offline checks; no synthesis or application launch."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().with_name("notes-fixture.py")
spec = importlib.util.spec_from_file_location("notes_fixture", SCRIPT)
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


    def test_inspect_help_names_the_forms_that_write_nothing_into_the_run(self):
        shown = subprocess.run([sys.executable, "-B", "-W", "error", str(SCRIPT), "--help"],
                               capture_output=True, text=True, timeout=60, check=True).stdout
        text = " ".join(shown.split())
        self.assertIn("inspect: write nothing anywhere, print the counts only; refused with --out", text)
        self.assertIn("--out OUT", text)
        self.assertIn("outside the run folder; nothing is written into the run folder; refused with --read-only", text)

    def test_final_event_rule_matches_the_app(self):
        for event in ({"is_final": True}, {"end_of_turn": True}, {"stability": "final"},
                      {"is_final": False, "end_of_turn": False, "stability": "final"}):
            self.assertTrue(fixture.is_final_event(event), event)
        for event in ({}, {"is_final": False}, {"stability": "interim"},
                      {"is_final": False, "end_of_turn": False, "stability": "stable"}):
            self.assertFalse(fixture.is_final_event(event), event)


def log_line(message, level="INFO"):
    return f"[2026-01-01 00:00:00.000 {level:<5} fixture] {message}"


LIVE_LOG = [log_line("synthetic heartbeat"), log_line("Deepgram test hook: forced reconnect"),
            log_line("synthetic warning", "WARN")]
LIVE_SCAN = {"forcedReconnects": 1, "levels": {"INFO": 2, "WARN": 1}}
RELAUNCH_LOG = [log_line("synthetic heartbeat")]
COUNTS = {"flat_rows": 2, "canonical_spans": 2, "first_final_spans": 2, "first_final_arrival_backward_starts": 1}


def saved_run(tmp, logs=None, scan=LIVE_SCAN, layout="profile"):
    """A retained run folder as `inspect` reads it, with synthetic content."""
    run = Path(tmp) / "run"
    data_root = run / "profile" / "data" if layout == "profile" else run / "data"
    transcripts = data_root / "transcripts"
    for directory in (transcripts, run / "private", run / "evidence"):
        directory.mkdir(parents=True)
    (run / "private" / "state.json").write_text(json.dumps({"sessionId": "fixture"}), encoding="utf-8")
    with (transcripts / "fixture.events.jsonl").open("wb") as f:
        for sequence, (span, start) in enumerate((("a", 5.0), ("b", 2.0)), 1):
            payload = {"span_id": span, "revision_number": 1, "start_time": start, "is_final": True}
            body = json.dumps({"sequence": sequence, "payload": payload}).encode()
            f.write(b"AGCL1 %016x " % len(body) + body + b"\n")
    (transcripts / "fixture.jsonl").write_text("{}\n{}\n", encoding="utf-8")
    (run / "evidence" / "log-live.json").write_text(json.dumps(scan), encoding="utf-8")
    # The relaunch archives the live launch's log and starts a new one.
    logs = {"audio-graph-20260101-000000.log": LIVE_LOG, "audio-graph.log": RELAUNCH_LOG} if logs is None else logs
    if logs is not False:
        (data_root / "logs").mkdir()
        for name, lines in logs.items():
            (data_root / "logs" / name).write_text("\n".join(lines) + "\n", encoding="utf-8")
    return run


def snapshot(folder):
    """Every entry with its bytes and write time: any write at all shows."""
    return {str(p.relative_to(folder)): (p.stat().st_mtime_ns, p.read_bytes() if p.is_file() else None)
            for p in sorted(folder.rglob("*"))}


def link_folder(target, link):
    if os.name == "nt":
        import _winapi
        _winapi.CreateJunction(str(target), str(link))
    else:
        os.symlink(target, link, target_is_directory=True)


def link_file(target, link):
    """Without the right to link a file, a junction to its folder leads out too."""
    try:
        os.symlink(target, link)
    except OSError:
        link_folder(target.parent, link)


class InspectTests(unittest.TestCase):
    def test_read_only_writes_nothing_into_the_run(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            before = snapshot(run)
            self.assertEqual(fixture.inspect_saved(run, read_only=True), COUNTS)
            self.assertEqual(snapshot(run), before)
            # The command line takes the same path, and prints the counts.
            shown = subprocess.run([sys.executable, "-B", str(SCRIPT), "inspect", "--run", str(run), "--read-only"],
                                   capture_output=True, text=True, timeout=60, check=True).stdout
            self.assertEqual(json.loads(shown), COUNTS)
            self.assertEqual(snapshot(run), before)

    def test_without_the_options_the_counts_are_saved_as_before(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            self.assertEqual(fixture.inspect_saved(run), COUNTS)
            saved = json.loads((run / "evidence" / "fixture-inspection.json").read_text(encoding="utf-8"))
            self.assertEqual(saved, COUNTS)

    def test_out_writes_a_new_file_outside_the_run_only(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            before = snapshot(run)
            out = Path(tmp) / "report.json"
            shown = subprocess.run([sys.executable, "-B", str(SCRIPT), "inspect", "--run", str(run), "--out", str(out)],
                                   capture_output=True, text=True, timeout=60, check=True).stdout
            self.assertEqual(json.loads(shown), COUNTS)
            self.assertEqual(json.loads(out.read_text(encoding="utf-8")), COUNTS)
            self.assertEqual(snapshot(run), before)
            kept = out.read_bytes()
            for target, reason in ((out, "out_exists"), (run / "report.json", "out_inside_run"),
                                   (run / "evidence" / "report.json", "out_inside_run"),
                                   (run / ".." / "run" / "report.json", "out_inside_run"),
                                   (SCRIPT.parent / "report.json", "path_inside_checkout")):
                with self.subTest(reason=reason, target=target.name):
                    with self.assertRaisesRegex(ValueError, f"^{reason}$"):
                        fixture.inspect_saved(run, out=target)
            self.assertEqual(out.read_bytes(), kept)
            self.assertEqual(snapshot(run), before)
            # Refused before anything is read: a run that could not be inspected says the same.
            (run / "private" / "state.json").unlink()
            with self.assertRaisesRegex(ValueError, "^out_exists$"):
                fixture.inspect_saved(run, out=out)
            self.assertFalse((SCRIPT.parent / "report.json").exists())

    def test_a_file_that_appears_during_the_inspection_is_not_replaced(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            out = Path(tmp) / "report.json"
            counted = fixture.log_counts

            # Written after the destination passed its check, before the report is.
            def late_writer(log):
                out.write_text("kept", encoding="utf-8")
                return counted(log)

            with mock.patch.object(fixture, "log_counts", late_writer):
                with self.assertRaisesRegex(ValueError, "^out_exists$"):
                    fixture.inspect_saved(run, out=out)
            self.assertEqual(out.read_text(encoding="utf-8"), "kept")

    def test_only_a_log_in_the_run_data_root_is_read(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            archived = run / "profile" / "data" / "logs" / "audio-graph-20260101-000000.log"
            self.assertEqual(fixture.inspect_saved(run, archived, read_only=True), COUNTS)
            with self.assertRaisesRegex(ValueError, "^live_log_identity_mismatch$"):
                fixture.inspect_saved(run, run / "profile" / "data" / "logs" / "audio-graph.log", read_only=True)
            # The same bytes outside the run's own logs folder are refused unread.
            for elsewhere in (Path(tmp) / "audio-graph.log", run / "profile" / "data" / "audio-graph.log"):
                elsewhere.write_bytes(archived.read_bytes())
                with self.assertRaisesRegex(ValueError, "^log_outside_run_data_root$"):
                    fixture.inspect_saved(run, elsewhere, read_only=True)

    def test_a_found_log_that_links_out_of_the_run_is_not_read(self):
        with TemporaryDirectory() as tmp:
            elsewhere = Path(tmp) / "elsewhere"
            elsewhere.mkdir()
            outside_log = elsewhere / "audio-graph.log"
            outside_log.write_text("\n".join(LIVE_LOG) + "\n", encoding="utf-8")
            # The only log that matches the live scan is the one outside.
            run = saved_run(tmp, {"audio-graph.log": RELAUNCH_LOG})
            link_file(outside_log, run / "profile" / "data" / "logs" / "audio-graph-20260101-000000.log")
            with self.assertRaisesRegex(ValueError, "^log_outside_run_data_root$"):
                fixture.inspect_saved(run, read_only=True)

    def test_a_logs_folder_that_links_out_of_the_run_is_not_read(self):
        with TemporaryDirectory() as tmp:
            elsewhere = Path(tmp) / "elsewhere"
            elsewhere.mkdir()
            (elsewhere / "audio-graph.log").write_text("\n".join(LIVE_LOG) + "\n", encoding="utf-8")
            run = saved_run(tmp, False)
            link_folder(elsewhere, run / "profile" / "data" / "logs")
            with self.assertRaisesRegex(ValueError, "^log_outside_run_data_root$"):
                fixture.inspect_saved(run, read_only=True)

    def test_a_run_the_summary_rejects_is_refused(self):
        def archives(count):
            logs = {"audio-graph.log": RELAUNCH_LOG}
            for day in range(1, count + 1):
                logs[f"audio-graph-2026010{day}-000000.log"] = LIVE_LOG if day == 1 else RELAUNCH_LOG
            return logs

        def inspect(tmp, folder, live, relaunch):
            scan = LIVE_SCAN if live is None else {**LIVE_SCAN, "archivedLogs": live}
            run = saved_run(tmp, archives(folder), scan)
            if relaunch is not None:
                (run / "evidence" / "log-relaunch.json").write_text(json.dumps({"archivedLogs": relaunch}), encoding="utf-8")
            before = snapshot(run)
            try:
                return fixture.inspect_saved(run, read_only=True)
            finally:
                self.assertEqual(snapshot(run), before)

        # The summary's rule on the two scans' counts, and the folder as it is now.
        for folder, live, relaunch in ((1, 0, 1), (1, 0, 0), (1, 0, None), (1, None, None)):
            with self.subTest(folder=folder, live=live, relaunch=relaunch), TemporaryDirectory() as tmp:
                self.assertEqual(inspect(tmp, folder, live, relaunch), COUNTS)
        for folder, live, relaunch in ((1, 1, 1), (1, 1, None), (1, 0, 2), (2, 0, 1), (2, None, None)):
            with self.subTest(folder=folder, live=live, relaunch=relaunch), TemporaryDirectory() as tmp:
                with self.assertRaisesRegex(ValueError, "^extra_run_log$"):
                    inspect(tmp, folder, live, relaunch)
        # Two archives made in one second: the second carries the counter suffix.
        with TemporaryDirectory() as tmp:
            logs = {
                "audio-graph.log": RELAUNCH_LOG,
                "audio-graph-20260101-000000.log": LIVE_LOG,
                "audio-graph-20260101-000000_0000000001.log": RELAUNCH_LOG,
            }
            run = saved_run(tmp, logs, {**LIVE_SCAN, "archivedLogs": 0})
            (run / "evidence" / "log-relaunch.json").write_text(json.dumps({"archivedLogs": 1}), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "^extra_run_log$"):
                fixture.inspect_saved(run, read_only=True)

    def test_a_named_log_that_is_not_a_file_has_a_closed_reason(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            (run / "profile" / "data" / "logs" / "audio-graph-folder").mkdir()
            for name in ("audio-graph-missing.log", "audio-graph-folder"):
                with self.subTest(name=name):
                    done = subprocess.run([sys.executable, "-B", str(SCRIPT), "inspect", "--run", str(run), "--read-only",
                                           "--log", str(run / "profile" / "data" / "logs" / name)], capture_output=True, text=True, timeout=60)
                    self.assertEqual(done.returncode, 1)
                    self.assertEqual(json.loads(done.stdout), {"ok": False, "reason": "no_run_log_file"})

    def test_read_only_with_out_is_refused_and_nothing_is_written(self):
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp)
            before = snapshot(run)
            out = Path(tmp) / "report.json"
            done = subprocess.run([sys.executable, "-B", str(SCRIPT), "inspect", "--run", str(run), "--read-only",
                                   "--out", str(out)], capture_output=True, text=True, timeout=60)
            self.assertEqual(done.returncode, 1)
            self.assertEqual(json.loads(done.stdout), {"ok": False, "reason": "read_only_with_out"})
            with self.assertRaisesRegex(ValueError, "^read_only_with_out$"):
                fixture.inspect_saved(run, read_only=True, out=out)
            self.assertFalse(out.exists())
            self.assertEqual(snapshot(run), before)

    def test_a_run_without_its_own_logs_has_a_closed_reason(self):
        cases = ((False, LIVE_SCAN, "no_run_logs_folder"), ({}, LIVE_SCAN, "no_run_log_file"),
                 ({"audio-graph.log": RELAUNCH_LOG}, LIVE_SCAN, "live_log_identity_mismatch"),
                 ({"audio-graph.log": LIVE_LOG, "audio-graph-1.log": LIVE_LOG}, LIVE_SCAN, "live_log_ambiguous"),
                 (None, {"unavailable": "no_run_logs_folder"}, "live_log_not_scanned"))
        for logs, scan, reason in cases:
            with self.subTest(reason=reason), TemporaryDirectory() as tmp:
                run = saved_run(tmp, logs, scan)
                before = snapshot(run)
                with self.assertRaisesRegex(ValueError, f"^{reason}$"):
                    fixture.inspect_saved(run)
                self.assertEqual(snapshot(run), before)

    def test_the_options_belong_to_their_modes(self):
        for args, reason in ((["schedule", "--read-only"], "read_only_not_for_this_mode"),
                             (["coverage", "--out", "x"], "out_inspect_only")):
            done = subprocess.run([sys.executable, "-B", str(SCRIPT), *args], capture_output=True, text=True, timeout=60)
            self.assertEqual(done.returncode, 1)
            self.assertEqual(json.loads(done.stdout), {"ok": False, "reason": reason})

    def test_run_data_root_handles_profile_legacy_and_both(self):
        # 1. Profile layout (<run>/profile/data)
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp, layout="profile")
            self.assertEqual(fixture.run_data_root(run), run / "profile" / "data")
            self.assertEqual(fixture.inspect_saved(run, read_only=True), COUNTS)
            self.assertEqual(len(fixture.read_events(run, {"sessionId": "fixture"})), 2)
        # 2. Legacy layout (<run>/data) from runs recorded before profile isolation
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp, layout="legacy")
            self.assertEqual(fixture.run_data_root(run), run / "data")
            self.assertEqual(fixture.inspect_saved(run, read_only=True), COUNTS)
            self.assertEqual(len(fixture.read_events(run, {"sessionId": "fixture"})), 2)
        # 3. Both present -> refused with closed code, writes nothing
        with TemporaryDirectory() as tmp:
            run = saved_run(tmp, layout="profile")
            (run / "data").mkdir()
            before = snapshot(run)
            with self.assertRaisesRegex(ValueError, "^ambiguous_run_data_root$"):
                fixture.run_data_root(run)
            with self.assertRaisesRegex(ValueError, "^ambiguous_run_data_root$"):
                fixture.inspect_saved(run)
            with self.assertRaisesRegex(ValueError, "^ambiguous_run_data_root$"):
                fixture.read_events(run, {"sessionId": "fixture"})
            self.assertEqual(snapshot(run), before)


if __name__ == "__main__":
    unittest.main()
