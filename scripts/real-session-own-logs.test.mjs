// Offline tests for the run kit's reading of a run's own logs, the holdback and
// Stop codes it counts there, and the late re-link's options in run.sh. The
// kit's own code is extracted from the runbook and run on synthetic logs.
// Nothing is played, recorded or launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const scanner = block("logscan.ts");
const summarizer = block("summarize.ts");
const driver = block("session.e2e.ts");
const runSh = block("run.sh");
const canary = "synthetic-private-CANARY";

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-own-logs-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args, env) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000, env: { ...process.env, ...env } });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}

const stamp = "2026-01-01 00:00:00.000";
const since = new Date(stamp.replace(" ", "T")).getTime();
const line = (message, level = "INFO", target = "audio_graph_lib::speech") => `[${stamp} ${level.padEnd(5)} ${target}] ${message}`;
/** Write `lines` as the app's log under `<data>/logs/` and scan that data root. */
function scan(t, lines, { folder = true, name = "audio-graph.log", from = since, env, also = [] } = {}) {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    const data = join(dir, "data");
    mkdirSync(folder ? join(data, "logs") : data, { recursive: true });
    if (folder && lines !== null) writeFileSync(join(data, "logs", name), lines.join("\n"));
    // Other files in the folder, each holding a line that must not be counted.
    for (const other of also) writeFileSync(join(data, "logs", other), line(canary, "ERROR"));
    return bun([script, data, String(from)], env);
}

// ── The run's own logs ─────────────────────────────────────────────────────
test("the log in the run's data root is the one counted", (t) => {
    const report = scan(t, [line("synthetic heartbeat"), line("synthetic warning", "WARN")]);
    assert.deepEqual(report.levels, { INFO: 1, WARN: 1 });
});

test("a data root without logs is a closed reason, whatever the real folder holds", (t) => {
    // A log where the app used to write, under this process's own APPDATA.
    const appData = dirFor(t);
    mkdirSync(join(appData, "audio-graph", "logs"), { recursive: true });
    writeFileSync(join(appData, "audio-graph", "logs", "audio-graph.log"), line("synthetic heartbeat", "ERROR"));
    const env = { APPDATA: appData };
    assert.deepEqual(scan(t, null, { folder: false, env }), { unavailable: "no_run_logs_folder", archivedLogs: null });
    assert.deepEqual(scan(t, null, { env }), { unavailable: "no_run_log_file", archivedLogs: 0 });
    // A file of another name in the folder is not the app's log.
    assert.deepEqual(scan(t, [line("synthetic heartbeat")], { name: "other.log", env }), { unavailable: "no_run_log_file", archivedLogs: 0 });
});

test("a log that is empty or starts before the phase counts nothing", (t) => {
    assert.deepEqual(scan(t, [""]), { unavailable: "no_log_lines", archivedLogs: 0 });
    assert.deepEqual(scan(t, [line(canary)], { from: since + 60000 }), { unavailable: "log_starts_before_phase", archivedLogs: 0 });
});

test("archived logs are counted by the app's name for them and never read", (t) => {
    const others = ["audio-graph-1.log", "audio-graph-20260101-000000_1.log", "audio-graph-20260101-000000.log.bak", "other-20260101-000000.log"];
    const archived = ["audio-graph-20260101-000000.log", "audio-graph-20260101-000000_0000000001.log"];
    const report = scan(t, [line("synthetic heartbeat")], { also: [...archived, ...others] });
    assert.deepEqual([report.archivedLogs, report.levels], [2, { INFO: 1 }]);
    assert.equal(scan(t, [line("synthetic heartbeat")]).archivedLogs, 0);
    // A count is still made when the active log cannot be counted.
    assert.deepEqual(scan(t, null, { also: archived }), { unavailable: "no_run_log_file", archivedLogs: 2 });
});

test("a launch between the count and the read of the log is seen", (t) => {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    const imported = /^import \{ ([^}]*)\breadFileSync\b([^}]*) \} from "node:fs";$/m;
    assert.match(scanner, imported);
    // A stand-in second launch: just before the active log is read, it is moved
    // aside under the app's archive name and another is started in its place.
    writeFileSync(script, scanner.replace(imported, [
        'import { existsSync, readdirSync, readFileSync as readNow, realpathSync, renameSync, writeFileSync } from "node:fs";',
        "function readFileSync(path: string, encoding: BufferEncoding) {",
        '  renameSync(path, path.replace(/audio-graph\\.log$/, "audio-graph-20260101-000000.log"));',
        `  writeFileSync(path, ${JSON.stringify(line("synthetic other copy"))});`,
        "  return readNow(path, encoding);",
        "}",
    ].join("\n")));
    mkdirSync(join(dir, "data", "logs"), { recursive: true });
    writeFileSync(join(dir, "data", "logs", "audio-graph.log"), line("synthetic heartbeat"));
    const report = bun([script, join(dir, "data"), String(since)]);
    assert.equal(report.archivedLogs, 1);
    // At the live scan that is one more than a fresh data root can hold.
    assert.equal(summarize(t, { live: report, relaunch: null }).logScan.live, "extra_run_log");
});

