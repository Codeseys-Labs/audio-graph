# Real-session runbook (Windows)

This is the procedure E1 of [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605) used to run a long, two-speaker podcast through the desktop app on `master` and record content-free results. E3 repeats it on the final `master`. The first report is [`real-session-run-2026-11-28-baseline.md`](real-session-run-2026-11-28-baseline.md).

The run drives the real compiled app through its own UI with the embedded WebdriverIO provider, plays the podcast as system audio, and writes one JSON line per observation. Each line holds counts, durations, diarizer labels and pass or fail flags. No transcript, note or graph-node text leaves the app. The driver reads that text only to count it or to test whether a speaker name occurs in it.

## Rules

- Provider calls go through the app's own credential store. Nothing in this procedure opens `credentials.yaml`, `credentials-state.yaml` or the OS keychain, and nothing prints, copies or exports a key.
- Reports, issues and commits carry no transcript text, no audio and no key material. They carry counts, durations, closed error codes, provider names and pass or fail.
- The podcast audio lives only in the evidence directory under `%TEMP%` and is deleted after the run. It never enters the repository.
- The driver files below are local-only. Do not commit them. This document is their record.

## 1. Prerequisites

- The toolchain from [`WINDOWS_QUICKSTART.md`](../WINDOWS_QUICKSTART.md): Rust through rustup (the repository pins 1.95.0), MSVC build tools, Bun. CMake and LLVM are not needed for the cloud build used here.
- `ffmpeg` and `ffplay` on `PATH` (E1 used the Scoop packages).
- Python 3.10 or later. The run creates its own virtual environment for `yt-dlp`, `pycaw`, `soundcard` and `numpy`.
- Node on `PATH`. `yt-dlp` needs a JavaScript runtime to get YouTube audio URLs; without one the download fails with `HTTP Error 403: Forbidden`.
- Provider choices saved through the app's Settings. They live in `%APPDATA%\com.rsac.audiograph\config.yaml`, outside the data root, so an isolated data root still uses them. E1 read only the provider type and model fields of that file. Credentials live under `%APPDATA%\audio-graph\` and the OS keychain, also outside the data root.

## 2. Build

The saved settings select Deepgram streaming ASR with provider diarization and an OpenRouter LLM. Both are cloud providers, and speaker identification (the `identity` module) is not feature-gated, so the cloud build covers every check. The `diarization` (Sortformer) and `diarization-clustering` features are only needed for local diarization modes; `diarization.mode: provider` does not use them.

The WebDriver plugins are only linked with the `wdio-e2e` feature and the `tauri.e2e.conf.json` overlay, exactly as `.github/workflows/tauri-shell-e2e.yml` builds the app under test:

```powershell
bun install --frozen-lockfile
$env:VITE_WDIO_E2E = "1"
bun run tauri build --no-bundle --ci --config src-tauri/tauri.e2e.conf.json -- --locked --no-default-features --features cloud,wdio-e2e
# -> src-tauri\target\release\audio-graph.exe
```

A cold build took 12 minutes on the E1 machine. Do not set `AUDIOGRAPH_EMBED_WINDOWS_TEST_MANIFEST` for this release build: `build.rs` panics when it is set outside the debug profile. It is only for `cargo test` binaries.

## 3. Evidence directory and data root

```bash
E1W='C:\Users\<you>\AppData\Local\Temp\audiograph-e1-<date>'
E1=$(cygpath -u "$E1W")
mkdir -p "$E1/data" "$E1/logs"
python -m venv "$E1/venv"
"$E1/venv/Scripts/python.exe" -m pip install -q "yt-dlp[default]" pycaw soundcard numpy
```

`AUDIOGRAPH_DATA_DIR` (resolved in `src-tauri/src/user_data.rs`) moves the whole session artifact root (sessions index, transcripts, graphs, notes, projections, ledgers, usage, crash reports) into the evidence directory. Settings and credentials stay where they are, so nothing has to be copied, and the real `~\.audiograph` is not touched.

Prove that by fingerprinting the real root before and after the run with the metadata-only digest the shell E2E uses:

```bash
bun -e 'import {realDataFingerprint} from "./e2e/dataRoot.ts"; console.log(realDataFingerprint())' > "$E1/logs/real-root-fingerprint-before.txt"
```

Two things outside the data root do change, and the report must say so:

