// Offline tests for the real-session kit's profile isolation, read-only install
// switch, startup_code, real-folder fingerprint comparison, profile credential
// emptiness, and onboarding-probe wait (#772). Nothing touches real application
// folders, credentials, the OS keychain, audio devices, or the real app binary.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const text = (path) =>
  readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) =>
  runbook.match(
    new RegExp(
      `<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`,
    ),
  )[1];
const runSh = block("run.sh");
const wdioConf = block("wdio.conf.ts");
const driver = block("session.e2e.ts");
const summarizer = block("summarize.ts");
const canary = "synthetic-private-CANARY";

// Read environment variable names from the Rust source so a rename in the app
// fails these tests rather than drifting silently.
const storageRoots = text("../src-tauri/src/storage_roots.rs");
const libRs = text("../src-tauri/src/lib.rs");
const rustConst = (src, name) =>
  src.match(new RegExp(`pub const ${name}: &str = "([^"]+)";`))?.[1];
const PROFILE_DIR_ENV = rustConst(storageRoots, "PROFILE_DIR_ENV");
const DATA_DIR_ENV = rustConst(storageRoots, "DATA_DIR_ENV");
assert.ok(PROFILE_DIR_ENV, "PROFILE_DIR_ENV missing from storage_roots.rs");
assert.ok(DATA_DIR_ENV, "DATA_DIR_ENV missing from storage_roots.rs");
const WEBVIEW2_ENV =
  storageRoots.match(/"(WEBVIEW2_USER_DATA_FOLDER)"/)?.[1] ??
  libRs.match(/"(WEBVIEW2_USER_DATA_FOLDER)"/)?.[1];
assert.ok(WEBVIEW2_ENV, "WEBVIEW2_USER_DATA_FOLDER missing from Rust source");
// The read-only install switch constant is built on the app branch in parallel
// and does not exist in this checkout yet. Read it from storage_roots.rs (or
// lib.rs) once present, and fall back to the contract's literal until then.
const READ_INSTALL_ENV =
  storageRoots.match(
    /pub const [A-Z0-9_]*READ_INSTALL[A-Z0-9_]*: &str = "(AUDIOGRAPH_[A-Z0-9_]+)";/,
  )?.[1] ??
  libRs.match(
    /pub const [A-Z0-9_]*READ_INSTALL[A-Z0-9_]*: &str = "(AUDIOGRAPH_[A-Z0-9_]+)";/,
  )?.[1] ??
  "AUDIOGRAPH_E2E_READ_INSTALL";
const READ_INSTALL_VALUE =
  storageRoots.match(
    /pub const [A-Z0-9_]*READ_INSTALL[A-Z0-9_]*VALUE[A-Z0-9_]*: &str = "([^"]+)";/,
  )?.[1] ?? "read-only";

const runReducer = (() => {
  const found = runSh.match(
    / {2}bun -e '\n( {6}const fs = require[\s\S]*?)\n {4}' "\$RUNW\\evidence"/,
  );
  return found[1];
})();

const gitBash =
  process.platform === "win32"
    ? join(
        spawnSync("git", ["--exec-path"], { encoding: "utf8" }).stdout?.trim() ??
          "",
        "../../../bin/bash.exe",
      )
    : "bash";

