import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runbook = readFileSync(new URL("../docs/ops/real-session-runbook.md", import.meta.url), "utf8").replaceAll("\r\n", "\n");
const driver = runbook.match(/<!-- kit: session\.e2e\.ts -->\n```ts\n([\s\S]*?)\n```\n/)[1];
const player = driver.slice(driver.indexOf("let player: ChildProcess"), driver.indexOf("\ninterface Cluster "));
const close = driver.slice(driver.indexOf("function closeAppNormally()"), driver.indexOf("\nasync function waitFor"));
const wait = driver.slice(driver.indexOf("async function waitFor("), driver.indexOf("\nasync function shellReady"));
const scanner = runbook.match(/<!-- kit: logscan\.ts -->\n```ts\n([\s\S]*?)\n```\n/)[1];

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-lifecycle-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function runScript(t, source, args = [], runtime = "bun") {
    const file = join(dirFor(t), "test.ts");
    writeFileSync(file, source);
    const output = spawnSync(runtime, [file, ...args], { encoding: "utf8", timeout: 20000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}

for (const specific of [false, true]) {
    test(`immediate player exit fails the ${specific ? "targeted" : "default"} route`, (t) => {
        const result = runScript(t, `
import { spawn as launch, type ChildProcess } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { join } from "node:path";
const RUN = "fixture";
const required = (name) => name;
let launched;
function spawn(command, args, options) {
    launched = {command, args, options};
    return launch(process.execPath, ["-e", "process.exit(17)"], {stdio: "ignore"});
}
const rows = [];
function record(kind, data) { rows.push({kind, ...data}); }
${player}
specificPlayer = ${specific};
// Execute production route selection with a harmless spawned child.
playerStopPath = "fixture-stop";
startPlayer();
let failure = null;
try { await playerPause(3000); } catch (e) { failure = e.message; }
const stop = await stopPlayer();
console.log(JSON.stringify({failure, stop, rows, launched}));
`);
        assert.equal(result.launched.command, specific ? "RS_PYTHON" : "ffplay");
        assert.equal(result.launched.args.includes("play"), specific);
        assert.equal(result.failure, "player_exited_early");
        assert.deepEqual(result.stop, { result: "exited_early", exitCode: 17, signal: null });
        assert.deepEqual(result.rows, [
            { kind: "failure", condition: "player_exited_early" },
            { kind: "playerExit", early: true, exitCode: 17, signal: null, specific },
        ]);
    });
}

// Exercise each selected stop path with a real, harmless child. The targeted
// fixture watches its private stop file; the default fixture accepts a kill.
for (const specific of [false, true]) {
    test(`planned player stop: ${specific ? "targeted" : "default"}`, (t) => {
        const result = runScript(t, `
import { spawn as launch, type ChildProcess } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { join } from "node:path";
const RUN = "fixture";
const required = (name) => name;
const rows = [];
function record(kind, data) { rows.push({kind, ...data}); }
function spawn() {
    const code = ${specific}
        ? "const fs=require('node:fs'); const timer=setInterval(()=>{if(fs.existsSync(process.argv[1])){clearInterval(timer);process.exit(0)}},20)"
        : "setInterval(()=>{},100)";
    return launch(process.execPath, ["-e", code, playerStopPath], {stdio:"ignore"});
}
${player}
specificPlayer = ${specific};
playerStopPath = join(import.meta.dir, "stop");
startPlayer();
await delay(100);
const stop = await stopPlayer();
console.log(JSON.stringify({stop, rows}));
`);
        assert.equal(result.stop.result, "stopped");
        assert.equal(result.rows.length, 1);
        assert.equal(result.rows[0].kind, "playerExit");
        assert.equal(result.rows[0].early, false);
        assert.equal(result.rows[0].specific, specific);
    });
}

for (const [name, runtime] of [["Node", process.execPath], ["Bun", "bun"]]) {
    test(`failed spawn is not an exit under ${name}`, (t) => {
        const result = runScript(t, `
import { spawn, type ChildProcess } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { join } from "node:path";
const RUN = "fixture";
const required = (name) => name;
const rows = [];
function record(kind, data) { rows.push({kind, ...data}); }
${player}
watchPlayer(spawn(join(import.meta.dirname, "absent-executable"), [], {stdio:"ignore"}));
let failure = null;
try { await playerPause(3000); } catch(e) { failure = e.message; }
const stop = await stopPlayer();
console.log(JSON.stringify({failure, stop, rows}));
`, [], runtime);
        assert.equal(result.failure, "player_spawn_failed");
        assert.deepEqual(result.stop, { result: "spawn_failed", exitCode: null, signal: null });
        assert.deepEqual(result.rows, [
            {kind: "failure", condition: "player_spawn_failed"},
            {kind: "playerError", condition: "player_process_error", specific: false},
        ]);
    });
}

test("waitFor rejects a dead player even if the predicate is ready", (t) => {
    const result = runScript(t, `
import { spawn, type ChildProcess } from "node:child_process";
import { writeFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
const rows = [];
function record(kind, data) { rows.push({kind, ...data}); }
${player}
${wait}
watchPlayer(spawn(process.execPath, ["-e", "process.exit(0)"], {stdio:"ignore"}));
while (!playerFailure) await delay(10);
let failure = null;
let calls = 0;
try { await waitFor(async () => { calls++; return true; }, 1000); } catch(e) { failure = e.message; }
console.log(JSON.stringify({failure, calls}));
`);
    assert.equal(result.failure, "player_exited_early");
    assert.equal(result.calls, 0);
});

test("live flow guards sampling and Stop before marking planned stop", () => {
    const capture = driver.slice(driver.indexOf("while (Date.now() - startAt < CAPTURE_MIN"), driver.indexOf("// Stop: pass needs"));
    assert.match(capture, /record\("sample", \{ stage: "live"[\s\S]*?assertPlayerAlive\(\);/);
    assert.match(capture, /await playerPause\(SAMPLE_S \* 1000\);/);
    const stop = driver.slice(driver.indexOf("// Stop: pass needs"), driver.indexOf("const toReady ="));
    assert.match(stop, /const stop = await \$\('button\[aria-label="Stop"\]'\);\s+assertPlayerAlive\(\);\s+const stopAt = Date.now\(\);\s+await stop.click\(\);\s+stopClicked = true;\s+assertPlayerAlive\(\);\s+plannedPlayerStop = true;/);
    // Playback is under way, or the phase has failed, before Start is looked for.
    assert.match(driver, /const playbackAt = await startPlayback\(\);\s+const start = await \$\('button\[aria-label="Start"\]'\);/);
    assert.match(driver, /startClicked = true;\s+await start.click\(\);/);
    assert.match(driver, /const toReady = await waitFor\([\s\S]*?captureReady = toReady !== null;/);
    assert.match(driver, /record\("playerStop", await stopPlayer\(\)\);[\s\S]*?record\("done"\);/);
});

test("after hook stops the player, tries capture recovery, and always records app close", () => {
    const start = driver.indexOf("  after(async () => {");
    const hook = driver.slice(start, driver.indexOf('  if (PHASE === "live") {', start));
    assert.match(hook, /try \{ record\("playerStop", await stopPlayer\(\)\); \}/);
    assert.match(hook, /finally \{[\s\S]*?captureStoppedBeforeClose = await stopCaptureBeforeClose\(\);[\s\S]*?record\("appClose", \{ \.\.\.closeAppNormally\(\), captureStoppedBeforeClose \}\);/);
});

for (const scenario of ["not_started", "already_ready", "stop_retry", "failed_stop", "already_clicked", "pending_start"]) {
    test(`failed capture cleanup: ${scenario}`, (t) => {
        const result = runScript(t, `
import { type ChildProcess } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
const scenario = "${scenario}";
let clicks = 0;
let lookups = 0;
let probes = 0;
async function $(selector) {
    if (selector !== 'button[aria-label="Stop"]') throw Error("unexpected control");
    lookups++;
    return {
        // A pending Start shows no Stop control for the first two looks.
        isExisting: async () => scenario !== "pending_start" || lookups > 2,
        isEnabled: async () => true,
        click: async () => { clicks++; if (scenario === "failed_stop" || (scenario !== "pending_start" && clicks === 1)) throw Error("fixture"); },
    };
}
const browser = {execute: async () => {
    probes++;
    // While a Start is pending the strip already reads Ready, but the control is busy.
    if (scenario === "pending_start") return {liveState: "ready", controlIdle: clicks >= 1};
    return {liveState: scenario === "stop_retry" && clicks >= 2 ? "ready" : "live", controlIdle: true};
}};
${player}
startClicked = scenario !== "not_started";
stopClicked = scenario === "already_clicked";
captureReady = scenario === "already_ready";
playerFailure = "player_exited_early";
const stopped = await stopCaptureBeforeClose(["stop_retry", "pending_start"].includes(scenario) ? 3000 : 20);
console.log(JSON.stringify({stopped, clicks, lookups, probes}));
`);
        assert.equal(result.stopped, {not_started: null, already_ready: true, stop_retry: true, failed_stop: false, already_clicked: false, pending_start: true}[scenario]);
        if (scenario === "pending_start") {
            // Ready with a busy control is not "stopped": it keeps looking, clicks Stop once it exists, then succeeds.
            assert.equal(result.clicks, 1);
            assert.equal(result.lookups, 3);
            assert.equal(result.probes, 3);
            return;
        }
        if (scenario === "stop_retry") {
            assert.equal(result.clicks, 2);
            assert.equal(result.probes, 2);
        } else if (scenario === "not_started" || scenario === "already_ready") {
            assert.deepEqual(result, {stopped: scenario === "not_started" ? null : true, clicks: 0, lookups: 0, probes: 0});
        } else if (scenario === "already_clicked") {
            assert.equal(result.clicks, 0);
            assert.ok(result.probes > 0);
        } else {
            assert.ok(result.clicks > 0);
            assert.ok(result.probes > 0);
        }
    });
}

// Execute the exact PowerShell decision logic against a synthetic process
// object. No real process is queried, closed or killed by this test.
const powershellAvailable = spawnSync("powershell", ["-NoProfile", "-Command", "exit 0"]).status === 0;
for (const scenario of ["self_exit", "timeout", "unconfirmed", "not_accepted_exit", "not_accepted_timeout", "none", "not_unique"]) {
    test(`close attribution: ${scenario}`, { skip: !powershellAvailable }, (t) => {
        const result = runScript(t, `
import { spawnSync as run } from "node:child_process";
const fake = \`
$env:RS_APP = 'fixture'
function Get-CimInstance {
  if ('${scenario}' -eq 'none') { return }
  @{ExecutablePath='fixture';ProcessId=1}
  if ('${scenario}' -eq 'not_unique') { @{ExecutablePath='fixture';ProcessId=2} }
}
function Get-Process {
  if ('${scenario}' -in 'none','not_unique') { throw 'unexpected process lookup' }
  $p = [PSCustomObject]@{Handle=1;HasExited=$false;ExitCode=23;Waited=$false}
  $p | Add-Member ScriptMethod CloseMainWindow { return ('${scenario}' -notlike 'not_accepted*') }
  $p | Add-Member ScriptMethod WaitForExit {
    param($ms)
    if ($ms -eq 30000) { $this.Waited = $true }
    if ('${scenario}' -in 'self_exit','not_accepted_exit' -or ($ms -eq 15000 -and '${scenario}' -in 'timeout','not_accepted_timeout')) { $this.HasExited = $true; return $true }
    return $false
  }
  $p | Add-Member ScriptMethod Kill { if (-not $this.Waited -or '${scenario}' -eq 'unconfirmed') { throw 'fixture' } }
  return $p
}
\`;
function spawnSync(cmd, args, opts) { return run(cmd, [...args.slice(0,-1), fake + args.at(-1)], opts); }
${close}
console.log(JSON.stringify(closeAppNormally()));
`);
        if (["none", "not_unique"].includes(scenario)) {
            assert.deepEqual(result, { result: scenario, closeRequested: null, elapsedMs: null, exitCode: null,
                exitedOnOwnWithinWait: null, forceRequested: null, endedBy: "unknown",
                processGoneBeforeWdioTeardown: scenario === "none" ? true : null,
                wdioTeardownEnded: scenario === "none" ? false : null });
            return;
        }
        // A request that is not accepted still gets the 30 s wait. Preserve
        // the original grader input for an exit inside that wait.
        const own = ["self_exit", "not_accepted_exit"].includes(scenario);
        const killed = ["timeout", "not_accepted_timeout"].includes(scenario);
        assert.equal(result.result, own ? "graceful" : "timeout");
        assert.equal(result.exitedOnOwnWithinWait, own);
        assert.equal(result.endedBy, own ? "app" : killed ? "kit" : "unknown");
        assert.equal(result.forceRequested, !own);
        assert.equal(result.exitCode, scenario === "unconfirmed" ? null : 23);
        assert.equal(result.wdioTeardownEnded, scenario === "unconfirmed" ? null : false);
        assert.equal(result.processGoneBeforeWdioTeardown, scenario !== "unconfirmed");
        assert.equal(result.elapsedMs === null, scenario === "unconfirmed");
        assert.equal(result.closeRequested, !scenario.startsWith("not_accepted"));
    });
}

test("close observation outer timeout preserves unknown fields", (t) => {
    const result = runScript(t, `
let timeout;
function spawnSync(cmd, args, opts) {
    timeout = opts.timeout;
    return {status: null, stdout: "", error: {code: "ETIMEDOUT"}};
}
${close}
const observed = closeAppNormally();
console.log(JSON.stringify({timeout, close: observed}));
`);
    assert.equal(result.timeout, 60000);
    assert.deepEqual(result.close, {result: "error", closeRequested: null, elapsedMs: null, exitCode: null,
        exitedOnOwnWithinWait: null, forceRequested: null, endedBy: "unknown",
        processGoneBeforeWdioTeardown: null, wdioTeardownEnded: null});
});

test("each phase scanner counts only the three closed shutdown INFO templates", (t) => {
    const dir = dirFor(t);
    const log = join(dir, "fixture.log");
    const timestamp = "2026-01-01 00:00:00.000";
    const prefix = `[${timestamp} INFO  fixture]`;
    const line = (msg) => `${prefix} ${msg}`;
    const result = [];
    for (const phase of ["live", "relaunch"]) {
        writeFileSync(log, [
            line("Graceful shutdown: begin"),
            line("Graceful shutdown: transcript writer flushed=true"),
            line("Graceful shutdown: transcript writer flushed=false"),
            line("Graceful shutdown: transcript writer flushed=synthetic-private-CANARY"),
            line("Graceful shutdown: begin extra"),
            `[${timestamp} DEBUG fixture] Graceful shutdown: begin`,
            ...(phase === "live" ? [line("Window close intercepted while capturing — hiding to tray (capture continues in the background)")] : []),
        ].join("\n"));
        result.push(runScript(t, scanner, [log, String(new Date(timestamp.replace(" ", "T")).getTime())]));
    }
    assert.deepEqual(result.map((r) => r.closeInfoCounts), [
        { window_close_intercepted: 1, shutdown_begin: 1, transcript_writer_flush: 2 },
        { window_close_intercepted: 0, shutdown_begin: 1, transcript_writer_flush: 2 },
    ]);
    assert.doesNotMatch(JSON.stringify(result), /synthetic-private-CANARY/);
});
test("summary lifecycle reducer preserves early exit and explicit phase attribution", (t) => {
    const dir = dirFor(t);
    const reducer = runbook.match(/bun -e '\n([\s\S]*?)\n    ' "\$RUNW\\evidence" \|\| \{ note "LIFECYCLE EVIDENCE FAILED"/)[1];
    // Strip any earlier bun -e block caught by the search.
    const code = reducer.slice(reducer.lastIndexOf('      const fs = require("node:fs");'));
    const records = [
        { phase: "live", kind: "failure", condition: "player_exited_early" },
        { phase: "live", kind: "playerExit", early: true, exitCode: 17, signal: null, specific: true },
        { phase: "live", kind: "playerError", condition: "player_process_error", specific: true },
        { phase: "live", kind: "appClose", result: "timeout", elapsedMs: 31000, closeRequested: true,
            exitedOnOwnWithinWait: false, forceRequested: true, processGoneBeforeWdioTeardown: true,
            wdioTeardownEnded: false, endedBy: "kit", captureStoppedBeforeClose: false, exitCode: 1 },
    ];
    writeFileSync(join(dir, "metrics.jsonl"), records.map(JSON.stringify).join("\n"));
    writeFileSync(join(dir, "phases.jsonl"), JSON.stringify({ phase: "live", app_close: "none" }));
    const file = join(dir, "run.json");
    writeFileSync(file, JSON.stringify({ wdio_live: 1, wdio_relaunch: null }));
    const output = spawnSync("bun", ["-e", code, dir], { encoding: "utf8" });
    assert.equal(output.status, 0, output.stderr);
    const result = JSON.parse(readFileSync(file, "utf8"));
    assert.equal(result.player[0].condition, "player_exited_early");
    assert.equal(result.player[1].exitCode, 17);
    assert.equal(result.player[2].kind, "playerError");
    assert.deepEqual(result.phase_closes[0], { phase: "live", phaseRan: true, result: "timeout",
        elapsedMs: 31000, closeRequested: true, exitedOnOwnWithinWait: false, forceRequested: true,
        processGoneBeforeWdioTeardown: true, wdioTeardownEnded: false, endedBy: "kit", captureStoppedBeforeClose: false, exitCode: 1, cleanup: "none" });
    assert.equal(result.phase_closes[1].phaseRan, false);
    assert.equal(result.phase_closes[1].wdioTeardownEnded, null);
    assert.equal(result.phase_closes[1].processGoneBeforeWdioTeardown, null);
    for (const cleanup of ["graceful", "forced", "still_running"]) {
        writeFileSync(join(dir, "metrics.jsonl"), "");
        writeFileSync(join(dir, "phases.jsonl"), JSON.stringify({ phase: "live", app_close: cleanup }));
        writeFileSync(file, JSON.stringify({ wdio_live: 0, wdio_relaunch: null }));
        const rerun = spawnSync("bun", ["-e", code, dir], { encoding: "utf8" });
        assert.equal(rerun.status, 0, rerun.stderr);
        const live = JSON.parse(readFileSync(file, "utf8")).phase_closes[0];
        // The app outlived WebdriverIO: teardown did not end it, and it was not gone before.
        assert.equal(live.wdioTeardownEnded, false);
        assert.equal(live.processGoneBeforeWdioTeardown, false);
        assert.equal(live.result, null);
        assert.equal(live.endedBy, cleanup === "forced" ? "kit" : "unknown");
    }
    assert.equal(result.phase_closes[1].endedBy, "unknown");
    assert.equal(result.phase_closes[1].elapsedMs, null);
});
