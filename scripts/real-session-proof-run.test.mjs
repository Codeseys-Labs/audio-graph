// Offline tests for the run kit's early failures and its extra evidence. The
// kit's own code is extracted from the runbook and run against a stand-in app,
// player, device and log. Nothing is played, recorded or launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const driver = block("session.e2e.ts");
const scanner = block("logscan.ts");
const summarizer = block("summarize.ts");
// The run.json lifecycle reducer inside run.sh.
const runReducer = (() => {
    const found = block("run.sh").match(/ {2}bun -e '\n( {6}const fs = require[\s\S]*?)\n {4}' "\$RUNW\\evidence"/);
    return found[1];
})();

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-proof-run-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args, env) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000, env: { ...process.env, ...env } });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}
const jsonl = (rows) => rows.map((row) => JSON.stringify(row)).join("\n");

// ── The live phase on a fake app, player and clock ─────────────────────────
// The driver's own waits move the clock, so a 25-minute capture costs a second.
const imports = /^import [^\n]*\n/gm;
const harness = `
import { appendFileSync, existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { EventEmitter } from "node:events";
import { join } from "node:path";
const scenario = JSON.parse(process.argv[2]);
const began = 1_000_000;
let clock = began;
Date.now = () => clock;
const children = [];
function finish(child, code, signal = null) {
    if (child.leaving) return;
    child.leaving = true;
    setImmediate(() => { child.exitCode = code; child.signalCode = signal; child.emit("exit", code, signal); });
}
function spawn(command, args) {
    const spec = scenario.players[Math.min(children.length, scenario.players.length - 1)];
    const child = Object.assign(new EventEmitter(), { pid: 100 + children.length, exitCode: null, signalCode: null,
        spec, born: clock, command, args, written: null, inputClosedAt: null, killed: false });
    // Whatever count an earlier player left must be gone before this one starts.
    child.staleAtSpawn = existsSync(join(process.env.RS_RUN, "private", "player-progress.json"));
    child.stdin = { end: () => { child.inputClosedAt = clock - began; if (!spec.ignoresClose) finish(child, 4); } };
    child.kill = () => { child.killed = true; if (!spec.unkillable) finish(child, null, "SIGTERM"); };
    children.push(child);
    return child;
}
function tick() {
    const child = children.at(-1);
    if (!child || child.leaving) return;
    if (existsSync(process.env.RS_PLAYER_STOP) && !child.spec.unkillable) return finish(child, 0);
    if (clock - child.born >= (child.spec.exitsAfterMs ?? Infinity)) return finish(child, 17);
    const { startsAfterMs = null, rate = 1, freezeAfterMs = Infinity, pauseFromMs = Infinity, pauseMs = 0, once = false } = child.spec;
    if (child.command !== process.env.RS_PYTHON || startsAfterMs === null) return;
    const age = clock - child.born - startsAfterMs;
    if (age < 0 || age > freezeAfterMs || (age >= pauseFromMs && age < pauseFromMs + pauseMs)) return;
    if (child.written !== null && (once || clock - child.written < 1000)) return;
    child.written = clock;
    const playingMs = once ? 100 : age + 100;
    writeFileSync(child.args.at(-1), JSON.stringify({ frames: Math.round(playingMs * 48 * (once ? 1 : rate)), playing_s: playingMs / 1000, ended: false, reason: null }));
}
async function delay(ms) {
    clock += Math.max(1, ms);
    tick();
    await new Promise((resolve) => setImmediate(resolve));
}
const app = { startClicks: 0, stopClicks: 0, startedAt: null, startClickedAtMs: null };
const rows = () => app.startedAt !== null && scenario.firstRowAfterMs !== null && clock - app.startedAt >= scenario.firstRowAfterMs ? 1 : 0;
// The speaker clusters of a scenario that names speakers: speaker n joins at
// joins[n] ms after Start, and a name once saved stays confirmed.
const names = new Map(), panel = { typed: null, saves: 0 };
const clusterKey = (id) => "deepgram:timeline:" + id;
const joined = () => Object.entries(scenario.joins ?? {})
    .filter(([, atMs]) => app.startedAt !== null && clock - app.startedAt >= atMs)
    .map(([id]) => ({ id, spans: 10 - Number(id), label: names.get(id) ?? "Speaker " + id,
        state: names.has(id) ? "user_confirmed" : "anonymous" }));
const browser = {
    execute: async (fn, ...args) => {
        const source = String(fn);
        if (scenario.joins && source.includes("speaker-quick-link")) return { cards: joined().length };
        if (scenario.joins && source.includes("button.focus()")) {
            const [, key, button] = args;
            const found = joined().find((c) => clusterKey(c.id) === key);
            if (found && button === "Save name") { names.set(found.id, panel.typed); panel.saves++; }
            return Boolean(found);
        }
        if (source.includes("planned: ")) return scenario.route ?? { configured: true, route: "A → B" };
        if (source.includes("controlIdle")) {
            return { liveState: app.stopClicks || app.startedAt === null ? "ready" : "live", mountedSegments: rows(), controlIdle: true };
        }
        if (source.includes("systemChecked")) return { checked: 1, systemChecked: true };
        throw new Error("unexpected page read");
    },
    tauri: { execute: async (fn) => {
        const source = String(fn);
        if (source.includes("list_audio_sources")) return { sources: 1, systemSources: 1, sourceType: "Device", rowIndex: 0 };
        if (source.includes("get_session_id")) return "fixture";
        if (scenario.joins && source.includes("list_session_speaker_clusters")) {
            return joined().map((c) => ({ cluster: { provider: "deepgram", timeline_id: "timeline", speaker_id: c.id },
                label: c.label, span_count: c.spans, state: c.state }));
        }
        if (source.includes("force_deepgram_reconnect")) return scenario.reconnectAccepted;
        throw new Error("unexpected command");
    } },
    pause: async (ms) => delay(ms),
};
async function $(selector) {
    if (scenario.joins && selector.endsWith("li[data-cluster-key] input")) {
        return { isExisting: async () => true, clearValue: async () => {}, setValue: async (value) => { panel.typed = value; } };
    }
    if (scenario.joins && selector === 'section[aria-label="Speaker identity"]') return { isDisplayed: async () => true };
    if (scenario.joins && selector.includes("Close speakers panel")) return { isExisting: async () => false };
    if (selector.includes("Start")) return { waitForEnabled: async () => {}, click: async () => {
        app.startClicks++; app.startedAt = clock; app.startClickedAtMs = clock - began;
    } };
    if (selector.includes("Stop")) return { isExisting: async () => true, isEnabled: async () => true, click: async () => { app.stopClicks++; } };
    throw new Error("unexpected control");
}
async function $$(selector) {
    return selector.includes("aria-expanded") ? [] : [{ getAttribute: async () => "true", click: async () => {} }];
}
let live, cleanup;
function describe(_, body) { body(); }
function it(_, body) { live = body; }
function after(body) { cleanup = body; }
`;
const harnessRun = `
shellReady = async () => scenario.probeSettled ?? true;
probe = async () => ({ transcript: { segments: rows() } });
nameSpeakers = async () => {};
notesEvidence = async () => ({ complete: false });
reviewLenses = async () => {};
closeAppNormally = () => ({ result: "graceful" });
if (scenario.joins) {
    probe = async () => ({ transcript: { segments: rows() },
        clusters: joined().map((c) => ({ speaker: c.id, label: c.label, spans: c.spans, state: c.state })) });
    // As the run's naming step: the two largest anonymous clusters take the run's labels.
    nameSpeakers = async () => {
        const top = joined().filter((c) => c.state === "anonymous").slice(0, 2);
        top.forEach((c, slot) => names.set(c.id, LABELS[slot]));
        writeState({ renameTargets: top.map((c, slot) => ({ slot, cluster: { speaker_id: c.id } })) });
        record("fixtureNaming", { speakers: top.map((c) => Number(c.id)) });
    };
    // The steps after the forced reconnect are tested on their own.
    relinkThroughInterface = async () => {};
}
// Reads of the player's count that fail, in ms since that player was started.
if (scenario.readFails) {
    const read = readProgress;
    readProgress = () => {
        const age = clock - children.at(-1).born;
        return age >= scenario.readFails[0] && age < scenario.readFails[1] ? null : read();
    };
}
// The steps after the forced reconnect, replaced by a record of what they were given.
if (scenario.seeRelink) relinkThroughInterface = async (name, forcedAt, step, sessionId) => record("fixtureRelink", { session: sessionId });
// A rename that takes its time before the reconnect is forced.
if (scenario.renameTakesMs) renameForReconnect = async () => { await delay(scenario.renameTakesMs); return { result: "done", name: "E1 Host", by: "run_label" }; };
if (scenario.renameTakesMs) relinkThroughInterface = async () => {};
let failure = null;
try { await live(); } catch (e) { failure = e.message; }
const liveEndedMs = clock - began;
await cleanup();
console.log(JSON.stringify({ failure, liveEndedMs, ...app, panelSaves: panel.saves, spawns: children.map((c) => ({ atMs: c.born - began,
    command: c.command, args: c.args, staleAtSpawn: c.staleAtSpawn, inputClosedAtMs: c.inputClosedAt, killed: c.killed })) }));
process.exit(0);
`;