function dirFor(t) {
  const dir = mkdtempSync(join(tmpdir(), "ag-profile-iso-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function bash(script, args = [], env = {}) {
  const inherited = Object.fromEntries(
    Object.entries(process.env).filter(
      ([k]) =>
        !/^(RS_|E1_|AUDIOGRAPH_PROFILE_DIR|AUDIOGRAPH_DATA_DIR|AUDIOGRAPH_E2E_READ_INSTALL|WEBVIEW2_USER_DATA_FOLDER)$/.test(
          k,
        ),
    ),
  );
  return spawnSync(gitBash, ["-s", "--", ...args], {
    input: `set -eu\n${script}\n`,
    encoding: "utf8",
    timeout: 60000,
    env: { ...inherited, ...env },
  });
}

// ── Stand-in app enforcing the startup contract ────────────────────────────
function runStandInApp(env) {
  const cleanEnv = Object.fromEntries(
    Object.entries(process.env).filter(
      ([k]) =>
        ![
          PROFILE_DIR_ENV,
          DATA_DIR_ENV,
          READ_INSTALL_ENV,
          WEBVIEW2_ENV,
        ].includes(k),
    ),
  );
  const standIn = `
    const profile = process.env[${JSON.stringify(PROFILE_DIR_ENV)}];
    const readInstall = process.env[${JSON.stringify(READ_INSTALL_ENV)}];
    if (profile === undefined) {
      process.stderr.write("storage_root/profile_dir_required\\n");
      process.exit(1);
    }
    if (profile === "") {
      process.stderr.write("storage_root/profile_dir_empty\\n");
      process.exit(1);
    }
    if (readInstall === undefined) {
      // The real app starts without the switch, but on an empty profile: no
      // provider settings and no key. For a real-provider launch that is a
      // failed launch, so the stand-in says so.
      process.stderr.write("stand_in/read_install_not_set\\n");
      process.exit(1);
    }
    if (readInstall !== ${JSON.stringify(READ_INSTALL_VALUE)}) {
      process.stderr.write("storage_root/read_install_invalid\\n");
      process.exit(1);
    }
    process.exit(0);
  `;
  return spawnSync("bun", ["-e", standIn], {
    encoding: "utf8",
    timeout: 30000,
    env: { ...cleanEnv, ...env },
  });
}

test("stand-in app enforces the startup contract", () => {
  const missing = runStandInApp({});
  assert.equal(missing.status, 1);
  assert.equal(missing.stderr.trim(), "storage_root/profile_dir_required");

  const noSwitch = runStandInApp({
    [PROFILE_DIR_ENV]: "C:\\Temp\\run\\profile",
  });
  assert.equal(noSwitch.status, 1);
  assert.equal(noSwitch.stderr.trim(), "stand_in/read_install_not_set");

  for (const bad of ["", "write", "READ-ONLY", "1", "read_only"]) {
    const invalid = runStandInApp({
      [PROFILE_DIR_ENV]: "C:\\Temp\\run\\profile",
      [READ_INSTALL_ENV]: bad,
    });
    assert.equal(invalid.status, 1, `value=${bad}`);
    assert.equal(
      invalid.stderr.trim(),
      "storage_root/read_install_invalid",
      `value=${bad}`,
    );
  }

  const ok = runStandInApp({
    [PROFILE_DIR_ENV]: "C:\\Temp\\run\\profile",
    [READ_INSTALL_ENV]: READ_INSTALL_VALUE,
  });
  assert.equal(ok.status, 0, ok.stderr);
  assert.equal(ok.stderr, "");
});

// ── Extracted wdio.conf.ts onPrepare and service.env (#772 guard) ──────────
function evaluateWdioConf(t, { source = wdioConf, env = {} } = {}) {
  const dir = dirFor(t);
  const confPath = join(dir, "wdio.conf.ts");
  writeFileSync(confPath, source);
  const runnerPath = join(dir, "eval.ts");
  writeFileSync(
    runnerPath,
    `
import { config } from "./wdio.conf.ts";
await config.onPrepare?.({}, []);
const serviceEntry = (config.services ?? [])[0] as [string, Record<string, unknown>];
const caps = (config.capabilities ?? []) as Record<string, unknown>[];
console.log(JSON.stringify({
  processEnv: {
    [${JSON.stringify(PROFILE_DIR_ENV)}]: process.env[${JSON.stringify(PROFILE_DIR_ENV)}],
    [${JSON.stringify(READ_INSTALL_ENV)}]: process.env[${JSON.stringify(READ_INSTALL_ENV)}],
    [${JSON.stringify(WEBVIEW2_ENV)}]: process.env[${JSON.stringify(WEBVIEW2_ENV)}],
    [${JSON.stringify(DATA_DIR_ENV)}]: process.env[${JSON.stringify(DATA_DIR_ENV)}],
    hasWebview2: ${JSON.stringify(WEBVIEW2_ENV)} in process.env,
    hasDataDir: ${JSON.stringify(DATA_DIR_ENV)} in process.env,
  },
  serviceName: serviceEntry[0],
  serviceOptions: serviceEntry[1],
  capOptions: caps[0]?.["wdio:tauriServiceOptions"] ?? null,
  outputDir: config.outputDir ?? null,
}));
`,
  );
  const baseEnv = Object.fromEntries(
    Object.entries(process.env).filter(
      ([k]) =>
        ![
          PROFILE_DIR_ENV,
          DATA_DIR_ENV,
          READ_INSTALL_ENV,
          WEBVIEW2_ENV,
        ].includes(k),
    ),
  );
  return spawnSync("bun", [runnerPath], {
    encoding: "utf8",
    timeout: 30000,
    env: { ...baseEnv, ...env },
  });
}

function assertWdioContract(result, profile, run, phase = "live") {
  assert.equal(result.status, 0, result.stderr);
  const parsed = JSON.parse(result.stdout);
  assert.equal(
    parsed.processEnv[PROFILE_DIR_ENV],
    profile,
    "onPrepare must set AUDIOGRAPH_PROFILE_DIR",
  );
  assert.equal(
    parsed.processEnv[READ_INSTALL_ENV],
    READ_INSTALL_VALUE,
    "onPrepare must set AUDIOGRAPH_E2E_READ_INSTALL=read-only",
  );
  assert.equal(
    parsed.processEnv.hasWebview2,
    false,
    "onPrepare must delete WEBVIEW2_USER_DATA_FOLDER",
  );
  assert.equal(
    parsed.processEnv.hasDataDir,
    false,
    "onPrepare must delete AUDIOGRAPH_DATA_DIR",
  );
  const serviceEnv = parsed.serviceOptions.env ?? {};
  assert.equal(
    serviceEnv[PROFILE_DIR_ENV],
    profile,
    "service.env must set AUDIOGRAPH_PROFILE_DIR",
  );
  assert.equal(
    serviceEnv[READ_INSTALL_ENV],
    READ_INSTALL_VALUE,
    "service.env must set AUDIOGRAPH_E2E_READ_INSTALL=read-only",
  );
  assert.equal(
    WEBVIEW2_ENV in serviceEnv,
    false,
    "service.env must not set WEBVIEW2_USER_DATA_FOLDER",
  );
  assert.equal(
    DATA_DIR_ENV in serviceEnv,
    false,
    "service.env must not set AUDIOGRAPH_DATA_DIR",
  );
  assert.equal(parsed.serviceOptions.captureBackendLogs, true);
  assert.equal(parsed.serviceOptions.backendLogLevel, "info");
  assert.equal(parsed.capOptions?.captureBackendLogs, true);
  assert.equal(parsed.outputDir, join(run, "private", "wdio", phase));
  return parsed;
}

test("wdio.conf.ts sets profile and read-only switch, deletes planted vars, and satisfies the stand-in app", (t) => {
  const run = "C:\\Temp\\audiograph-real-session-20261207T000000Z-smoke";
  const profile = `${run}\\profile`;
  const data = `${profile}\\data`;
  const checkout = "C:\\Checkout\\audio-graph";
  const env = {
    RS_RUN: run,
    RS_PROFILE: profile,
    RS_DATA: data,
    RS_CHECKOUT: checkout,
    RS_APP: `${checkout}\\src-tauri\\target\\release\\audio-graph.exe`,
    RS_PHASE: "live",
    // Planted inherited variables that must be stripped.
    [WEBVIEW2_ENV]: "C:\\Planted\\WebView2",
    [DATA_DIR_ENV]: "C:\\Planted\\OldData",
  };
  const live = assertWdioContract(
    evaluateWdioConf(t, { env }),
    profile,
    run,
    "live",
  );
  // Relaunch uses the exact same profile and its own private wdio log directory.
  assertWdioContract(
    evaluateWdioConf(t, { env: { ...env, RS_PHASE: "relaunch" } }),
    profile,
    run,
    "relaunch",
  );

  // Merged environment passed to the stand-in app succeeds cleanly.
  const launchEnv = (parsed) => ({
    ...(parsed.processEnv[PROFILE_DIR_ENV] !== undefined
      ? { [PROFILE_DIR_ENV]: parsed.processEnv[PROFILE_DIR_ENV] }
      : {}),
    ...(parsed.processEnv[READ_INSTALL_ENV] !== undefined
      ? { [READ_INSTALL_ENV]: parsed.processEnv[READ_INSTALL_ENV] }
      : {}),
    ...parsed.serviceOptions.env,
  });
  const launch = runStandInApp(launchEnv(live));
  assert.equal(launch.status, 0, launch.stderr);

  // Removing either assignment from wdio.conf.ts must make the contract assertion fail.
  const withoutProfile = wdioConf
    .replace(/process\.env\.AUDIOGRAPH_PROFILE_DIR = profile;\n/, "")
    .replace(/AUDIOGRAPH_PROFILE_DIR: profile,\n/, "");
  assert.throws(
    () =>
      assertWdioContract(
        evaluateWdioConf(t, { source: withoutProfile, env }),
        profile,
        run,
      ),
    /onPrepare must set AUDIOGRAPH_PROFILE_DIR/,
  );

  const withoutSwitch = wdioConf
    .replace(/process\.env\.AUDIOGRAPH_E2E_READ_INSTALL = "read-only";\n/, "")
    .replace(/AUDIOGRAPH_E2E_READ_INSTALL: "read-only",\n/, "");
  assert.throws(
    () =>
      assertWdioContract(
        evaluateWdioConf(t, { source: withoutSwitch, env }),
        profile,
        run,
      ),
    /onPrepare must set AUDIOGRAPH_E2E_READ_INSTALL=read-only/,
  );

  // And the launch itself fails against the stand-in, each for its own reason.
  for (const [source, code] of [
    [withoutProfile, "storage_root/profile_dir_required"],
    [withoutSwitch, "stand_in/read_install_not_set"],
  ]) {
    const evaluated = evaluateWdioConf(t, { source, env });
    assert.equal(evaluated.status, 0, evaluated.stderr);
    const failed = runStandInApp(launchEnv(JSON.parse(evaluated.stdout)));
    assert.equal(failed.status, 1, code);
    assert.equal(failed.stderr.trim(), code);
  }
});

test("wdio.conf.ts refuses invalid profile or data paths", (t) => {
  const run = "C:\\Temp\\audiograph-real-session-test";
  const profile = `${run}\\profile`;
  const data = `${profile}\\data`;
  const checkout = "C:\\Checkout\\audio-graph";
  const realRoot = join(homedir(), ".audiograph");
  const base = {
    RS_RUN: run,
    RS_PROFILE: profile,
    RS_DATA: data,
    RS_CHECKOUT: checkout,
    RS_APP: `${checkout}\\src-tauri\\target\\release\\audio-graph.exe`,
  };
  const badCases = [
    ["relative profile", { RS_PROFILE: "profile" }],
    ["profile not under run", { RS_PROFILE: "C:\\Temp\\other\\profile" }],
    [
      "profile inside checkout",
      {
        RS_RUN: `${checkout}\\run`,
        RS_PROFILE: `${checkout}\\run\\profile`,
        RS_DATA: `${checkout}\\run\\profile\\data`,
      },
    ],
    ["profile equals real root", { RS_RUN: homedir(), RS_PROFILE: realRoot }],
    ["legacy RS_DATA (<run>\\data)", { RS_DATA: `${run}\\data` }],
    ["relative RS_DATA", { RS_DATA: "profile\\data" }],
    ["RS_DATA equals real root", { RS_DATA: realRoot }],
  ];
  for (const [label, patch] of badCases) {
    const res = evaluateWdioConf(t, { env: { ...base, ...patch } });
    assert.notEqual(res.status, 0, `expected refusal for ${label}`);
  }
});

// ── run.sh preflight refusals, path checks, and launch handoff ─────────────
const envRefusals = runSh.match(
  /^for v in AUDIOGRAPH_PROFILE_DIR[\s\S]*?unset WEBVIEW2_USER_DATA_FOLDER\n/m,
)[0];
const checkRunPath = runSh.match(/^check_run_path\(\) \{\n[\s\S]*?^\}\n/m)[0];
const runPhaseFn = runSh.match(/^run_phase\(\) \{\n[\s\S]*?^\}\n/m)[0];

test("run.sh refuses AUDIOGRAPH_PROFILE_DIR, AUDIOGRAPH_DATA_DIR, and AUDIOGRAPH_E2E_READ_INSTALL, and unsets WEBVIEW2_USER_DATA_FOLDER", () => {
  for (const [name, value] of [
    [PROFILE_DIR_ENV, "C:\\Temp\\existing"],
    [PROFILE_DIR_ENV, ""],
    [DATA_DIR_ENV, "C:\\Temp\\existing"],
    [READ_INSTALL_ENV, READ_INSTALL_VALUE],
    [READ_INSTALL_ENV, ""],
  ]) {
    const res = bash(`die() { echo "$*" >&2; exit 1; }\n${envRefusals}`, [], {
      [name]: value,
    });
    assert.equal(res.status, 1, `should refuse ${name}=${JSON.stringify(value)}`);
    assert.match(res.stderr, new RegExp(`${name} is set`));
  }

  const clean = bash(
    `die() { echo "$*" >&2; exit 1; }\n${envRefusals}printf 'wv2=%s' "\${${WEBVIEW2_ENV}-unset}"`,
    [],
    { [WEBVIEW2_ENV]: "C:\\Planted\\WebView2" },
  );
  assert.equal(clean.status, 0, clean.stderr);
  assert.equal(clean.stdout, "wv2=unset");
});

test("run.sh check_run_path validates both profile and data root", (t) => {
  const base = dirFor(t);
  const checkout = join(base, "checkout");
  const tempRoot = join(base, "temp");
  const runDir = join(tempRoot, "run");
  const profileDir = join(runDir, "profile");
  const dataDir = join(profileDir, "data");
  const outsideDir = join(base, "outside");
  mkdirSync(checkout, { recursive: true });
  mkdirSync(dataDir, { recursive: true });
  mkdirSync(outsideDir, { recursive: true });

  const lowerWinLine = runSh.match(/^lower_win\(\) .*$/m)[0];
  const insideLine = runSh.match(/^inside\(\) .*$/m)[0];
  const helper = `
    die() { echo "$*" >&2; exit 1; }
    ${lowerWinLine}
    ${insideLine}
    RUN=$(cygpath -u "$1")
    TEMPU=$(cygpath -u "$2")
    CHECKOUT=$(cygpath -u "$3")
    REAL_ROOT=$(cygpath -u "$4")
    ${checkRunPath}
    check_run_path "$5" "$(cygpath -u "$6")" "$7"
  `;
  const realRoot = join(base, ".audiograph");
  mkdirSync(realRoot);

  // Valid profile and data root pass.
  for (const [label, dirp] of [
    ["profile", profileDir],
    ["data root", dataDir],
  ]) {
    const ok = bash(helper, [
      runDir,
      tempRoot,
      checkout,
      realRoot,
      label,
      dirp,
      dirp,
    ]);
    assert.equal(ok.status, 0, `${label}: ${ok.stderr}`);
  }
  // Bad paths are refused.
  for (const [name, dirp, winp, match] of [
    ["relative", profileDir, "relative\\profile", /not an absolute Windows path/],
    ["outside run", outsideDir, outsideDir, /escaped the run directory/],
    ["inside checkout", checkout, checkout, /escaped the run directory|inside the checkout/],
    ["equals real root", realRoot, realRoot, /escaped the run directory|is the real root/],
  ]) {
    const bad = bash(helper, [
      runDir,
      tempRoot,
      checkout,
      realRoot,
      "profile",
      dirp,
      winp,
    ]);
    assert.equal(bad.status, 1, `expected failure for ${name}`);
    assert.match(bad.stderr, match, name);
  }
});

test("run_phase unsets WEBVIEW2_USER_DATA_FOLDER and passes the same RS_PROFILE and RS_DATA to live and relaunch", (t) => {
  const dir = dirFor(t);
  const ev = join(dir, "evidence");
  const fakeBin = join(dir, "bin");
  mkdirSync(ev);
  mkdirSync(fakeBin);
  // Real /usr/bin/env invokes an executable on PATH, not a bash function, so
  // placing a fake bunx on PATH tests the actual `env -u` behavior end to end.
  writeFileSync(
    join(fakeBin, "bunx"),
    `#!/usr/bin/env bash
printf 'RS_PHASE=%s\\nRS_PROFILE=%s\\nRS_DATA=%s\\nWV2=%s\\nDATA_ENV=%s\\n' \
  "\${RS_PHASE-}" "\${RS_PROFILE-}" "\${RS_DATA-}" "\${${WEBVIEW2_ENV}-unset}" "\${${DATA_DIR_ENV}-unset}"
`,
  );
  const script = `
    PATH="$(cygpath -u "${fakeBin.replaceAll("\\", "/")}"):$PATH"
    cygpath() { echo "\${!#}"; }
    EV="${ev.replaceAll("\\", "/")}"
    RUNW="C:\\\\Temp\\\\run" PROFILEW="C:\\\\Temp\\\\run\\\\profile" DATAW="C:\\\\Temp\\\\run\\\\profile\\\\data"
    APPW="a" CHECKOUT="c" AUDIO="u" CAPTURE_MIN=1 NAME_AT_MIN=1 SAMPLE_S=1 PY="p" KITW="k" PLAYER_STOP="s"
    FORCE_RECONNECT_AT_MIN=0 RS_RELINK_MIN_S="" RS_RELINK_MAX_S="" DRV="v"
    ${runPhaseFn}
    run_phase live >/dev/null
    run_phase relaunch >/dev/null
  `;
  const res = bash(script, [], {
    [WEBVIEW2_ENV]: "C:\\Planted\\WebView2",
    [DATA_DIR_ENV]: "C:\\Planted\\Data",
  });
  assert.equal(res.status, 0, res.stderr);
  const parse = (name) =>
    Object.fromEntries(
      readFileSync(join(ev, name), "utf8")
        .trim()
        .split("\n")
        .map((l) => l.split("=")),
    );
  const live = parse("wdio-live.log");
  const relaunch = parse("wdio-relaunch.log");
  assert.equal(live.RS_PHASE, "live");
  assert.equal(relaunch.RS_PHASE, "relaunch");
  assert.equal(live.RS_PROFILE, "C:\\Temp\\run\\profile");
  assert.equal(relaunch.RS_PROFILE, live.RS_PROFILE);
  assert.equal(live.RS_DATA, "C:\\Temp\\run\\profile\\data");
  assert.equal(relaunch.RS_DATA, live.RS_DATA);
  assert.equal(live.WV2, "unset");
  assert.equal(relaunch.WV2, "unset");
  assert.equal(live.DATA_ENV, "unset");
});

// ── startup_code extraction in run.sh's reducer ────────────────────────────
function reduceRun(t, { runJson, metrics = [], backendLogs = {} }) {
  const dir = dirFor(t);
  const ev = join(dir, "evidence");
  mkdirSync(ev, { recursive: true });
  writeFileSync(join(ev, "run.json"), JSON.stringify(runJson));
  if (metrics.length > 0) {
    writeFileSync(
      join(ev, "metrics.jsonl"),
      metrics.map((r) => JSON.stringify(r)).join("\n"),
    );
  }
  for (const [phase, lines] of Object.entries(backendLogs)) {
    const wdioDir = join(dir, "private", "wdio", phase);
    mkdirSync(wdioDir, { recursive: true });
    writeFileSync(
      join(wdioDir, "wdio-2026-12-07T00-00-00-000Z.log"),
      lines
        .map(
          (msg) =>
            `2026-12-07T00:00:00.000Z INFO tauri-service:service: [Tauri:Backend] ${msg}`,
        )
        .join("\n") + "\n",
    );
  }
  const out = spawnSync("bun", ["-e", runReducer, ev], { encoding: "utf8" });
  assert.equal(out.status, 0, out.stderr);
  return JSON.parse(readFileSync(join(ev, "run.json"), "utf8"));
}

test("startup_code records closed storage_root/* codes, none when started, and unknown otherwise", (t) => {
  // Never launched.
  assert.equal(
    reduceRun(t, {
      runJson: { failure_reason: "audio_source_unavailable", wdio_live: null, wdio_relaunch: null },
    }).startup_code,
    "none",
  );

  // App started (metrics has live rows).
  assert.equal(
    reduceRun(t, {
      runJson: { failure_reason: "none", wdio_live: 0, wdio_relaunch: null },
      metrics: [{ phase: "live", kind: "shell" }],
      backendLogs: { live: ["storage_root/profile_dir_required"] },
    }).startup_code,
    "none",
  );

  // Every closed contract code on live startup failure.
  for (const code of [
    "storage_root/profile_dir_required",
    "storage_root/read_install_requires_e2e_build",
    "storage_root/read_install_invalid",
    "storage_root/read_install_in_ci",
    "storage_root/install_settings_missing",
    "storage_root/install_settings_unreadable",
    "storage_root/install_settings_inline_credentials",
    "storage_root/install_settings_machine_credentials",
    "storage_root/read_install_profile_has_settings",
  ]) {
    const res = reduceRun(t, {
      runJson: { failure_reason: "none", wdio_live: 1, wdio_relaunch: null },
      backendLogs: { live: [code] },
    });
    assert.equal(res.startup_code, code);
  }

  // Two lines (even when one is a closed code) -> unknown, canary not copied.
  const twoLines = reduceRun(t, {
    runJson: { failure_reason: "none", wdio_live: 1, wdio_relaunch: null },
    backendLogs: { live: ["storage_root/profile_dir_required", canary] },
  });
  assert.equal(twoLines.startup_code, "unknown");
  assert.doesNotMatch(JSON.stringify(twoLines), /CANARY/);

  // Non-closed single line -> unknown, canary not copied.
  const badLine = reduceRun(t, {
    runJson: { failure_reason: "none", wdio_live: 1, wdio_relaunch: null },
    backendLogs: { live: [`thread 'main' panicked: ${canary}`] },
  });
  assert.equal(badLine.startup_code, "unknown");
  assert.doesNotMatch(JSON.stringify(badLine), /CANARY/);

  // Missing backend log on failed start -> unknown.
  assert.equal(
    reduceRun(t, {
      runJson: { failure_reason: "none", wdio_live: 1, wdio_relaunch: null },
    }).startup_code,
    "unknown",
  );

  // Relaunch failed to start after live succeeded -> reads relaunch's stderr.
  assert.equal(
    reduceRun(t, {
      runJson: { failure_reason: "none", wdio_live: 0, wdio_relaunch: 1 },
      metrics: [{ phase: "live", kind: "done" }],
      backendLogs: {
        live: ["normal live log"],
        relaunch: ["storage_root/install_settings_unreadable"],
      },
    }).startup_code,
    "storage_root/install_settings_unreadable",
  );
});

// ── Real-folder fingerprint comparison (all three readings) ────────────────
const compareRealFoldersFn = runSh.match(
  /^compare_real_folders\(\) \{\n[\s\S]*?^\}\n/m,
)[0];

test("real-folder-fingerprint.py self-test passes on synthetic fixtures", () => {
  const python = ["python3", "python", "py"].find(
    (cmd) =>
      spawnSync(cmd, [
        "-I",
        "-S",
        "-c",
        "import sys; sys.exit(sys.version_info < (3, 10))",
      ]).status === 0,
  );
  assert.ok(python, "Python 3.10+ required");
  const out = spawnSync(
    python,
    ["-I", "scripts/real-folder-fingerprint.py", "--self-test"],
    { encoding: "utf8", timeout: 30000 },
  );
  assert.equal(out.status, 0, out.stderr);
});

test("compare_real_folders handles unchanged, changed (single and multi-group), and unavailable readings", (t) => {
  const python = ["python3", "python", "py"].find(
    (cmd) =>
      spawnSync(cmd, [
        "-I",
        "-S",
        "-c",
        "import sys; sys.exit(sys.version_info < (3, 10))",
      ]).status === 0,
  );
  assert.ok(python, "Python 3.10+ required");
  const dir = dirFor(t);
  const ev = join(dir, "evidence");
  mkdirSync(ev);
  const snap = join(ev, "real-folders-before.json");
  writeFileSync(snap, "{}");

  const runCompare = ({ snapOk = true, fakeExit = 0, fakeStderr = "" }) => {
    const fakeScript = join(dir, "fake-fp.py");
    writeFileSync(
      fakeScript,
      `import sys\nsys.stderr.write(${JSON.stringify(fakeStderr)})\nsys.exit(${fakeExit})\n`,
    );
    const script = `
      PY="${python}"
      EV="${ev.replaceAll("\\", "/")}"
      REAL_FOLDERS_SCRIPTW="${fakeScript.replaceAll("\\", "\\\\")}"
      REAL_FOLDERS_SNAPW="${snap.replaceAll("\\", "\\\\")}"
      REAL_FOLDERS_SNAP_OK=${snapOk ? "true" : "false"}
      ${compareRealFoldersFn}
      compare_real_folders
    `;
    const res = bash(script);
    assert.equal(res.status, 0, res.stderr);
    const out = res.stdout.trim();
    const sep = out.indexOf("|");
    return {
      unchanged: JSON.parse(out.slice(0, sep)),
      group: out.slice(sep + 1),
    };
  };

  // 1. Unchanged
  assert.deepEqual(runCompare({ fakeExit: 0 }), {
    unchanged: true,
    group: "none",
  });

  // 2. Changed: single group and multiple groups (including CRLF from Windows Python)
  assert.deepEqual(
    runCompare({
      fakeExit: 1,
      fakeStderr: "AudioGraph storage changed in: settings\r\n",
    }),
    { unchanged: false, group: "settings" },
  );
  assert.deepEqual(
    runCompare({
      fakeExit: 1,
      fakeStderr:
        "AudioGraph storage changed in: credentials and logs, test identifiers\r\n",
    }),
    { unchanged: false, group: "credentials and logs, test identifiers" },
  );

  // 3. Unavailable: snapshot failed, unexpected error/traceback with canary, unknown group
  assert.deepEqual(runCompare({ snapOk: false, fakeExit: 0 }), {
    unchanged: "unavailable",
    group: "unavailable",
  });
  for (const [fakeExit, fakeStderr] of [
    [2, `Traceback: ${canary}\n`],
    [1, `RuntimeError: ${canary}\n`],
    [1, `AudioGraph storage changed in: ${canary}\n`],
    [1, "AudioGraph storage changed in: settings\nextra line\n"],
    [1, ""],
  ]) {
    const res = runCompare({ fakeExit, fakeStderr });
    assert.deepEqual(res, {
      unchanged: "unavailable",
      group: "unavailable",
    });
    assert.doesNotMatch(JSON.stringify(res), /CANARY/);
  }
});

// ── profile_credentials_empty check ────────────────────────────────────────
const credsEmptyFn = runSh.match(
  /^profile_credentials_empty\(\) \{\n[\s\S]*?^\}\n/m,
)[0];

test("profile_credentials_empty checks listing count only and rejects non-empty or linked folders", (t) => {
  const checkCreds = (profileDir) => {
    const res = bash(
      `PROFILEW="${profileDir.replaceAll("\\", "\\\\")}"\n${credsEmptyFn}profile_credentials_empty`,
    );
    assert.equal(res.status, 0, res.stderr);
    return res.stdout.trim();
  };

  // Absent -> true
  const pAbsent = join(dirFor(t), "profile");
  mkdirSync(pAbsent);
  assert.equal(checkCreds(pAbsent), "true");

  // Present and empty -> true
  const pEmpty = join(dirFor(t), "profile");
  mkdirSync(join(pEmpty, "credentials"), { recursive: true });
  assert.equal(checkCreds(pEmpty), "true");

  // File present (with canary contents never read) -> false
  const pFile = join(dirFor(t), "profile");
  mkdirSync(join(pFile, "credentials"), { recursive: true });
  writeFileSync(join(pFile, "credentials", "credentials.yaml"), canary);
  const resFile = checkCreds(pFile);
  assert.equal(resFile, "false");
  assert.doesNotMatch(resFile, /CANARY/);

  // Dotfile present -> false
  const pDot = join(dirFor(t), "profile");
  mkdirSync(join(pDot, "credentials"), { recursive: true });
  writeFileSync(join(pDot, "credentials", ".keep"), "");
  assert.equal(checkCreds(pDot), "false");

  // Symlink / junction -> false
  const pLink = join(dirFor(t), "profile");
  const target = join(dirFor(t), "empty-target");
  mkdirSync(pLink);
  mkdirSync(target);
  symlinkSync(target, join(pLink, "credentials"), "junction");
  assert.equal(checkCreds(pLink), "false");
});

// ── Summary isolation grading & run.sh exit grading ────────────────────────
test("summarize.ts grades isolation across unchanged, changed, unavailable, and non-empty credentials", (t) => {
  const grade = (runJson) => {
    const dir = dirFor(t);
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    mkdirSync(join(dir, "evidence"));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), "");
    writeFileSync(join(dir, "evidence", "run.json"), JSON.stringify(runJson));
    const out = spawnSync("bun", [script, dir], { encoding: "utf8" });
    assert.equal(out.status, 0, out.stderr);
    return JSON.parse(out.stdout);
  };

  const pass = grade({
    real_root_unchanged: true,
    config_files_unchanged: true,
    config_files_changed_group: "none",
    profile_credentials_empty: true,
    startup_code: "none",
  });
  assert.equal(pass.isolation.result, "pass");
  assert.deepEqual(pass.isolation.failures, []);

  const changed = grade({
    real_root_unchanged: true,
    config_files_unchanged: false,
    config_files_changed_group: "settings",
    profile_credentials_empty: true,
    startup_code: "none",
  });
  assert.equal(changed.isolation.result, "fail");
  assert.deepEqual(changed.isolation.failures, ["real_folders_changed"]);
  assert.equal(changed.isolation.configFilesChangedGroup, "settings");

  const unavailable = grade({
    real_root_unchanged: true,
    config_files_unchanged: "unavailable",
    config_files_changed_group: "unavailable",
    profile_credentials_empty: true,
    startup_code: "none",
  });
  assert.equal(unavailable.isolation.result, "fail");
  assert.deepEqual(unavailable.isolation.failures, ["real_folders_unavailable"]);

  const dirtyCreds = grade({
    real_root_unchanged: true,
    config_files_unchanged: true,
    config_files_changed_group: "none",
    profile_credentials_empty: false,
    startup_code: "none",
  });
  assert.equal(dirtyCreds.isolation.result, "fail");
  assert.deepEqual(dirtyCreds.isolation.failures, [
    "profile_credentials_not_empty",
  ]);
});

