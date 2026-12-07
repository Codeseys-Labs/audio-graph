#!/usr/bin/env python3
"""Build and verify the local two-role Notes rehearsal; never print dialogue or ids."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import wave
from collections import Counter

ROOT = Path(__file__).resolve().parent.parent
DIALOGUE = Path(__file__).with_name("notes-fixture-dialogue.txt")
TOTAL = 2040
RATE = 16000
SLOT = 13
WINDOWS = ((60, 450), (520, 700), (760, 1440))
EMPTY = ((0, 30), (455, 515), (700, 760))
LABELS = ("E1 Host", "E1 Guest")
UNDERTAKING = re.compile(
    r"\b(?:I|we)\s+(?:will|shall)\b|\bI\s+am\s+going\s+to\b|"
    r"\bwe\s+are\s+going\s+to\b|\bI['’]m\s+going\s+to\b|"
    r"\bwe['’]re\s+going\s+to\b|\b(?:I|we)['’]ll\b|\blet\s+(?:me|us)\b",
    re.I,
)


def require(ok, code):
    if not ok:
        raise ValueError(code)


def schedule(path=DIALOGUE):
    pairs = []
    for line in path.read_text(encoding="utf-8-sig").splitlines():
        if not line or line.startswith("#"):
            continue
        base, kind, a, b = line.split("|")
        require(kind in ("discussion", "commitment"), "invalid_kind")
        pairs.append((int(base), kind, (a, b)))
    require([p[0] for p in pairs] == list(range(0, TOTAL, 30)), "invalid_grid")
    slots = []
    for base, kind, sentences in pairs:
        for role, (offset, sentence) in enumerate(zip((2, 17), sentences)):
            require(not re.search(r"\bSpeaker\s+\d+\b|\bE1 (?:Host|Guest)\b", sentence, re.I), "forbidden_label")
            commitment = kind == "commitment"
            require(bool(UNDERTAKING.search(sentence)) == commitment, "commitment_marker_mismatch")
            if commitment:
                require(sentence.startswith("I will ") and sentence.count(".") == 1 and sentence.endswith("."), "commitment_not_one_sentence")
            start = base + offset
            slots.append({"role": role, "start": start, "end": start + SLOT, "commitment": commitment, "text": sentence})
    validate_slots(slots)
    return slots


def validate_slots(slots):
    require(len(slots) == 136, "slot_count")
    counts = [[0, 0, 0], [0, 0, 0]]
    for i, s in enumerate(slots):
        require(s["role"] == i % 2 and s["start"] == (i // 2) * 30 + (2, 17)[i % 2], "slot_grid")
        require(s["start"] < s["end"] <= min(s["start"] + SLOT, TOTAL), "slot_duration")
        if s["commitment"]:
            require(not any(s["start"] < end and s["end"] > start for start, end in EMPTY), "commitment_in_empty_band")
            matches = [j for j, (start, end) in enumerate(WINDOWS) if start <= s["start"] and s["end"] <= end]
            require(len(matches) == 1, "commitment_outside_window")
            counts[s["role"]][matches[0]] += 1
    require(all(n >= 4 for row in counts for n in row), "commitments_below_minimum")
    for start in range(0, TOTAL, 60):
        require({s["role"] for s in slots if start <= s["start"] < start + 60} == {0, 1}, "missing_voice_in_minute")
    speaking = [sum(s["end"] - s["start"] for s in slots if s["role"] == i) for i in range(2)]
    require(min(speaking) / sum(speaking) >= .35, "unbalanced_speech")
    return counts, speaking


def outside(path):
    p = path.resolve()
    temp = Path(tempfile.gettempdir()).resolve()
    require(p != ROOT and ROOT not in p.parents, "path_inside_checkout")
    require(temp in p.parents, "path_outside_temp")
    return p


def digest(p):
    h = hashlib.sha256()
    with p.open("rb") as f:
        for b in iter(lambda: f.read(1048576), b""):
            h.update(b)
    return h.hexdigest()


# System.Speech writes files directly; never calls a sound endpoint or cloud service.
SYNTH = r"""
param([string]$InputFile, [string]$OutDir)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
try {
 $voices = @($s.GetInstalledVoices() | Where-Object { $_.Enabled -and $_.VoiceInfo.Culture.TwoLetterISOLanguageName -eq 'en' })
 $selected = @('Male','Female' | ForEach-Object { $g=$_; $v=@($voices | Where-Object { $_.VoiceInfo.Gender.ToString() -eq $g } | Sort-Object {$_.VoiceInfo.Name}); if ($v.Count -eq 0) { throw 'required_local_voice_missing' }; $v[0].VoiceInfo.Name })
 if ($selected.Count -ne 2 -or $selected[0] -eq $selected[1]) { throw 'distinct_voices_missing' }
 $slots = Get-Content -Raw -LiteralPath $InputFile | ConvertFrom-Json
 $format = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000,[System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,[System.Speech.AudioFormat.AudioChannel]::Mono)
 $s.Rate = 0; $s.Volume = 100
 for ($i=0; $i -lt $slots.Count; $i++) {
  $slot=$slots[$i]; $s.SelectVoice($selected[$slot.role]); $s.SetOutputToWaveFile((Join-Path $OutDir "$i.wav"),$format); $s.Speak($slot.text); $s.SetOutputToNull()
 }
} finally { $s.Dispose() }
"""


def build(kit):
    audio = outside(kit) / "audio"
    audio.mkdir(exist_ok=True)
    require(not audio.is_symlink(), "linked_audio_directory")
    target = audio / "notes-fixture.mp3"
    meta = audio / "notes-fixture-metadata.json"
    require(not target.exists() and not meta.exists(), "fixture_exists")
    slots = schedule()
    with tempfile.TemporaryDirectory(prefix="fixture-build-", dir=kit) as stage:
        work = Path(stage)
        (work / "slots.json").write_text(json.dumps(slots), encoding="utf-8")
        (work / "synth.ps1").write_text(SYNTH, encoding="utf-8")
        proc = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(work / "synth.ps1"), str(work / "slots.json"), str(work)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        require(proc.returncode == 0, "local_synthesis_failed")
        samples = bytearray(TOTAL * RATE * 2)
        measured = []
        for i, slot in enumerate(slots):
            with wave.open(str(work / f"{i}.wav"), "rb") as w:
                require((w.getframerate(), w.getnchannels(), w.getsampwidth()) == (RATE, 1, 2), "invalid_synthesis_format")
                frames = w.getnframes()
                require(0 < frames <= SLOT * RATE, "utterance_exceeds_slot")
                raw = w.readframes(frames)
            # WAV clip duration includes short engine pauses; the schedule remains fixed.
            start = slot["start"] * RATE * 2
            samples[start:start + len(raw)] = raw
            measured.append({"role": slot["role"], "start": slot["start"], "end": slot["start"] + frames / RATE, "commitment": slot["commitment"]})
        counts, speaking = validate_slots(measured)
        with wave.open(str(work / "fixture.wav"), "wb") as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(RATE); w.writeframes(samples)
        subprocess.run(["ffmpeg", "-v", "error", "-n", "-i", str(work / "fixture.wav"), "-c:a", "libmp3lame", "-b:a", "64k", str(work / "fixture.mp3")], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        result = {"version": 1, "duration": TOTAL, "sha256": digest(work / "fixture.mp3"), "dialogue_sha256": digest(DIALOGUE), "slots": measured}
        (work / "metadata.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
        (work / "fixture.mp3").rename(target)
        (work / "metadata.json").rename(meta)
    return verify(kit)


def verify(kit):
    audio = outside(kit) / "audio"
    target = audio / "notes-fixture.mp3"
    meta = json.loads((audio / "notes-fixture-metadata.json").read_text(encoding="utf-8"))
    require(meta["version"] == 1 and meta["duration"] == TOTAL, "metadata_mismatch")
    require(meta["dialogue_sha256"] == digest(DIALOGUE), "dialogue_differs_from_build")
    require(meta["sha256"] == digest(target), "hash_mismatch")
    expected = schedule()
    require(all((s["role"], s["start"], s["commitment"]) == (t["role"], t["start"], t["commitment"]) for s, t in zip(meta["slots"], expected)), "schedule_mismatch")
    counts, speaking = validate_slots(meta["slots"])
    length = float(subprocess.check_output(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", str(target)], text=True))
    require(abs(length - TOTAL) <= .1, "wrong_mp3_duration")
    return {"sha256": meta["sha256"], "dialogue_sha256": meta["dialogue_sha256"], "length_s": length, "commitment_counts": counts, "clip_seconds": [round(x, 3) for x in speaking], "clip_share_pct": [round(100*x/sum(speaking), 2) for x in speaking], "slots": len(meta["slots"])}


def is_final_event(event):
    """The app's rule for a final transcript event (`projection_event_is_eligible`)."""
    return bool(event.get("is_final") or event.get("end_of_turn") or event.get("stability") == "final")