const healthy = { startsAfterMs: 500 };
function runLive(t, { players = [healthy], firstRowAfterMs = 2000, specific = true, captureMin = 3, forceAtMin = 0, reconnectAccepted = true,
    snapshot, ...extra } = {}) {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    mkdirSync(join(dir, "private"));
    // The app's scheduler snapshot in the run's profile data root, as the Stop pass left it.
    mkdirSync(join(dir, "profile", "data", "projections"), { recursive: true });
    if (snapshot !== undefined) writeFileSync(join(dir, "profile", "data", "projections", "fixture.scheduler_queue.json"), snapshot);
    writeFileSync(join(dir, "private", "endpoint.json"), JSON.stringify({ id: "fixture", specific }));
    // A count left behind by an earlier player.
    writeFileSync(join(dir, "private", "player-progress.json"), JSON.stringify({ frames: 999_999_999, playing_s: 1 }));
    const file = join(dir, "live.ts");
    writeFileSync(file, `${harness}\n${driver.replace(imports, "")}\n${harnessRun}`);
    const result = bun([file, JSON.stringify({ players, firstRowAfterMs, reconnectAccepted, ...extra })], {
        RS_RUN: dir, RS_PROFILE: join(dir, "profile"), RS_DATA: join(dir, "profile", "data"), RS_PHASE: "live", RS_APP: "app", RS_PYTHON: "python", RS_AUDIO_PY: "audio.py", RS_AUDIO: "audio",
        RS_PLAYER_STOP: join(dir, "private", "player-stop"), RS_CAPTURE_MIN: String(captureMin),
        RS_NAME_AT_MIN: "1.5", RS_SAMPLE_S: captureMin > 3 ? "20" : "15", RS_FORCE_RECONNECT_AT_MIN: String(forceAtMin),
    });
    const metrics = readFileSync(join(dir, "evidence", "metrics.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
    const all = (kind) => metrics.filter((row) => row.kind === kind);
    // run.sh's reducer and the summary, over the records the driver wrote.
    const summary = () => {
        writeFileSync(join(dir, "evidence", "run.json"), JSON.stringify({ failure_reason: "none", wdio_live: result.failure ? 1 : 0, wdio_relaunch: null }));
        const reduced = spawnSync("bun", ["-e", runReducer, join(dir, "evidence")], { encoding: "utf8" });
        assert.equal(reduced.status, 0, reduced.stderr);
        const script = join(dir, "summarize.ts");
        writeFileSync(script, summarizer);
        return bun([script, dir]);
    };
    return { ...result, metrics, all, summary };
}
const conditions = (run) => run.all("failure").map((row) => row.condition);

function failedBeforeStart(run, ended) {
    assert.equal(run.failure, "player_not_advancing");
    assert.equal(run.startClicks, 0);
    assert.equal(run.stopClicks, 0);
    assert.deepEqual(conditions(run), ["player_not_advancing"]);
    assert.deepEqual(run.all("playerNotAdvancing").map((row) => [row.attempt, row.ended]), ended);
    assert.equal(run.all("live").length + run.all("sample").length + run.all("done").length, 0);
    assert.equal(run.all("appClose")[0].captureStoppedBeforeClose, null);
}

test("an unconfigured provider route stops before the player starts with providers_not_ready", (t) => {
    const run = runLive(t, { route: { configured: false } });
    assert.equal(run.failure, "providers_not_ready");
    assert.equal(run.spawns.length, 0);
    assert.equal(run.startClicks, 0);
    assert.equal(run.stopClicks, 0);
    assert.deepEqual(conditions(run), ["providers_not_ready"]);
    assert.equal(run.all("route")[0].configured, false);
    assert.equal(run.all("sources").length, 0);
    assert.equal(run.all("done").length, 0);
    assert.equal(run.all("playerStop")[0].result, "none");
    assert.equal(run.all("appClose")[0].captureStoppedBeforeClose, null);
    const summary = run.summary();
    assert.equal(summary.run.failure_reason, "providers_not_ready");
    assert.equal(summary.run.live_failure, "providers_not_ready");
    assert.equal(summary.run.startup_code, "none");
    assert.equal(summary.checks.a.liveFailure, "providers_not_ready");
    assert.equal(summary.checks.a.result, "not_testable");
    assert.equal(summary.checks.b.result, "not_testable");
    assert.equal(summary.checks.d.result, "not_testable");
    assert.equal(summary.redactedStrings, 0);
});

test("a startup probe that never settles stops before the route is read, and is not a missing provider", (t) => {
    // The chip would read "not configured" while the probe is still running.
    const run = runLive(t, { probeSettled: false, route: { configured: false } });
    assert.equal(run.failure, "provider_probe_timeout");
    assert.equal(run.spawns.length, 0);
    assert.equal(run.startClicks, 0);
    assert.deepEqual(conditions(run), ["provider_probe_timeout"]);
    assert.equal(run.all("route").length, 0);
    assert.equal(run.all("sources").length, 0);
    assert.equal(run.all("done").length, 0);
    const summary = run.summary();
    assert.equal(summary.run.failure_reason, "provider_probe_timeout");
    assert.equal(summary.run.live_failure, "provider_probe_timeout");
    assert.equal(summary.checks.a.liveFailure, "provider_probe_timeout");
    assert.equal(summary.checks.a.result, "not_testable");
    assert.equal(summary.redactedStrings, 0);
});

test("a player that never advances is restarted once, then fails before Start", (t) => {
    const run = runLive(t, { players: [{}] });
    failedBeforeStart(run, [[1, "input_closed"], [2, "input_closed"]]);
    assert.equal(run.spawns.length, 2);
    assert.deepEqual(run.spawns.map((s) => [s.staleAtSpawn, s.killed]), [[false, false], [false, false]]);
    // The full 8 s each, and the first is gone before the second starts.
    assert.ok(run.spawns[0].inputClosedAtMs >= 8000 && run.spawns[0].inputClosedAtMs < 8500);
    assert.ok(run.spawns[1].atMs >= run.spawns[0].inputClosedAtMs);
    assert.ok(run.liveEndedMs < 20000);
    assert.ok(run.spawns.every((s) => s.args.at(-1).endsWith("player-progress.json")));
    const exits = run.all("playerExit");
    assert.deepEqual(exits.map((row) => [row.early, row.retired]), [[false, true], [false, true]]);
    assert.equal(run.all("playerStop")[0].result, "none");
    const summary = run.summary();
    assert.equal(summary.run.live_failure, "player_not_advancing");
    assert.deepEqual(summary.run.player.filter((row) => row.kind === "playerNotAdvancing").map((row) => row.attempt), [1, 2]);
    assert.equal(summary.checks.a.liveFailure, "player_not_advancing");
    assert.equal(summary.checks.a.result, "not_testable");
    assert.equal(summary.playback.notAdvancingStarts, 2);
    // Every new record passes the driver's string allow-list.
    assert.equal(summary.redactedStrings, 0);
});

test("one accepted block and then nothing is not advancing", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 500, once: true }] });
    failedBeforeStart(run, [[1, "input_closed"], [2, "input_closed"]]);
    assert.deepEqual(run.all("playerNotAdvancing").map((row) => row.frames), [4800, 4800]);
});