test("a path that cannot be resolved is a closed reason that prints no path", (t) => {
    const imported = /^import \{ ([^}]*)\brealpathSync\b([^}]*) \} from "node:fs";$/m;
    assert.match(scanner, imported);
    const archived = ["audio-graph-20260101-000000.log", "audio-graph-20260102-000000.log"];
    // The stand-in fails as a rename between two calls does, naming the path.
    function unresolved(ending) {
        const dir = dirFor(t);
        const script = join(dir, "logscan.ts");
        writeFileSync(script, scanner.replace(imported, [
            'import { existsSync, readdirSync, readFileSync, realpathSync as resolveNow } from "node:fs";',
            "function realpathSync(path: string) {",
            `  if (path.endsWith(${JSON.stringify(ending)})) throw new Error("ENOENT " + path);`,
            "  return resolveNow(path);",
            "}",
        ].join("\n")));
        mkdirSync(join(dir, "data", "logs"), { recursive: true });
        for (const name of ["audio-graph.log", ...archived]) writeFileSync(join(dir, "data", "logs", name), line("synthetic heartbeat"));
        const output = spawnSync("bun", [script, join(dir, "data"), String(since)], { encoding: "utf8", timeout: 60000 });
        assert.equal(output.status, 0, ending);
        assert.doesNotMatch(output.stdout + output.stderr, /ag-own-logs-|ENOENT/, ending);
        return JSON.parse(output.stdout);
    }
    // The data root or the folder: nothing is counted.
    for (const ending of ["data", "logs"]) {
        assert.deepEqual(unresolved(ending), { unavailable: "run_log_unreadable", archivedLogs: null }, ending);
    }
    // The log, after the folder was found to be the run's own: its count stays,
    // and still shows that another copy used this data root.
    const report = unresolved("audio-graph.log");
    assert.deepEqual(report, { unavailable: "run_log_unreadable", archivedLogs: 2 });
    const clean = scan(t, cleanLines);
    assert.deepEqual(summarize(t, { live: clean, relaunch: report }).logScan,
        { live: "extra_run_log", relaunch: "run_log_unreadable" });
});

test("every refusal after the first count counts the archived logs again", (t) => {
    const imported = /^import \{ existsSync, readdirSync, readFileSync, realpathSync \} from "node:fs";$/m;
    assert.match(scanner, imported);
    // The relaunch scan has counted the one archive it expects. Then another
    // launch moves the active log aside, just as the scan reaches the named step.
    const moveAside = 'renameSync(path, path.replace(/audio-graph\\.log$/, "audio-graph-20260101-000000.log"));';
    const standIns = {
        missing: `function existsSync(path: string) { if (path.endsWith("audio-graph.log")) ${moveAside} return existsNow(path); }`,
        unresolved: `function realpathSync(path: string) { if (path.endsWith("audio-graph.log")) { ${moveAside} throw new Error("ENOENT " + path); } return resolveNow(path); }`,
        linked: `function realpathSync(path: string) { if (path.endsWith("audio-graph.log")) { ${moveAside} return resolveNow(path.replace(/audio-graph\\.log$/, "audio-graph-20260101-000000.log")); } return resolveNow(path); }`,
        unreadable: `function readFileSync(path: string, encoding: BufferEncoding): string { ${moveAside} throw new Error("EBUSY " + path); }`,
    };
    // The count itself can fail on the way out; the reason is still the one found.
    const recountFails = [
        "let listed = 0;",
        'function readdirSync(path: string) { if (++listed > 1) throw new Error("EPERM " + path); return listNow(path); }',
    ].join("\n");
    function refused(standIn, active = true) {
        const dir = dirFor(t);
        const script = join(dir, "logscan.ts");
        const own = (name) => new RegExp(`function ${name}\\(`).test(standIn);
        const names = [["existsSync", "existsNow"], ["readdirSync", "listNow"], ["readFileSync", "readNow"], ["realpathSync", "resolveNow"]]
            .map(([name, now]) => (own(name) ? `${name} as ${now}` : name));
        writeFileSync(script, scanner.replace(imported, `import { ${names.join(", ")}, renameSync } from "node:fs";\n${standIn}`));
        mkdirSync(join(dir, "data", "logs"), { recursive: true });
        writeFileSync(join(dir, "data", "logs", "audio-graph-20251231-000000.log"), line(canary));
        if (active) writeFileSync(join(dir, "data", "logs", "audio-graph.log"), line("synthetic heartbeat"));
        const output = spawnSync("bun", [script, join(dir, "data"), String(since)], { encoding: "utf8", timeout: 60000 });
        assert.equal(output.status, 0, standIn);
        assert.doesNotMatch(output.stdout + output.stderr, /ag-own-logs-|ENOENT|EBUSY|EPERM/, standIn);
        return JSON.parse(output.stdout);
    }
    const reasons = { missing: "no_run_log_file", unresolved: "run_log_unreadable", linked: "log_outside_run_data_root", unreadable: "run_log_unreadable" };
    const clean = scan(t, cleanLines);
    for (const [step, reason] of Object.entries(reasons)) {
        const report = refused(standIns[step]);
        assert.deepEqual(report, { unavailable: reason, archivedLogs: 2 }, step);
        // So the live launch's log is no longer evidence.
        assert.deepEqual(summarize(t, { live: clean, relaunch: report }).logScan, { live: "extra_run_log", relaunch: reason }, step);
    }
    assert.deepEqual(refused(recountFails, false), { unavailable: "no_run_log_file", archivedLogs: 1 });
});