def run_data_root(run):
    """The run's data root: <run>/profile/data when present, else legacy <run>/data; refused if both exist."""
    profile_data = run / "profile" / "data"
    legacy_data = run / "data"
    has_profile = profile_data.exists() or profile_data.is_symlink()
    has_legacy = legacy_data.exists() or legacy_data.is_symlink()
    require(not (has_profile and has_legacy), "ambiguous_run_data_root")
    return profile_data if has_profile else legacy_data


def read_events(run, state):
    sid = state["sessionId"]
    require(re.fullmatch(r"[A-Za-z0-9_-]{1,128}", sid), "invalid_session_identity")
    stream = run_data_root(run) / "transcripts" / (sid + ".events.jsonl")
    latest = {}
    with stream.open("rb") as f:
        for seq, line in enumerate(f, 1):
            m = re.fullmatch(rb"AGCL1 ([0-9a-f]{16}) (.*)\n", line)
            require(m and len(m[2]) == int(m[1], 16), "invalid_frame")
            record = json.loads(m[2])
            require(record["sequence"] == seq, "invalid_sequence")
            e = record["payload"]
            row = {k: e.get(k) for k in ("span_id", "speaker_id", "start_time", "end_time", "is_final", "text")}
            row["is_final"] = is_final_event(e)
            latest[e["span_id"]] = row
    return [e for e in latest.values() if e["is_final"]]