- The app log. `%APPDATA%\audio-graph\logs\audio-graph.log` is archived to `audio-graph-<timestamp>.log` and restarted on every launch (archive mode). Copy the active log into `$E1/logs` after each launch you want to keep.
- `%APPDATA%\com.rsac.audiograph\` is read for settings. The run does not save settings.

## 4. Audio

### 4.1 The podcast

E1 used the Dwarkesh Patel episode with Andrej Karpathy (`https://www.youtube.com/watch?v=lXUZvyajciY`, 2 h 26 min, two speakers). Download the full audio, then cut the first 34 minutes:

```bash
cd "$E1"
./venv/Scripts/yt-dlp.exe --no-warnings --no-progress --js-runtimes node \
  -f "140-2/140/bestaudio[ext=m4a]" -o "podcast-full.%(ext)s" \
  "https://www.youtube.com/watch?v=lXUZvyajciY"
ffmpeg -v error -y -i podcast-full.m4a -t 00:34:00 -c copy podcast.m4a
rm podcast-full.m4a
```

Two traps:

- Run `yt-dlp` from inside the evidence directory with a relative `-o`. From Git Bash, an absolute `/c/Users/...` output path is passed through unconverted and lands in `C:\c\Users\...`.
- `--download-sections` streams the section through ffmpeg and did not finish in 10 minutes. The full download took about 25 seconds.

### 4.2 Muted capture

The driver mutes the default output endpoint and sets its volume to 5 % before playback, then restores both. Check first that loopback still receives audio with the endpoint muted, because that depends on the device. `vol.py` reads and sets the endpoint state; `looptest.py` records 4 seconds of loopback from the default output and prints its level:

```bash
P="$E1/venv/Scripts/python.exe"
"$P" "$E1/vol.py" state                 # note device, muted, scalar
"$P" "$E1/vol.py" set 0.05; "$P" "$E1/vol.py" mute
(ffplay -v quiet -nodisp -autoexit -f lavfi -i "sine=frequency=440:duration=7" &); sleep 1.5; "$P" "$E1/looptest.py"
"$P" "$E1/vol.py" unmute; "$P" "$E1/vol.py" set 1.0
```