test("a player that exits during the wait is not restarted", (t) => {
    const run = runLive(t, { players: [{ exitsAfterMs: 1000 }] });
    assert.equal(run.failure, "player_exited_early");
    assert.equal(run.spawns.length, 1);
    assert.equal(run.startClicks, 0);
    assert.deepEqual(conditions(run), ["player_exited_early"]);
});

test("the second start is used when it advances", (t) => {
    const run = runLive(t, { players: [{}, healthy] });
    assert.equal(run.failure, null);
    assert.equal(run.startClicks, 1);
    assert.equal(run.spawns.length, 2);
    assert.deepEqual(conditions(run), []);
    assert.equal(run.all("done").length, 1);
    // Audio times are measured from the player that is playing, not the first.
    const from = run.all("live")[0].audioCaptureFromS;
    assert.ok(from >= 3 && from < 4, String(from));
    assert.ok(Math.abs((run.startClickedAtMs - run.spawns[1].atMs) / 1000 - from) < 0.01);
    assert.equal(run.summary().playback.notAdvancingStarts, 1);
});

test("a player that ignores its closed input is forced before the second start", (t) => {
    const run = runLive(t, { players: [{ ignoresClose: true }, healthy] });
    assert.equal(run.failure, null);
    assert.deepEqual(run.spawns.map((s) => s.killed), [true, false]);
    assert.ok(run.spawns[1].atMs - run.spawns[0].inputClosedAtMs >= 5000);
    assert.deepEqual(run.all("playerNotAdvancing").map((row) => row.ended), ["forced"]);
});

test("a player that cannot be removed gets no second one", (t) => {
    const run = runLive(t, { players: [{ ignoresClose: true, unkillable: true }] });
    failedBeforeStart(run, [[1, "still_running"]]);
    assert.equal(run.spawns.length, 1);
    assert.equal(run.all("playerStop")[0].result, "still_running");
});

// The helper publishes about once a second; the first increase from 3 s on is the one used.
for (const [name, startsAfterMs, earliest, latest] of [["quick", 200, 3000, 4500], ["slow", 6000, 7000, 7600]]) {
    test(`Start waits for rising progress: ${name} player`, (t) => {
        const run = runLive(t, { players: [{ startsAfterMs }] });
        assert.equal(run.failure, null);
        assert.equal(run.spawns.length, 1);
        assert.ok(run.startClickedAtMs >= earliest && run.startClickedAtMs < latest, String(run.startClickedAtMs));
    });
}

for (const [name, freezeAfterMs] of [["briefly", 1500], ["until just before the 3 s mark", 2200]]) {
    test(`progress that rises ${name} and then stops is not advancing`, (t) => {
        const run = runLive(t, { players: [{ startsAfterMs: 500, freezeAfterMs }] });
        failedBeforeStart(run, [[1, "input_closed"], [2, "input_closed"]]);
        assert.ok(run.all("playerNotAdvancing").every((row) => row.frames > 4800), "the count did rise");
        assert.ok(run.spawns[0].inputClosedAtMs >= 8000);
    });
}

// The last write lands after the last poll before 3 s and is first read by the
// poll at the mark: higher than the count before it, with nothing after.
test("a last write read by the first poll at the 3 s mark is not advancing", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 1000, freezeAfterMs: 2000 }] });
    failedBeforeStart(run, [[1, "input_closed"], [2, "input_closed"]]);
    // Writes at 1, 2 and 3 s, the last one 2.1 s of playing time.
    assert.deepEqual(run.all("playerNotAdvancing").map((row) => row.frames), [2100 * 48, 2100 * 48]);
    assert.ok(run.spawns[0].inputClosedAtMs >= 8000);
});

// The boundary case of #663: writes at 1, 2 and 3 s, and the read at the 3 s
// mark fails. The count kept from before the mark must not serve as the
// baseline, or the last write would then pass for a player that has stopped.
test("a failed read at the 3 s mark does not let an earlier count stand in for it", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 1000, freezeAfterMs: 2000 }], readFails: [3000, 3250] });
    failedBeforeStart(run, [[1, "input_closed"], [2, "input_closed"]]);
    assert.deepEqual(run.all("playerNotAdvancing").map((row) => row.frames), [2100 * 48, 2100 * 48]);
});

test("a healthy player passes although the read at the 3 s mark fails", (t) => {
    const run = runLive(t, { readFails: [3000, 3250] });
    assert.equal(run.failure, null);
    assert.equal(run.startClicks, 1);
    assert.equal(run.spawns.length, 1);
    // The baseline is the next read; a rise after it takes up to another second.
    assert.ok(run.startClickedAtMs > 3250 && run.startClickedAtMs < 5000, String(run.startClickedAtMs));
});

