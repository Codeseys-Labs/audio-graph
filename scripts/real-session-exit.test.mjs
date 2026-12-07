// Offline tests for the run kit's reading of the app's close: the log scanner's
// exit codes and the summary's grading of them, on synthetic logs. The last
// tests read the Rust source so a new step or code cannot pass unnoticed.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const scanner = block("logscan.ts");
const summarizer = block("summarize.ts");

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-exit-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}

const since = new Date("2026-01-01T00:00:00.000").getTime();
const line = (message, ms = 0, level = "INFO") =>
    `[2026-01-01 00:00:${String(Math.floor(ms / 1000)).padStart(2, "0")}.${String(ms % 1000).padStart(3, "0")} ${level.padEnd(5)} fixture] ${message}`;
function scan(t, lines) {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    // The scan takes a data root and reads the app's log inside it.
    mkdirSync(join(dir, "logs"));
    writeFileSync(join(dir, "logs", "audio-graph.log"), lines.join("\n"));
    return bun([script, dir, String(since)]);
}
// One launch's log: the close request, the shutdown, then whatever the case adds.
const closing = (...codes) => [line("synthetic heartbeat"), line("close.exit_requested", 1000), line("shutdown.begin", 1100),
    ...codes.map((code, i) => line(code, 1200 + i)), line("shutdown.exit", 2100), line("synthetic last line", 2500)];
const clean = closing("shutdown.capture.done", "shutdown.transcript_writer.done");

// A run whose reload check passes on everything but what the case changes.
function reload(close = {}) {
    const row = { status: "complete", hasDuration: true, segments: 3 };
    const store = { notes: { notes: 1 }, materializedGraph: { nodes: 2, edges: 1 } };
    const lenses = (phase) => ["transcript", "notes", "graph", "timeline"].map((lens) => ({ phase, kind: "lens", lens, state: "loaded", notices: [],
        access: lens === "transcript" ? { firstSavedMounted: true, saved: 3 } : undefined,
        graphNodes: lens === "graph" ? 2 : undefined, graphEdges: lens === "graph" ? 1 : undefined }));
    const { live = "graceful", relaunch = "graceful" } = close;
    return [
        { phase: "live", kind: "sample", stage: "post-stop+120s", sessions: { row }, saved: { segments: 3 }, ...store },
        ...lenses("live"), { phase: "live", kind: "appClose", result: live },
        { phase: "relaunch", kind: "relaunchRow", sessions: { row }, ...store },
        ...lenses("relaunch"), { phase: "relaunch", kind: "appClose", result: relaunch },
    ];
}
function summarize(t, logs, metrics = reload()) {
    const dir = dirFor(t);
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    mkdirSync(join(dir, "evidence"));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), metrics.map((row) => JSON.stringify(row)).join("\n"));
    for (const [launch, lines] of Object.entries(logs)) {
        if (lines) writeFileSync(join(dir, "evidence", `log-${launch}.json`), JSON.stringify(scan(t, lines)));
    }
    return bun([script, dir]);
}
const both = (t, liveLines, metrics) => summarize(t, { live: liveLines, relaunch: clean }, metrics);

test("two clean closes pass, with their durations", (t) => {
    const { exit, checks } = summarize(t, { live: clean, relaunch: clean });
    assert.equal(checks.g.result, "pass");
    assert.deepEqual(checks.g.exitFailures, { live: [], relaunch: [] });
    assert.equal(exit.live.result, "pass");
    assert.deepEqual([exit.live.closeRequestedToBeginMs, exit.live.beginToExitMs, exit.live.closeRequestedToLastLineMs], [100, 1000, 1500]);
    assert.equal(exit.live.shutdownExitSeen, true);
    assert.equal(exit.live.unknown_exit_code, 0);
    assert.equal(exit.live.driverClose, "graceful");
    assert.deepEqual(exit.live.codes, { "close.exit_requested": 1, "shutdown.begin": 1, "shutdown.capture.done": 1,
        "shutdown.transcript_writer.done": 1, "shutdown.exit": 1 });
});