On the E1 machine (default output: SteelSeries Sonar virtual device) the muted endpoint delivered the full test tone to loopback (RMS 0.021, peak 0.125, the tone's own amplitude). If your device returns near-zero RMS while muted, delete the `vol("mute")` call from the driver and keep only the low volume.

`vol.py`:

```python
"""Endpoint volume helper for the E1 run: state | mute | unmute | set <scalar>."""
import json
import sys

from pycaw.pycaw import AudioUtilities

dev = AudioUtilities.GetSpeakers()
vol = dev.EndpointVolume
cmd = sys.argv[1] if len(sys.argv) > 1 else "state"
if cmd == "mute":
    vol.SetMute(1, None)
elif cmd == "unmute":
    vol.SetMute(0, None)
elif cmd == "set":
    vol.SetMasterVolumeLevelScalar(float(sys.argv[2]), None)
print(json.dumps({
    "device": dev.FriendlyName,
    "muted": bool(vol.GetMute()),
    "scalar": round(vol.GetMasterVolumeLevelScalar(), 3),
}))
```

`looptest.py`:

```python
"""Record 4 s of default-speaker loopback and print RMS (content-free)."""
import json
import warnings

import numpy as np
import soundcard as sc

warnings.filterwarnings("ignore")
spk = sc.default_speaker()
mic = sc.get_microphone(spk.name, include_loopback=True)
with mic.recorder(samplerate=48000) as rec:
    data = rec.record(numframes=48000 * 4)
rms = float(np.sqrt(np.mean(np.square(data))))
print(json.dumps({"speaker": spk.name, "rms": round(rms, 5), "peak": round(float(np.max(np.abs(data))), 4)}))
```

## 5. Drive the app

### 5.1 Driver files

Put these two files in the checkout, run, then delete them. They are not committed.

`e2e/wdio.real-session.conf.ts`:

```ts
/**
 * E1 real-session driver config (#605). Local-only: not committed.
 * Same embedded provider as wdio.conf.ts, but a fixed, kept data root, a long
 * mocha timeout and only the real-session spec.
 */
import { join } from "node:path";
import type { TauriCapabilities } from "@wdio/tauri-service";

const evidence = process.env.E1_DIR;
if (!evidence) throw new Error("Set E1_DIR to the evidence directory");
const appBinaryPath =
  process.env.APP_BINARY_PATH ?? "../src-tauri/target/release/audio-graph.exe";
const dataRoot = process.env.E1_DATA ?? join(evidence, "data");

const caps: TauriCapabilities = {
  browserName: "tauri",
  "tauri:options": { application: appBinaryPath },
  "wdio:tauriServiceOptions": { captureBackendLogs: true },
};

export const config: WebdriverIO.Config = {
  runner: "local",
  onPrepare() {
    process.env.AUDIOGRAPH_DATA_DIR = dataRoot;
  },
  specs: ["./real-session/**/*.e2e.ts"],
  maxInstances: 1,
  services: [
    [
      "@wdio/tauri-service",
      {
        appBinaryPath,
        env: { AUDIOGRAPH_DATA_DIR: dataRoot },
        driverProvider: "embedded",
        startTimeout: 120000,
        captureBackendLogs: true,
        captureFrontendLogs: true,
        backendLogLevel: "warn",
        frontendLogLevel: "warn",
      },
    ],
  ],
  capabilities: [caps],
  framework: "mocha",
  reporters: ["spec"],
  mochaOpts: { ui: "bdd", timeout: 3 * 60 * 60 * 1000 },
  outputDir: join(evidence, "wdio-logs"),
  logLevel: "warn",
  bail: 1,
  waitforTimeout: 15000,
  connectionRetryTimeout: 120000,
  connectionRetryCount: 1,
};
```

`e2e/real-session/real-session.e2e.ts`:

```ts
/**
 * E1 real-session driver (#605). Local-only: not committed.
 *
 * Drives the real app through its UI: pick the System source, Start, let a
 * podcast play through system audio, name the two largest speaker clusters
 * in the Speaker identity panel, Stop, then reopen the session from the
 * Sessions browser. Every sample written to metrics.jsonl is content-free:
 * counts, durations, diarizer labels, the two E1 labels, pass/fail flags.
 * Transcript, note and node text never leave the app.
 */
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { join } from "node:path";

declare const document: {
  querySelectorAll(sel: string): ArrayLike<{
    className: string;
    textContent: string | null;
    getAttribute(name: string): string | null;
  }>;
  querySelector(sel: string): { textContent: string | null } | null;
};

const E1 = process.env.E1_DIR as string;
const PY = join(E1, "venv", "Scripts", "python.exe");
const AUDIO = join(E1, "podcast.m4a");
const METRICS = join(E1, process.env.E1_METRICS ?? "metrics.jsonl");
const CAPTURE_MIN = Number(process.env.E1_CAPTURE_MIN ?? 25);
const NAME_AT_MIN = Number(process.env.E1_NAME_AT_MIN ?? 8);
const SAMPLE_S = Number(process.env.E1_SAMPLE_S ?? 20);
const LABELS = ["E1 Host", "E1 Guest"];

let player: ChildProcess | null = null;
const t0 = Date.now();

function record(kind: string, data: Record<string, unknown>): void {
  appendFileSync(
    METRICS,
    `${JSON.stringify({ kind, at: new Date().toISOString(), t: (Date.now() - t0) / 1000, ...data })}\n`,
  );
}

function vol(...args: string[]): string {
  return spawnSync(PY, [join(E1, "vol.py"), ...args], { encoding: "utf-8" })
    .stdout.trim();
}

async function invoke<T>(cmd: string, args: Record<string, unknown> = {}): Promise<T | { error: string }> {
  try {
    return (await browser.tauri.execute(
      ({ core }, c: string, a: Record<string, unknown>) => core.invoke(c, a),
      cmd,
      args,
    )) as T;
  } catch (e) {
    return { error: String(e).slice(0, 300) };
  }
}

const isErr = (v: unknown): v is { error: string } =>
  typeof v === "object" && v !== null && "error" in v;

interface Seg { speaker_id: string | null; speaker_label: string | null; start_time: number; end_time: number }

function transcriptStats(segs: Seg[]) {
  const bySpeaker: Record<string, { segments: number; seconds: number }> = {};
  let minStart = Number.POSITIVE_INFINITY;
  let maxEnd = 0;
  for (const s of segs) {
    const key = s.speaker_label ?? s.speaker_id ?? "(none)";
    const e = (bySpeaker[key] ??= { segments: 0, seconds: 0 });
    e.segments += 1;
    e.seconds += Math.max(0, s.end_time - s.start_time);
    minStart = Math.min(minStart, s.start_time);
    maxEnd = Math.max(maxEnd, s.end_time);
  }
  for (const v of Object.values(bySpeaker)) v.seconds = Math.round(v.seconds);
  return {
    segments: segs.length,
    speakers: Object.keys(bySpeaker).length,
    bySpeaker,
    firstStart: segs.length ? minStart : null,
    lastEnd: segs.length ? maxEnd : null,
  };
}

/** Content-free DOM state: segment count, visible labels, toasts, strip. */
interface DomState { domSegments: number; visibleLabels: Record<string, number>; toasts: { cls: string; text: string }[]; state: string | null; alerts: string[] }
async function domState(): Promise<DomState> {
  return (await browser.execute((labels: string[]) => {
    const segs = document.querySelectorAll("[data-segment-id]");
    const visibleLabels: Record<string, number> = {};
    for (const el of Array.from(document.querySelectorAll("[data-segment-id] .ag-label"))) {
      const l = el.textContent ?? "";
      const key = /^(Speaker \d+|speaker[-_ ]?\w+|deepgram-\d+)$/i.test(l) || labels.includes(l) ? l : "(other)";
      visibleLabels[key] = (visibleLabels[key] ?? 0) + 1;
    }
    const toasts = Array.from(document.querySelectorAll(".notifications .notification")).map((n) => ({
      cls: n.className,
      text: (n.textContent ?? "").slice(0, 240),
    }));
    const state = document.querySelector(".workspace-switcher__state")?.textContent ?? null;
    const alerts = Array.from(document.querySelectorAll('[role="alert"]')).map((n) => (n.textContent ?? "").slice(0, 240));
    return { domSegments: segs.length, visibleLabels, toasts, state, alerts };
  }, LABELS)) as unknown as DomState;
}

function graphCounts(g: unknown) {
  if (isErr(g) || !g) return g;
  const snap = g as { nodes: { name?: string; entity_type?: string }[]; links: unknown[]; stats: unknown };
  const types: Record<string, number> = {};
  for (const n of snap.nodes) types[n.entity_type ?? "?"] = (types[n.entity_type ?? "?"] ?? 0) + 1;
  return {
    nodes: snap.nodes.length,
    links: snap.links.length,
    stats: snap.stats,
    types,
    hasLabelNode: LABELS.map((l) => snap.nodes.some((n) => n.name === l)),
    anonSpeakerNodes: snap.nodes.filter((n) => /^Speaker \d+$/.test(n.name ?? "")).length,
  };
}

function notesCounts(a: unknown) {
  if (isErr(a) || !a) return a;
  const art = a as { notes: { notes: { body: string; title: string }[]; last_sequence: number } | null; projection_events: unknown[]; basis_unavailable?: unknown };
  const notes = art.notes?.notes ?? [];
  return {
    notes: notes.length,
    lastSequence: art.notes?.last_sequence ?? null,
    projectionEvents: art.projection_events.length,
    basisUnavailable: art.basis_unavailable ?? null,
    mentionsLabel: LABELS.map((l) => notes.some((n) => n.body.includes(l) || n.title.includes(l))),
    mentionsAnon: notes.filter((n) => /Speaker \d+/.test(n.body)).length,
  };
}

function materializedGraphCounts(m: unknown) {
  if (isErr(m) || !m) return m ?? null;
  const g = m as { nodes: { name: string }[]; edges: unknown[]; last_sequence: number };
  return {
    nodes: g.nodes.length,
    edges: g.edges.length,
    lastSequence: g.last_sequence,
    hasLabelNode: LABELS.map((l) => g.nodes.some((n) => n.name === l)),
  };
}

async function sample(phase: string, sessionId: string | null) {
  const [transcript, graph, pipeline, runtime, dom] = await Promise.all([
    invoke<Seg[]>("get_transcript", {}),
    invoke("get_graph_snapshot"),
    invoke("get_pipeline_status"),
    invoke("get_projection_runtime_status_cmd"),
    domState(),
  ]);
  const clusters = sessionId ? await invoke("list_session_speaker_clusters", { sessionId }) : null;
  const notes = sessionId ? await invoke("load_session_notes_artifacts_cmd", { sessionId }) : null;
  const mgraph = sessionId ? await invoke("load_session_graph_artifact_cmd", { sessionId }) : null;
  record("sample", {
    phase,
    transcript: isErr(transcript) ? transcript : transcriptStats(transcript),
    graph: graphCounts(graph),
    notes: notesCounts(notes),
    materializedGraph: materializedGraphCounts(mgraph),
    clusters,
    pipeline,
    runtime,
    dom,
  });
  return { transcript, clusters };
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

function stopPlayer() {
  if (player && player.exitCode === null) player.kill();
  player = null;
}

describe("E1 real session", () => {
  after(() => {
    stopPlayer();
    record("restore", { volume: vol("unmute"), volumeSet: vol("set", process.env.E1_RESTORE_VOL ?? "1.0") });
  });

  it("captures, names speakers, stops and reloads", async () => {
    let sessionId: string | null = null;

    // ── Launch ─────────────────────────────────────────────────────────
    await $("#workspace-tab-capture").waitForDisplayed({ timeout: 60000 });
    const ps = spawnSync("powershell", ["-NoProfile", "-Command", "(Get-Process audio-graph | Sort-Object StartTime | Select-Object -First 1).StartTime.ToString('o')"], { encoding: "utf-8" }).stdout.trim();
    record("launch", { processStart: ps, shellDisplayedAt: new Date().toISOString() });
    try {
      await browser.setWindowSize(1680, 1050);
    } catch (e) {
      record("note", { setWindowSize: String(e).slice(0, 200) });
    }
    await sleep(4000);
    const settings = await invoke<{ asr_provider: { type: string; model?: string; enable_diarization?: boolean }; llm_provider: { type: string; model?: string }; diarization?: unknown }>("load_settings_cmd");
    if (!isErr(settings)) {
      record("settings", {
        asr: settings.asr_provider?.type,
        asrModel: settings.asr_provider?.model,
        asrDiarization: settings.asr_provider?.enable_diarization,
        llm: settings.llm_provider?.type,
        llmModel: settings.llm_provider?.model,
        diarization: settings.diarization,
      });
    }
    record("startup", { ...(await domState()) });

    // ── Source ─────────────────────────────────────────────────────────
    const sources = await invoke<{ id: string; name: string; source_type: unknown; is_default?: boolean }[]>("list_audio_sources");
    if (isErr(sources)) throw new Error(`list_audio_sources: ${sources.error}`);
    record("sources", { count: sources.length, types: sources.map((s) => s.source_type) });
    const system = sources.find((s) => JSON.stringify(s.source_type).toLowerCase().includes("system"));
    if (!system) throw new Error("no system source");
    record("systemSource", { id: system.id, name: system.name });

    let row: WebdriverIO.Element | undefined;
    await browser.waitUntil(async () => {
      for (const r of await $$('[role="checkbox"]')) {
        if ((await r.getText()).includes(system.name)) {
          row = r;
          return true;
        }
      }
      return false;
    }, { timeout: 30000, timeoutMsg: "system source row not found" });
    if ((await row?.getAttribute("aria-checked")) !== "true") await row?.click();
    record("sourceSelected", { checked: await row?.getAttribute("aria-checked") });

    // ── Audio + Start ─────────────────────────────────────────────────
    record("volume", { before: vol("state") });
    record("volume", { muted: vol("set", "0.05"), mute: vol("mute") });
    player = spawn("ffplay", ["-nodisp", "-autoexit", "-loglevel", "error", AUDIO], { stdio: "ignore" });
    await sleep(3000);
    const startBtn = await $('button[aria-label="Start"]');
    await startBtn.waitForEnabled({ timeout: 30000 });
    const startAt = Date.now();
    await startBtn.click();
    record("start", { clickedAt: new Date(startAt).toISOString() });

    await browser.waitUntil(async () => ((await domState()).state ?? "").includes("Live session"), { timeout: 60000, timeoutMsg: "never went live" });
    record("live", { msFromStart: Date.now() - startAt });
    const sid = await invoke<string>("get_session_id");
    sessionId = isErr(sid) ? null : sid;
    record("session", { sessionId });

    let firstTranscriptMs: number | null = null;
    while (Date.now() - startAt < 180000) {
      if ((await domState()).domSegments > 0) {
        firstTranscriptMs = Date.now() - startAt;
        break;
      }
      await sleep(500);
    }
    record("firstTranscript", { msFromStart: firstTranscriptMs });

    // ── Live loop ─────────────────────────────────────────────────────
    let named = false;
    while (Date.now() - startAt < CAPTURE_MIN * 60000) {
      const elapsedMin = (Date.now() - startAt) / 60000;
      const s = await sample("live", sessionId);
      if (player && player.exitCode !== null) record("note", { playerExited: player.exitCode });

      if (!named && elapsedMin >= NAME_AT_MIN && sessionId && Array.isArray(s.clusters)) {
        named = true;
        await nameSpeakers(sessionId, s.clusters as Cluster[]);
      }
      await sleep(SAMPLE_S * 1000);
    }

    // ── Stop ──────────────────────────────────────────────────────────
    const beforeStop = await invoke<Seg[]>("get_transcript", {});
    const stopAt = Date.now();
    const captureElapsedS = (stopAt - startAt) / 1000;
    await (await $('button[aria-label="Stop"]')).click();
    let stopUiMs: number | null = null;
    while (Date.now() - stopAt < 120000) {
      if (!((await domState()).state ?? "").includes("Live session")) {
        stopUiMs = Date.now() - stopAt;
        break;
      }
      await sleep(250);
    }
    stopPlayer();
    record("stop", {
      stopUiMs,
      captureElapsedS,
      segmentsAtStop: isErr(beforeStop) ? beforeStop : beforeStop.length,
      lastEndAtStop: isErr(beforeStop) ? null : transcriptStats(beforeStop).lastEnd,
    });
    for (const waitS of [5, 15, 30, 60, 120]) {
      await sleep((waitS - (Date.now() - stopAt) / 1000) * 1000);
      await sample(`post-stop+${waitS}s`, sessionId);
    }
    const listed = await invoke<{ id: string; status: string; segment_count: number; speaker_count: number; entity_count: number; duration_seconds: number | null }[]>("list_sessions", {});
    record("sessionsIndex", { rows: isErr(listed) ? listed : listed.map((r) => ({ id: r.id, status: r.status, segments: r.segment_count, speakers: r.speaker_count, entities: r.entity_count, duration: r.duration_seconds })) });

    // ── Reload from the Sessions browser ───────────────────────────────
    if (!sessionId) throw new Error("no session id");
    await (await $("#workspace-tab-sessions")).click();
    const selectBtn = await $(`[data-testid="session-select-${sessionId}"]`);
    await selectBtn.waitForDisplayed({ timeout: 30000 });
    await selectBtn.click();
    await sleep(5000);
    for (const lens of ["transcript", "notes", "graph", "timeline"]) {
      const tab = await $(`#sessions-lens-tab-${lens}`);
      if (!(await tab.isExisting())) {
        record("reloadLens", { lens, exists: false });
        continue;
      }
      await tab.click();
      const lensOpened = Date.now();
      // Notes and Graph show "Loading…" for 5-15 s on a 25-minute session.
      await browser.waitUntil(
        async () => !(await browser.execute((l: string) => (document.querySelector(`#sessions-lens-panel-${l}`)?.textContent ?? "").startsWith("Loading"), lens)),
        { timeout: 90000, interval: 500 },
      ).catch(() => undefined);
      const loadMs = Date.now() - lensOpened;
      await sleep(1000);
      const dom = await browser.execute((l: string) => {
        const panel = document.querySelectorAll(`#sessions-lens-panel-${l} [data-segment-id]`);
        const labels: Record<string, number> = {};
        for (const el of Array.from(document.querySelectorAll(`#sessions-lens-panel-${l} [data-segment-id] .ag-label`))) {
          const t = el.textContent ?? "";
          const k = /^(Speaker \d+|E1 Host|E1 Guest)$/.test(t) ? t : "(other)";
          labels[k] = (labels[k] ?? 0) + 1;
        }
        const alerts = Array.from(document.querySelectorAll('[role="alert"]')).map((n) => (n.textContent ?? "").slice(0, 240));
        const canvas = document.querySelectorAll(`#sessions-lens-panel-${l} canvas`).length;
        const text = document.querySelector(`#sessions-lens-panel-${l}`)?.textContent ?? "";
        // Short panel text is app copy (loading, empty, notices), never session content.
        return { segments: panel.length, labels, alerts, canvas, textLen: text.length, shortText: text.length <= 120 ? text : null };
      }, lens);
      record("reloadLens", { lens, exists: true, loadMs, ...dom });
    }
    const loaded = await invoke<{ transcript: Seg[]; graph: { nodes: unknown[]; links: unknown[] }; diarization_events?: unknown[] }>("load_session", { sessionId });
    record("reloadData", {
      transcript: isErr(loaded) ? loaded : transcriptStats(loaded.transcript),
      graph: isErr(loaded) ? null : graphCounts(loaded.graph),
      diarizationEvents: isErr(loaded) ? null : (loaded.diarization_events?.length ?? null),
      notes: notesCounts(await invoke("load_session_notes_artifacts_cmd", { sessionId })),
      materializedGraph: materializedGraphCounts(await invoke("load_session_graph_artifact_cmd", { sessionId })),
      clusters: await invoke("list_session_speaker_clusters", { sessionId }),
      dom: await domState(),
    });
  });
});