/** Make `link` lead to the file `target`. Without the right to link a file, a
 * junction to its folder leads out of the same place. */
function linkFile(target, link) {
    try {
        symlinkSync(target, link, "file");
    } catch {
        symlinkSync(join(target, ".."), link, "junction");
    }
}

test("a logs folder or log that leads out of the data root is not read", (t) => {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    const elsewhere = join(dir, "elsewhere");
    mkdirSync(elsewhere);
    writeFileSync(join(elsewhere, "audio-graph.log"), line(canary, "ERROR"));
    const folderLinked = join(dir, "folder-linked");
    mkdirSync(folderLinked);
    symlinkSync(elsewhere, join(folderLinked, "logs"), "junction");
    const fileLinked = join(dir, "file-linked");
    mkdirSync(join(fileLinked, "logs"), { recursive: true });
    linkFile(join(elsewhere, "audio-graph.log"), join(fileLinked, "logs", "audio-graph.log"));
    // A linked folder is refused before anything in it is looked at: no count of
    // what is there, whether or not it holds an active log.
    const archived = ["audio-graph-20260101-000000.log", "audio-graph-20260102-000000.log"];
    const empty = join(dir, "elsewhere-without-a-log");
    mkdirSync(empty);
    for (const name of archived) {
        writeFileSync(join(elsewhere, name), line(canary));
        writeFileSync(join(empty, name), line(canary));
    }
    const folderLinkedEmpty = join(dir, "folder-linked-empty");
    mkdirSync(folderLinkedEmpty);
    symlinkSync(empty, join(folderLinkedEmpty, "logs"), "junction");
    for (const data of [folderLinked, folderLinkedEmpty]) {
        const report = bun([script, data, String(since)]);
        assert.deepEqual(report, { unavailable: "log_outside_run_data_root", archivedLogs: null }, data.slice(dir.length));
        // So what lies outside cannot take the other launch's log away.
        const clean = { ...scan(t, cleanLines) };
        assert.equal(summarize(t, { live: clean, relaunch: report }).logScan.live, "scanned");
    }
    // A linked log in the run's own folder: that folder's count stands.
    assert.equal(bun([script, fileLinked, String(since)]).archivedLogs, 0);
    for (const data of [folderLinked, fileLinked]) {
        const report = bun([script, data, String(since)]);
        assert.equal(report.unavailable, "log_outside_run_data_root", data.slice(dir.length));
        assert.equal(report.levels, undefined);
    }
});

test("another copy's log in the run's data root leaves neither launch's log as evidence", (t) => {
    const clean = scan(t, cleanLines);
    const at = (live, relaunch) => summarize(t, { live: { ...clean, archivedLogs: live }, relaunch: { ...clean, archivedLogs: relaunch } });
    // A fresh data root: none archived while live, the live launch's one at the relaunch.
    for (const [live, relaunch] of [[0, 1], [0, 0]]) {
        const summary = at(live, relaunch);
        assert.deepEqual([summary.logScan, summary.archivedLogs], [{ live: "scanned", relaunch: "scanned" }, { live, relaunch }]);
        assert.deepEqual([summary.checks.g.result, summary.checks.h.result], ["pass", "pass"]);
    }
    for (const [live, relaunch] of [[1, 1], [0, 2], [1, 2]]) {
        const summary = at(live, relaunch);
        assert.deepEqual(summary.logScan, { live: "extra_run_log", relaunch: "extra_run_log" }, `${live} then ${relaunch}`);
        assert.deepEqual(summary.archivedLogs, { live, relaunch });
        assert.deepEqual([summary.checks.g.result, summary.checks.h.result], ["not_testable", "not_testable"]);
        assert.deepEqual([summary.checks.h.logLive, summary.checks.h.logRelaunch, summary.audioReachedPipeline], [null, null, null]);
    }
    // A scan that already had its own reason keeps it.
    const unread = { unavailable: "log_starts_before_phase", archivedLogs: 2 };
    assert.deepEqual(summarize(t, { live: { ...clean, archivedLogs: 0 }, relaunch: unread }).logScan,
        { live: "extra_run_log", relaunch: "log_starts_before_phase" });
});