for (const [name, lines, failures] of [
    ["the deadline", closing("shutdown.exit.deadline"), ["exit_deadline"]],
    ["the deadline and no exit", [line("close.exit_requested", 1000), line("shutdown.begin", 1100), line("shutdown.exit.deadline", 1200, "ERROR")],
        ["exit_deadline"]],
    ["a deadline that cut a late save", [line("close.exit_requested", 1000), line("shutdown.begin", 1100), line("shutdown.graph_save.timeout", 1200, "WARN"),
        line("shutdown.graph_save.late", 1300, "WARN"), line("shutdown.exit.deadline", 1400, "ERROR")], ["exit_deadline"]],
    ["no shutdown.exit after the begin", [line("close.exit_requested", 1000), line("shutdown.begin", 1100)], ["exit_not_reached"]],
    ["a late save that failed", closing("shutdown.graph_save.late", "shutdown.graph_save.late_failed"), ["late_save_failed"]],
    ["an abandoned save", closing("shutdown.graph_save.late", "shutdown.graph_save.abandoned"), ["late_save_abandoned"]],
    ["another step's late failure", closing("shutdown.finalize.late_failed"), ["late_save_failed"]],
    ...["failed", "late_failed", "abandoned"].map((outcome) => [
        `an incomplete worker drain (${outcome})`, closing(`shutdown.app_workers.${outcome}`), ["worker_drain_incomplete"],
    ]),
    ["rows left unwritten", closing("shutdown.transcript_rows_unwritten count=3"), ["transcript_rows_unwritten"]],
    ["a close that logged nothing", [line("synthetic heartbeat")], ["exit_codes_missing"]],
]) {
    test(`the reload check fails on ${name}`, (t) => {
        const { exit, checks } = both(t, lines);
        assert.equal(checks.g.result, "fail");
        assert.deepEqual(checks.g.exitFailures, { live: failures, relaunch: [] });
        assert.equal(exit.live.result, "fail");
        assert.equal(exit.relaunch.result, "pass");
    });
}

const SAVES = ["finalize", "graph_save", "projection_event_writer", "transcript_event_writer", "transcript_writer"];
for (const step of SAVES) {
    for (const launch of ["live", "relaunch"]) {
        test(`the reload check fails on a failed ${step} on the ${launch} launch`, (t) => {
            const failed = closing(`shutdown.${step}.failed`);
            const { exit, checks } = summarize(t, { live: clean, relaunch: clean, [launch]: failed });
            assert.equal(checks.g.result, "fail");
            assert.deepEqual(checks.g.exitFailures, { live: [], relaunch: [], [launch]: ["save_step_failed"] });
            assert.equal(exit[launch].result, "fail");
        });
    }
}

test("what is only reported does not fail the reload check", (t) => {
    const { exit, checks } = both(t, closing("shutdown.capture.timeout", "shutdown.graph_save.late", "shutdown.graph_save.late_done",
        "shutdown.app_workers.late", "shutdown.app_workers.late_done",
        "shutdown.transcript_writer.absent", "shutdown.autosave_join.failed", "shutdown.card_summary.failed", "shutdown.watchdog_unavailable",
        "capture_stop.transcript_tail_unconfirmed", "shutdown.transcript_rows_unwritten count=0"));
    assert.equal(checks.g.result, "pass");
    assert.deepEqual(exit.live.failures, []);
    assert.deepEqual(exit.live.timeoutSteps, ["capture"]);
    assert.deepEqual(exit.live.failedSteps, ["autosave_join", "card_summary"]);
    assert.deepEqual(exit.live.absentSteps, ["transcript_writer"]);
    assert.deepEqual(exit.live.lateCodes, { graph_save: { late: 1, late_done: 1 }, app_workers: { late: 1, late_done: 1 } });
    assert.equal(exit.live.watchdogUnavailable, 1);
    assert.equal(exit.live.deadline, 0);
    assert.equal(exit.live.transcriptTailUnconfirmed, 1);
    assert.equal(exit.live.transcriptRowsUnwritten, 0);
});

test("unwritten rows are summed over the launch's lines", (t) => {
    const { exit } = both(t, closing("shutdown.transcript_rows_unwritten count=3", "shutdown.transcript_rows_unwritten count=4"));
    assert.equal(exit.live.transcriptRowsUnwritten, 7);
});

test("the two launches are read apart", (t) => {
    const { exit, checks } = summarize(t, { live: clean, relaunch: closing("shutdown.graph_save.abandoned") });
    assert.deepEqual(checks.g.exitFailures, { live: [], relaunch: ["late_save_abandoned"] });
    assert.deepEqual([exit.live.result, exit.relaunch.result], ["pass", "fail"]);
    assert.deepEqual(exit.live.lateCodes, {});
    assert.equal(checks.g.result, "fail");
});

// The app was asked to close and never reached the end of its exit.
const hung = (...codes) => [line("synthetic heartbeat"), ...codes.map((code, i) => line(code, 1000 + i))];
for (const [name, lines, driver, failures, result] of [
    ["only a hide while capturing, and the driver's close timing out", hung("close.hidden_capturing"), "timeout",
        ["close_timed_out", "exit_not_reached"], "fail"],
    ["only the exit request", hung("close.exit_requested"), "graceful", ["exit_not_reached"], "fail"],
    ["only a failed hide", hung("close.hide_failed"), "graceful", ["exit_not_reached"], "fail"],
    // The kit's list is behind the app: the log says neither that the exit ran nor that it did not.
    ["only an unknown code", hung("shutdown.synthetic_new"), "graceful", [], "not_testable"],
    ["only an unknown code and the driver's close timing out", hung("shutdown.synthetic_new"), "timeout", ["close_timed_out"], "fail"],
]) {
    test(`an exit that did not finish: ${name}`, (t) => {
        const { exit, checks } = both(t, lines, reload({ live: driver }));
        assert.deepEqual(exit.live.failures, failures);
        assert.equal(exit.live.result, result);
        assert.equal(checks.g.result, result);
        assert.equal(exit.relaunch.result, "pass");
    });
}