interface Cluster { cluster: { provider: string; timeline_id: string; speaker_id: string }; label: string; span_count: number; state: string }

async function ensureIdentityPanel() {
  const sel = 'section[aria-label="Speaker identity"]';
  if (await (await $(sel)).isDisplayed().catch(() => false)) return "pinned";
  const btn = await $('button[aria-label="Speakers"]');
  if (await btn.isExisting()) {
    await btn.click();
    await sleep(1000);
    return "drawer";
  }
  return "missing";
}

async function nameSpeakers(sessionId: string, clusters: Cluster[]) {
  const where = await ensureIdentityPanel();
  const top = [...clusters].sort((a, b) => b.span_count - a.span_count).slice(0, 2);
  record("nameStart", { where, clusters: clusters.map((c) => ({ ...c })) });
  for (const [i, c] of top.entries()) {
    const key = `${c.cluster.provider}:${c.cluster.timeline_id}:${c.cluster.speaker_id}`;
    const li = await $(`li[data-cluster-key="${key}"]`);
    if (!(await li.isExisting())) {
      record("nameResult", { key, ok: false, reason: "row missing" });
      continue;
    }
    const began = Date.now();
    await (await li.$("button=Rename")).click();
    const input = await li.$("input");
    await input.clearValue();
    await input.setValue(LABELS[i]);
    await (await li.$("button=Save name")).click();
    let status: string | null = null;
    let alert: string | null = null;
    await browser.waitUntil(async () => {
      const st = await $('section[aria-label="Speaker identity"] [role="status"]');
      const al = await $('section[aria-label="Speaker identity"] [role="alert"]');
      if (await st.isExisting()) status = await st.getText();
      if (await al.isExisting()) alert = await al.getText();
      return status !== null || alert !== null;
    }, { timeout: 30000 }).catch(() => undefined);
    record("nameResult", { key, label: LABELS[i], ms: Date.now() - began, ok: status !== null && alert === null, status, alert });
    await sleep(2000);
  }
  record("nameEnd", { clusters: await invoke("list_session_speaker_clusters", { sessionId }) });
}
```

Type-check them with `bunx tsc -p e2e/tsconfig.json --noEmit` before a long run.

### 5.2 What the driver does

1. Waits for the shell, records the process start time, sets the window to 1680 x 1050 so the `wide` layout tier pins the Speaker identity panel, and records the provider types and models from `load_settings_cmd`.
2. Calls `list_audio_sources`, finds the `SystemDefault` source and ticks its row in the source list.
3. Mutes the endpoint, starts `ffplay` on `podcast.m4a`, waits 3 seconds, clicks **Start** (`button[aria-label="Start"]`). Start is capture plus transcription in one action.
4. Times Start to "Live session" and Start to the first transcript row in the DOM.
5. Every `E1_SAMPLE_S` seconds, records a sample: `get_transcript` (segment count, speaker labels, seconds per label, last end time), `get_graph_snapshot` (node and link counts, node types, whether a node carries each E1 name), `get_pipeline_status`, `get_projection_runtime_status_cmd`, `list_session_speaker_clusters`, `load_session_notes_artifacts_cmd` (note count, whether any note mentions an E1 name or a `Speaker N` label), `load_session_graph_artifact_cmd` (materialized graph counts), and the DOM (transcript rows, visible speaker chips, toasts, alerts, the live-state text).
6. At `E1_NAME_AT_MIN`, names the two clusters with the most spans through the Speaker identity panel: **Rename**, type `E1 Host` or `E1 Guest`, **Save name**, then waits for the panel's status or alert line. These neutral names are used instead of the real speakers' names so the report stays content-free.
7. At `E1_CAPTURE_MIN`, clicks **Stop**, times Stop to "Ready", stops `ffplay`, and samples again at 5, 15, 30, 60 and 120 seconds after Stop.
8. Opens the **Sessions** destination, selects the session row (`[data-testid="session-select-<id>"]`), opens the Transcript, Notes, Graph and Timeline lenses, waits until each lens stops showing "Loading…" (up to 90 s), and records load time, counts, alerts, and the panel text when it is 120 characters or shorter (that is app copy such as a loading or coverage notice, never session content). Then it calls `load_session` and the two artifact loaders for the same session.
9. Restores the endpoint (unmute, volume `E1_RESTORE_VOL`, default 1.0) in `after`, even if the test fails.

Notes come from the automatic projection scheduler. The Capture destination has no **Synthesize notes** button (its document tile replaced `NotesPanel`); prose synthesis is offered only in the Sessions detail.

**Changes since E1.** The version above is what E3 should run. E1 ran it with two differences: it waited a fixed 4 s per lens, so on the 25-minute session the Notes and Graph lenses were still "Loading…" when sampled, and it looked for the Synthesize button (it recorded `exists: false`). E1 re-checked the lenses with a separate short spec that relaunched the app on the same data root, selected the session and sampled each lens at 1, 5, 15, 30 and 60 s; the lens wait above replaces that spec.

### 5.3 Run

Set every variable explicitly in a fresh shell. The E1 shell kept `E1_DATA` and `E1_METRICS` exported from a short smoke run, so the long run wrote into the smoke data root and metrics file.

```bash
env -u E1_DATA -u E1_METRICS \
  E1_DIR="$E1W" E1_CAPTURE_MIN=25 E1_NAME_AT_MIN=8 E1_SAMPLE_S=20 \
  APP_BINARY_PATH="$(cygpath -w "$PWD/src-tauri/target/release/audio-graph.exe")" \
  bunx wdio run e2e/wdio.real-session.conf.ts > "$E1/logs/run-wdio.log" 2>&1