test("no kit script names the real logs folder", () => {
    for (const name of ["run.sh", "audio.py", "wdio.conf.ts", "session.e2e.ts", "logscan.ts", "summarize.ts"]) {
        assert.doesNotMatch(block(name), /audio-graph[\\/]+logs|[\\/]logs[\\/]+audio-graph|^LOG=/m, name);
    }
    // What the run still reads beside the settings is names, sizes and times of the
    // files directly in those two folders, which leaves their logs folder out.
    assert.equal((runSh.match(/\$APPDATAU/g) ?? []).length, 2);
    assert.match(runSh, /find "\$APPDATAU\/com\.rsac\.audiograph" "\$APPDATAU\/audio-graph" -maxdepth 1 -type f -printf '%f %s %T@\\n'/);
});

// Git's own bash, which runs run.sh. A bare "bash" can be another system's.
const gitBash = process.platform === "win32"
    ? join(spawnSync("git", ["--exec-path"], { encoding: "utf8" }).stdout?.trim() ?? "", "../../../bin/bash.exe")
    : "bash";
function bash(script, args = [], env = {}) {
    // Only what the case sets: a run's own variables on this machine stay out.
    const inherited = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(RS_|E1_)/.test(key)));
    return spawnSync(gitBash, ["-c", `set -eu\n${script}`, "run.sh", ...args], { encoding: "utf8", timeout: 60000, env: { ...inherited, ...env } });
}

test("run.sh scans the run's data root after each phase", (t) => {
    const ev = dirFor(t).replaceAll("\\", "/");
    const calls = runSh.match(/^bun "\$KITW\\\\logscan\.ts" .*$/gm);
    assert.equal(calls.length, 2);
    const result = bash(`bun() { printf '%s|' "$@"; }\nnote() { :; }\nKITW=kit DATAW=run-data RUN_START_MS=11 RELAUNCH_START_MS=22\n${calls.join("\n")}`, [], { EV: ev });
    assert.equal(result.status, 0, result.stderr);
    const args = (name) => readFileSync(join(ev, name), "utf8").split("|").slice(1, 3);
    assert.deepEqual(args("log-live.json"), ["run-data", "11"]);
    assert.deepEqual(args("log-relaunch.json"), ["run-data", "22"]);
});

// ── The summary without a log ──────────────────────────────────────────────
/** Metrics of a run in which checks g and h pass when both logs are clean. */
function metrics(close = "graceful") {
    const row = { status: "complete", hasDuration: true, segments: 3 };
    const store = { notes: { notes: 1 }, materializedGraph: { nodes: 2, edges: 1 } };
    const lenses = (phase) => ["transcript", "notes", "graph", "timeline"].map((lens) => ({ phase, kind: "lens", lens, state: "loaded", notices: [],
        access: lens === "transcript" ? { firstSavedMounted: true, saved: 3 } : undefined,
        graphNodes: lens === "graph" ? 2 : undefined, graphEdges: lens === "graph" ? 1 : undefined }));
    return [
        { phase: "live", kind: "firstTranscript", msFromStart: 5 },
        { phase: "live", kind: "sample", stage: "post-stop+120s", sessions: { row }, saved: { segments: 3 }, ...store },
        ...lenses("live"), { phase: "live", kind: "appClose", result: close },
        { phase: "relaunch", kind: "relaunchRow", sessions: { row }, ...store },
        ...lenses("relaunch"), { phase: "relaunch", kind: "appClose", result: "graceful" },
    ];
}
const cleanLines = ["AudioPipeline: created a resampler: 48000Hz", "close.exit_requested", "shutdown.begin", "shutdown.exit"].map((m) => line(m));
function summarize(t, logs, rows = metrics()) {
    const dir = dirFor(t);
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    mkdirSync(join(dir, "evidence"));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), rows.map((r) => JSON.stringify(r)).join("\n"));
    for (const [launch, report] of Object.entries(logs)) {
        if (report !== null) writeFileSync(join(dir, "evidence", `log-${launch}.json`), JSON.stringify(report));
    }
    return bun([script, dir]);
}