def live_launch_logs(run, log):
    """The log files the live launch may have left: only those in the run's own data root."""
    data_root = run_data_root(run)
    folder = data_root / "logs"
    require(folder.is_dir(), "no_run_logs_folder")
    # Neither the profile/data root nor the logs folder nor a log in it may link elsewhere.
    require(folder.resolve() == run.resolve() / data_root.relative_to(run) / "logs", "log_outside_run_data_root")
    folder = folder.resolve()
    # A run archives one log, the live launch's. More means another copy used this
    # A second archive made in the same second carries a counter suffix.
    # data root: the summary's reason, from the folder as it is now.
    archived = [entry for entry in folder.iterdir() if re.fullmatch(r"audio-graph-[0-9]{8}-[0-9]{6}(?:_[0-9]{10})?\.log", entry.name)]
    require(len(archived) <= 1, "extra_run_log")
    # The relaunch archives the live launch's log, so its name is not fixed.
    candidates = sorted(folder.glob("audio-graph*.log"))
    if log is not None:
        candidates = [log]
    require(bool(candidates), "no_run_log_file")
    # Every one, found or named, must lie in the folder before any is opened.
    candidates = [candidate.resolve() for candidate in candidates]
    require(all(candidate.parent == folder for candidate in candidates), "log_outside_run_data_root")
    require(all(candidate.is_file() for candidate in candidates), "no_run_log_file")
    return candidates


def log_counts(log):
    level_counts = Counter()
    markers = 0
    with log.open(encoding="utf-8", errors="replace") as f:
        for line in f:
            m = re.match(r"^\[\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3} (TRACE|DEBUG|INFO|WARN|ERROR)\s+([A-Za-z0-9_:]+)\] (.*)$", line.rstrip("\r\n"))
            if not m:
                continue
            level, target, msg = m.groups()
            level_counts[level] += 1
            markers += msg == "Deepgram test hook: forced reconnect"
    return dict(level_counts), markers


def report_path(run, out):
    """A new file for a report, under the temp folder and outside the run folder."""
    out = outside(out)
    require(out != run and run not in out.parents, "out_inside_run")
    require(not out.exists(), "out_exists")
    return out


def extra_run_log(run, live):
    """The summary's rule on the two scans' archive counts: a fresh data root has
    none while the live launch is scanned and one at the relaunch."""
    def archived(record):
        count = record.get("archivedLogs")
        return count if type(count) is int and count > 0 else 0

    relaunch = run / "evidence" / "log-relaunch.json"
    later = json.loads(relaunch.read_text(encoding="utf-8")) if relaunch.is_file() else {}
    return archived(live) > 0 or archived(later) > 1