cp "$APPDATA/audio-graph/logs/audio-graph.log" "$E1/logs/app-run.log"
```

A 3-minute smoke first (`E1_CAPTURE_MIN=3 E1_NAME_AT_MIN=1.5 E1_SAMPLE_S=15 E1_DATA="$E1W\\smoke-data" E1_METRICS=smoke-metrics.jsonl`) catches selector and timing problems for about 6 minutes of cost. The 25-minute run takes about 33 minutes end to end.

## 6. Reading the checks

All commands run in `$E1`. `M` is the metrics file of the run.

| Check | Records | How to read |
|---|---|---|
| a. Live transcript, saved | `firstTranscript.msFromStart`; last `live` sample `transcript.segments`, `transcript.lastEnd`; `reloadData.transcript` | Time to first row; segment count; minutes covered = `lastEnd / 60`. Saved = `reloadData` segment count equals the post-Stop count |
| b. Diarization | `transcript.bySpeaker` of the last sample | Distinct labels and seconds per label |
| c. Speaker identification | `nameStart`, `nameResult`, `nameEnd`; then `clusters`, `dom.visibleLabels`, `graph.hasLabelNode`, `notes.mentionsLabel`, `notes.mentionsAnon`, toasts; `reloadLens` labels | Rename succeeded; the name shows in the transcript chips, the cluster list and the graph; whether notes and other surfaces pick it up; whether it survives reload |
| d. Notes | `notes.notes` and `notes.lastSequence` per sample | Count, and whether it kept rising until Stop |
| e. Graph | `graph.nodes`, `graph.links`, `materializedGraph.nodes`, `.edges` per sample | Counts, and whether they kept rising |
| f. Stop | `stop.stopUiMs`; `stop.segmentsAtStop` vs the `post-stop+5s` sample; `stop.captureElapsedS` vs `lastEnd` | Stop duration; whether finals arrived after Stop; gap between the last word and Stop |
| g. Reload | `reloadLens`, `reloadData` vs the `post-stop+120s` sample; `sessionsIndex` | Same segment, note and node counts; lens alerts; index row status |
| h. Errors | `dom.toasts`, `dom.alerts` per sample; app log | Count toasts by class; count log `WARN` and `ERROR` by target and closed code |

Useful one-liners:

```bash
jq -c 'select(.kind=="sample") | [(.t|floor), .phase, .transcript.segments, .transcript.speakers, .graph.nodes, .graph.links, .notes.notes, .materializedGraph.nodes, .materializedGraph.edges, (.dom.toasts|length)]' M
jq -c 'select(.kind!="sample" and .kind!="sources")' M | cut -c1-600
jq -c 'select(.kind=="sample") | .dom.toasts[] | .cls' M | sort | uniq -c
```

Count log levels and closed codes without reading message bodies:

```bash
L=logs/app-run.log
awk '{print $3}' "$L" | sort | uniq -c
awk '$3=="WARN"||$3=="ERROR"{print $3, $4}' "$L" | sort | uniq -c | sort -rn
grep -o -E '(error_code|reason|code)=[a-z_]+' "$L" | sort | uniq -c | sort -rn
grep -c -i 'reconnect' "$L"
```

The saved settings set `log_level: trace`, so the log can contain provider payload fragments. Quote only levels, targets and `key=value` codes from it.

## 7. Cleanup

```bash
bun -e 'import {realDataFingerprint} from "./e2e/dataRoot.ts"; console.log(realDataFingerprint())' > "$E1/logs/real-root-fingerprint-after.txt"
diff "$E1/logs/real-root-fingerprint-before.txt" "$E1/logs/real-root-fingerprint-after.txt" && echo "real root untouched"
"$E1/venv/Scripts/python.exe" "$E1/vol.py" state      # muted false, scalar as before
tasklist | grep -i -E "ffplay|audio-graph"             # nothing left
rm "$E1/podcast.m4a"
rm e2e/wdio.real-session.conf.ts; rm -r e2e/real-session
```

Keep `$E1` (data root, metrics, logs) as evidence. Delete the virtual environment if space matters.