test("without the run's log the checks that read it are not testable, and say why", (t) => {
    const clean = scan(t, cleanLines);
    const scanned = summarize(t, { live: clean, relaunch: clean });
    assert.deepEqual(scanned.logScan, { live: "scanned", relaunch: "scanned" });
    assert.deepEqual([scanned.checks.g.result, scanned.checks.h.result, scanned.audioReachedPipeline], ["pass", "pass", true]);

    const none = { unavailable: "no_run_logs_folder" };
    const summary = summarize(t, { live: none, relaunch: none });
    assert.deepEqual(summary.logScan, { live: "no_run_logs_folder", relaunch: "no_run_logs_folder" });
    assert.deepEqual([summary.checks.g.result, summary.checks.h.result], ["not_testable", "not_testable"]);
    assert.deepEqual([summary.exit.live.result, summary.exit.relaunch.result], ["not_testable", "not_testable"]);
    assert.deepEqual([summary.audioReachedPipeline, summary.coverageLatency, summary.staleness.log], [null, null, null]);
    assert.deepEqual([summary.checks.h.logLive, summary.checks.h.logRelaunch], [null, null]);

    // One launch without its log is that launch's alone; a crashed scan leaves no file.
    const half = summarize(t, { live: clean, relaunch: { unavailable: "log_starts_before_phase" } });
    assert.deepEqual(half.logScan, { live: "scanned", relaunch: "log_starts_before_phase" });
    assert.deepEqual([half.checks.g.result, half.checks.h.result], ["not_testable", "pass"]);
    assert.deepEqual(summarize(t, { live: null, relaunch: clean }).logScan, { live: "no_scan", relaunch: "scanned" });

    // An observed failure needs no log.
    const timedOut = summarize(t, { live: none, relaunch: none }, metrics("timeout"));
    assert.deepEqual([timedOut.checks.g.result, timedOut.checks.g.exitFailures.live], ["fail", ["close_timed_out"]]);
    // A reason that is not a closed word is not repeated.
    assert.equal(summarize(t, { live: { unavailable: canary }, relaunch: clean }).logScan.live, "no_scan");
});

// The folder and file name are the app's.
test("the log's folder and name in the source are the ones the scan reads", () => {
    const logging = text("../src-tauri/src/logging/mod.rs");
    assert.equal(logging.match(/const LOG_FILE_NAME: &str = "([^"]+)";/)[1], scanner.match(/^const LOG_NAME = "([^"]+)";/m)[1]);
    // The folder is joined where the logs directory is resolved: in logging, or in
    // storage_roots once logging asks it for the root.
    const resolver = logging.match(/\nfn logs_dir\(\)[\s\S]*?\n\}\n|\npub fn logs_dir\(\)[\s\S]*?\n\}\n/)[0];
    const joined = resolver.includes("storage_roots::logs_root")
        ? text("../src-tauri/src/storage_roots.rs").match(/\nfn logs_root_in\([\s\S]*?\n\}\n/)[0] : resolver;
    assert.match(joined, new RegExp(`\\.join\\("${scanner.match(/^const LOG_FOLDER = "([^"]+)";/m)[1]}"\\)`));
    // The name an earlier log is moved to is the one the scan counts.
    assert.match(logging, /chrono::Local::now\(\)\.format\("%Y%m%d-%H%M%S"\)/);
    assert.ok(logging.includes('format!("audio-graph-{stamp}.log")'));
    assert.ok(logging.includes('format!("audio-graph-{stamp}_{sequence:010}.log")'));
    // The inspection looks for the same names, archived ones included.
    assert.match(text("./notes-fixture.py"), /folder = run \/ "data" \/ "logs"\n[\s\S]*?folder\.glob\("audio-graph\*\.log"\)/);
});

// ── Holdback and Stop codes ────────────────────────────────────────────────
const listed = scanner.match(/^const PROJECTION_CODES = \[\n([\s\S]*?)\n\];/m)[1].match(/[a-z_]+\.[a-z_]+/g);
const asked = ["projection_stop.waiting_for_transcript_tail", "projection_stop.transcript_tail_unconfirmed",
    "projection_capture.coverage_unverified", "projection_observation.clock_spawn_failed", "projection_dispatch.stopped"];