// ── What the app's Stop pass said about each lane ──────────────────────────
const queue = (stopCoverage) => JSON.stringify({ notes_pending_basis: null, notes_in_flight: { id: "synthetic-private-CANARY" },
    graph_pending_basis: null, graph_in_flight: null, ...(stopCoverage === undefined ? {} : { stop_coverage: stopCoverage }) });

for (const [name, snapshot, expected] of [
    ["both lanes covered", queue(["covered", "covered"]), ["read", "covered", "covered"]],
    ["each lane apart", queue(["job_failed", "deadline_exceeded"]), ["read", "job_failed", "deadline_exceeded"]],
    ["a lane still pending or superseded", queue(["pending", "superseded"]), ["read", "pending", "superseded"]],
    ["a word the kit does not know", queue(["synthetic-private-CANARY", "covered"]), ["read", "unknown", "covered"]],
    ["no Stop pass", queue(undefined), ["no_stop_pass", null, null]],
    ["no snapshot", undefined, ["no_snapshot", null, null]],
    ["a snapshot that is not JSON", "{ synthetic-private-CANARY", ["unreadable", null, null]],
    ["another shape", queue(["covered"]), ["unreadable", null, null]],
]) {
    test(`Stop coverage per lane: ${name}`, (t) => {
        const run = runLive(t, { snapshot });
        assert.equal(run.failure, null);
        const rows = run.all("stopCoverage");
        assert.deepEqual(rows.map((r) => [r.result, r.notes, r.graph]), [expected]);
        // Read after the last sample after Stop, when the pass has had its time.
        const order = run.metrics.map((row) => row.stage ?? row.kind);
        assert.ok(order.indexOf("stopCoverage") > order.indexOf("post-stop+120s"), order.join(" "));
        assert.doesNotMatch(JSON.stringify(run.metrics), /CANARY/);
        const summary = run.summary();
        assert.deepEqual(summary.stopCoverage, { result: expected[0], notes: expected[1], graph: expected[2] });
        assert.equal(summary.redactedStrings, 0);
    });
}

test("a live phase that never reached Stop has no Stop coverage", (t) => {
    const run = runLive(t, { firstRowAfterMs: null, snapshot: queue(["covered", "covered"]) });
    assert.equal(run.all("stopCoverage").length, 0);
    assert.equal(run.summary().stopCoverage, null);
});

test("the steps after the reconnect are given the session", (t) => {
    const run = runLive(t, { forceAtMin: 1, seeRelink: true });
    assert.deepEqual(run.all("fixtureRelink").map((r) => r.session), ["fixture"]);
});

// The words and the file the driver reads are the app's.
test("the Stop coverage snapshot in the source is the one the driver reads", () => {
    const source = (path) => text(`../src-tauri/src/${path}`);
    const enumeration = source("projection_scheduler/stop_coverage.rs").match(/#\[serde\(rename_all = "snake_case"\)\]\npub enum StopCoverage \{([^}]*)\}/);
    const variants = [...enumeration[1].matchAll(/^\s*([A-Z][A-Za-z]*),/gm)].map((m) => m[1].replace(/(?<=[a-z])(?=[A-Z])/g, "_").toLowerCase());
    const known = driver.match(/\[([^\]]*)\]\.includes\(v\) \? \(v as string\) : "unknown"\)/)[1].match(/[a-z_]+/g);
    assert.deepEqual([...variants].sort(), [...known].sort());
    const scheduler = source("projection_scheduler.rs");
    assert.match(scheduler, /pub struct SchedulerQueueState \{[\s\S]*?pub stop_coverage: Option<\[StopCoverage; 2\]>,/);
    assert.match(source("user_data.rs"), /Ok\(projections_dir\(\)\?\.join\(format!\("\{session_id\}\.scheduler_queue\.json"\)\)\)/);
    assert.match(source("user_data.rs"), /ensure_dir\(data_root\(\)\?\.join\("projections"\)\)/);
    // Notes first, then graph.
    assert.match(source("projection_scheduler/stop_coverage.rs"), /ProjectionKind::Notes => 0,\n\s*ProjectionKind::Graph => 1,/);
});

test("a count that stops for 30 s during the capture fails the phase", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 500, freezeAfterMs: 60000 }], captureMin: 25 });
    assert.equal(run.failure, "player_stalled");
    assert.deepEqual(conditions(run), ["player_stalled"]);
    // The last write is at about 60.5 s; one slow sample may delay the verdict.
    assert.ok(run.liveEndedMs >= 90000 && run.liveEndedMs < 91500, String(run.liveEndedMs));
    assert.equal(run.stopClicks, 1);
    assert.equal(run.all("appClose")[0].captureStoppedBeforeClose, true);
    assert.equal(run.all("stop").length + run.all("done").length, 0);
    assert.equal(run.all("playerStop")[0].result, "stopped");
    assert.ok(run.all("sample").every((row) => row.player.frames > 0 && row.player.playingS > 0));
    const summary = run.summary();
    assert.equal(summary.run.live_failure, "player_stalled");
    assert.equal(summary.checks.a.liveFailure, "player_stalled");
});

test("a pause shorter than 30 s is not a stall", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 500, pauseFromMs: 40000, pauseMs: 28000 }] });
    assert.equal(run.failure, null);
    assert.equal(run.all("done").length, 1);
});

test("the player's position at Stop is recorded and its rate reported", (t) => {
    const run = runLive(t, { players: [{ startsAfterMs: 500, rate: 0.968 }] });
    assert.equal(run.failure, null);
    const stop = run.all("stop")[0];
    assert.equal(stop.player.positionS, stop.player.frames / 48000);
    assert.ok(stop.player.playingS > 180 && stop.player.playingS <= stop.audioCaptureToS);
    const { playback, checks } = run.summary();
    assert.equal(playback.positionAtStopS, stop.player.positionS);
    assert.equal(playback.playingS, stop.player.playingS);
    assert.equal(playback.sinceLaunchS, stop.audioCaptureToS);
    assert.equal(playback.positionPerPlayingSecond, 0.968);
    assert.equal(checks.a.liveFailure, null);
});

test("the default route keeps its fixed pause and reports no position", (t) => {
    const run = runLive(t, { specific: false, players: [{}] });
    assert.equal(run.failure, null);
    assert.equal(run.spawns.length, 1);
    assert.equal(run.spawns[0].command, "ffplay");
    assert.ok(!run.spawns[0].args.some((arg) => arg.includes("progress")));
    assert.ok(run.startClickedAtMs >= 3000 && run.startClickedAtMs < 3500);
    assert.equal(run.all("stop")[0].player, null);
    assert.ok(run.all("sample").every((row) => row.stage !== "live" || row.player === null));
    assert.deepEqual(run.summary().playback, { notAdvancingStarts: 0, positionAtStopS: null, playingS: null,
        sinceLaunchS: run.all("stop")[0].audioCaptureToS, positionPerPlayingSecond: null });
});