// The whole check: whatever the log holds, and whichever launch it was.
for (const [name, lines] of [["a complete exit", clean], ["no log scan", null], ["no INFO lines", [line("synthetic warning", 0, "WARN")]]]) {
    for (const launch of ["live", "relaunch"]) {
        test(`a close the driver timed out on fails the reload check: ${name}, ${launch} launch`, (t) => {
            const metrics = reload({ [launch]: "timeout" });
            // The relaunch then finds the session as the kill left it.
            metrics.find((row) => row.kind === "relaunchRow").sessions = { row: { status: "crashed", hasDuration: true, segments: 3 } };
            const { exit, checks } = summarize(t, { live: clean, relaunch: clean, [launch]: lines }, metrics);
            assert.equal(checks.g.result, "fail");
            assert.deepEqual(exit[launch].failures, ["close_timed_out"]);
            assert.equal(exit[launch].result, "fail");
        });
    }
}

for (const driverClose of ["none", "not_unique", "error", null]) {
    test(`a complete log with driver close ${driverClose} is not a pass`, (t) => {
        const metrics = reload().filter((row) => driverClose !== null || row.kind !== "appClose" || row.phase !== "live");
        if (driverClose !== null) metrics.find((row) => row.kind === "appClose").result = driverClose;
        const { exit, checks } = both(t, clean, metrics);
        assert.equal(exit.live.result, "not_testable");
        assert.deepEqual(exit.live.failures, []);
        assert.notEqual(checks.g.result, "pass");
    });
}

for (const driverClose of ["timeout", "none"]) {
    test(`a close with no line, driver close ${driverClose}`, (t) => {
        const { exit, checks } = both(t, [line("synthetic heartbeat")], reload({ live: driverClose }));
        assert.deepEqual(exit.live.failures, driverClose === "timeout" ? ["close_timed_out", "exit_codes_missing"] : []);
        assert.equal(exit.live.result, driverClose === "timeout" ? "fail" : "not_testable");
        assert.notEqual(checks.g.result, "pass");
    });
}

for (const [name, lines] of [["no log scan", null], ["no INFO lines and no codes", [line("synthetic warning", 0, "WARN")]]]) {
    test(`not measured, never zero: ${name}`, (t) => {
        const { exit, checks } = both(t, lines);
        assert.equal(checks.g.result, "not_testable");
        assert.equal(exit.live.result, "not_testable");
        for (const key of ["closeRequestedToBeginMs", "beginToExitMs", "closeRequestedToLastLineMs", "shutdownExitSeen", "timeoutSteps",
            "failedSteps", "absentSteps", "deadline", "watchdogUnavailable", "lateCodes", "transcriptRowsUnwritten",
            "transcriptTailUnconfirmed", "unknown_exit_code", "codes"]) assert.equal(exit.live[key], null, key);
    });
}

test("a duration with a missing end is not measured", (t) => {
    const noRequest = both(t, [line("shutdown.begin", 1100), line("shutdown.exit", 1600)]).exit.live;
    assert.deepEqual([noRequest.closeRequestedToBeginMs, noRequest.beginToExitMs, noRequest.closeRequestedToLastLineMs], [null, 500, null]);
    const noExit = both(t, [line("close.exit_requested", 1000), line("shutdown.begin", 1100)]).exit.live;
    assert.deepEqual([noExit.closeRequestedToBeginMs, noExit.beginToExitMs, noExit.closeRequestedToLastLineMs], [100, null, 100]);
});

test("only a whole code is counted, and an unknown one is not dropped", (t) => {
    const strangers = ["shutdown.nosuchstep.done", "shutdown.capture.vanished", "shutdown.begin synthetic-private-CANARY",
        "shutdown.capture.done extra", "close.synthetic_new", "shutdown.transcript_rows_unwritten count=synthetic-private-CANARY"];
    const report = scan(t, [...strangers.map((message) => line(message)), line("note: shutdown.begin"), line("closed.synthetic")]);
    assert.deepEqual(report.exit.codes, {});
    assert.equal(report.exit.unknown_exit_code, strangers.length);
    assert.doesNotMatch(JSON.stringify(report), /CANARY|synthetic_new|nosuchstep/);
    // Counted, shown, and not itself a failure.
    const { exit, checks } = both(t, closing("shutdown.synthetic_new"));
    assert.equal(exit.live.unknown_exit_code, 1);
    assert.equal(checks.g.result, "pass");
});