test("each holdback and Stop code is counted by its own name", (t) => {
    const lines = listed.flatMap((code, i) => Array(i + 1).fill(line(code, "WARN")));
    const report = scan(t, [...lines, line("synthetic heartbeat"),
        // Not the code, whole: counted nowhere as a known one.
        line(`${asked[0]} ${canary}`), line(`note: ${asked[1]}`), line("projection_stop.synthetic_new_code", "WARN")]);
    assert.deepEqual(report.projectionStop.codes, Object.fromEntries(listed.map((code, i) => [code, i + 1])));
    for (const code of asked) assert.ok(code in report.projectionStop.codes, code);
    // The trailing-text line and the new code are unknown; the prefixed one is neither.
    assert.equal(report.projectionStop.unknown, 2);
    // At WARN a known code is listed under its own name, not as unlisted.
    assert.equal(report.problems[`WARN audio_graph_lib::speech ${asked[0]}`], listed.indexOf(asked[0]) + 1);
    assert.equal(report.problems["WARN audio_graph_lib::speech unlisted"], 1);
    assert.doesNotMatch(JSON.stringify(report), /CANARY/);
});

test("a log without them counts zero of each", (t) => {
    const report = scan(t, [line("synthetic heartbeat")]);
    assert.deepEqual(report.projectionStop, { codes: Object.fromEntries(listed.map((code) => [code, 0])), unknown: 0,
        retry: { started: [], outcomes: [], notRetried: [], malformed: 0 } });
});

test("a failed job is filed under the lane its line names", (t) => {
    const failed = [line("Projection job generation failed lane=notes", "WARN"),
        line("Projection job apply failed lane=graph error_code=patch_apply_failed", "WARN"),
        // The older form still counts.
        line("Projection job apply failed kind=Notes error_code=save_notes_failed", "WARN"),
        line(`Projection job generation failed lane=${canary}`, "WARN")];
    const report = scan(t, [...failed, line("Deepgram test hook: forced reconnect"), failed[0]]);
    assert.deepEqual(report.projectionProblemsBefore, {
        "projection_generation_failed kind=Notes error_code=none": 1,
        "projection_apply_failed kind=Graph error_code=patch_apply_failed": 1,
        "projection_apply_failed kind=Notes error_code=save_notes_failed": 1,
        "projection_generation_failed kind=unknown error_code=none": 1,
    });
    assert.deepEqual(report.projectionProblemsAfter, { "projection_generation_failed kind=Notes error_code=none": 1 });
    assert.equal(report.problems["WARN audio_graph_lib::speech projection_generation_failed kind=Notes"], 2);
    assert.doesNotMatch(JSON.stringify(report), /CANARY/);
});

function rustSources(dir) {
    return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
        const path = join(dir, entry.name);
        if (entry.isDirectory()) return rustSources(path);
        return entry.name.endsWith(".rs") ? [readFileSync(path, "utf8").replaceAll("\r\n", "\n")] : [];
    });
}

test("every holdback and Stop code in the source is known to the scan", () => {
    const sources = rustSources(fileURLToPath(new URL("../src-tauri/src/", import.meta.url)));
    const found = new Set(sources.flatMap((source) =>
        [...source.matchAll(/"(projection_(?:stop|capture|observation|dispatch)\.[a-z_]+)"/g)].map((m) => m[1])));
    assert.deepEqual([...found].sort(), [...listed].sort());
    // The one the runbook says a saved level of INFO hides.
    assert.ok(sources.some((source) => source.includes('log::debug!("projection_dispatch.stopped")')));
});

