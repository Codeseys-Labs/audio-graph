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
const scanner = runbook.match(/<!-- kit: logscan\.ts -->\n```ts\n([\s\S]*?)\n```\n/)[1];

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-lifecycle-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function runScript(t, source, args = []) {
    const file = join(dirFor(t), "test.ts");
    writeFileSync(file, source);
    const output = spawnSync("bun", [file, ...args], { encoding: "utf8", timeout: 20000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}

for (const specific of [false, true]) {
    test(`immediate player exit fails the ${specific ? "targeted" : "default"} route`, (t) => {
        const result = runScript(t, `
import { spawn as launch, type ChildProcess } from "node:child_process";
import { writeFileSync } from "node:fs";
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

// Execute the exact PowerShell decision logic against a synthetic process
// object. No real process is queried, closed or killed by this test.
const powershellAvailable = spawnSync("powershell", ["-NoProfile", "-Command", "exit 0"]).status === 0;
for (const scenario of ["self_exit", "timeout", "unconfirmed", "not_accepted_exit", "not_accepted_timeout"]) {
    test(`close attribution: ${scenario}`, { skip: !powershellAvailable }, (t) => {
        const result = runScript(t, `
import { spawnSync as run } from "node:child_process";
const fake = \`
$env:RS_APP = 'fixture'
function Get-CimInstance { @{ExecutablePath='fixture';ProcessId=1} }
function Get-Process {
  $p = [PSCustomObject]@{Handle=1;HasExited=$false}
  $p | Add-Member ScriptMethod CloseMainWindow { return ('${scenario}' -notlike 'not_accepted*') }
  $p | Add-Member ScriptMethod WaitForExit {
    param($ms)
    if ('${scenario}' -in 'self_exit','not_accepted_exit' -or ($ms -eq 15000 -and '${scenario}' -in 'timeout','not_accepted_timeout')) { $this.HasExited = $true; return $true }
    return $false
  }
  $p | Add-Member ScriptMethod Kill { if ('${scenario}' -eq 'unconfirmed') { throw 'fixture' } }
  return $p
}
\`;
function spawnSync(cmd, args, opts) { return run(cmd, [...args.slice(0,-1), fake + args.at(-1)], opts); }
${close}
console.log(JSON.stringify(closeAppNormally()));
`);
        // A request that is not accepted still gets the 30 s wait: an exit inside
        // it is the app's own (and is not called graceful), and only a real
        // timeout leads to the kit's kill.
        const own = ["self_exit", "not_accepted_exit"].includes(scenario);
        const killed = ["timeout", "not_accepted_timeout"].includes(scenario);
        assert.equal(result.result, { self_exit: "graceful", not_accepted_exit: "exited_without_close_request" }[scenario] ?? "timeout");
        assert.equal(result.exitedOnOwnWithinWait, own);
        assert.equal(result.endedBy, own ? "app" : killed ? "kit" : "unknown");
        assert.equal(result.forceRequested, killed);
        assert.equal(result.wdioTeardownEnded, scenario === "unconfirmed" ? null : false);
        assert.equal(result.processGoneBeforeWdioTeardown, scenario !== "unconfirmed");
        assert.equal(result.elapsedMs === null, scenario === "unconfirmed");
        assert.equal(result.closeRequested, !scenario.startsWith("not_accepted"));
    });
}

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
        { phase: "live", kind: "appClose", result: "timeout", elapsedMs: 31000, closeRequested: true,
            exitedOnOwnWithinWait: false, forceRequested: true, processGoneBeforeWdioTeardown: true,
            wdioTeardownEnded: false, endedBy: "kit" },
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
    assert.deepEqual(result.phase_closes[0], { phase: "live", attempted: true, result: "timeout",
        elapsedMs: 31000, closeRequested: true, exitedOnOwnWithinWait: false, forceRequested: true,
        processGoneBeforeWdioTeardown: true, wdioTeardownEnded: false, endedBy: "kit", cleanup: "none" });
    assert.equal(result.phase_closes[1].attempted, false);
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