for (const specific of [true, false]) {
    test(`no first transcript fails the ${specific ? "explicit" : "default"} route at once`, (t) => {
        const run = runLive(t, { specific, firstRowAfterMs: null, captureMin: 25 });
        assert.equal(run.failure, "no_first_transcript");
        assert.deepEqual(conditions(run), ["no_first_transcript"]);
        assert.equal(run.all("firstTranscript")[0].msFromStart, null);
        // Three minutes of waiting, not the 25-minute capture.
        assert.ok(run.liveEndedMs >= 183000 && run.liveEndedMs < 185000, String(run.liveEndedMs));
        assert.equal(run.startClicks, 1);
        assert.equal(run.stopClicks, 1);
        assert.equal(run.all("appClose")[0].captureStoppedBeforeClose, true);
        assert.equal(run.all("sample").length + run.all("done").length, 0);
        const summary = run.summary();
        assert.equal(summary.checks.a.result, "fail");
        assert.equal(summary.checks.a.liveFailure, "no_first_transcript");
        assert.equal(summary.run.live_failure, "no_first_transcript");
        // It is not a player record.
        assert.ok(summary.run.player.every((row) => row.condition !== "no_first_transcript"));
    });
}

test("a late first transcript inside the window is not a failure", (t) => {
    const run = runLive(t, { firstRowAfterMs: 175000, captureMin: 4 });
    assert.equal(run.failure, null);
    assert.ok(run.all("firstTranscript")[0].msFromStart >= 175000);
    assert.equal(run.all("done").length, 1);
});

// The stand-in page has no speaker panel, so every interface step fails.
for (const [name, reconnectAccepted, steps] of [["accepted", true, ["rename", "notice"]], ["refused", false, ["rename"]]]) {
    test(`failed interface steps never cost the capture, reconnect ${name}`, (t) => {
        const run = runLive(t, { forceAtMin: 1, reconnectAccepted });
        assert.equal(run.failure, null);
        assert.equal(run.stopClicks, 1);
        assert.equal(run.all("done").length, 1);
        assert.deepEqual(run.all("reconnectRename").map((r) => [r.renameBeforeReconnect, r.testName]), [["control_missing", null]]);
        assert.deepEqual(run.all("forcedReconnect").map((r) => r.accepted), [reconnectAccepted]);
        assert.deepEqual(run.all("reconnectInterfaceError").map((r) => r.step), steps);
    });
}

test("the reconnect is recorded when it was forced, after the rename", (t) => {
    const run = runLive(t, { forceAtMin: 1, renameTakesMs: 40000 });
    assert.equal(run.failure, null);
    const [forced] = run.all("forcedReconnect");
    // The loop turn at about one minute, then 40 s of renaming.
    assert.ok(forced.sinceStartS >= 100 && forced.sinceStartS < 117, String(forced.sinceStartS));
});

const naming = (run) => ({
    rename: run.all("reconnectRename").map((r) => [r.renameBeforeReconnect, r.testName]),
    ordinary: run.all("fixtureNaming").map((r) => r.speakers),
    order: run.metrics.map((row) => row.kind).filter((kind) => ["fixtureNaming", "reconnectRename"].includes(kind)),
});

test("with both speakers there, the ordinary naming runs first and the reconnect rename reuses its name", (t) => {
    // The second speaker is there before the reconnect minute and before the naming minute.
    const run = runLive(t, { forceAtMin: 1, joins: { 1: 0, 2: 50000 } });
    assert.equal(run.failure, null);
    const { rename, ordinary, order } = naming(run);
    // "done" by the run's own label: the confirmed name, with nothing renamed again.
    assert.deepEqual(rename, [["done", "run_label"]]);
    assert.equal(run.panelSaves, 0);
    assert.deepEqual(ordinary, [[1, 2]]);
    assert.deepEqual(order, ["fixtureNaming", "reconnectRename"]);
});

test("with one speaker at the reconnect, it is renamed there and the ordinary naming takes two others later", (t) => {
    // After the drop the second voice joins, and the first again under a new id.
    const run = runLive(t, { forceAtMin: 1, joins: { 1: 0, 2: 100000, 3: 100000 } });
    assert.equal(run.failure, null);
    const { rename, ordinary, order } = naming(run);
    assert.deepEqual(rename, [["done", "kit_name"]]);
    assert.equal(run.panelSaves, 1);
    // The kit's own name stays confirmed, so it is not one of the two.
    assert.deepEqual(ordinary, [[2, 3]]);
    assert.deepEqual(order, ["reconnectRename", "fixtureNaming"]);
});

test("with one speaker at the reconnect and one more later, the ordinary naming has only one left", (t) => {
    const run = runLive(t, { forceAtMin: 1, joins: { 1: 0, 2: 100000 } });
    assert.equal(run.failure, null);
    assert.deepEqual(naming(run).rename, [["done", "kit_name"]]);
    assert.deepEqual(naming(run).ordinary, []);
    assert.deepEqual(run.all("nameStart").map((r) => [r.notTestable, r.eligible]), [["fewer_than_two_clusters", 1]]);
    // It waited for a second one until 30 s before Stop (150 s of 180).
    const waitedS = run.all("nameStart")[0].t - run.all("live")[0].t;
    assert.ok(waitedS >= 149, String(waitedS));
});