test("the failed-job lines in the source still name the lane as the scan reads it", () => {
    const speech = text("../src-tauri/src/speech/mod.rs");
    // Whatever fields follow, the lane comes first.
    assert.match(speech, /"Projection job apply failed lane=\{\} error_code=\{error_code\}[^"\n]*",\s*projection_kind_key\(&job\.kind\)/);
    assert.match(speech, /"Projection job generation failed lane=\{\}(?: \{\})?",\s*projection_kind_key\(&job\.kind\)/);
    assert.match(speech, /fn projection_kind_key\(kind: &ProjectionKind\) -> &'static str \{\s*match kind \{\s*ProjectionKind::Notes => "notes",\s*ProjectionKind::Graph => "graph",/);
});

// ── The late re-link's options ─────────────────────────────────────────────
const options = runSh.match(/^for v in \$\(compgen -v[\s\S]*?needs RS_RELINK_MIN_S"\nfi\n/m)[0];
const check = (mode, env) => {
    const result = bash(`die() { echo "$*" >&2; exit 1; }\nMODE=$1\n${options}echo "$RS_RELINK_MIN_S/$RS_RELINK_MAX_S"`, [mode], env);
    return result.status === 0 ? result.stdout.trim() : "refused";
};

test("the late re-link is off by default and takes whole seconds in a reconnect mode", () => {
    for (const mode of ["smoke", "long", "reconnect", "reconnect-smoke"]) assert.equal(check(mode, {}), "/", mode);
    assert.equal(check("reconnect", { RS_RELINK_MIN_S: "60" }), "60/300");
    assert.equal(check("reconnect-smoke", { RS_RELINK_MIN_S: "1", RS_RELINK_MAX_S: "600" }), "1/600");
    assert.equal(check("reconnect", { RS_RELINK_MIN_S: "90", RS_RELINK_MAX_S: "90" }), "90/90");
});

for (const [name, mode, env] of [
    ["another mode", "long", { RS_RELINK_MIN_S: "60" }],
    ["preflight", "preflight", { RS_RELINK_MIN_S: "60" }],
    ["zero", "reconnect", { RS_RELINK_MIN_S: "0" }],
    ["not a number", "reconnect", { RS_RELINK_MIN_S: "1m" }],
    ["an expression", "reconnect", { RS_RELINK_MIN_S: "60+60" }],
    ["a minimum above the default maximum", "reconnect", { RS_RELINK_MIN_S: "301" }],
    ["a maximum below the minimum", "reconnect", { RS_RELINK_MIN_S: "90", RS_RELINK_MAX_S: "60" }],
    ["a maximum past ten minutes", "reconnect", { RS_RELINK_MIN_S: "60", RS_RELINK_MAX_S: "601" }],
    ["a maximum alone", "reconnect", { RS_RELINK_MAX_S: "60" }],
    ["a misspelled option", "reconnect", { RS_RELINK_MIN: "60" }],
]) {
    test(`late re-link options are refused: ${name}`, () => {
        assert.equal(check(mode, env), "refused");
    });
}

test("run.sh hands both times to the driver, empty when unset", (t) => {
    const ev = dirFor(t).replaceAll("\\", "/");
    const runPhase = runSh.match(/^run_phase\(\) \{\n[\s\S]*?^\}\n/m)[0];
    const passed = (setup) => {
        const result = bash(`env() { printf '%s\\n' "$@"; }\ncygpath() { echo "\${!#}"; }\n` +
            `RUNW=r DATAW=d APPW=a CHECKOUT=c AUDIO=u CAPTURE_MIN=1 NAME_AT_MIN=1 SAMPLE_S=1 PY=p KITW=k PLAYER_STOP=s ` +
            `FORCE_RECONNECT_AT_MIN=0 DRV=v\n${setup}\n${runPhase}run_phase live`, [], { EV: ev });
        assert.equal(result.status, 0, result.stderr);
        return readFileSync(join(ev, "wdio-live.log"), "utf8").split("\n").filter((l) => l.startsWith("RS_RELINK_"));
    };
    assert.deepEqual(passed("RS_RELINK_MIN_S=60 RS_RELINK_MAX_S=300"), ["RS_RELINK_MIN_S=60", "RS_RELINK_MAX_S=300"]);
    assert.deepEqual(passed("RS_RELINK_MIN_S= RS_RELINK_MAX_S="), ["RS_RELINK_MIN_S=", "RS_RELINK_MAX_S="]);
});

// ── Export log templates and speaker-cluster refusal (#736) ────────────────
const exportCounts = "live_graph_bytes=12 diarization_events_bytes=34 projection_events_bytes=56 " +
    "materialized_notes_bytes=78 materialized_graph_bytes=90 response_bytes=4194305 elapsed_ms=17";

test("session_export_bundle INFO and large-response WARN templates are known and reject session ids", (t) => {
    const infoLine = line(`session_export_bundle ${exportCounts}`, "INFO", "audio_graph_lib::commands");
    const warnSmall = line(`session_export_bundle ${exportCounts}`, "WARN", "audio_graph_lib::commands");
    const warnLarge = line(`session_export_bundle.response_large ${exportCounts}`, "WARN", "audio_graph_lib::commands");
    const legacyWithId = line(`session_export_bundle session_id=${canary} ${exportCounts}`, "WARN", "audio_graph_lib::commands");
    const largeWithTrailing = line(`session_export_bundle.response_large ${exportCounts} ${canary}`, "WARN", "audio_graph_lib::commands");

    const clean = scan(t, [infoLine, warnLarge]);
    assert.deepEqual(clean.levels, { INFO: 1, WARN: 1 });
    assert.deepEqual(clean.problems, { "WARN audio_graph_lib::commands session_export_bundle.response_large": 1 });

    const both = scan(t, [warnSmall, warnLarge, legacyWithId, largeWithTrailing]);
    assert.deepEqual(both.problems, {
        "WARN audio_graph_lib::commands session_export_bundle": 1,
        "WARN audio_graph_lib::commands session_export_bundle.response_large": 1,
        "WARN audio_graph_lib::commands unlisted": 2,
    });
    assert.doesNotMatch(JSON.stringify(both), /CANARY/);
});

test("session_export_bundle in the source omits session_id and matches the scan templates", () => {
    const commands = text("../src-tauri/src/commands.rs");
    const formatter = commands.match(/\nfn session_export_bundle_log_line\([\s\S]*?\n\}\n/)[0];
    assert.doesNotMatch(formatter, /session_id=/);
    assert.match(formatter, /"session_export_bundle\.response_large \{counts\}"/);
    assert.match(formatter, /"session_export_bundle \{counts\}"/);
    assert.match(formatter, /live_graph_bytes=\{live_graph_bytes\} diarization_events_bytes=\{diarization_bytes\} projection_events_bytes=\{projection_events_bytes\} materialized_notes_bytes=\{notes_bytes\} materialized_graph_bytes=\{materialized_graph_bytes\} response_bytes=\{response_bytes\} elapsed_ms=\{elapsed_ms\}/);
});

test("probe and summary classify speaker_session_changed on relaunch without leaking bare strings", (t) => {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    mkdirSync(join(dir, "private"));
    const script = join(dir, "probe-clusters.ts");
    const imports = /^import [^\n]*\n/gm;
    const harness = [
        'import { appendFileSync, readFileSync, writeFileSync } from "node:fs";',
        'import { join } from "node:path";',
        'const rejections = JSON.parse(process.argv[2]);',
        'let currentRejection: unknown = null;',
        'globalThis.document = { querySelector: () => null, querySelectorAll: () => [] };',
        'globalThis.window = { crypto: { subtle: { digest: async () => new Uint8Array([1, 2, 3, 4]).buffer } }, __rs: { counts: {} } };',
        'const browser = { tauri: { execute: async (fn: any, a: any) => fn({ core: { invoke: async (cmd: string) => {',
        '  if (cmd === "list_session_speaker_clusters") throw currentRejection;',
        '  if (cmd === "get_transcript" || cmd === "load_session_transcript" || cmd === "list_sessions") return [];',
        '  if (cmd === "get_graph_snapshot") return { nodes: [], links: [] };',
        '  if (cmd === "get_pipeline_status") return {};',
        '  if (cmd === "get_projection_runtime_status_cmd") return { transcript_span_count: 0, materialized: {}, schedulers: {} };',
        '  if (cmd === "load_session_notes_artifacts_cmd") return { notes: { notes: [], last_sequence: 0 }, projection_events: [] };',
        '  if (cmd === "load_session_graph_artifact_cmd") return null;',
        '  throw new Error("unexpected " + cmd);',
        '} } }, a) } };',
        'function describe() {}',
    ].join("\n");
    const runProbe = [
        'const results = [];',
        'for (const rejection of rejections) {',
        '  currentRejection = rejection;',
        '  const s = await probe({ sessionId: "reviewed-session", labels: LABELS, checkSaved: false });',
        '  const before = redactions;',
        '  const scrubbed = scrub(s.clusters);',
        '  results.push({ clusters: scrubbed, redactions: redactions - before });',
        '}',
        'console.log(JSON.stringify(results));',
    ].join("\n");
    writeFileSync(script, `${harness}\n${driver.replace(imports, "")}\n${runProbe}`);
    const results = bun([script, JSON.stringify([
        { code: "speaker_session_changed" },
        "speaker session has changed",
        canary,
    ])], { RS_RUN: dir, RS_PHASE: "relaunch" });
    assert.deepEqual(results, [
        { clusters: { error: "speaker_session_changed" }, redactions: 0 },
        { clusters: { error: "unclassified" }, redactions: 0 },
        { clusters: { error: "unclassified" }, redactions: 0 },
    ]);
    assert.doesNotMatch(JSON.stringify(results), /CANARY/);

    // Summary copies the closed refusal into checks.c.clustersAfterRelaunch with zero redactions.
    const rows = metrics().map((row) => row.kind === "relaunchRow" ? { ...row, clusters: results[0].clusters } : row);
    const clean = scan(t, cleanLines);
    const summary = summarize(t, { live: clean, relaunch: clean }, rows);
    assert.deepEqual(summary.checks.c.clustersAfterRelaunch, { error: "speaker_session_changed" });
    assert.equal(summary.redactedStrings, 0);

    // Source-lock: list_session_speaker_clusters returns AppError::SpeakerSessionChanged.
    const commands = text("../src-tauri/src/commands.rs");
    const listImpl = commands.match(/\nfn list_session_speaker_clusters_impl\([\s\S]*?\n\}\n/)[0];
    assert.match(listImpl, /return Err\(AppError::SpeakerSessionChanged\);/);
    const errors = text("../src-tauri/src/error.rs");
    assert.match(errors, /AppError::SpeakerSessionChanged,\s*serde_json::json!\(\{"code": "speaker_session_changed"\}\)/);
});