test("run.sh exit grading fails when config_files_unchanged or profile_credentials_empty is not true", () => {
  const exitChecks = runSh.match(
    / {2}\[\[ "\$cfg_unchanged" == true \]\][\s\S]*? {2}exit 0\n/,
  )[0];
  const runExit = (cfgUnchanged, credsEmpty) =>
    bash(
      `note() { echo "$*" >&2; }\ncfg_unchanged=${cfgUnchanged} cfg_changed_group=settings creds_empty=${credsEmpty} RESTORE_STATUS=0 MONITOR_STATUS=0 DEFAULT_STATUS=0 status=0 targeted_left=null\n${exitChecks}`,
    );
  assert.equal(runExit("true", "true").status, 0);
  assert.equal(runExit("false", "true").status, 1);
  assert.equal(runExit('"unavailable"', "true").status, 1);
  assert.equal(runExit("true", "false").status, 1);
});

// ── shellReady waits for data-onboarding-probe to settle ───────────────────
test("shellReady waits for data-onboarding-probe to leave pending, and says when it never does", (t) => {
  const waitSnippet = driver.slice(
    driver.indexOf("async function waitFor("),
    driver.indexOf("\n// ── Phase: live"),
  );
  const file = join(dirFor(t), "shell-ready.ts");
  // The waits move a fake clock, so the 30 s limit costs no real time.
  writeFileSync(
    file,
    `
const settlesAtPoll = Number(process.argv[2]);
const t0 = 0;
let clock = 0;
Date.now = () => clock;
let polls = 0;
const records: unknown[] = [];
const assertPlayerAlive = () => {};
const playerPause = async (ms: number) => { clock += ms; };
const record = (kind: string, data: unknown) => records.push({ kind, data });
const installToastObserver = async () => {};
const $ = () => ({ waitForDisplayed: async () => {} });
const browser = {
  setWindowSize: async () => {},
  execute: async (fn: () => unknown) => {
    polls += 1;
    (globalThis as Record<string, unknown>).document = {
      querySelector: (sel: string) =>
        sel === '[data-onboarding-probe="pending"]' && polls < settlesAtPoll ? {} : null,
    };
    return fn();
  },
};
${waitSnippet}
const settled = await shellReady();
console.log(JSON.stringify({ settled, polls, waitedMs: clock, records }));
`,
  );
  const shell = (settlesAtPoll) => {
    const out = spawnSync("bun", [file, String(settlesAtPoll)], { encoding: "utf8" });
    assert.equal(out.status, 0, out.stderr);
    return JSON.parse(out.stdout);
  };
  const settled = shell(3);
  assert.equal(settled.settled, true);
  assert.equal(settled.polls, 3);
  assert.equal(settled.records[0].kind, "shell");

  const never = shell(1e9);
  assert.equal(never.settled, false);
  assert.equal(never.waitedMs, 30000);
  assert.equal(never.records[0].kind, "shell");
});