// The relaunch phase's own block, with its reads stubbed: only the wiring is under test.
const relaunchRun = `
shellReady = async () => true;
probe = async () => ({});
notesEvidence = async () => ({ complete: false });
reviewLenses = async (_, onTranscript) => { if (onTranscript) await onTranscript(); };
reviewRestart = async (name) => record("fixtureReview", { named: name === "E1 Host" });
closeSpeakersDrawer = async () => {};
closeAppNormally = () => ({ result: "graceful" });
await live();
process.exit(console.log("{}") ?? 0);
`;
for (const [name, forceAtMin, reviews] of [["a reconnect run reads the restart marker", "12", 1], ["another run does not", "0", 0]]) {
    test(`relaunch: ${name} in review`, (t) => {
        const dir = dirFor(t);
        mkdirSync(join(dir, "evidence"));
        mkdirSync(join(dir, "private"));
        writeFileSync(join(dir, "private", "state.json"), JSON.stringify({ sessionId: "fixture", reconnectName: "E1 Host" }));
        const file = join(dir, "relaunch.ts");
        writeFileSync(file, `${harness}\n${driver.replace(imports, "")}\n${relaunchRun}`);
        bun([file, JSON.stringify({ players: [{}] })], {
            RS_RUN: dir, RS_PHASE: "relaunch", RS_APP: "app", RS_PYTHON: "python", RS_AUDIO_PY: "audio.py", RS_AUDIO: "audio",
            RS_FORCE_RECONNECT_AT_MIN: forceAtMin,
        });
        const metrics = readFileSync(join(dir, "evidence", "metrics.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
        assert.deepEqual(metrics.filter((row) => row.kind === "fixtureReview").map((row) => row.named), Array(reviews).fill(true));
        assert.equal(metrics.filter((row) => row.kind === "done").length, 1);
    });
}

// ── The player helper's progress file ──────────────────────────────────────
const fixture = fileURLToPath(new URL("./fixtures/real-session-audio.py", import.meta.url));
const python = ["python3", "python", "py"].find((cmd) =>
    spawnSync(cmd, ["-I", "-S", "-c", "import sys; sys.exit(sys.version_info < (3, 10))"]).status === 0);
const pythonOptions = { skip: python ? false : "Python 3.10+ unavailable" };
function play(t, playback) {
    const dir = dirFor(t);
    writeFileSync(join(dir, "audio.py"), block("audio.py"));
    const output = spawnSync(python, ["-I", "-S", "-B", fixture, join(dir, "audio.py"),
        JSON.stringify({ match: "selected", steps: ["snapshot"], playback })], { encoding: "utf8", timeout: 10000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    const result = JSON.parse(output.stdout);
    assert.equal(result.rows.at(-1).code, 0);
    assert.equal(existsSync(join(dir, "progress.tmp")), false);
    return result;
}
const counted = (frames, playing_s, reason = null) => ({ frames, playing_s, ended: reason !== null, reason });

for (const end of ["stopped", "end_of_audio", "owner_gone"]) {
    test(`player progress is published about once a second and at the end: ${end}`, pythonOptions, (t) => {
        const result = play(t, { end, blocks: 20 });
        assert.deepEqual(result.published, [counted(0, 0), counted(4800, 0.125), counted(43200, 1.125),
            counted(81600, 2.125), counted(96000, 2.5, end)]);
    });
}

test("a stuck device call publishes nothing new", pythonOptions, (t) => {
    const result = play(t, { end: "stopped", blocks: 4, blocked_call: 3 });
    assert.deepEqual(result.blocked, [counted(4800, 0.125)]);
});

test("a progress file that cannot be replaced never stops playback", pythonOptions, (t) => {
    const some = play(t, { end: "stopped", blocks: 20, failed_replaces: 2 });
    assert.equal(some.calls, 20);
    assert.deepEqual(some.last, counted(96000, 2.5, "stopped"));
    // The end record is retried: all four earlier writes and four tries at it fail.
    const final = play(t, { end: "stopped", blocks: 20, failed_replaces: 8 });
    assert.equal(final.calls, 20);
    assert.deepEqual(final.published, [counted(96000, 2.5, "stopped")]);
});

// ── Samples ────────────────────────────────────────────────────────────────
test("samples carry no capture or pipeline count and keep the staleness map", (t) => {
    const probe = driver.slice(driver.indexOf("async function probe("), driver.indexOf("\ninterface ClusterRef"));
    const file = join(dirFor(t), "probe.ts");
    writeFileSync(file, `
const PHASE = "live";
const writeState = () => {};
const document = { querySelector: () => null, querySelectorAll: () => [] };
const window = {};
const stage = (count) => ({ type: "Running", processed_count: count });
const replies = {
    get_transcript: [],
    get_graph_snapshot: { nodes: [], links: [] },
    get_pipeline_status: { capture: stage(0), pipeline: stage(0), asr: stage(7), diarization: stage(3), entity_extraction: stage(2), graph: stage(1) },
    get_projection_runtime_status_cmd: { transcript_span_count: 4, materialized: {}, schedulers: {
        notes: { kind: "notes", metrics: { jobs_started: 9, repair_jobs_started: 2, stale_discards: 2,
            stale_discards_by_code: { non_tail_span_inserted: 2, "synthetic-private-CANARY": 1, stale_span_revision: "synthetic-private-CANARY" } } },
        graph: { kind: "graph", metrics: { jobs_started: 3 } },
    } },
};
const core = { invoke: async (command) => replies[command] };
const browser = { tauri: { execute: async (fn, args) => fn({ core }, args) } };
${probe}
console.log(JSON.stringify(await probe({ sessionId: null, labels: [], checkSaved: false })));
`);
    const out = bun([file]);
    assert.deepEqual(out.stages.capture, { type: "Running" });
    assert.deepEqual(out.stages.pipeline, { type: "Running" });
    assert.deepEqual(out.stages.asr, { type: "Running", count: 7 });
    assert.deepEqual(out.stages.graph, { type: "Running", count: 1 });
    assert.deepEqual(out.runtime.notes, { jobs_started: 9, repair_jobs_started: 2, stale_discards: 2,
        stale_discards_by_code: { non_tail_span_inserted: 2 } });
    assert.deepEqual(out.runtime.graph, { jobs_started: 3, stale_discards_by_code: null });
});

// ── The app log ────────────────────────────────────────────────────────────
const stamp = "2026-01-01 00:00:00.000";
const line = (message, level = "INFO") => `[${stamp} ${level.padEnd(5)} fixture] ${message}`;
function scan(t, lines) {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    mkdirSync(join(dir, "logs"));
    writeFileSync(join(dir, "logs", "audio-graph.log"), lines.join("\n"));
    return bun([script, dir, String(new Date(stamp.replace(" ", "T")).getTime())]);
}
const flowZero = { capture_committed: 0, capture_receiving: 0, pipeline_started: 0, pipeline_first_chunk: 0,
    capture_recoverable_error: 0, capture_stream_ended: 0 };
const flowLines = [
    line("Committed a capture of 1 source(s)"),
    line("[capture fixture [CANARY] source] Receiving audio buffers"),
    line("AudioPipeline: starting processing loop"),
    line("AudioPipeline: created a resampler: 48000Hz → 16000Hz"),
    line("[capture fixture] Recoverable stream error (continuing): synthetic-private-CANARY", "WARN"),
    line("[capture fixture] Recoverable stream error (continuing): synthetic-private-CANARY", "WARN"),
    line("[capture fixture] Audio stream ended (disconnected)"),
];
const nearMisses = [
    line("[capture fixture] Ready; awaiting commit"),
    line("note: Committed a capture of 1 source(s)"),
    line("AudioPipeline: processing loop ended (channel closed)"),
    line("note: AudioPipeline: created a resampler"),
];

test("the log scan counts whether audio reached the pipeline", (t) => {
    const report = scan(t, [...flowLines, ...nearMisses]);
    assert.deepEqual(report.captureFlow, { capture_committed: 1, capture_receiving: 1, pipeline_started: 1,
        pipeline_first_chunk: 1, capture_recoverable_error: 2, capture_stream_ended: 1 });
    assert.doesNotMatch(JSON.stringify(report), /CANARY/);
    assert.deepEqual(scan(t, nearMisses).captureFlow, flowZero);
});

function summarize(t, metrics, log) {
    const dir = dirFor(t);
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    mkdirSync(join(dir, "evidence"));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), jsonl(metrics));
    if (log) writeFileSync(join(dir, "evidence", "log-live.json"), JSON.stringify(log));
    return bun([script, dir]);
}

for (const [name, lines, segments, expected] of [
    ["resampler line", flowLines, 3, true],
    ["no resampler line, no rows", [line("Committed a capture of 1 source(s)")], 0, false],
    ["rows without a resampler line (16 kHz source)", [line("Committed a capture of 1 source(s)")], 3, null],
    ["no INFO lines in the log", [line("synthetic warning", "WARN")], 0, null],
    ["no log scan", null, 0, null],
]) {
    test(`summary: audio reached the pipeline, ${name}`, (t) => {
        const metrics = [{ kind: "sample", phase: "live", stage: "live", transcript: { segments } }];
        const summary = summarize(t, metrics, lines && scan(t, lines));
        assert.equal(summary.audioReachedPipeline, expected);
        assert.equal(summary.checks.a.audioReachedPipeline, expected);
    });
}

const discard = (lane, phase, code, timing, level = "INFO") => line(
    `Projection stale discard lane=${lane} phase=${phase} error_code=stale_basis staleness_code=${code}` +
    (timing === undefined ? "" : ` late_by_speech_ms=${timing + 3000} late_by_arrival_ms=${timing}`), level);
const arrivals = [4000, 0, 9000, -5, 2000, 500, 8000, 1000, 6000, 3000];
const discards = [
    ...arrivals.map((ms) => discard("notes", "apply", "non_tail_span_inserted", ms)),
    discard("graph", "scheduler_completion_recheck", "stale_span_revision", undefined, "WARN"),
    discard("notes", "before_prompt", "covered_span_count_mismatch"),
    discard("graph", "apply", "non_tail_span_inserted"),
];
const malformed = [
    discard("notes", "apply", "synthetic_new_code"),
    discard("notes", "later", "stale_span_revision"),
    discard("other", "apply", "stale_span_revision"),
    discard("notes", "apply", "stale_span_revision", 12),
    line("Projection stale discard lane=notes phase=apply error_code=stale_basis staleness_code=non_tail_span_inserted late_by_speech_ms=1"),
    `${discard("notes", "apply", "stale_span_revision")} synthetic-private-CANARY`,
    line("quoted: Projection stale discard"),
    "continuation Projection stale discard synthetic-private-CANARY",
];

test("the log scan counts stale discards and their arrival gaps", (t) => {
    const { staleDiscards, problems } = scan(t, [...discards, ...malformed]);
    assert.equal(staleDiscards.lines, 13);
    assert.equal(staleDiscards.malformed, malformed.length);
    assert.deepEqual(staleDiscards.counts, [
        { lane: "graph", phase: "apply", code: "non_tail_span_inserted", level: "INFO", count: 1 },
        { lane: "graph", phase: "scheduler_completion_recheck", code: "stale_span_revision", level: "WARN", count: 1 },
        { lane: "notes", phase: "apply", code: "non_tail_span_inserted", level: "INFO", count: 10 },
        { lane: "notes", phase: "before_prompt", code: "covered_span_count_mismatch", level: "INFO", count: 1 },
    ]);
    // Nearest rank over -5, 0, 500, 1000, 2000, 3000, 4000, 6000, 8000, 9000.
    assert.deepEqual(staleDiscards.lateByArrivalMs, { count: 10, min: -5, median: 2000, p90: 8000, max: 9000,
        atOrBelow: { ms0: 2, ms1000: 4, ms2000: 5, ms3000: 6, ms4000: 7, ms6000: 8, ms8000: 9 } });
    assert.deepEqual([staleDiscards.lateBySpeechMs.count, staleDiscards.lateBySpeechMs.min, staleDiscards.lateBySpeechMs.max], [10, 2995, 12000]);
    assert.doesNotMatch(JSON.stringify({ staleDiscards, problems }), /CANARY|synthetic_new_code/);
});

const unmeasured = { count: 0, min: null, median: null, p90: null, max: null, atOrBelow: null };

test("a log with no discards reports its statistics as not measured", (t) => {
    const { staleDiscards } = scan(t, [line("synthetic heartbeat")]);
    assert.deepEqual(staleDiscards, { lines: 0, malformed: 0, counts: [], lateByArrivalMs: unmeasured, lateBySpeechMs: unmeasured });
});

const runtime = (notes, graph) => [{ kind: "sample", phase: "live", stage: "post-stop+120s", runtime: { notes, graph } }];
const lane = (jobs, repairs, discarded, byCode) => ({ jobs_started: jobs, repair_jobs_started: repairs,
    stale_discards: discarded, stale_discards_by_code: byCode });

test("summary: staleness per lane from the runtime, with the log's counts", (t) => {
    const notes = lane(40, 6, 6, { non_tail_span_inserted: 4, stale_span_revision: 1, covered_span_count_mismatch: 2, missing_current_span: 1 });
    const summary = summarize(t, runtime(notes, lane(30, 0, 0, {})), scan(t, discards));
    const { staleness } = summary;
    assert.equal(staleness.runtimeFrom, "post-stop+120s");
    assert.deepEqual(staleness.notes, { jobsStarted: 40, repairJobsStarted: 6, staleDiscards: 6, generatedTwicePercent: 15,
        beforePromptDiscards: 1, loggedDiscards: 11, discardsByCode: notes.stale_discards_by_code,
        codeSharePercent: { non_tail_span_inserted: 50, stale_span_revision: 12.5, covered_span_count_mismatch: 25 } });
    assert.equal(staleness.graph.generatedTwicePercent, 0);
    assert.equal(staleness.graph.loggedDiscards, 2);
    // No discards counted: there is nothing to take a share of.
    assert.deepEqual(staleness.graph.codeSharePercent, { non_tail_span_inserted: null, stale_span_revision: null, covered_span_count_mismatch: null });
    assert.equal(staleness.log.lines, 13);
    assert.equal(staleness.log.lateByArrivalMs.p90, 8000);
});

test("summary: an empty or unread run has no staleness rate", (t) => {
    const empty = summarize(t, runtime(lane(0, 0, 0, {}), lane(0, 0, 0, {})), scan(t, [line("synthetic heartbeat")]));
    assert.equal(empty.staleness.notes.generatedTwicePercent, null);
    assert.equal(empty.staleness.notes.codeSharePercent.non_tail_span_inserted, null);
    assert.equal(empty.staleness.log.lateByArrivalMs.median, null);
    // Without INFO lines the handled discards cannot be in the log at all.
    const quiet = summarize(t, [], scan(t, [line("synthetic warning", "WARN")]));
    assert.equal(quiet.staleness.log, null);
    assert.equal(quiet.staleness.runtimeFrom, null);
    for (const name of ["notes", "graph"]) {
        assert.deepEqual(quiet.staleness[name], { jobsStarted: null, repairJobsStarted: null, staleDiscards: null,
            generatedTwicePercent: null, beforePromptDiscards: null, loggedDiscards: null, discardsByCode: null,
            codeSharePercent: { non_tail_span_inserted: null, stale_span_revision: null, covered_span_count_mismatch: null } });
    }
});

// ── Projection coverage latency ────────────────────────────────────────────
const latency = (lane, newest, oldest, covered, extra = "") => line(
    `projection.coverage_latency lane=${lane} newest_final_age_ms=${newest} oldest_final_age_ms=${oldest} covered_count=${covered}${extra}`);
// Nearest rank over 100..1000 in steps of 100, given out of order.
const notesLines = [500, 100, 900, 300, 700, 200, 1000, 400, 800, 600].map((ms) => latency("notes", ms, ms * 10, 2));

test("the log scan reports coverage latency per lane and per key", (t) => {
    const { coverageLatency } = scan(t, [...notesLines, latency("graph", 0, 50, 7)]);
    assert.equal(coverageLatency.malformed, 0);
    assert.equal(coverageLatency.notes.lines, 10);
    assert.deepEqual(coverageLatency.notes.keys, {
        covered_count: { count: 10, min: 2, median: 2, p90: 2, max: 2 },
        newest_final_age_ms: { count: 10, min: 100, median: 500, p90: 900, max: 1000 },
        oldest_final_age_ms: { count: 10, min: 1000, median: 5000, p90: 9000, max: 10000 },
    });
    assert.deepEqual(coverageLatency.graph, { lines: 1, keys: {
        covered_count: { count: 1, min: 7, median: 7, p90: 7, max: 7 },
        newest_final_age_ms: { count: 1, min: 0, median: 0, p90: 0, max: 0 },
        oldest_final_age_ms: { count: 1, min: 50, median: 50, p90: 50, max: 50 },
    } });
});

test("a coverage latency key the kit has never seen is reported under its name", (t) => {
    const { coverageLatency } = scan(t, [latency("graph", 1, 2, 3, " queued_ms=40"), latency("graph", 1, 2, 3),
        line("projection.coverage_latency lane=graph constructor=5")]);
    assert.equal(coverageLatency.malformed, 0);
    assert.equal(coverageLatency.graph.lines, 3);
    assert.deepEqual(coverageLatency.graph.keys.queued_ms, { count: 1, min: 40, median: 40, p90: 40, max: 40 });
    assert.equal(coverageLatency.graph.keys.constructor.max, 5);
    assert.equal(coverageLatency.graph.keys.covered_count.count, 2);
    assert.equal(coverageLatency.notes, null);
});

test("a malformed coverage latency line is a count and nothing else", (t) => {
    const bad = [
        latency("notes", 1, 2, 3, " note=synthetic-private-CANARY"),
        latency("notes", 1, 2, 3, " synthetic_private_CANARY"),
        latency("notes", -1, 2, 3),
        latency("notes", "1.5", 2, 3),
        latency("notes", 1, 2, 3, " covered_count=4"),
        latency("notes", 1, 2, 3, " lane=4"),
        latency("notes", 1, 2, 3, " CANARY=4"),
        latency("other", 1, 2, 3),
        line("projection.coverage_latency newest_final_age_ms=1 lane=notes"),
    ];
    const { coverageLatency } = scan(t, bad);
    assert.deepEqual(coverageLatency, { malformed: bad.length, notes: null, graph: null });
    const mixed = scan(t, [...bad, latency("notes", 8, 9, 1)]).coverageLatency;
    assert.deepEqual([mixed.malformed, mixed.notes.lines, mixed.notes.keys.newest_final_age_ms.max], [bad.length, 1, 8]);
    assert.doesNotMatch(JSON.stringify(mixed), /CANARY/);
});

test("without a coverage latency line the reading is null, not zero", (t) => {
    // The marker inside another message is not the app's line.
    const scanned = scan(t, [line("synthetic heartbeat"), line("quoted: projection.coverage_latency lane=notes covered_count=1")]);
    assert.equal(scanned.coverageLatency, null);
    assert.equal(summarize(t, [], scanned).coverageLatency, null);
    assert.equal(summarize(t, [], null).coverageLatency, null);
});

test("summary: the live launch's coverage latency, never graded", (t) => {
    const metrics = [{ kind: "sample", phase: "live", stage: "post-stop+120s" }];
    const without = summarize(t, metrics, scan(t, [line("synthetic heartbeat")]));
    const slow = scan(t, [latency("notes", 999999999, 999999999, 0), line("projection.coverage_latency lane=graph x")]);
    const summary = summarize(t, metrics, slow);
    assert.deepEqual(summary.coverageLatency, slow.coverageLatency);
    assert.equal(summary.coverageLatency.notes.keys.newest_final_age_ms.max, 999999999);
    assert.equal(summary.coverageLatency.malformed, 1);
    const results = (s) => Object.entries(s.checks).map(([key, check]) => [key, check.result]);
    assert.deepEqual(results(summary), results(without));
});

// ── Drift from the product source ──────────────────────────────────────────
const projections = text("../src-tauri/src/projections.rs");
const scheduler = text("../src-tauri/src/projection_scheduler.rs");
const quoted = (source) => [...source.matchAll(/=> "([a-z_]+)"/g)].map((m) => m[1]);
const body = (source, start) => source.slice(source.indexOf(start), source.indexOf("\n}\n", source.indexOf(start)));

test("the kit's staleness codes and phases are the source's", () => {
    const kit = [...scanner.match(/const STALENESS_CODES = \[\n([\s\S]*?)\n\];/)[1].matchAll(/"([a-z_]+)"/g)].map((m) => m[1]);
    const source = quoted(body(projections, "impl ProjectionBasisStaleness {"));
    assert.equal(source.length, 12);
    assert.deepEqual([...kit].sort(), [...source].sort());
    const phases = scanner.match(/phase=\(([a-z_|]+)\)/)[1].split("|");
    assert.deepEqual(phases.sort(), quoted(body(scheduler, "impl StaleDiscardPhase {")).sort());
});

test("the product's discard line formats are counted, not malformed", (t) => {
    const formats = [...scheduler.matchAll(/"(Projection stale discard lane=\{lane\} [^"]*)"/g)].map((m) => m[1]);
    assert.equal(formats.length, 2);
    const filled = formats.map((format) => {
        const code = format.includes("late_by_arrival_ms") ? "non_tail_span_inserted" : "stale_span_revision";
        return line(format.replace("{lane}", "notes").replace("{phase}", "apply").replace("{code}", code).replaceAll("{}", "7"));
    });
    const { staleDiscards } = scan(t, filled);
    assert.deepEqual([staleDiscards.lines, staleDiscards.malformed, staleDiscards.lateByArrivalMs.count], [2, 0, 1]);
});

test("the product's capture and pipeline lines are the ones counted", (t) => {
    const sources = text("../src-tauri/src/audio/capture.rs") + text("../src-tauri/src/audio/pipeline.rs");
    const lines = ["Committed a capture of", "Receiving audio buffers", "Recoverable stream error", "Audio stream ended",
        "AudioPipeline: starting processing loop", "AudioPipeline: created a resampler"].map((needle) => {
        const found = sources.match(new RegExp(`"([^"\\n]*${needle}[^"\\n]*)"`));
        assert.ok(found, needle);
        return line(found[1].replaceAll(/\{[^}]*\}/g, "1"));
    });
    assert.deepEqual(scan(t, lines).captureFlow, Object.fromEntries(Object.keys(flowZero).map((key) => [key, 1])));
});