def inspect_saved(run, log=None, read_only=False, out=None):
    """Only counts from the retained test root and the live launch's log."""
    run = outside(run)
    # Refused before anything is read, so a bad destination costs nothing.
    require(not (read_only and out is not None), "read_only_with_out")
    if out is not None:
        out = report_path(run, out)
    state = json.loads((run / "private" / "state.json").read_text(encoding="utf-8"))
    sid = state["sessionId"]
    require(re.fullmatch(r"[A-Za-z0-9_-]{1,128}", sid), "invalid_session_identity")
    data_root = run_data_root(run)
    stream = data_root / "transcripts" / (sid + ".events.jsonl")
    latest = {}
    first_finals = {}
    with stream.open("rb") as f:
        for seq, line in enumerate(f, 1):
            m = re.fullmatch(rb"AGCL1 ([0-9a-f]{16}) (.*)\n", line)
            require(m and len(m[2]) == int(m[1], 16), "invalid_frame")
            record = json.loads(m[2]); require(record["sequence"] == seq, "invalid_sequence")
            event = record["payload"]
            span = event["span_id"]
            latest[span] = event["revision_number"]
            if is_final_event(event):
                first_finals.setdefault(span, event["start_time"])
    starts = list(first_finals.values())
    flat = data_root / "transcripts" / (sid + ".jsonl")
    with flat.open("rb") as f:
        flat_rows = sum(bool(line.strip()) for line in f)
    expected = json.loads((run / "evidence" / "log-live.json").read_text(encoding="utf-8"))
    require("unavailable" not in expected, "live_log_not_scanned")
    require(not extra_run_log(run, expected), "extra_run_log")
    matching = [c for c in live_launch_logs(run, log)
                if (lambda levels, markers: markers == expected["forcedReconnects"] == 1 and levels == expected["levels"])(*log_counts(c))]
    require(bool(matching), "live_log_identity_mismatch")
    require(len(matching) == 1, "live_log_ambiguous")
    results = {"flat_rows": flat_rows, "canonical_spans": len(latest), "first_final_spans": len(starts),
      "first_final_arrival_backward_starts": sum(b < a for a, b in zip(starts, starts[1:]))}
    if out is not None:
        # Exclusive creation: a file that appeared since the check above is not replaced.
        try:
            with out.open("x", encoding="utf-8") as f:
                f.write(json.dumps(results, indent=2))
        except FileExistsError:
            require(False, "out_exists")
    elif not read_only:
        (run / "evidence" / "fixture-inspection.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
    return results


def fourgrams(text):
    words = re.findall(r"[a-z0-9]+", text.casefold())
    return set(zip(words, words[1:], words[2:], words[3:]))


def role_matches(events, authored, target_ids, cutoff):
    # Compare privately against the authored dialogue, not raw clock overlap:
    # the fixture position and transcript clock can have different rates.
    # A phrase shared by both roles provides no identity evidence.
    grams = [set().union(*(fourgrams(s["text"]) for s in authored if s["role"] == r)) for r in (0, 1)]
    unique = [grams[0] - grams[1], grams[1] - grams[0]]
    scores = [[0, 0] for _ in target_ids]
    for e in events:
        if e["end_time"] > cutoff or e["speaker_id"] not in target_ids:
            continue
        row = scores[target_ids.index(e["speaker_id"])]
        observed = fourgrams(e["text"] or "")
        for role in (0, 1):
            row[role] += len(observed & unique[role])
    mapping = [max(range(2), key=lambda role: row[role]) for row in scores]
    require(len(set(mapping)) == 2 and all(row[role] >= 4 * max(1, row[1-role]) for row, role in zip(scores, mapping)), "role_mapping_ambiguous")
    return mapping, scores


def fit_clock(points):
    """Robust affine fit from transcript time to fixture position, in seconds."""
    require(len(points) >= 8 and all(math.isfinite(v) for point in points for v in point), "clock_fit_insufficient")
    ordered = sorted(points)
    require(ordered[-1][0] - ordered[0][0] >= 120, "clock_fit_insufficient")
    # Median pairwise slope over separated anchors avoids overweighting split
    # finals and near neighbours; median intercept resists boundary clipping.
    slopes = [(y2-y1)/(x2-x1) for i, (x1, y1) in enumerate(ordered)
              for x2, y2 in ordered[i+1:] if x2-x1 > 60]
    require(bool(slopes), "clock_fit_insufficient")
    slope = statistics.median(slopes)
    intercept = statistics.median(y-slope*x for x, y in ordered)
    residual = max(abs(y-intercept-slope*x) for x, y in ordered)
    require(slope > 0 and math.isfinite(residual), "clock_fit_invalid")
    return {"slope": slope, "intercept_s": intercept, "max_residual_s": residual, "matched_slots": len(ordered)}


def fit_fixture_clock(events, authored, slots):
    """Associate final spans with uniquely matching authored slots in private."""
    owners = {}
    for i, slot in enumerate(authored):
        for gram in fourgrams(slot["text"]):
            owners.setdefault(gram, set()).add(i)
    unique = {g: next(iter(ids)) for g, ids in owners.items() if len(ids) == 1}
    groups = {}
    for event in events:
        hits = Counter(unique[g] for g in fourgrams(event["text"] or "") if g in unique).most_common(2)
        if hits and hits[0][1] >= 2 and (len(hits) == 1 or hits[0][1] > hits[1][1]):
            groups.setdefault(hits[0][0], []).append(event)
    socket_points = {"original": [], "replacement": []}
    for i, group in groups.items():
        sockets = {"replacement" if re.search(r":connection-\d+$", e["span_id"]) else "original" for e in group}
        if len(sockets) != 1:
            continue
        # One anchor per authored slot: compare observed and synthesized clip
        # midpoints, with all matching finals combined. Never emit an anchor.
        x = (min(e["start_time"] for e in group) + max(e["end_time"] for e in group)) / 2
        y = (slots[i]["start"] + slots[i]["end"]) / 2
        socket_points[next(iter(sockets))].append((x, y))
    all_points = socket_points["original"] + socket_points["replacement"]
    return {"all": fit_clock(all_points), **{key: fit_clock(points) for key, points in socket_points.items()}}


def fit_boundary(recorded_s, capture_start_s, band, clock, speech_before=True, speech_after=True):
    pos = clock["intercept_s"] + clock["slope"] * (recorded_s-capture_start_s)
    left, right = pos-band[0], band[1]-pos
    require(math.isfinite(pos) and min(left, right) >= 0, "boundary_outside_empty_band")
    # A fit whose observed residual reaches a band edge is not strong enough
    # to qualify a commitment count, even if the point estimate is inside.
    # Only an edge with fixture speech beyond it can move a count: the band
    # that opens the fixture has nothing before it, the closing one nothing after.
    guarded = [margin for margin, speech in ((left, speech_before), (right, speech_after)) if speech]
    require(min(guarded) >= clock["max_residual_s"], "boundary_margin_insufficient")
    return {"fixture_position_s": pos, "margin_from_start_s": left, "margin_to_end_s": right,
            "recorded_minus_fitted_s": recorded_s-pos}


def coverage(kit, run, read_only=False):
    verify(kit)
    run = outside(run)
    meta = json.loads((kit / "audio" / "notes-fixture-metadata.json").read_text(encoding="utf-8"))
    summary = json.loads((run / "evidence" / "summary.json").read_text(encoding="utf-8"))
    # Only a full run reaches the fixture's bands; `reconnect-smoke` is a dry run.
    require(summary["run"].get("mode") == "reconnect", "run_not_full_reconnect")
    require(summary["run"]["audio_fixture_sha256"] == meta["sha256"], "run_fixture_hash_mismatch")
    rows = [json.loads(line) for line in (run / "evidence" / "metrics.jsonl").read_text(encoding="utf-8").splitlines()]
    c = summary["checks"]["c"]["notesSpeakerRefs"]["corpus"]
    start, end = c["audioCaptureFromS"], c["audioCaptureToS"]
    drop = next(r["sinceStartS"] for r in rows if r["kind"] == "forcedReconnect") + start
    state = json.loads((run / "private" / "state.json").read_text(encoding="utf-8"))
    targets = sorted(state["renameTargets"], key=lambda t: t["slot"])
    require([t["slot"] for t in targets] == [0, 1], "missing_rename_targets")
    events = read_events(run, state)
    original = [e for e in events if not re.search(r":connection-\d+$", e["span_id"])]
    slots = meta["slots"]
    authored = schedule()
    cutoff = min(w["fromS"] for w in c["audioRenameWindows"]) - start
    mapping, scores = role_matches(original, authored, [t["cluster"]["speaker_id"] for t in targets], cutoff)
    clocks = fit_fixture_clock(events, authored, slots)
    clock = clocks["all"]
    require(EMPTY[0][0] == 0, "opening_band_not_at_fixture_start")
    boundaries = {"capture_start": fit_boundary(start, start, EMPTY[0], clock, speech_before=False),
        "drop": fit_boundary(drop, start, EMPTY[2], clock),
        "stop": fit_boundary(end, start, (WINDOWS[-1][1], TOTAL), clock, speech_after=False)}
    for i, rename in enumerate(c["audioRenameWindows"]):
        boundaries[f"rename_{i+1}_from"] = fit_boundary(rename["fromS"], start, EMPTY[1], clock)
        boundaries[f"rename_{i+1}_to"] = fit_boundary(rename["toS"], start, EMPTY[1], clock)
    pos = {key: b["fixture_position_s"] for key, b in boundaries.items()}
    counts = []
    for i, role in enumerate(mapping):
        commits = [s for s in slots if s["role"] == role and s["commitment"] and pos["capture_start"] <= s["start"] and s["end"] <= pos["stop"]]
        counts.append([sum(s["end"] < pos[f"rename_{i+1}_from"] for s in commits),
                       sum(s["start"] > pos[f"rename_{i+1}_to"] and s["end"] < pos["drop"] for s in commits),
                       sum(s["start"] > pos["drop"] for s in commits)])
    # Exact existing kit input shape, in rename-slot order. Never copy metadata or ids into it.
    out = {"before": [x[0] for x in counts], "after": [x[1]+x[2] for x in counts]}
    result = {"counts_by_run_label": counts, "coverage": out, "role_match_unique_fourgrams": scores}
    result["clock_fits"] = {key: {k: round(v, 6) for k, v in fit.items()} for key, fit in clocks.items()}
    result["boundary_margins"] = {key: {k: round(v, 3) for k, v in b.items()} for key, b in boundaries.items()}
    coverage_path = run / "private" / "corpus-coverage.json"
    corpus_path = run / "evidence" / "fixture-corpus.json"
    if read_only:
        require(json.loads(coverage_path.read_text(encoding="utf-8")) == out, "saved_coverage_mismatch")
        saved = json.loads(corpus_path.read_text(encoding="utf-8"))
        require(all(saved[k] == result[k] for k in ("counts_by_run_label", "coverage", "role_match_unique_fourgrams")), "saved_corpus_mismatch")
    else:
        coverage_path.write_text(json.dumps(out), encoding="utf-8")
        corpus_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return result


def instrument(kit):
    kit = outside(kit)
    p = kit / "session.e2e.ts"
    log = kit / "logscan.ts"
    # Read both originals before checking or constructing either patch.
    driver_text = p.read_text(encoding="utf-8")
    log_text = log.read_text(encoding="utf-8")
    s = driver_text
    old = re.search(r"function closeAppNormally\(\): string \{[\s\S]*?\n\}", s)
    require(old and 'Wait-Process -Id $id -Timeout 30' in old[0], "unexpected_close_helper")
    new = r'''function closeAppNormally(): { result: string; elapsedMs: number | null } {
  const script = `$ids = @(Get-CimInstance Win32_Process -Filter "Name='audio-graph.exe'" | Where-Object { $_.ExecutablePath -eq '${APP}' } | ForEach-Object { $_.ProcessId }); if ($ids.Count -eq 0) { '{"result":"none","elapsedMs":null}'; exit }; $sw = [Diagnostics.Stopwatch]::StartNew(); foreach ($id in $ids) { $p = Get-Process -Id $id -ErrorAction SilentlyContinue; if ($p) { [void]$p.CloseMainWindow() } }; while (@(Get-Process -Id $ids -ErrorAction SilentlyContinue).Count -gt 0 -and $sw.Elapsed.TotalSeconds -lt 300) { Start-Sleep -Milliseconds 100 }; $gone = @(Get-Process -Id $ids -ErrorAction SilentlyContinue).Count -eq 0; @{result=$(if($gone){'graceful'}else{'timeout'});elapsedMs=$sw.ElapsedMilliseconds} | ConvertTo-Json -Compress`;
  const r = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], { encoding: "utf-8" });
  try { return r.status === 0 ? JSON.parse(r.stdout) : { result: "error", elapsedMs: null }; } catch { return { result: "error", elapsedMs: null }; }
}'''
    require(s.count('record("appClose", { result: closeAppNormally() });') == 1, "unexpected_close_record")
    s = s[:old.start()] + new + s[old.end():]
    s = s.replace('record("appClose", { result: closeAppNormally() });', 'record("appClose", closeAppNormally());')
    driver_new = s
    s = log_text
    require(s.count('const levels: Record<string, number> = {};') == 1 and s.count('  bump(levels, level);') == 1, "unexpected_logscan")
    s = s.replace('const levels: Record<string, number> = {};', 'const closeTail: { target: string; template: string }[] = [];\nconst levels: Record<string, number> = {};')
    s = s.replace('  bump(levels, level);', r'''  bump(levels, level);
  const closeTemplate = /^Graceful shutdown: begin$/.test(msg) ? "shutdown_begin" : /^Graceful shutdown: transcript writer flushed=/.test(msg) ? "transcript_writer_flush" : /^Graceful shutdown: sentry flushed=/.test(msg) ? "sentry_flush" : /^Graceful shutdown: complete$/.test(msg) ? "shutdown_complete" : /^ExitRequested: sentry pre-exit flushed=/.test(msg) ? "pre_exit_flush" : /^Session .* finalized on exit$/.test(msg) ? "session_finalized" : /^Graph auto-save: final save on exit complete$/.test(msg) ? "graph_final_save" : /^Graph auto-save: stop signalled, exiting$/.test(msg) ? "graph_auto_save_stop" : "unlisted";
  closeTail.push({ target, template: closeTemplate }); if (closeTail.length > 12) closeTail.shift();''')
    require(s.count('projectionProblemsBefore, projectionProblemsAfter }') == 1, "unexpected_logscan_output")
    s = s.replace('projectionProblemsBefore, projectionProblemsAfter }', 'projectionProblemsBefore, projectionProblemsAfter, closeTail }')
    # Both sets of anchors have been validated; refusal above writes nothing.
    p.write_text(driver_new, encoding="utf-8")
    log.write_text(s, encoding="utf-8")
    return {"close_wait_seconds": 300, "grader_unchanged": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("schedule", "build", "verify", "coverage", "instrument", "inspect"))
    parser.add_argument("--kit", type=Path)
    parser.add_argument("--run", type=Path)
    parser.add_argument("--log", type=Path, help="inspect: the live launch's log, which must be in the run's profile/data/logs (or legacy data/logs) folder (default: found there)")
    parser.add_argument("--read-only", action="store_true",
        help="coverage: compare retained counts without writing evidence; inspect: write nothing anywhere, print the counts only; refused with --out")
    parser.add_argument("--out", type=Path,
        help="inspect: write the counts to this new file, under the temp folder and outside the run folder; nothing is written into the run folder; refused with --read-only")
    args = parser.parse_args()
    require(not args.read_only or args.mode in ("coverage", "inspect"), "read_only_not_for_this_mode")
    require(args.out is None or args.mode == "inspect", "out_inspect_only")
    if args.mode == "schedule":
        counts, speaking = validate_slots(schedule())
        result = {"commitment_counts": counts, "slots": len(schedule()), "slot_seconds": speaking}
    elif args.mode == "inspect":
        require(args.run is not None, "run_required")
        result = inspect_saved(args.run, args.log, args.read_only, args.out)
    else:
        require(args.kit is not None, "kit_required")
        if args.mode == "coverage":
            require(args.run is not None, "run_required")
            result = coverage(args.kit, args.run, args.read_only)
        else:
            result = {"build": build, "verify": verify, "instrument": instrument}[args.mode](args.kit)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, subprocess.SubprocessError) as e:
        # The underlying error may include private filenames, ids or dialogue.
        print(json.dumps({"ok": False, "reason": str(e) if isinstance(e, ValueError) and re.fullmatch(r"[a-z_]+", str(e)) else "operation_failed"}))
        raise SystemExit(1)