for (const [name, failure, rows, expected] of [
    ["the kit ended it before any row", "no_first_transcript", 0, "not_testable"],
    ["the kit ended it after rows", "player_stalled", 3, "fail"],
    ["it ran its length with no row", null, 0, "fail"],
]) {
    test(`diarization and notes when ${name}`, (t) => {
        const metrics = [{ phase: "live", kind: "sample", stage: "live", transcript: { segments: rows } }];
        if (failure) metrics.push({ phase: "live", kind: "failure", condition: failure });
        const { checks } = summarize(t, {}, metrics);
        assert.deepEqual([checks.b.result, checks.d.result], [expected, expected]);
        if (failure === "no_first_transcript") assert.equal(checks.a.result, "fail");
    });
}

test("known close codes at WARN are not listed as problems; ERROR and unknown ones are", (t) => {
    const slow = ["shutdown.graph_save.timeout", "shutdown.graph_save.late", "shutdown.transcript_writer.absent",
        "capture_stop.transcript_tail_unconfirmed", "shutdown.transcript_rows_unwritten count=0"];
    const { problems, levels, exit } = scan(t, [...slow.map((code, i) => line(code, i, "WARN")),
        line("shutdown.graph_save.failed", 10, "ERROR"), line("shutdown.synthetic_new", 11, "WARN"), line("synthetic warning", 12, "WARN")]);
    assert.deepEqual(problems, { "ERROR fixture unlisted": 1, "WARN fixture unlisted": 2 });
    assert.deepEqual([levels.WARN, levels.ERROR], [7, 1]);
    assert.equal(Object.keys(exit.codes).length, slow.length + 1);
});

// ── Drift from the product source ──────────────────────────────────────────
function withoutTests(path, marker) {
    const source = text(path);
    const at = source.search(marker);
    assert.ok(at > 0, `${path}: test module not found`);
    return source.slice(0, at);
}
const lib = withoutTests("../src-tauri/src/lib.rs", /\nmod shutdown_tests \{/);
const shutdown = withoutTests("../src-tauri/src/shutdown.rs", /\n#\[cfg\(test\)\]\n(?:pub\(crate\) )?mod /);
const commands = text("../src-tauri/src/commands.rs");
const found = (source, pattern) => [...new Set([...source.matchAll(pattern)].map((m) => m[1]))].sort();
const steps = found(lib + shutdown, /(?:tracked_step|run_step|start_step|step)\(\s*"([a-z_]+)"/g);
const literals = found(lib + shutdown + commands, /log::(?:error|warn|info|debug|trace)!\(\s*"((?:close|shutdown|capture_stop)\.[^"]*)"/g);

test("every step name and close code in the source is known to the kit", (t) => {
    // Floors, so that a changed call style cannot empty the lists unnoticed.
    assert.ok(steps.length >= 12, steps.join());
    assert.ok(literals.length >= 18, literals.join());
    const outcomes = literals.filter((code) => code.startsWith("shutdown.{name}.")).map((code) => code.split(".").at(-1));
    // The late ones are format strings, logged for the steps tracked_step registers.
    assert.deepEqual(outcomes.filter((o) => !["done", "timeout", "failed", "absent"].includes(o)), ["abandoned", "late", "late_done", "late_failed"]);
    const tracked = found(lib, /tracked_step\(\s*"([a-z_]+)"/g);
    assert.deepEqual(tracked, ["app_workers", ...SAVES]);
    const saves = tracked.filter((step) => step !== "app_workers");
    // The graded list is this list: a new save step stops here until it is decided.
    const graded = JSON.parse(summarizer.match(/const SAVE_STEPS = (\[[^\]]*\]);/)[1]);
    assert.deepEqual([...graded].sort(), saves);
    const codes = [
        ...literals.filter((code) => !code.includes("{name}")).map((code) => code.replace(/\{[a-z_]*\}/g, "7")),
        ...steps.flatMap((step) => outcomes.map((outcome) => `shutdown.${step}.${outcome}`)),
    ];
    const { exit } = scan(t, codes.map((code) => line(code)));
    const counted = Object.keys(exit.codes);
    const missed = codes.filter((code) => !counted.includes(code.replace(/ count=7$/, "")));
    assert.deepEqual(missed, []);
    assert.equal(exit.unknown_exit_code, 0);
});

test("the kit accepts the late outcomes for any step", (t) => {
    const codes = steps.flatMap((step) => ["late", "late_done", "late_failed", "abandoned"].map((o) => `shutdown.${step}.${o}`));
    const { exit } = scan(t, codes.map((code) => line(code)));
    assert.equal(exit.unknown_exit_code, 0);
    assert.equal(Object.keys(exit.codes).length, codes.length);
});
