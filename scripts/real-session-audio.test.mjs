import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const runbook = readFileSync(new URL("../docs/ops/real-session-runbook.md", import.meta.url), "utf8").replaceAll("\r\n", "\n");
const [, audio] = runbook.match(/<!-- kit: audio\.py -->\n`{3}python\n([\s\S]*?)\n`{3}\n/);
const fixture = fileURLToPath(new URL("./fixtures/real-session-audio.py", import.meta.url));
const python = ["python3", "python", "py"].find((cmd) =>
    spawnSync(cmd, ["-I", "-S", "-c", "import sys; sys.exit(sys.version_info < (3, 10))"]).status === 0);
const options = { skip: python ? false : "Python 3.10+ unavailable" };

function extracted(t) {
    const dir = mkdtempSync(join(tmpdir(), "audio-graph-endpoint-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    writeFileSync(join(dir, "audio.py"), audio);
    return dir;
}

function args(dir, scenario) {
    // Isolated mode without site packages. The fixture installs the only
    // device modules the extracted helper can import.
    return ["-I", "-S", "-B", fixture, join(dir, "audio.py"), JSON.stringify(scenario)];
}

function run(t, scenario) {
    const res = spawnSync(python, args(extracted(t), scenario), { encoding: "utf8", timeout: 10000 });
    assert.equal(res.status, 0, res.error?.message ?? res.stderr);
    return JSON.parse(res.stdout);
}

for (const [name, match, reason, changes = []] of [
    ["zero matches", "absent", "endpoint_match_not_unique"],
    ["several matches", "fixture", "endpoint_match_not_unique"],
    ["default fragment", "def;ault", "selected_endpoint_is_default"],
    ["empty value", "", "invalid_endpoint_match"],
    ["trailing separator", "selected;", "invalid_endpoint_match"],
    ["all fragments", "LECT;fix", null],
    ["exact match", "=Fixture Selected", null],
    ["exact near-miss", "=fixture select", "endpoint_match_not_unique"],
    ["exact default", "=fixture default", "selected_endpoint_is_default"],
    ["exact duplicate", "=fixture selected", "endpoint_match_not_unique", ["duplicate-name"]],
    ["empty exact name", "= ", "invalid_endpoint_match"],
    ["SoundCard render id near-miss", "selected", "soundcard_endpoint_missing", ["render-id"]],
    ["SoundCard loopback id near-miss", "selected", "soundcard_endpoint_missing", ["loopback-id"]],
    ["matching id without loopback", "selected", "soundcard_endpoint_missing", ["non-loopback"]],
]) {
    test("endpoint selection: " + name, options, (t) => {
        const { rows: [row], writes } = run(t, { match, changes });
        assert.deepEqual(row, reason ? { code: 3, result: { ok: false, reason } } : { code: 0, result: { ok: true, specific: true } });
        assert.deepEqual(writes, [[], [], []]);
    });
}

const volumeCycle = [["volume", 0.05], ["mute", 1], ["volume", 0.8], ["mute", 0]];

test("unset selects, lowers, checks and restores the default", options, (t) => {
    const { rows, writes } = run(t, { steps: ["snapshot", "lower", "same", "restore"] });
    assert.deepEqual(rows.map((r) => [r.code, r.result.ok]), Array(4).fill([0, true]));
    assert.equal(rows[0].result.specific, false);
    assert.equal(rows[1].result.default_state_unchanged, false);
    assert.equal(rows[2].result.default_id_unchanged, true);
    assert.equal(rows[3].result.default_state_unchanged, true);
    assert.deepEqual(writes, [volumeCycle, [], []]);
});

test("unset refuses to lower a replaced default and restores the original", options, (t) => {
    const { rows, writes } = run(t, { steps: ["snapshot", "switch", "same", "lower", "restore"] });
    assert.deepEqual(rows.map((r) => r.code), [0, 4, 4, 0]);
    assert.deepEqual(writes, [volumeCycle.slice(2), [], []]);
});

for (const change of ["switch", "unavailable", "stuck"]) {
    test("selected restore and default guard: " + change, options, (t) => {
        const { writes, rows } = run(t, { match: "selected", steps: ["snapshot", "lower", change, "restore"] });
        const { code, result } = rows.at(-1);
        assert.deepEqual(writes, [[], volumeCycle, []]);
        assert.equal(code, change === "stuck" ? 2 : 0);
        assert.equal(result.ok, change !== "stuck");
        assert.equal(result.default_state_unchanged, { switch: false, unavailable: null, stuck: true }[change]);
    });
}

test("monitor fails at its maximum lifetime with an open owner pipe", options, (t) => {
    const scenario = { match: "selected", steps: ["snapshot", "deadline"] };
    const { rows } = run(t, scenario);
    assert.deepEqual(rows.at(-1), { code: 4, result: { ok: false, reason: "monitor_lifetime_ended" } });
    const blocked = spawnSync(python, args(extracted(t), { ...scenario, blocked: true }), { timeout: 6000 });
    assert.equal(blocked.status, 4, blocked.error?.message ?? blocked.stderr.toString());
});

async function until(predicate) {
    for (let i = 0; i < 200; i++) {
        if (predicate()) return;
        await delay(25);
    }
    assert.fail("fixture process exceeded deadline");
}

for (const watch of ["monitor", "play"]) {
    test(watch + " stops when its owner dies", options, async (t) => {
        const dir = extracted(t);
        const result = join(dir, "result");
        // Detach from the Windows owner's job so its own teardown cannot
        // make a broken owner-pipe guard look successful. The helper holds
        // stdout open until it actually exits, including on POSIX.
        const ownerScript = "const child = require('node:child_process').spawn(process.argv[1], JSON.parse(process.argv[2]), " +
            "{detached:true, windowsHide:true, stdio:['pipe', 1, 'inherit']}); process.send(child.pid);";
        const owner = spawn(process.execPath, ["-e", ownerScript, python, JSON.stringify(args(dir, {
            match: "selected", steps: ["snapshot"], watch,
        }))], { stdio: ["ignore", "pipe", "inherit", "ipc"] });
        owner.stdout.resume();
        const [helperPid] = await once(owner, "message");
        try {
            await until(() => existsSync(join(dir, "ready")));
            owner.kill("SIGKILL");
            await until(() => existsSync(result) && readFileSync(result, "utf8").includes('"rows"'));
            const { rows } = JSON.parse(readFileSync(result, "utf8"));
            assert.equal(rows.at(-1).code, watch === "monitor" ? 4 : 0);
            assert.equal(existsSync(join(dir, "stop")), false);
        } finally {
            owner.kill("SIGKILL");
            try { await until(() => owner.stdout.readableEnded); }
            catch { process.kill(helperPid, "SIGKILL"); assert.fail("orphan helper survived"); }
        }
    });
}
