# Real-session runbook (Windows)

This is the procedure for playing a long, two-speaker podcast through the desktop app on Windows and recording content-free results. It serves [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605): short confirmation runs after fixes, and the final run (E3). The first report, E1, is [`real-session-run-2026-11-28-baseline.md`](real-session-run-2026-11-28-baseline.md). E1 used an earlier version of this procedure; section 9 lists the differences.

The run drives the real compiled app through its own UI with the embedded WebdriverIO provider, plays the podcast as system audio, and writes one JSON line per observation. The kit's own scripts do the whole run, so it can be repeated exactly. They are in the appendix and are extracted from this file, not committed separately.

## Rules

- Provider calls go through the app's own credential store. Nothing in this procedure opens `credentials.yaml`, `credentials-state.yaml`, `config.yaml`, `settings.json` or the OS keychain, and nothing prints, copies or exports a key.
- Reports, issues and commits carry no transcript text, no audio and no key material: counts, durations, closed error codes, provider names and pass or fail only. The one file meant to leave the machine is `evidence/summary.json` (section 7).
- Every path the run writes is derived from one fresh directory under `%TEMP%`, outside the checkout. The only exception is the driver directory inside the checkout (section 5), which the run creates new and removes.
- The podcast audio comes from the show's public podcast feed, as a podcast app gets it: no YouTube, no browser cookies, no sign-in, no credentials. The first 34 minutes are kept in the kit's `audio\` directory (under `%TEMP%`, outside the checkout) and reused by every run of that kit; the full episode is deleted as soon as it is cut. The audio is never placed in the repository and goes when the kit is deleted.
- The selected output device is put back exactly as it was, on the same endpoint, when the run ends. With an explicit non-default output, the Windows default endpoint is never changed, lowered or muted by the kit; its id and state are sampled read-only.

### What the run promises about settings and credentials

The app runs in an isolated per-run profile (`AUDIOGRAPH_PROFILE_DIR=<run>\profile`) with the explicit read-only install switch (`AUDIOGRAPH_E2E_READ_INSTALL=read-only`). The switch is accepted only by an end-to-end (`wdio-e2e`) build with a valid profile and never in CI (`CI` or `GITHUB_ACTIONS`). While the mode is on:

1. **What the app reads from the install, and how.** Through its own code, the app reads the desktop install's canonical `config.yaml` (under identifier `com.rsac.audiograph`), with usage reporting off in the copy it uses; it never reads legacy `settings.json` and refuses to start if `config.yaml` is missing, unreadable or carries inline credentials. The run's profile must hold no settings file of its own: the app refuses to start if `<run>\profile\settings\config.yaml` exists, and never reads it. For provider keys, a separate read-only reader performs one OS keychain read per allowed key under the install's service name and reads `credentials-state.yaml` for deletion marks (without creating its folder); `credentials.yaml` is never opened, so a key kept only there reads as missing. Nothing is copied into the profile and nothing is written to the install or the keychain.
2. **What is refused while the mode is on.** Every credential save, set or delete is refused with a closed code before any store is called; `save_settings_cmd` is refused with a closed code; and any command that takes an endpoint or base URL from its caller refuses to fall back to a saved key.
3. **What the driver still never does.** The driver calls no settings or credential command and never opens Settings. It reads the planned-route chip after the app's own startup probe settles, and stops before playback with `failure_reason: "providers_not_ready"` if the strip still reads `planned: not configured`.
4. **What the kit checks afterwards.** Before the first launch and after the last process has gone, `run.sh` runs `scripts/real-folder-fingerprint.py` from the checkout (entry metadata only; no file contents, no path printed) and records `config_files_unchanged` (`true`, `false` or `"unavailable"`) and `config_files_changed_group` (`"none"`, the changed group name(s) or `"unavailable"`) in `evidence/run.json`. With the read-only mode nothing in the real folders may change, so `config_files_unchanged: true` is required on every machine and anything else fails acceptance. `run.sh` also checks that `<run>\profile\credentials` is absent or empty by listing count only (`profile_credentials_empty: true`, never opening any file) and fails acceptance on `false`. The real session root `~\.audiograph` is also checked with the metadata fingerprint in `e2e/dataRoot.ts` (`real_root_unchanged`).

The providers are recorded from what the UI already shows: the planned-route chip on the strip ("planned: Deepgram → OpenRouter"). The strip does not show models. If a report needs the model, read it by eye in Settings before the run, without saving, and write it into the report by hand.

## 1. Shell and tools

The commands assume:

| Tool | Used for |
|---|---|
| Git Bash from Git for Windows (bash 5 with `cygpath`, `sed`, `awk`, `find`, `sha256sum`, `date`) | every command block below |
| Windows PowerShell (`powershell.exe`) | temp-path, process and window lookups |
| Git | locating the checkout |
| Bun 1.3 or later | build, WebdriverIO, the kit's TypeScript helpers |
| Node | present on the E1 machine; `bunx wdio` may run WebdriverIO's CLI under it |
| `curl` (ships with Git for Windows) | the podcast feed and the episode audio |
| Python 3.10 or later | the kit's audio helper, in a kit-local virtual environment |
| `ffmpeg`, `ffprobe`, `ffplay` on `PATH` | cutting, checking and playing the audio, the loopback test tone |
| `jq` (optional) | the queries in section 7 |

The app must run in English: the driver matches English UI strings (button names, states and notices).

## 2. Build

The saved settings select Deepgram streaming ASR with provider diarization and an OpenRouter LLM. Speaker identification (the `identity` module) is not feature-gated, so the cloud build covers every check. The `diarization` (Sortformer) and `diarization-clustering` features are needed only for local diarization modes; `diarization.mode: provider` does not use them.

The WebDriver plugins are linked only with the `wdio-e2e` feature and the `tauri.e2e.conf.json` overlay, exactly as `.github/workflows/tauri-shell-e2e.yml` builds the app under test. From the checkout root:

```bash
bun install --frozen-lockfile
VITE_WDIO_E2E=1 bun run tauri build --no-bundle --ci --config src-tauri/tauri.e2e.conf.json -- --locked --no-default-features --features cloud,wdio-e2e
# -> src-tauri/target/release/audio-graph.exe
```

A cold build took 12 minutes on the E1 machine. Do not set `AUDIOGRAPH_EMBED_WINDOWS_TEST_MANIFEST` for this build: `build.rs` panics when it is set outside the debug profile. It is only for `cargo test` binaries.

To exercise reconnect recovery at a chosen point during Deepgram transcription, call the test-build command once from the WebdriverIO driver:

```ts
await browser.tauri.execute(({ core }) => core.invoke("force_deepgram_reconnect"));
```

The command interrupts the current socket. The usual reconnect ladder opens its replacement. A call without an active socket returns `no_active_deepgram_socket`.

## 3. The kit

The kit is the six files in the appendix plus a Python virtual environment. It lives in its own new directory under `%TEMP%`, outside the checkout, and can serve any number of runs. From the checkout root:

```bash
cd "$(git rev-parse --show-toplevel)"
TEMPU=$(cygpath -u "$(powershell -NoProfile -Command '[IO.Path]::GetTempPath()' | tr -d '\r')")
[[ -d "$TEMPU" ]] || { echo "no temp directory"; exit 1; }
KIT="${TEMPU%/}/audiograph-real-session-kit-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir "$KIT" || exit 1
bun -e '
const { readFileSync, writeFileSync } = require("node:fs");
const path = require("node:path");
const [doc, dir] = process.argv.slice(-2);
if (path.resolve(dir).toLowerCase().startsWith(process.cwd().toLowerCase() + path.sep)) throw new Error("kit directory is inside the checkout");
const names = new Set(["run.sh", "audio.py", "wdio.conf.ts", "session.e2e.ts", "logscan.ts", "summarize.ts"]);
const block = /<!-- kit: ([\w.]+) -->\n\x60{3}\w*\n([\s\S]*?)\n\x60{3}\n/g;
const seen = new Set();
for (const [, name, body] of readFileSync(doc, "utf-8").replace(/\r\n/g, "\n").matchAll(block)) {
  if (!names.has(name) || seen.has(name)) throw new Error(`unexpected kit block ${name}`);
  seen.add(name);
  writeFileSync(path.join(dir, name), `${body}\n`, { flag: "wx" });
}
if (seen.size !== names.size) throw new Error("missing kit blocks");
console.log(`wrote ${seen.size} kit files`);
' docs/ops/real-session-runbook.md "$(cygpath -w "$KIT")"
python -m venv "$(cygpath -w "$KIT/venv")"
"$KIT/venv/Scripts/python.exe" -m pip install -q comtypes==1.5.0 numpy==2.2.6 pycaw==20260927 SoundCard==0.4.6
echo "KIT=$KIT"
```

The extractor writes only the six named files, refuses to overwrite, and refuses a kit directory inside the checkout. The first run of a kit adds `audio\podcast-first-34min.mp3` (about 33 MB); later runs reuse it.

## 4. Runs

Close every AudioGraph window first: `run.sh` refuses to start while any `audio-graph.exe` runs, because the app's single-instance lock is shared with it. If the running copy belongs to another agent's test, wait until it has been gone for a minute; never close it from here. To see whose it is:

```bash
powershell -NoProfile -Command "Get-Process audio-graph -ErrorAction SilentlyContinue | Select-Object Id, StartTime, Path"
```

Only a path under this checkout's `src-tauri\target\release\` is this run's build. The check runs only at start. The log counts in `log-*.json` come from the run's own data root, which a copy launched without that data root does not write to. A copy that does use it shows as an extra archived log (section 7, "The app log").

Each command is complete. Run it from the checkout root in a fresh Git Bash; set `KIT` to the path the kit step printed.

```bash
cd "$(git rev-parse --show-toplevel)"
KIT='/c/Users/<you>/AppData/Local/Temp/audiograph-real-session-kit-<stamp>'
bash "$KIT/run.sh" preflight      # checks only, creates nothing
bash "$KIT/run.sh" smoke          # 3-minute capture, about 10 minutes end to end
bash "$KIT/run.sh" long           # 25-minute capture, about 40 minutes end to end
bash "$KIT/run.sh" reconnect      # long capture with one forced Deepgram reconnect
bash "$KIT/run.sh" reconnect-smoke # dry run of reconnect, about 20 minutes end to end
```

| Mode | Capture | Names speakers from | Samples every | Forced reconnect |
|---|---|---|---|---|
| `smoke` | 3 min | 1.5 min | 15 s | none |
| `long` | 25 min | 8 min | 20 s | none |
| `reconnect` | 25 min | 8 min | 20 s | 12 min |
| `reconnect-smoke` | 11 min | 1.5 min | 15 s | 3.5 min |

`reconnect-smoke` is a dry run of the mechanics of `reconnect`: the same driver steps, check i, exit grading and relaunch, so a fault in them shows up before a 25-minute run is spent on it. It is not a rehearsal. On the rehearsal audio its capture ends long before the bands the fixture's `coverage` step needs, so check c's Notes part stays `not_testable`, and `coverage` refuses the run (`run_not_full_reconnect`). It captures 11 minutes because the interface waits must all fit after the drop: the drop comes at the first sample from 3.5 min (up to 15 s later), and the waits can add up to 370 s (notice and marker 120, quick link 120, its click 10, the link 30, Undo 30, then 30 for the second link's button and 30 for the link). That ends by about 9.9 min, before the naming step's last chance 30 s before Stop (10.5 min); a 10-minute capture would not hold it. A naming or rename still due runs just before the drop and moves it later, normally by seconds. If those ran long as well, nothing is cut off: Stop is clicked only after the steps end, and the capture runs longer.

`run.sh` picks its own isolated profile (`<run>\profile`, with data root `<run>\profile\data`) and refuses to start if `AUDIOGRAPH_PROFILE_DIR`, `AUDIOGRAPH_DATA_DIR` or `AUDIOGRAPH_E2E_READ_INSTALL` is already set. It unsets `WEBVIEW2_USER_DATA_FOLDER` before each launch, and `wdio.conf.ts` sets `AUDIOGRAPH_PROFILE_DIR` and `AUDIOGRAPH_E2E_READ_INSTALL=read-only` while deleting `WEBVIEW2_USER_DATA_FOLDER` and `AUDIOGRAPH_DATA_DIR`. See `src-tauri/src/storage_roots.rs`. The script also refuses `E1_*` and `RS_*` environment variables except `RS_MUTE`, `RS_AUDIO_SOURCE`, `RS_OUTPUT_ENDPOINT`, and the two of the late re-link below. Set `RS_MUTE=0` to keep output unmuted at 5 % on devices whose loopback goes silent when muted. The two reconnect modes need a test build and a Deepgram streaming route. Each requests one socket drop at the first live sample at or after its minute in the table.

### Optional late re-link

In a reconnect mode the driver makes the link of check i as soon as a quick link is there, about a second after the restart notice. That is before any note carries the new speaker's anonymous label, so such a run says nothing about notes after a link ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)). Two variables make the link later:

| Variable | Meaning | Default |
|---|---|---|
| `RS_RELINK_MIN_S` | link no earlier than this many seconds after the restart notice, and then only once a note shows the anonymous label | unset: the option is off |
| `RS_RELINK_MAX_S` | link at this many seconds after the notice even if no note shows the label | `300` |

Both are whole seconds with 1 <= minimum <= maximum <= 600. `run.sh` refuses them outside a reconnect mode, and refuses `RS_RELINK_MAX_S` without `RS_RELINK_MIN_S`.

```bash
RS_RELINK_MIN_S=120 bash "$KIT/run.sh" reconnect
```

Link, Undo and link again are the same, only later, and check i is graded the same. The wait delays the samples, and in `reconnect-smoke` it can push the end of the interface steps past the time Stop would have been clicked; Stop then waits for them. Section 6 describes the steps and section 7 the numbers.

### Optional non-default render endpoint

Unset `RS_OUTPUT_ENDPOINT` for the original system-default/ffplay path. To isolate playback and capture on a second virtual output device that is not the system default, use the recommended exact form below. The leading `=` requires the whole friendly name to match, case-insensitively. The fragment form accepts one or more nonempty semicolon-separated fragments, all of which must occur in the name. If the intended device is disabled, a unique fragment match can select another active device. Supply the actual value only in the environment.

```bash
export RS_OUTPUT_ENDPOINT='=<full-friendly-name>'
bash "$KIT/run.sh" preflight
bash "$KIT/run.sh" smoke
```

Preflight and snapshot must each resolve exactly one active render endpoint, not the default, with an exact-id SoundCard render and loopback device. No default-device switch or per-app routing preference is set. The selected endpoint id stays in the private snapshot. The tone and loopback use that exact id; ffmpeg streams 48 kHz stereo PCM through a pipe to the kit-local SoundCard player on the same endpoint. No decoded file is created, even if the run is killed. `ffplay` remains the system-default player; it is not used for the explicit route because it does not provide a reliable Windows endpoint-id selector. The app must expose one supported `Device` output source whose id exactly matches the snapshot, and its checkbox must be the only one selected. There is no fallback to system-default capture. If validation, tone, capture, or restore fails, stop rather than switching devices.

`audio-before.json`, `audio-lowered.json`, `default-after-live.json` and `audio-restore.json` hold only numeric/boolean state and default identity equality. In default mode, lowering the selected endpoint changes the default itself, so `default_state_unchanged` is expected to be false in `audio-lowered.json` and `default-after-live.json` when volume or mute differs from the snapshot. In explicit mode the monitor samples only the multimedia role’s default render device, approximately every 0.5 seconds until restore. It cannot observe changes between samples, to the communications default or to per-application device preferences. The kit’s only device writes are volume and mute on the selected endpoint. A default mismatch fails the wrapper independently of the selected endpoint’s restore. The monitor stops when it loses the shell’s pipe or reaches its two-hour lifetime. The targeted player stops when it loses its driver’s pipe. Each helper allows two seconds to leave a blocked I/O call before terminating its own process. Cleanup gives the monitor a ten-second deadline. `run.json` records `specific_output`, `default_guard_status` for the explicit default check, monitor status and surviving targeted-player count. The actual name and id are never written to public evidence.

Player-clock diagnostic (#663): without the app, the nominal 40 s and 10 s
decoded playback probes did not finish within 80 s and 35 s respectively; the
instrumented shorter attempt did not report a completed first second. A
decode-only 10 s probe returned the expected 1,920,000 stereo PCM bytes in
0.129 s. Direct submissions of 48 kHz stereo PCM through the same endpoint
and 4,800-frame blocks advanced 9 s of audio between 0.985 s and 10.235 s
wall time (0.973 times wall-clock rate); with 48,000-frame blocks, 15 s
advanced between 4.077 s and 19.114 s (0.998 times wall-clock rate).
These are submission-clock observations, not loopback measurements; initial
buffering and native call timing differ. They suggest a block-size-sensitive
effect but do not isolate the cause of the prior rehearsal's drift or prove
a safe playback change. Retain the existing player and fit the actual
fixture clock; do not assume either of these rates applies to another run.
Every explicit-route run now measures its own rate
(`playback.positionPerPlayingSecond`, section 7).

#### Player progress (explicit route only)

A player can hang inside a decoder read or a device call without exiting, and
then no audio reaches the app although nothing has failed
([#663](https://github.com/Codeseys-Labs/audio-graph/issues/663)). On the
explicit route the player helper therefore writes
`<run>\private\player-progress.json`: frames handed to the device, its own
playing time in seconds, whether it has ended, and why (`stopped`,
`end_of_audio` or `owner_gone`). It replaces the file about once a second and
once more when it ends, from the playback thread itself, so a stuck call stops
the count. A replace that fails is skipped; it never stops playback.

The player and the default monitor learn that their owner has gone by polling
the pipe on their standard input, never by reading it: a blocking read on the
input pipe stalls any native library that inspects the standard handles while
it loads, and it stopped the player from ever starting.

- **Before Start.** The count must be above zero and seen to rise between 3 and
  8 seconds after launch. One block fits in the output buffer even when the output
  never drains, so a single non-zero count is not enough, and a count that rose
  and stopped before the 3 s mark is not either. Otherwise the driver
  records `playerNotAdvancing`, closes the player's input, waits 5 s, forces it
  if it is still there, and starts it once more. A second failure, or a player
  that cannot be removed, fails the live phase with `player_not_advancing`.
  Start has not been clicked: there was no capture and no provider call. A
  player that exits during the wait is `player_exited_early`, with no restart.
- **During the capture.** A count that has not advanced for 30 seconds fails
  the live phase with `player_stalled`. The driver looks while it waits and at
  every sample, so detection can take one slow sample longer than 30 s.
- **At Stop.** The count and the playing time are recorded with the capture time.

The default route plays with `ffplay`, which writes no progress. It keeps the
fixed 3-second pause before Start, has neither check, and reports no position.
A hung `ffplay` is caught only by the missing first transcript below, or not at
all if it hangs later.

#### No first transcript

If no transcript row appears within 180 seconds of reaching the Live session
state, the live phase fails at once with `no_first_transcript`, on both routes.
Read `audioReachedPipeline` (section 7) to see whether audio reached the app.

#### How a failed live phase ends

`provider_probe_timeout`, `providers_not_ready`, `player_exited_early`, `player_spawn_failed`,
`player_not_advancing`, `player_stalled` and `no_first_transcript` all take the same path: the driver
records a `failure` row with the closed reason, stops the player, clicks Stop if
Start was clicked and Stop was not, waits for an idle Ready, closes the app and
records the close. For `provider_probe_timeout` (the app's startup probe did not
settle within 30 s, so the strip says nothing yet) and for `providers_not_ready`
(the strip still reads `planned: not configured` after the probe settled), the driver
stops before starting the player, and `run.json` records the reason
in both `failure_reason` and `live_failure`. The live phase writes no `done` record, so the relaunch phase
does not run; the live log is still scanned and `run.json` and `summary.json`
are still written. `run.json` holds the reason in `live_failure`, the player
rows in `player`, and `summary.json` repeats it in `checks.a.liveFailure`.

In a fresh process there is no live transcript. Both `relaunchRow.saved.lastSegmentSaved` and `relaunchRow.saved.sameOrderWithLive` therefore read false. The saved order can still be compared across processes using the recorded digest.

The podcast remains the default. For check c, `RS_AUDIO_SOURCE=notes_fixture`
selects prepared two-voice rehearsal audio from `<kit>/audio/notes-fixture.mp3`
in `reconnect` mode. Keep its speaker and commitment timing metadata private.
The run records the fixture SHA-256 and grades commitment counts against the
observed capture and rename windows. This mode exercises the same live capture
and provider route with synthesized speech.

### A full rehearsal, in order

This is the whole sequence for the speaker rehearsal
([#667](https://github.com/Codeseys-Labs/audio-graph/issues/667)). Run it from
the checkout root in one Git Bash, with `KIT` set as above. Close AudioGraph
first. For the default playback route, leave out the `export` line; otherwise
set it once, in the exact form of "Optional non-default render endpoint".

```bash
export RS_OUTPUT_ENDPOINT='=<full-friendly-name>'

# 1. Dry run: the kit, the app and the reconnect mechanics work end to end.
bash "$KIT/run.sh" preflight
bash "$KIT/run.sh" reconnect-smoke

# 2. Build and verify the rehearsal audio (offline, below).
python scripts/notes-fixture.py build --kit "$(cygpath -w "$KIT")"
python scripts/notes-fixture.py verify --kit "$(cygpath -w "$KIT")"
python -B scripts/test-notes-fixture.py

# 3. The reconnect run on that audio.
RS_AUDIO_SOURCE=notes_fixture bash "$KIT/run.sh" reconnect

# 4. The run printed "run directory <Windows path>". Name it:
RUN="$(cygpath -u '<that Windows path>')"

# 5. Count the commitments of this run, then grade it again with them.
python scripts/notes-fixture.py coverage --kit "$(cygpath -w "$KIT")" --run "$(cygpath -w "$RUN")"
bun "$(cygpath -w "$KIT")\\summarize.ts" "$(cygpath -w "$RUN")" > "$RUN/evidence/summary.json"
```

6. Read `$RUN/evidence/summary.json`. `run.live_failure` is null and
   `redactedStrings` is 0. A full rehearsal is "8 of 8 plus i": `checks.a` to
   `checks.h` and `checks.i` each read `pass` (section 7). Before step 5, check
   c's Notes part reads `not_testable`, whatever the run did.

Step 4's path differs for every run. The dry run of step 1 has its own run
directory; it is not the one to grade here. If its check i or either launch's
close did not pass, look at why before step 3.

#### The rehearsal audio

On Windows, `scripts/notes-fixture.py` builds the prepared rehearsal from
`scripts/notes-fixture-dialogue.txt`. It needs Python 3.10+, Windows PowerShell
with the local .NET `System.Speech` synthesizer and enabled English voices of
two different genders, plus ffmpeg and ffprobe. No network speech service or
account is used. The synthesizer writes WAV clips directly to disk, never to
an output endpoint. The generator places alternating clips into fixed 13-second
slots on a 30-second grid, then encodes 2,040 seconds of audio as MP3. Fixed
slots give the same schedule; encoded bytes may vary with installed engine
and encoder versions. It refuses overlong clips, missing or unbalanced voices,
commitments outside the three specified windows, and forbidden labels.
Discussion and first-person commitment slots are separate.

The build writes `<kit>/audio/notes-fixture.mp3` and
`<kit>/audio/notes-fixture-metadata.json`, both private. It reports only the
hash, duration, scheduled commitment counts, and clip-duration shares. The
integrated close diagnostics now apply to every phase and keep the original
30-second wait. The older instrumentation command remains available for
retained, older kits only; do not apply it to a newly extracted kit.

#### Coverage

After the capture (steps 4 and 5 above), derive the run-local coverage file using the actual
capture/rename windows and a distinct role-to-confirmed-cluster match from
pre-rename saved speaker spans. The private comparison counts unique four-word
phrases of the authored dialogue per role, excludes shared phrases and refuses
ambiguous matches; it never emits words, ids or transcript text. `coverage`
checks the fixture and dialogue byte hashes, fits an affine mapping from
transcript time to fixture position using uniquely matched authored slots on
both connections, and refuses a boundary outside its commitment-free band or
with insufficient margin for the fitted residual. The margin is required
towards fixture speech only: the capture start needs none towards the start of
the fixture, and Stop needs none towards its end. It reports the boundary
margins and three separate commitment counts in run label order to
`evidence/fixture-corpus.json`, and writes precisely the existing count-only input
`<run>/private/corpus-coverage.json` (`before` and `after` arrays). The `after`
array includes both post-rename groups; the existing grader is unchanged.

For independent regrading without changing the retained evidence, pass
`--read-only` to `coverage`; it compares the new counts to the saved ones
without rewriting either file. The dialogue byte hash is preserved across Git
checkouts; a dialogue mismatch is distinct from a corrupted audio hash.

Keep the generated audio, metadata, and run-local coverage private; do not
commit any of them. Preserve the graded evidence until independent regrading.

For fixture shutdown and chronology diagnostics, `inspect --run <run>` finds the
live launch's log in `<run>\profile\data\logs\` (or legacy `<run>\data\logs\`
for runs recorded before profile isolation; refused with
`ambiguous_run_data_root` if both exist), by its level counts and forced-drop
marker against the kit's live log extract, and counts flat and canonical rows
and first-final arrival-order decreases. It prints them and writes them to
`evidence/fixture-inspection.json`. For a regrade, add `--read-only`: it prints
the counts and writes nothing. `--out <file>` writes them instead to a new file
under `%TEMP%` and outside the run folder, with nothing written into the run
folder. The two options are not taken together (`read_only_with_out`):
`--read-only` writes nothing anywhere. `--log` names one file of the run's logs
folder (`<run>\profile\data\logs\` or legacy `<run>\data\logs\`) and takes no file
elsewhere. Closed refusals: `ambiguous_run_data_root`, `no_run_logs_folder`, `no_run_log_file`,
`log_outside_run_data_root`, `live_log_not_scanned`, `live_log_identity_mismatch`,
`live_log_ambiguous`, `extra_run_log` (the summary's rule on the two scans'
archive counts, or more than one archived log in the folder now),
`read_only_with_out`, `out_inside_run`, `out_exists`. The close of each launch is
in `summary.json` (section 7, "Exit").

A phase counts as finished when the driver writes its `done` record. Either playback route exiting before the planned Stop records `player_exited_early` and fails the live phase; a spawn failure records `player_spawn_failed`. The exit record contains the numeric exit code or signal (not process output). Cleanup distinguishes an already exited player from a requested stop. Player failures appear in `run.player` and `run.live_failure`, not in the setup-only `run.failure_reason`; a provider route that stays unconfigured after startup records `providers_not_ready` in both `live_failure` and `failure_reason` before playback starts. The other closed live-phase reasons are under "How a failed live phase ends" above. The spec closes the app itself. If WebdriverIO teardown fails after a finished phase, `run.sh` reports the exit status and uses the completed evidence. If the app exits before the embedded WebDriver is ready, `run.json` records `startup_code`: the single closed `storage_root/<code_name>` line from the app's captured stderr, `none` when the app started, or `unknown` otherwise; no other stderr text is copied into `run.json` or `summary.json`. If audio is unavailable or too short, the run stops before touching the output device or launching the app. `evidence/run.json` records `started: false` with `audio_source_unavailable` or `audio_too_short`. A run that starts records `started: true`, `failure_reason: "none"` (unless stopped by `providers_not_ready`), and `audio_source` as `downloaded`, `cached`, or `notes_fixture`.

The exit status is non-zero when a phase did not finish (WebdriverIO's status, or 1), when `summary.json` could not be written, when `config_files_unchanged` is not `true`, when `profile_credentials_empty` is not `true`, when the audio restore failed, or when the script itself failed. `evidence/run.json` records every status, WebdriverIO's included.

## 5. What `run.sh` does

1. **Preflight.** Checks the environment rules above; that it runs at the root of an audio-graph checkout with `node_modules` installed; every tool in section 1; the kit's virtual environment and modules; the built app; that no `audio-graph.exe` runs; that `%TEMP%` (resolved with `[IO.Path]::GetTempPath()`) exists and is outside the checkout; and that the kit is outside the checkout. `preflight` stops here.
2. **Run directory.** Creates `%TEMP%\audiograph-real-session-<UTC stamp>-<mode>\` with `mkdir` (never reuses one), resolves it, and checks it is under `%TEMP%` and outside the checkout. Every other path comes from it:

   | Path | Holds | Leaves the machine |
   |---|---|---|
   | `profile\` | the app's isolated profile (`AUDIOGRAPH_PROFILE_DIR`); `profile\credentials\` must remain absent or empty | never |
   | `profile\data\` | the app's data root inside the profile: the session itself, transcripts included | never |
   | `profile\data\logs\` | the app's logs of this run, at its saved level | never; counted in place |
   | `download\` | the feed and the full episode while it is cut | deleted at the end |
   | `private\` | the endpoint snapshot, session and cluster identities, player PID, player stop file and progress counts (explicit route; a `.tmp` beside it if a replace failed), `private\wdio\<phase>\` captured backend/WebdriverIO logs, run-local comparison key and digest, optional corpus counts | never |
   | `evidence\metrics.jsonl` | the driver's scrubbed records | no; summarize it |
   | `evidence\summary.json` | the check table | **yes, this is the export** |
   | `evidence\log-*.json` | counts from the app log | through `summary.json` |
   | `evidence\real-folders-before.json` | per-group SHA-256 metadata snapshot from `scripts/real-folder-fingerprint.py` (no paths) | never |
   | `evidence\run.json`, `phases.jsonl`, `audio-*.json`, `loopback.json` | run status, close, isolation and restore outcomes, `startup_code`, levels | through `summary.json` |
   | `evidence\wdio-*.log`, `download.log` | WebdriverIO runner output, and `curl` and `ffmpeg` errors; may hold exception messages | never |

   The profile must be exactly `<run>\profile` and the data root must be exactly `<run>\profile\data`, both absolute Windows paths inside the run directory under `%TEMP%`, outside the checkout and not the real root. `wdio.conf.ts` checks both paths again before it starts the app, sets `AUDIOGRAPH_PROFILE_DIR` and `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, and deletes `WEBVIEW2_USER_DATA_FOLDER` and `AUDIOGRAPH_DATA_DIR`.
3. **Before anything changes.** Records the real-root fingerprint and takes the real-folders metadata snapshot with `scripts/real-folder-fingerprint.py --snapshot` into `evidence\real-folders-before.json`, then installs the cleanup handler (step 9) for exit, Ctrl+C and termination.
4. **Audio.** Reuses `<kit>\audio\podcast-first-34min.mp3` if it exists and is at least the capture length plus 2 minutes long. Otherwise it fetches the feed `https://api.substack.com/feed/podcast/69345.rss` with `curl` (https only, redirects followed only to https, no cookies) into `download\`, finds the item whose guid is `substack:post:176425744` (the Dwarkesh Patel episode with Andrej Karpathy, two speakers), downloads its `audio/` enclosure, cuts the first 34 minutes to a partial file in the kit, checks that it holds the full 34 minutes (whatever the mode, since later long runs reuse it), and only then moves it into place. Any failure here ends the run as not started (section 4). E1 played the YouTube copy of the same episode, so later runs hear the same conversation but not byte-identical audio.
5. **Driver directory.** Creates `e2e/real-session-<stamp>/` in the checkout with `mkdir` (it fails if the directory exists), copies in `wdio.conf.ts` and `session.e2e.ts`, and remembers exactly those two files.
6. **Output device.** Saves the selected output endpoint's id, mute bit and volume, and the default endpoint state to `private\endpoint.json` (refusing if it exists), then on that endpoint sets volume 5 % and mutes it (unless `RS_MUTE=0`), and reads both back. It plays a 6-second test tone, records 3 seconds of loopback from that endpoint, waits for the tone player to exit, and aborts if the loopback level is below 0.005 RMS. On a second virtual output device that is not the system default, a muted endpoint can still deliver the full tone to loopback.
7. **Live phase.** Unsets `WEBVIEW2_USER_DATA_FOLDER`, runs WebdriverIO with the live phase (section 6) using the run's profile and `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, keeps its exit status, then makes sure the app it launched is gone (step 9's close), checks whether the default output endpoint changed during the run, and scans the run's own app log in `<run>\profile\data\logs\` in place (section 7).
8. **Relaunch phase.** Only if the live phase wrote its `done` record: launches the same binary on the same profile (`<run>\profile`) with `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, reads the stored session (section 6), closes the app, and scans that launch's log in `<run>\profile\data\logs\`.
9. **Cleanup, on every exit.** In order: stops the tone player; stops the podcast player and waits for it (default: recorded PID of an `ffplay` process; explicit: private stop file, then only an owned helper process matching that run); closes any `audio-graph.exe` whose executable path is this checkout's build (never another copy), first with `CloseMainWindow` and a 30-second wait, then forced, and records which; restores the saved endpoint (volume first, then mute), reads it back, and ends the optional default-state monitor, warning loudly if either fails; deletes a partial audio cut if one was left; deletes the two driver files and removes the driver directory only if it is then empty; deletes `download\`; compares the real-root fingerprint and runs `scripts/real-folder-fingerprint.py --compare`, checks by listing count that `<run>\profile\credentials` is absent or empty, derives `startup_code` if a launch failed before WebDriver became ready; writes `run.json`; writes `summary.json`.

## 6. What the driver does

`session.e2e.ts` runs twice. It reduces content-bearing IPC results and page text inside the WebView before returning counts, flags and closed labels to the driver. The session and rename target identities and the run-local keyed display digest stay in the private state. `record()` replaces strings outside its allow-list with `<redacted>` and counts those records in `summary.json` as `redactedStrings`. Device names, endpoint ids, session ids, transcript, note, toast, alert, status and error text are excluded from `metrics.jsonl`.

**Live phase**

1. Waits for the shell and, up to 30 s, for the app's startup probe (`data-onboarding-probe`) to settle; a probe still pending after that records `failure` with `provider_probe_timeout` and aborts before the route is read; sets the window to 1680 × 1050 so the `wide` layout tier pins the Speaker identity panel; installs a notification observer in the page that counts every notification element added, by severity and by kind (question card naming an anonymous label, a renamed cluster's anonymous label, a run label, or other).
2. Records the planned-route chip. If the strip still reads `planned: not configured` (for example when a required key is absent from the OS keychain in read-only install mode), records `failure` with `providers_not_ready` and aborts before selecting audio sources or starting the player.
3. Calls `list_audio_sources`; requires exactly one source whose type is `SystemDefault` (default route) or a supported `Device` output whose exact device id matches the private snapshot (explicit route), and exactly one source row showing it; ticks it; aborts before Start unless it is then the only ticked row. The evidence records the source type, not its name or id.
4. Starts the player on the cut audio (`ffplay` for default, SoundCard on the decoded PCM for explicit). The default route waits 3 s; the explicit route waits 3 to 8 s for the frame count to rise above the first one a read succeeds in getting at or after the 3 s mark, restarts once, then fails with `player_not_advancing` (section 4). Then clicks **Start** (`button[aria-label="Start"]`; Start is capture plus transcription). Times Start to the "Live session" state (abort after 60 s) and Start to the first transcript row (up to 180 s from the Live session state; none fails the phase with `no_first_transcript`). `firstTranscript.msFromStart` counts from the Start click and `msFromLive` from the moment the strip read Live session.
5. At the mode's sample interval (section 4), takes a sample of transcript counts per speaker label and seconds, live graph counts and node types, stage states (the `capture` and `pipeline` stages carry no count: this app leaves both at zero), the player's progress on the explicit route, projection scheduler counters including each lane's `stale_discards_by_code`, speaker clusters, notes counts, materialized graph counts and coverage, the session's index row, and the DOM (live state, mounted transcript rows, speaker chips, visible toasts, alerts, observer counts). Additional diagnostic-only chronology records adjacent equal and backward starts, repeated segment ids, first/last time and per-label seconds for original and replacement Deepgram socket speaker ids (missing speaker ids are unclassified), and the refused-final counter. Saved reads record the same counts and equality of ordered ids/times with live; a private digest compares the saved order after relaunch. None of these additions changes a grading threshold. Each saved graph read is also reduced per speaker group inside the WebView: a group is a cluster from `list_session_speaker_clusters` with the speakers linked into it, and each group's counts leave the page with no label or origin (section 7, "Check c saved graph"). The driver keeps every sample's group counts in its memory; when a rename makes a group a target, it records that target's counts from the earlier samples as one `graphSpeakerBefore` record, and later samples carry them under `materializedGraph.speakers`. Saved reads also count the notes still active (`notes.active`) and read the saved timeline the way the Timeline lens does, at most 200 entries (`timeline.entries`, with the session's `total`).
6. From the mode's naming minute (section 4), or at the forced reconnect if it comes first and both speakers are there, as soon as two anonymous clusters with at least 2 spans exist, names the two largest through the Speaker identity panel: **Rename**, type `E1 Host` or `E1 Guest`, **Save name**. It classifies the panel's response (`renamed` only when the status line reads exactly "Renamed to <name>"), then reads the cluster list back and records whether that cluster now carries the name with state `user_confirmed`. It keeps waiting for the second cluster until 30 s before Stop; if two clusters never appear by then, check c is recorded as not testable. Each `nameResult` holds `questionToastsAtRename`, the observer's count of question notifications at that moment. Right before each rename and right after its read-back, the driver reads the saved graph for that speaker once more; a verified rename records the two reads as one `graphSpeakerAtRename` record, with the counts a sample holds.
7. At the capture length, clicks **Stop**, records the player's position (explicit route), and waits up to 60 s for the strip to read "Ready". `stop.toReadyMs` counts from when the Stop click returned and `toReadyFromStopClickMs` from just before the click began. Stops the player and waits for it to exit. Samples again at 5, 15, 30, 60 and 120 s after Stop, comparing the live transcript's last segment with the saved transcript. The 120 s sample also reads production note display and reduces check c evidence inside the WebView. After it, the driver records `stopCoverage`: what the app's Stop pass says about each lane (section 7, "Stop coverage per lane").
8. Opens **Sessions**, selects the session row, and opens the Transcript, Notes, Graph and Timeline lenses. Right after Stop the app shows the just-stopped session from the data it already holds and does not load it when its row is selected; that view keeps only the latest 500 segments and has no timeline. So the driver waits up to 5 s for the detail's **Saved version** control and, if it is there, presses it (once; it does nothing if the control is already on), which shows the session as saved. After a relaunch there is no such control: selecting the row loads the session. Each lens is polled until it leaves "Loading…" (up to 90 s) and classified as `loaded`, `empty`, `error`, `blank` or `timeout`, with any known notice (behind transcript, basis unavailable, projection gap, stale view). The Notes and Timeline lens records also hold `items`: the notes the lens lists, and the timeline blocks it draws. On the Transcript lens the driver also waits, within the same 90 s, for the stored session's Review pane, which loads before it shows rows. An app that offers no saved version keeps the resident view, which is read as it is when the 90 s end. The lens record's `review` says which of the two was read, and its `loadMs` includes this wait. On the Transcript lens, which opens with the last 200 segments, it presses the "Show N earlier segments" control until the first saved segment is mounted or the control is gone, at most 25 times (200 segments a press). It then scrolls to the top and records the presses, the rows mounted, why it stopped pressing (`first_mounted`, `control_gone`, `press_limit` when the bound is hit, `press_no_effect` when a press mounts nothing within 10 s) and whether the first saved segment is mounted.
9. Closes the app through its main window (`CloseMainWindow`, the same as clicking the window's X) and waits up to 30 s, whether or not the request was accepted (a hidden window does not accept it). The driver records `appClose` with close-request acceptance, elapsed milliseconds to observed process exit (null if not observed), whether it exited on its own within the wait, whether the kit requested a forced exit, and the observed ending actor. On timeout the kit attempts the fallback kill before WebdriverIO teardown, so a timeout remains `timeout` even if the kill succeeds. An unconfirmed termination is `unknown`, never graceful; the phase shell cleanup outcome and WDIO status remain separate evidence. `run.phase_closes` exports these observations for both phases (including nulls for an unobserved or unattempted close). `wdioTeardownEnded: false` means WebdriverIO's teardown did not end the process: either it was already gone before teardown (`processGoneBeforeWdioTeardown: true`), or it was still running after teardown and the phase's shell cleanup dealt with it (`processGoneBeforeWdioTeardown: false`, with `cleanup` of `graceful`, `forced` or `still_running`). Null means attribution is unknown, not that teardown was proven to end it. A failed live phase that issued Start but has not observed Ready first tries Stop (if it has not already clicked Stop) and polls for Ready with a 60 s polling budget (individual WebDriver calls retain their transport timeout), without the player-aware wait. `captureStoppedBeforeClose` is true when Ready was observed, false when this recovery could not confirm Ready (the app may still be capturing), and null when Start was not issued, including relaunch. `graceful` means only that the process went away by itself within the wait, regardless of whether the request was accepted; `closeRequested` and the observed process `exitCode` (null when not observed or unavailable) are separate facts. `none` means no matching process was present at close; its ending actor is unknown. `not_unique` means more than one matching process was present and the driver did not choose one to close. `error` means the close observation failed. `phaseRan` means the wrapper ran that WebdriverIO phase, not that a close request was issued. `run.player` exports the closed playback lifecycle records.

**Reconnect modes only: the restart notice and one re-link**

These steps happen at the forced reconnect, inside step 5, and again in the relaunch phase. Check i (section 7) grades them. They use the controls a person would use. No suggestion is confirmed or dismissed. Records hold counts, booleans, milliseconds and closed words; no speaker name or transcript text.

1. **A name before the restart.** If step 6 already renamed the largest speaker to `E1 Host` and the cluster list confirms it, that name is used (`testName: run_label`) and nothing is renamed again, so check c keeps its name. Otherwise the speaker with the most spans is renamed to `Kit Speaker A` through its card: **Rename**, the input, **Save name** (`testName: kit_name`); that speaker is then a third target of the saved graph reading (`kit_speaker`), with the same two reads around its rename. `renameBeforeReconnect` is `done`, `no_speaker` (no card within 60 s), `control_missing` (the panel, the card or a control is not there) or `refused` (the cluster list does not show the confirmed name within 30 s). A naming step still pending goes first when both speakers are there, so the rename here cannot take one of its two. With only one speaker there, this rename takes it, and step 6 then needs two other anonymous speakers. Then the reconnect is forced, and `forcedReconnect.sinceStartS` is the time it was forced (the fixture's `coverage` places the drop with it).
2. **Notice and marker.** Up to 120 s for the restart notice in the page and a restart marker in the live transcript. `reconnectNotice` records whether each was seen, the milliseconds from the forced reconnect, and the marker count.
3. **Link.** Up to 120 s for a quick link whose accessible name starts `Same as <name>: link `, preferring one whose speaker has a row after the last marker. With `RS_RELINK_MIN_S` set (section 4, "Optional late re-link"), the driver then waits before the click: until the minimum time since the notice has passed and at least one active note shows the anonymous label of this speaker, or until the maximum. It reads the session export about every 10 s for that, in the page, and keeps counts only. `reconnectLateLink` records `minS`, `maxS`, `waitedMs`, `sinceNoticeMs`, `notesAtLink`, `rowsAtLink` (mounted transcript rows showing that speaker's label), `linked` (whether the button was clicked) and `reason`: `note_shows_label`, `max_wait`, `notes_unreadable` (the maximum passed and the export never gave a count) or `no_notice` (nothing to wait from; it links at once). What the link tracks is read after the wait. 30 s after the click that made the link that stays (the second one, or the first if no Undo was offered), `reconnectLateLinkAfter` records how many notes still show the label (`notes`) and the time since that click (`sinceLinkMs`). Before the click the driver notes the ids of that speaker's rows after the marker (`trackedRows` is their number; the ids stay in its memory). The button is found in that speaker's card by its accessible name and clicked in one page call; if there is not exactly one enabled match for 10 s, the result is `link_gone` and the steps end. It then waits up to 30 s for **Undo** and for the tracked rows to show the name. Recorded: `trackedPresent` and `trackedNamed` (tracked rows still in the page, and those showing the name), `undoPresent`, focus (`undo`, `body` or `other`), whether the speaker's label is `anonymous` or `named`, and `beforeMarkerKept` (a row from before the marker that showed the name still does; null if there was none or it left the page). A marker is not a row.
4. **Undo.** Clicks **Undo** and waits up to 30 s. Recorded: whether Undo is gone (`undoGone`), whether the linked speaker's own card is back (`cardBack`), speaker cards before and after, focus (`card`, `panel`, `body` or `other`), and the same two tracked-row counts.
5. **Link again**, with the same quick link found the same way, so the session ends linked. Recorded: the result and the two tracked-row counts.
6. **After the relaunch**, on the Transcript lens: presses "Show N earlier segments" until a marker is in the page (at most 25 times), then records the marker count, whether the last marker's text equals `speakerIdentity.reconnect.reviewMarker` in the checkout's `en.json` (only that equality is recorded), the rows after it that show the name, and the numbers of quick links and restart notices in the page (reported).

`reconnectLink.result` is `done`, `undo_missing`, `no_quick_link` (none within 120 s, as with only one speaker), `no_test_name` (step 1 gave no name), `link_gone` or `panel_unavailable` (the identity panel could not be opened, so nothing after the forced reconnect was read). `reconnectRelink.result` is `done`, `undo_missing` or `no_quick_link`. A page error ends the steps without costing the capture and records `reconnectInterfaceError` with the step: `rename`, `notice`, `link`, `undo`, `relink` or `review`. A player failure during them still ends the live phase. The identity panel is pinned at the `wide` tier; otherwise the driver opens the Speakers drawer and closes it afterwards. These waits delay the next samples by up to about eight minutes in the worst case.

**Relaunch phase**

1. Starts the same binary on the same profile (`<run>\profile`), waits for the shell, installs the observer.
2. Reads the stored session's index row, notes, saved timeline and materialized graph counts (per target too, with the groups taken from the verified speaker history in the export), then repeats the note display probe and records whether the private digest agrees. The active-cluster IPC is scoped to the active session. Check c derives reload identities from the verified speaker history in the export of the stored session.
3. Reviews the four lenses as in step 8, then closes the app the same way.

Closing the app from inside the test ends the WebDriver connection before WebdriverIO's own teardown. WebdriverIO then reports the spec as `FAILED` and exits 1, with `DELETE /session/<id>` refused (`ECONNREFUSED`) and "Failed launching test session" in `private/wdio/<phase>/wdio.log`. That is the expected teardown after a normal close, seen in both phases of the first kit smoke: the `done` record in `metrics.jsonl` is the authority for the checks, and `run.sh` reports the teardown as a note (section 4). Any other error in `wdio.log` is a real failure.

## 7. Reading the checks

After a run, `evidence/summary.json` holds a `result` (`pass`, `fail` or `not_testable`) and the numbers for each check. Re-create it at any time with `bun "$(cygpath -w "$KIT")\\summarize.ts" "$(cygpath -w "$RUN")"`, with `RUN` set as in step 4 of "A full rehearsal, in order" (section 4).

**2026-12-06 — speaker-resolved graph reads (#735):** A materialized node with
`speaker_origin` displays the current user-confirmed group name only when
all spans of that origin agree on a group; otherwise it displays its
anonymous label. Linked active nodes in one confirmed group display as the
canonical origin's node (the earliest graph-order node if absent); edges
follow the representative, newly collapsed self-edges disappear, existing
self-edges remain, and duplicate folded relations keep the first edge id.
The live saved-graph view refreshes on speaker revisions independent of
Graph patches, as do reads after Stop, historical review, and session
export. Resolution is a view: materialized files, patch logs, and reducer
state retain stored names and bytes. Untied nodes and origin-free older
graphs are unchanged. See [panel Question A](../reviews/2026-12-06-panel-goal-6-designs.md#question-a-how-does-a-speaker-rename-reach-the-saved-graph-735).

| Check | Passes when |
|---|---|
| a. Live transcript, saved | A transcript row appears within 180 s of the Live session state (none fails this check and ends the live phase; `liveFailure` names it, and `audioReachedPipeline` says whether audio got that far). At Stop + 120 s, the saved and live segment counts match. No sampled live transcript has a start time earlier than the previous segment. The last saved end time is within 10% of the capture length, with at least 15 s of tolerance for short runs. Evidence contains counts and times only. `firstTranscriptMs` counts from the Start click; `firstTranscriptFromLiveMs`, reported, from the Live session state. |
| b. Diarization | At least two speaker labels each hold at least 5 % of the transcribed seconds. Reported: labels, segments, seconds and share per label |
| c. Speaker identification | Both eligible clusters were renamed and read back as `user_confirmed`. The first transcript chip sample after the rename, the live graph and the relaunched Transcript lens show both names. In the saved graph, each renamed speaker's tied node shows its name in every sample after the rename and after the relaunch ("Check c saved graph" below). Sample the saved lens after revealing earlier rows. No question notification uses a renamed cluster's anonymous label after rename. The Notes part uses the two display reads and corpus qualification described below; on the rehearsal audio it reads `not_testable` until the fixture's `coverage` step and a second `summarize.ts` (section 4, "A full rehearsal, in order", step 5). Exercised through **Rename**. |
| d. Notes | Notes exist, the count never falls across live samples, and it is higher at Stop than at mid-capture |
| e. Knowledge graph | Live and materialized node counts must each grow after mid-capture and never fall between successful live reads, with one allowance for the materialized count: between two consecutive reads it may fall by at most as much as its tied count (nodes with a speaker origin) fell, because a resolved read folds the tied nodes of linked speakers into one. A fall of untied nodes is a loss. `materializedFoldFalls` reports the falls the allowance covered and `materializedTied` the last tied count. A failed read supplies no sample. A successful read of an absent materialized graph counts as zero. The summary reports missing sample counts. If either series lacks its midpoint or last live count, growth is `not_testable` unless an observed failure already settles the check. |
| f. Stop | The strip returns to Ready within 60 s of Stop (a timeout fails), and the live transcript's last segment 120 s after Stop is in the saved transcript. This does not measure whether the last seconds of speech before Stop were transcribed. `toReadyMs` counts from when the Stop click returned; `toReadyFromStopClickMs`, reported, from just before the click began |
| g. Reload | 120 s after Stop, with the app still running, the session row reads `complete` with a duration. This in-process read is the evidence for #607: `active` exists only inside the running process, because a normal exit finalizes the row and the next launch marks a killed one `crashed`. After the relaunch the row still reads `complete`; this part is graded only when the live phase closed the app normally (`liveAppClose: graceful`), because a forced close leaves `crashed` by design. The relaunch, a fresh process, must read the same counts as the live end state: saved segments, notes, materialized nodes and edges (`sameAfterRelaunch`). Every lens reaches `loaded` with no notice, after Stop and after the relaunch (#608 shows as `behind_transcript`). The first saved segment is mounted after pressing "Show N earlier segments" until it is there or the control is gone, then scrolling to the top (#611, #630); graded in the live phase, reported for the relaunch. `firstSegmentAccess` holds the presses, the rows mounted before and after, and why the pressing stopped; `press_limit` and `press_no_effect` are failures of the control or the kit, so look before blaming the app. A session of 200 segments or fewer, every smoke included, has no such control and reads 0 presses. The Graph lens counts equal the materialized graph counts; both sides are resolved reads, so a fold of linked speakers' nodes shows on both. Reported, not graded: `notesLensMatchesSaved` (the Notes lens lists as many notes as are active in the saved notes) and `timelineLensMatchesSaved` (the Timeline lens draws as many blocks as the saved timeline read returns), each after Stop and after the relaunch, null when either side was not read. Each launch must also have closed cleanly: by its exit codes, and with the driver seeing the process go by itself ("Exit" below) |
| h. No crash, error toast or stuck state | At Stop + 120 s, neither `entity_extraction` nor `graph` reads `Running` (#609). The observer saw no error notification and no sample saw an alert region. The live log contains zero `ERROR` lines and zero refused transcript finals. A reconnect mode also requires IPC acceptance, one observed forced socket drop, and a reconnect attempt. |
| i. Restart notice and one re-link | The two reconnect modes only; other modes read `not_applicable`. The notice and the marker are seen within 120 s. The rows judged are the linked speaker's rows after the marker, tracked from before the click: the link gives every one still in the page the name, a row before the marker keeps the name, and **Undo** is offered. Undo takes the name off the tracked rows, removes its own control and brings the speaker's card back; the second link is `done` and puts the name back. After the relaunch the transcript has a marker with the review text and at least one row after it with the name. Focus after link and Undo is reported, never graded. `not_measured`: no speaker to name before the restart (whatever the notice did: the app then has none to show), or the notice and marker seen and `no_quick_link`. `not_testable`: no tracked row, or none left in the page at a step, with nothing else failing; `panel_unavailable`; `link_gone` |

A full rehearsal of the speaker work ([#667](https://github.com/Codeseys-Labs/audio-graph/issues/667)) is a `reconnect` run on the rehearsal audio with every check from a to h passing and check i passing: "8 of 8 plus i". Section 4, "A full rehearsal, in order", has the commands, the fixture `coverage` step included. A `reconnect-smoke` run is never one. `not_measured` is not a pass; run it again with audio in which two speakers talk on both sides of the restart.

**Short runs.** A smoke (3 minutes) checks that the kit and the app work end to end. Its b, c, d and e verdicts depend on the window: a second speaker may say little; the rename may come so late that no question notification or note follows it; and growth past mid-capture is measured over 90 seconds. Read b, c, d and e from a long run; do not report a smoke's b, c, d or e as an app result, and do not lower the thresholds to make a short run pass. The same holds for `reconnect-smoke`; its check i and exit checks are graded as in `reconnect`.

### Check c saved graph

The app ties a Person node to the speaker it stands for (`speaker_origin`: provider, timeline and speaker id) when it accepts a Graph patch, and the saved graph read shows that node under its speaker's current name ([#735](https://github.com/Codeseys-Labs/audio-graph/issues/735)). Check c reads this per rename target: `host` (`E1 Host`), `guest` (`E1 Guest`) and, in a reconnect mode where the kit renamed that speaker before the forced reconnect, `kit_speaker` (`Kit Speaker A`). A target's group is its cluster and every speaker linked into it. During capture the groups come from `list_session_speaker_clusters`; after the relaunch, from the verified speaker history in the export of the stored session. A group's anonymous labels are the labels its speakers had before any name.

At every saved graph read the WebView counts, for each target, over rows not invalidated:

| Field | Counts |
|---|---|
| `tiedNodes` | nodes tied to one of the group's speakers |
| `tiedNamed` | of those, the nodes whose name is the group's confirmed name |
| `tiedAnonymous` | of those, the nodes whose name is one of the group's anonymous labels |
| `tiedEdges` | edges with a tied node at either end |
| `tiedUpdatedBySequence` | the highest `updated_by_sequence` of the tied nodes (null with none) |
| `oldLabelNodes`, `oldLabelEdges` | nodes named with one of the group's anonymous labels, tied or not, and the edges on them |
| `oldLabelTied` | of those nodes, the ones tied to the group |
| `untiedPersonNamed` | untied Person nodes with the group's confirmed name |

Each read also records the graph's `lastSequence`, `tied` (every row with a speaker origin, as `nodes` counts every row) and `tiedUnknownOrigin` (tied rows whose origin is in no group; null when the groups could not be read). An app build that writes no `speaker_origin` reads zero tied nodes everywhere.

`checks.c.savedGraph.<target>` grades the rows after that target's rename (the rename verified as `user_confirmed`) and the relaunch row:

- `fail` with `failures`: `tied_node_not_named` (a row with a tied node that is not all named), `fold_did_not_hold` (more than one tied node in a row: the read did not fold the group into one) or `tied_node_lost` (no tied node in a row after one was seen, the relaunch included).
- `pass` when nothing failed, a tied node was seen, and the relaunch row has one.
- `not_testable` otherwise: no tied node after the rename, or no relaunch row (`reloadSample: false`). A target that was not renamed is null.

A successful read of an absent graph is a row with no tied node, during capture and after the relaunch, so a tied node seen before it reads as lost. A failed read, or one where the speaker groups could not be read, is no row.

`checks.c.savedGraph.result` passes when every target passes, fails when one fails, and is otherwise `not_testable`. It is part of check c. Reported with it, never graded: `samplesAfterRename`, `samplesWithTiedNode` and `firstSampleWithTiedNode` (seconds since Start; null without rows); `followedWithoutPatch`, true when the name changed between two rows and the tied node's `updated_by_sequence` did not, false when every such change came with a write, null when no change from the anonymous label to the name was sampled; `followedPair`, the two rows of that change with whether the graph's `lastSequence` moved between them; `oldLabelNodesMax`, `oldLabelEdgesMax` and `untiedPersonNamedMax` over the rows after the rename; and `rows`, every row with `afterRename`. The two reads around the rename itself are rows too (`stage` `before_rename` and `after_rename`): a few seconds apart, they leave a patch little time to come in between, so `followedWithoutPatch` usually rests on them. They are reported and never graded; the verdict reads the samples and the relaunch. `checks.c.materializedGraphNamed`, whether any saved node had the name at the last sample, is reported and no longer graded.

A saved graph read that could not use the session's speaker history shows tied nodes under their fallback labels and folds nothing; the app then logs `graph_speaker_labels_unavailable` at WARN. `graphSpeakerLabelsUnavailable` in `summary.json` counts those lines per launch (null without a counted log, or from a scan by an earlier kit). Read a `tied_node_not_named` or a `fold_did_not_hold` together with it: a count above zero says the read lacked the history; zero says the history was read and the name still did not show.

`checks.c.questionToastsAfterRename` reports, per rename, the question notifications of any kind the observer counted between that rename and the 120 s sample (null when either count is missing), beside the graded zero of `questionToastsWithRenamedAnonLabel`.

### Check c note display and corpus

The Notes check implements [§12.50](../designs/note-speaker-references.md#12-acceptance-tests). In each phase it selects active notes whose stored provenance is `projection_patch_v2` or `projection_patch_repair_v2`. It uses the `export_session_bundle` display for notes with references and the contract's unchanged title and active blocks (or legacy body) for notes without references. It counts every §5.6 match in those displayed fields whose anonymous label belongs to a currently user-confirmed cluster that the naming step renamed. The speaker check i links is confirmed too, but notes do not follow a speaker correction ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)), so its old label prohibits nothing; `checks.i.notesShowingLinkedLabel` reports, in each phase, how many of the same notes show it (a count, never graded; null when nothing was linked). A reference counts for a renamed cluster only when its validated range, exact cluster and production label-map entry agree with the rendered export. Plain mentions of run names have no bearing on the count. The fresh process compares HMAC-SHA-256 digests of the ordered title and body pairs with line endings normalized, using a key generated for this run. Only the equality flag is part of the evidence.

`checks.c.notesSpeakerRefs` reports the number of active v2 notes and notes without references, prohibited matches, resolved references by rename slot, and resolver and writer diagnostics. A prohibited match inside a verified unresolved reference is reported as such. If the matching snapshot has exactly one nonzero resolver failure class, the report names it. Other matches retain an unattributed count. The aggregate movement diagnostics describe repair and clamp behavior; the stored reader data omits literal-range and per-occurrence clamp provenance. Exact attribution of those matches needs a phase-scoped, content-free count by occurrence cause from the production path. Several aggregate counters can be nonzero for unrelated jobs or anchors.

The probe reads the eight §7.1 integers in `speaker_resolve_stats` alongside `speaker_labels` from `load_session_notes_artifacts_cmd`. The `speaker_revision` from that resolver call must match the verified export's replay length. The log scanner reads `references_stored`, `speaker_repairs`, `clamped_atoms`, `numbered_labels_accepted`, `first_draft_kept` and `offer_collisions` from the Notes movement line. It reads the closed `speaker_ref_repair_suspended` message from the executor. Repairs and first draft kept each take values of 0 or 1 per job. Writer counters cover the live phase, including jobs that leave no active note. Older kit records and absent or incomplete diagnostics yield missing evidence. An observed violation takes precedence.

For a qualifying long run, verify two commitments by each speaker before and two after their rename within the captured audio. The pinned podcast has prior two-speaker and rename evidence, but it cannot qualify: on 2026-12-05 two independent readers found no commitments by either speaker in any of the four windows (see the [acceptance report](real-session-run-2026-12-05-goal3-acceptance.md)), so its Notes result is always `not_testable`; use the rehearsal for check c. For other audio, an operator can review the cut offline and check the counts against the recorded capture bounds and each rename's click-to-acknowledgement window in `checks.c.notesSpeakerRefs.corpus`. These times are relative to player launch. Time since player launch is not necessarily audio position. Fit the mapping against the actual audio before counting commitment windows, or independently bound the mapping error and report the margin to both edges of every relevant commitment-free band. If uncertainty reaches a band edge, do not qualify the counts. Count only commitments clearly on the relevant side of the rename window, using the speaker assigned to each run label. Save only counts to `<run>/private/corpus-coverage.json` as `{"before":[2,2],"after":[2,2]}` with actual counts in E1 Host, E1 Guest order, then recreate the summary. Missing or insufficient commitments leave the Notes result `not_testable` unless a violation was observed. The fixture counts are an operator observation and do not require an additional provider call.

`checks.c.clustersAfterRelaunch` records the result of `list_session_speaker_clusters` after the relaunch. Because that command is scoped to the live session, a fresh launch refuses the stored session with the closed code `speaker_session_changed`, so this field records `{"error": "speaker_session_changed"}` (reported, never graded; reload identities come from the verified export).

A check whose evidence is missing (no +120 s sample, no relaunch record or exit scan for g, no log scan for h) reads `not_testable`, never `pass`. When `run.live_failure` is set and no transcript row was ever seen, b and d read `not_testable`: there was nothing to diarize or to take notes from. Also in `summary.json`: `route` (provider names from the strip), `run` (exit statuses, close and restore outcomes, `real_root_unchanged`, `config_files_unchanged`, `config_files_changed_group`, `profile_credentials_empty`, `startup_code`), `isolation` (the acceptance verdict over `real_root_unchanged`, `config_files_unchanged` and `profile_credentials_empty`), `redactedStrings` (should be 0; anything else means a reducer let text through and must be fixed before the evidence is used), and `logLive` / `logRelaunch`.

**Read `run.live_failure` first.** If it is not null the live phase ended early, and the `result` of checks b to h describes a run that was never completed, not the app. `checks.a.liveFailure` repeats the first such reason. For `player_not_advancing` and `player_stalled` the kit's playback failed, so check a is `not_testable` unless something else settles it.

**Did audio reach the app.** `audioReachedPipeline` (also in `checks.a`) comes from the live launch's log. `false` means the pipeline never created its resampler and no transcript row was seen: look at the player and the capture before the speech provider. Read it with `logLive.captureFlow`, which counts capture committed, capture receiving, pipeline started, pipeline first chunk (the resampler line), recoverable capture errors and capture stream ends. `null` means not measured: no log scan, no INFO lines at the saved log level, or rows arrived without that line (a 16 kHz source needs no resampler).

**Playback.** `playback.notAdvancingStarts` counts starts that were replaced before Start. At Stop, `positionAtStopS` is the audio handed to the device, `playingS` the player's own time at that count, `sinceLaunchS` the driver's time since launch, and `positionPerPlayingSecond` their ratio (1 is real time). The ratio is the measure of the slow player clock (#663). It is reported, never graded, and is null on the default route.

**Stale projection discards** (#665). `staleness.notes` and `staleness.graph` come from the last sample that read the runtime (`runtimeFrom`): jobs started, repair jobs started, scheduler stale discards, `discardsByCode`, and:

- `generatedTwicePercent`: repair jobs started over jobs started, the measure used for the 2026-12-05 baseline comparison. A job refused before its prompt (`beforePromptDiscards`, from the log) is repaired but was never generated the first time.
- `codeSharePercent`: of all discards counted by code, the shares of `non_tail_span_inserted` (a late result), `stale_span_revision` (a replaced interim) and `covered_span_count_mismatch`. The third is ambiguous, because it absorbs both of the others when they land in the compacted part of a basis. Report it as its own kind and never add it to either.
- `staleness.log`: the log's discard lines by lane, phase, code and level; `malformed`, lines that carry the marker but not the format (expected 0); and for late insertions the count, minimum, median, 90th percentile, maximum and counts at or below 0, 1000, 2000, 3000, 4000, 6000 and 8000 ms of `late_by_arrival_ms` (and the same for `late_by_speech_ms`). Percentiles are nearest rank.

Null means not measured, never zero: no jobs, no discards to take a share of, no runtime read, no log scan or no INFO lines, and no late insertion for the gap statistics. A run with no transcript has no staleness rate.

**Failed jobs and tokens per lane** ([#614](https://github.com/Codeseys-Labs/audio-graph/issues/614), [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613)). `projectionJobs` reads three lines of the live launch's log, `Projection job generation failed`, `Projection job apply failed` and `projection.job_tokens`. Their fields and closed codes are the app's, from [#727](https://github.com/Codeseys-Labs/audio-graph/pull/727): a build without that change writes no `projection.job_tokens` line and no cause fields. Per lane (`lanes.notes`, `lanes.graph`):

- `generationFailures`: one row for each `error_code`, `phase`, `provider_code` and `status_class` seen together, with its count. `applyFailures` the same for `error_code`, `apply_cause` and `operation`. `client_refused` includes a refusal at the transport's own check before a send.
- `jobs`: `lines` (one per job that reached generation, written when its worker ends), `byOutcome`, `calls`, `repair_calls`, `usage_reports`, and for each of the four token counts `sum`, `knownJobs` and `unknownJobs`. An `unknown` count is never added as zero; `sum` is null when no job had a number. `jobs` is null when the lane has no `projection.job_tokens` line.
- What the app counts: `calls` are those whose request was sent (0 for a call stopped before any send; a resend inside a call is not counted again), and `repair_calls` is the repair among them. `usage_reports` includes the usage on a reply that failed for want of a choice; only the reply that ended a call is read, so after a resend the tokens need not match what was billed. A token count is `unknown` also when the provider sent a value that is not a non-negative 32-bit integer. The outcome `unfinished` is a worker that unwound before any other outcome. A job whose process exits before its worker returns has no token line: a limit of the app, not a finding of the kit.

Beside the lanes, `format` is `fail` when any of these lines is not exactly its fixed form, `pass` when all are, and `not_testable` when there is none. `findings` counts such lines by line kind, lane (`unknown` when the line gave none), `finding` (`missing_field`, `field_order`, `unexpected_text` or `unlisted_value`) and field; nothing else is taken from them. `tokens` is `not_testable` when the log has no `projection.job_tokens` line, as from an older app build or a saved level without INFO, and `jobsInLog` says whether any job ran. `lines` counts the lines of each kind, rejected ones included. An older build's failure lines lack fields, so they read as `missing_field`. No rule across fields is checked. All of it is reported and never part of a check. `projectionJobs` is null without a counted log; the relaunch's reading is in `checks.h.logRelaunch.projectionJobs`.

**Projection coverage latency.** `coverageLatency` comes from the live launch's `projection.coverage_latency lane=<notes|graph> key=<integer> ...` lines, one per accepted projection patch (the app change is [#683](https://github.com/Codeseys-Labs/audio-graph/pull/683)). For each lane it holds `lines` and, for every key found, the count, minimum, median, 90th percentile (nearest rank) and maximum. The kit does not list the keys, so an added or renamed field appears under its own name. `malformed` counts lines with the marker but another lane, or anything that is not one `key=<non-negative integer>` per key after the lane; nothing from such a line is read. `coverageLatency` is null when the log has no such line (an app build without it, or no INFO lines), and a lane is null when it has no well-formed line. It is reported and never graded.

**Stop coverage per lane.** `stopCoverage` comes from the scheduler snapshot the app saves in the run's data root (`profile\data\projections\<session>.scheduler_queue.json`, field `stop_coverage`), read after the last sample after Stop. `result` is `read`, `no_snapshot`, `no_stop_pass` (the app ran none), `unreadable` or `no_session`. With `read`, `notes` and `graph` each hold the app's word: `covered`, `job_failed`, `deadline_exceeded`, `superseded` or `pending` (not settled when read); `unknown` is a word the kit does not know. Reported, never graded. `stopCoverage` is null when the live phase never got that far.

**Late re-link** ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)). `checks.i.lateLink` is null unless the run asked for it. Otherwise it holds the fields of `reconnectLateLink` and, under `after`, the 30 s count. The count at the end of the run is `checks.i.notesShowingLinkedLabel` (`stopPlus120`, and `reload` after the relaunch), which every reconnect run has. All of it is reported, never graded.

**The app log.** With `AUDIOGRAPH_PROFILE_DIR` set to `<run>\profile`, the app writes its data under `<run>\profile\data\` and its log under `<run>\profile\data\logs\audio-graph.log`, at its saved level (which at trace can include provider payload fragments), and archives it at the next launch on the same profile, leaving `%APPDATA%\audio-graph\logs\` untouched. `logscan.ts` is given the profile's data root (`<run>\profile\data`) and reads that file and no other; the kit never reads the logs folder under `%APPDATA%`. When it cannot count the run's log, `log-*.json` holds `{"unavailable": <reason>}`, `logScan` in `summary.json` names the reason per launch, and every check that reads the log has no evidence for that launch: `no_run_logs_folder` (an app build that logs elsewhere), `no_run_log_file`, `run_log_unreadable`, `log_outside_run_data_root` (the logs folder or the log is a link that leads elsewhere), `no_log_lines` or `log_starts_before_phase`. `logScan` reads `scanned` for a counted log and `no_scan` when the scan itself failed. A fresh run folder has no `logs` folder, so the live phase leaves only the active log, and the relaunch moves it to `audio-graph-<YYYYMMDD-HHMMSS>.log` and starts a new one. Further archives in the same second add a ten-digit counter before the extension, starting at `_0000000001`. `logscan.ts` counts the archived logs beside the active one, without reading them, before it reads that one and again after, also when it then gives up on it, and `summary.json` reports them as `archivedLogs.live` and `archivedLogs.relaunch`: expected 0, then 1. More means another copy used the same data root during the run; then every counted log reads `extra_run_log` in `logScan`, and no check takes evidence from either launch's log. `logscan.ts` reads the log right after each phase and emits only: line counts per level; `WARN` and `ERROR` lines counted by target and by known message template (`projection_apply_failed`, `projection_generation_failed`, `credential_store_warning`, `asr_reconnecting`, `session_export_bundle.response_large`, `session_export_bundle`, `graph_speaker_labels_unavailable`, a holdback or Stop code under its own name, otherwise `unlisted`; known close and shutdown codes at `WARN` are left to "Exit" and not repeated here), with `kind=Notes|Graph` where the line names a lane (`lane=notes` or the older `kind=Notes`); closed `error_code=` and `reason=` values; reconnect attempts; lines mentioning `network_unreachable` at any level; and receiver disconnects (one is the normal close at Stop). Keepalive send failures count under `asr_keepalive_failed`; stalled-socket and reconnect reasons appear as `reason=` codes. It also counts the app's close and shutdown codes ("Exit" below). It also counts the capture and pipeline lines of `captureFlow`, the `Projection stale discard` lines described above, and the `projection.coverage_latency` lines; these give numbers, closed words and the latency lines' field names only. `projectionProblemsBeforeForcedReconnect` and `projectionProblemsAfterForcedReconnect` split the failed Notes and Graph job lines (WARN and ERROR, by template, lane and `error_code`) at the forced reconnect's log line; the older names `projectionProblemsBefore` and `projectionProblemsAfter` hold the same counts for one more release, and `summary.json` adds the new names to a scan that has only the old ones. `graphSpeakerOrigins` counts the Graph job's `projection.graph_speaker_origins lane=graph tied=<n> shared_label_untied=<n> tied_merges_refused=<n>` lines and sums each field (null with no line); `malformed` counts lines with the marker in another form. `logging` counts the file logger's `logging/file_enabled mode=<archive|overwrite>`, `logging/level_applied level=<OFF|ERROR|WARN|INFO|DEBUG|TRACE>` and `logging/archives_purged` lines; a value outside those sets is counted as `unlisted_value` and other forms as `malformed`. `summary.json` reports both per launch as `graphSpeakerOrigins` and `logging`. Read them together with `levels.INFO`: zero counts can also mean the saved log level did not include INFO.

**Holdback and Stop codes.** `logLive.projectionStop` and `logRelaunch.projectionStop` count, per launch, each of `projection_stop.waiting_for_transcript_tail`, `projection_stop.transcript_tail_unconfirmed`, `projection_stop.policy_refused`, `projection_stop.superseded`, `projection_capture.coverage_unverified`, `projection_observation.clock_spawn_failed` and `projection_dispatch.stopped`, whole message only; `unknown` counts any other line that starts with one of those four prefixes (expected 0), except the retry lines below, which `projectionStop.retry` counts. `projection_dispatch.stopped` is logged at DEBUG, so a 0 at a saved level of INFO says nothing about it. Reported; a code logged at ERROR still counts for check h like any ERROR line. The offline tests fail when the source gains or loses one.

**Stop retry amendment, 2026-12-06.** Each lane can generate one new draft on
the failed, still-current final basis within its original attempt and time
budgets. The running lane keeps its existing status. After the deadline or
supersession, no patch is submitted to the writer. An admitted write retains
receipt recovery. The eligibility table is in [ADR-0045](../adr/0045-schedule-projections-on-per-kind-coalescing-slots-with-derived-coverage-heads.md#amendment-2026-12-06--one-retry-at-stop).
The rationale is in [Question B](../reviews/2026-12-06-panel-goal-6-designs.md).

The app emits these INFO lines. The lane is `notes` or `graph`.
`projectionStop.retry` counts them per launch: `started` by lane and cause,
`outcomes` by lane, outcome and cause (`none` unless the outcome is `failed`)
and `notRetried` by lane and reason. A value outside the closed sets is counted
as `unlisted_value`, never copied; a line with the marker in another form is
counted in `malformed` (expected 0). None is counted in `unknown`. `summary.json`
reports them as `stopRetry.live` and `stopRetry.relaunch`.

| Line | Closed fields |
|---|---|
| `projection_stop.retry_started lane=<lane> cause=<cause>` | The preceding generation or apply cause. |
| `projection_stop.retry_outcome lane=<lane> outcome=<outcome>` | `covered`, `deadline_exceeded`, `superseded`. |
| `projection_stop.retry_outcome lane=<lane> outcome=failed cause=<cause>` | Closed generation, apply or runtime cause, or `unknown`. |
| `projection_stop.not_retried lane=<lane> reason=<reason>` | `cause_never_retried`, `attempts_used_up`, `too_little_time_left`, `basis_no_longer_current`, `cause_unknown`, `retry_already_used`. |


**Projection job log fields** ([#614](https://github.com/Codeseys-Labs/audio-graph/issues/614), [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613)). Three lines say why a Notes or Graph job failed and what it spent. Every value is a closed code or a number; none carries provider text, a path, an id or transcript content. Fields are space-separated `key=value` pairs in the order shown, and every field is always present.

| Line (level, target `audio_graph::speech`) | Fields, in order |
| --- | --- |
| `Projection job generation failed` (WARN) | `lane=<notes\|graph> error_code=<generation cause> phase=<draft\|repair\|none> provider_code=<provider code\|none> status_class=<redirect\|client_error\|server_error\|none>` |
| `Projection job apply failed` (WARN) | `lane=<notes\|graph> error_code=<apply code> apply_cause=<apply cause\|none> operation=<operation\|none>` |
| `projection.job_tokens` (INFO) | `lane=<notes\|graph> outcome=<outcome> calls=<n> repair_calls=<n> usage_reports=<n> input_tokens=<n\|unknown> output_tokens=<n\|unknown> total_tokens=<n\|unknown> cached_input_tokens=<n\|unknown>` |

| Field | Closed set | Meaning |
| --- | --- | --- |
| generation cause | `route_refused`, `client_unavailable`, `client_refused`, `request_build_failed`, `prompt_build_failed`, `provider_call_failed`, `local_engine_failed`, `completion_truncated`, `completion_refused`, `completion_failed`, `completion_transport_lost`, `repair_prompt_failed`, `repair_exhausted`, `draft_unusable`, `executor_unavailable`, `executor_mismatch` (and `stale_basis`, which is never on this line: a stale prompt logs a `Projection stale discard` line instead) | No route for this provider; no client or engine configured or loaded; the job's client was replaced by a settings save or its slot is poisoned, found at the executor's check or at the transport's admission check before a send (a resend refused after an earlier send of the same call is this cause too, and that call is counted); the request's output schema could not be built; the draft prompt could not be built; an HTTP provider call failed, or the client stopped it before its send (a prompt policy block, an address that does not parse, a deadline that ran out first, a request the HTTP builder rejected; see `provider_code`, and `calls` for whether it was sent); a local engine call failed; the completion stopped at its length limit, was refused by the provider, ended unusable or empty, or lost its stream; the draft did not validate and the repair prompt could not be built; the draft and its repair both did not validate; a draft with unresolved speaker references could not be kept even with them cleared; no executor worker answered (none started, it ended, or the job was dropped from a full queue); the executor answered with another kind of result. Source: `ProjectionGenerationCause` in `src-tauri/src/llm/projection_job_log.rs`. |
| `phase` | `draft`, `repair`, `none` | The step the failure came from. `repair` covers the repair prompt and the repair call; `none` is before the draft call (route, prompt, executor). |
| `provider_code` | the `RuntimeErrorCode` wire values (`rate_limited`, `network_unreachable`, `timeout`, `provider_unavailable`, `protocol_error`, `invalid_response`, `request_rejected`, `credential_rejected`, `credential_expired`, `permission_denied`, `invalid_configuration`, `capacity_exhausted`, `policy_blocked`, `unsupported`, `cancelled`, `internal`), `credential_store`, `none` | Only for `provider_call_failed`; `none` otherwise. By status: 401 with a key sent `credential_rejected`, 402 `capacity_exhausted`, 403 `permission_denied`, 408 `timeout`, 429 `rate_limited`, 5xx `provider_unavailable`, any other 3xx or 4xx `request_rejected`. Without a status: a timeout is `timeout`, a failed connection `network_unreachable`, an unreadable answer `invalid_response`. |
| `status_class` | `redirect`, `client_error`, `server_error`, `none` | Only when the provider answered with a non-success status. |
| apply code (`error_code`) | unchanged: `patch_apply_failed`, `rotation_in_progress`, `session_mismatch`, `patch_basis_mismatch`, `save_notes_failed`, `save_graph_failed`, `projection_save_confirmation_pending`, `projection_storage_full`, `projection_invalid_history`, `projection_commit_refused`, `projection_uncommitted_attempt`, `projection_write_failed`, `event_writer_unavailable`, `event_enqueue_failed`, `session_changed_during_apply` | As before this change. |
| `apply_cause` | `wrong_kind`, `stale_sequence`, `graph_operation_in_notes_patch`, `note_operation_in_graph_patch`, `unsupported_operation`, `missing_edge_endpoint`, `missing_graph_node`, `missing_graph_edge`, `invalid_edge_weight_delta`, `merge_into_self`, `split_too_few_nodes`, `split_reuses_node_id`, `invalid_split`, `missing_note_to_reorder`, `missing_reorder_anchor`, `missing_note`, `missing_note_block`, `note_text_anchor_missing`, `note_text_anchor_ambiguous`, `none` (`stale_basis` is in the mapping but never logged here: a stale apply logs a stale discard) | Which apply error a `patch_apply_failed` was; `none` for every other apply code. An edge whose endpoint node does not exist is `missing_edge_endpoint`; an operation on a node, edge, note or block that does not exist (or is invalidated) is `missing_graph_node`, `missing_graph_edge`, `missing_note` or `missing_note_block`. Source: `ProjectionApplyError::log_cause` in `src-tauri/src/projections.rs`. |
| `operation` | `upsert_graph_edge`, `invalidate_graph_node`, `invalidate_graph_edge`, `strengthen_graph_edge`, `weaken_graph_edge`, `merge_graph_nodes`, `split_graph_node`, `reorder_note`, `upsert_note_block`, `invalidate_note`, `invalidate_note_block`, `replace_note_text`, `other`, `none` | The kind of operation the apply rejected, as the patch format names it; `none` when the error is about the patch as a whole or the code is not `patch_apply_failed`. |
| `outcome` | `accepted`, `superseded`, `stale_before_prompt`, `stale_at_apply`, `generation_failed`, `apply_failed`, `unfinished` | How the job ended. `superseded`: a newer job, a Stop or a session change took its place after generation and its patch was discarded unapplied. `unfinished`: the job reached generation and its worker ended without any of the other outcomes (it unwound). Exactly one `projection.job_tokens` line per job that reached generation, written when the job's worker ends; a job dropped before generation logs none. A worker that Stop stopped waiting for writes its line when it returns, so the line can come after the Stop's own lines. **Limit:** if the process exits before such a worker returns, that job has no line. An executor worker that ends mid-call is not `unfinished`: the job is answered `generation_failed` with `error_code=executor_unavailable`, and the calls sent before it ended are counted. |
| `calls` | integer | Model calls whose request was sent, answered or not: the draft, and the repair when there was one. A call counts once, when its first request is handed to the HTTP transport (the transport reports each send) or its local engine is invoked, also when the worker unwinds after that. A call stopped before any send counts zero: no route, no client, a refused admission, a prompt policy block, an address that does not parse, a deadline that ran out before the send, a request the HTTP builder rejected. Resends inside one call (a client's transport retry, or the same-route resend in JSON mode after a refused output schema) are not counted again, also when the resend is refused. |
| `repair_calls` | integer (0 or 1) | Of `calls`, the repair. |
| `usage_reports` | integer | Usage blocks received: one per reply that carried one, including a reply that failed validation for want of a choice. A call that failed without a reply has none. Within one call only the reply that ended it is read, so after a transport retry or a JSON-mode resend the counts need not be what was billed. |
| `input_tokens`, `output_tokens`, `total_tokens`, `cached_input_tokens` | integer or `unknown` | The provider's `prompt_tokens`, `completion_tokens`, `total_tokens` and `prompt_tokens_details.cached_tokens`, summed over the usage reports received, so a number is the whole job's only when `usage_reports` equals `calls`. `total_tokens` is the client's existing total and keeps that client's decoding: on the API client an absent total is the legacy 0 and a `null` or non-integer one fails the reply; on OpenRouter a `null` one is absent and a non-integer one fails the reply, which is then retried as a decode failure. The other three never affect the reply on either client: once the reply is accepted they are read from a second, separate parse of the same body, which can only leave a count `unknown`. In that parse a member that repeats is read at its last occurrence. (OpenRouter's own usage triple still decodes `prompt_tokens` and `completion_tokens` as it did before this change, so a non-integer one there fails the reply and is retried, as before; that is the triple's decoding, not the token line's.) A count is `unknown` for the whole job when there is no usage report, or when for at least one report: the count is absent; or it is not a non-negative integer within 32 bits. The three counts of the second parse are also `unknown` for a report in which `usage` is not an object, or in which that parse fails (nesting deeper than 128 levels, or a number out of range anywhere in the body). `total_tokens` follows its client there. On the API client it is `unknown` for a report in which the second parse does not find it, because the legacy 0 does not tell an absent total from a zero one. On OpenRouter it is the typed triple's total, so a `usage` that the triple accepts although it is not an object (an array in the triple's order) can still give a number while the other three are `unknown`. Never written as zero for a missing count. The native engine reports only `total_tokens`; the mistral.rs schema-constrained path reports nothing (`unknown`), and its JSON-mode fallback reports `total_tokens`. |

The test kit reads these lines: `projectionJobs` ("Failed jobs and tokens per lane" above) reads every field of all three and reports a line that does not have exactly this form, and the scan's count of `WARN` lines by template takes the first `error_code=` of a `projection_generation_failed` line, so those lines count by cause. The kit's tests compare its closed sets and field order with the source. The app's existing token total is unchanged.

### Exit

The app logs its close as fixed codes. `logscan.ts` counts each one per launch, whole message only, in `logLive.exit` and `logRelaunch.exit`:

- `close.hidden_capturing`, `close.capturing_no_tray`, `close.exit_requested`, `close.hide_failed`;
- `shutdown.begin`, `shutdown.exit`, `shutdown.exit.deadline`, `shutdown.watchdog_unavailable`, `shutdown.capture_ledger_uncertain`, `shutdown.capture_ledger_failed`;
- `shutdown.<step>.<outcome>`, where the step is `pre_exit_analytics`, `process_services`, `capture`, `status`, `session_workers`, `transcript_producers`, `transcript_writer`, `transcript_event_writer`, `projection_event_writer`, `autosave_join`, `graph_save`, `finalize`, `card_summary`, `app_workers` or `analytics`, and the outcome is `done`, `timeout`, `failed`, `absent`, `late`, `late_done`, `late_failed` or `abandoned`. The kit accepts every outcome for every step. The five save steps and `app_workers` can report late outcomes. A timeout starts a late wait against the shared grace deadline. `late_done` confirms completion and `abandoned` means grace expired, including on an armed exit.
- `shutdown.transcript_rows_unwritten count=<n>`, summed into `transcriptRowsUnwritten`;
- `capture_stop.transcript_tail_unconfirmed` and `capture_stop.session_workers_pending`. The latter records that Stop reached its deadline with session workers still running.

Before the final graph write, Exit reopens a session row previously completed by Stop. If an accepted transcript is still recovering, `shutdown.graph_save.done` records the first snapshot. Exit keeps the row open while callbacks, extraction and proposals drain. Successful finalization publishes the settled graph and counts, then completes the row using the original Stop time when available. If a graph replacement fails, Exit uses the entity count from the surviving snapshot when readable. An active row left after failure or exhausted grace becomes crashed on the next launch.

An `abandoned` save has reached the grace deadline. The process retains its worker handle during framework teardown. The display writer flushes its queued rows and each later final while publishers drain. An armed exit reserves one second of the 20-second watchdog budget for that teardown. If Tauri finishes cleanup early, AudioGraph uses the time left on the same deadline to join outstanding shutdown steps and disk writers before returning the desktop exit code. A blocked graph worker can still finish writing during that interval, while the row remains recoverable. If the index itself cannot be read or replaced, Exit still attempts the graph write and reports failure. In that case the previous index row can remain on disk.

Any other line starting `close.` or `shutdown.` is counted in `unknown_exit_code` (expected 0). It means the app gained a code the kit does not know: read the source before trusting the verdict. The offline tests fail when a step name or a code in `src-tauri/src` is unknown to the kit.

`summary.json` has `exit.live` and `exit.relaunch`. Each holds `closeRequestedToBeginMs`, `beginToExitMs` and `closeRequestedToLastLineMs` (from log timestamps; null is "not measured", never zero), `shutdownExitSeen`, `timeoutSteps`, `failedSteps`, `absentSteps`, `deadline` and `watchdogUnavailable` (counts), `lateCodes` (per step), `transcriptRowsUnwritten`, `transcriptTailUnconfirmed`, `unknown_exit_code`, every code's count, and `driverClose` (what the driver observed). A launch with no log scan, or a log with neither these codes nor any INFO line, is not measured.

A launch passes only when its log has a known `close.` or `shutdown.` code, nothing below failed, and `driverClose` is `graceful`. It reads `not_testable`, never `pass`, when the log is not measured, when the only such lines are unknown codes (the kit's list is behind the app, so the log says neither that the exit ran nor that it did not), or when the driver did not observe the close (`none`, `not_unique`, `error`, or no record).

Check g grades both launches, on top of its other conditions. `checks.g.exitFailures` names what failed:

| Reason | Meaning |
|---|---|
| `close_timed_out` | `driverClose` is `timeout`: the app was asked to close and its process was still there after the wait. It fails whatever the log holds, measured or not |
| `exit_codes_missing` | The driver closed the app (`graceful` or `timeout`) and the log has INFO lines but no `close.` or `shutdown.` line |
| `exit_deadline` | `shutdown.exit.deadline`: the 20 s watchdog ended the process. A late save it cut off has no outcome line; that is this failure, not a second one |
| `exit_not_reached` | A known `close.` or `shutdown.` code with neither `shutdown.exit` nor `shutdown.exit.deadline`. A close that only hid the window (`close.hidden_capturing`, `close.hide_failed`) or only asked for the exit is this |
| `late_save_failed` | A step other than `app_workers` reported `.late_failed` |
| `late_save_abandoned` | A step other than `app_workers` reported `.abandoned` |
| `worker_drain_incomplete` | `app_workers` reported `failed`, `late_failed` or `abandoned` |
| `transcript_rows_unwritten` | A positive unwritten row count |
| `save_step_failed` | `.failed` on one of the five save steps: `transcript_writer`, `transcript_event_writer`, `projection_event_writer`, `graph_save` or `finalize` |

Reported, not graded: a `.timeout` followed by `shutdown.exit`, a `.late` followed by `.late_done`, `.absent` on a writer step, the `.failed` of a step that saves no user data (it is in `failedSteps`) and `capture_stop.transcript_tail_unconfirmed`.

Queries over the scrubbed metrics, if you need more than the summary:

```bash
RUN='/c/Users/<you>/AppData/Local/Temp/audiograph-real-session-<stamp>-long'
M="$RUN/evidence/metrics.jsonl"
jq -c 'select(.kind=="sample") | [(.t|floor), .stage, .transcript.segments, .graph.nodes, .notes.notes, .materializedGraph.nodes, .dom.liveState]' "$M"
jq -c 'select(.kind=="lens") | {phase, lens, state, notices, loadMs}' "$M"
jq -c 'select(.kind=="nameResult")' "$M"
```

## 8. Cleanup and what is left

`run.sh` cleans up after itself (section 5, step 9). Afterwards, check its last lines and `evidence/run.json`:

- `audio_restore` is 0. If not, the terminal says `AUDIO NOT RESTORED`; set the output device back by hand.
- `ffplay_processes_left` is 0 and `app_close_at_cleanup` is `none` (the phases already closed the app) or `graceful`.
- `real_root_unchanged` is `true`, `config_files_unchanged` is `true` (`config_files_changed_group` is `"none"`), and `profile_credentials_empty` is `true`. `summary.json` carries the same verdict in `isolation.result` (`"pass"`).
- `startup_code` is `"none"`.
- `build` names what ran, taken before the live phase: `app_sha256` (the app executable), `kit_sha256` (each kit file; null for one that is not there), `commit` (the checkout's `HEAD`) and `tree_clean` (whether `git status` showed nothing). It is null when the identity could not be taken.
- `git status` in the checkout shows no `e2e/real-session-*` directory. If one is left, it held files the run did not create; look before deleting.

Left on the machine by design: the run directory (`profile\` with the data root `<run>\profile\data\` and the run's app logs `<run>\profile\data\logs\`, `private\` with the player's progress counts on the explicit route and captured WebdriverIO backend logs, and `evidence\`) and the kit with its cached audio. With `AUDIOGRAPH_PROFILE_DIR` set to `<run>\profile` and `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, the app writes no files into the real per-user folders and leaves `<run>\profile\credentials\` absent or empty. Delete the run directory when its report is merged; it holds the session's transcript and its logs. Delete the kit directory, and with it the cached audio, when no more runs need it.

### Troubleshooting

- **The app exits at startup before the embedded WebDriver is ready.** Read `startup_code` in `evidence/run.json`. It holds the single closed `storage_root/<code_name>` code printed on stderr (for example `storage_root/profile_dir_required`, `storage_root/read_install_requires_e2e_build`, `storage_root/read_install_invalid`, `storage_root/read_install_in_ci`, `storage_root/install_settings_missing`, `storage_root/install_settings_unreadable`, `storage_root/install_settings_inline_credentials`, `storage_root/install_settings_machine_credentials` or `storage_root/read_install_profile_has_settings`), or `"unknown"` if stderr held something else. No other stderr text is copied into `run.json` or `summary.json`.
- **`startup_code` is `storage_root/install_settings_machine_credentials`.** The install's settings select AWS Transcribe or AWS Bedrock with the default credential chain or a named AWS profile. Those credentials belong to the machine, not to the app's store, and read-only install mode does not use them. Choose access keys for that provider in the desktop app's Settings and save them there, or select another provider, then re-run `smoke`.
- **`failure_reason: "provider_probe_timeout"` before playback starts.** The app's startup probe was still pending 30 s after the shell appeared, so the planned-route chip was not read. It says nothing about which keys exist. In read-only install mode the probe reads the OS keychain; a keychain that prompts, or is slow to answer the end-to-end binary, shows up here. Re-run `smoke` once; if it repeats, report the reason as it is.
- **`failure_reason: "providers_not_ready"` before playback starts.** The planned-route chip stayed `planned: not configured` after the app's startup probe settled. In read-only install mode the app reads keys only from the OS keychain (honoring deletion marks in `credentials-state.yaml`) and never opens `credentials.yaml`. Save any missing key once in the desktop app's Settings so it is stored in the OS keychain, then re-run `smoke`. That works only when the desktop app saves to the keychain (its default, or `keychain_with_file_fallback` while the keychain accepts the save). With `AUDIO_GRAPH_CREDENTIAL_BACKEND=file` the save goes to `credentials.yaml` and the key still reads as missing.
- **`config_files_unchanged` is `false` or `"unavailable"`.** Read `config_files_changed_group` in `evidence/run.json`. A group name (`session data`, `credentials and logs`, `settings`, `models`, `local app data` or `test identifiers`) says which real storage group changed across the run; `"unavailable"` means the before/after metadata comparison could not run and does not count as unchanged.
- **`profile_credentials_empty` is `false`.** An entry appeared in `<run>\profile\credentials\` during the run, which is forbidden while read-only install mode is active.

## 9. Changes since E1

E1 ran an earlier driver. Its numbers stand, but these differences matter when comparing runs:

- E1 read provider types, models and the diarization setting with `load_settings_cmd`. Now the providers come from the route chip and the driver makes no settings call.
- E1 exported device names, cluster objects and short panel text, and copied the trace-level app log into its evidence folder. Now everything is reduced in the page, scrubbed, and the log is counted in place.
- E1 counted toasts only when a 20 s sample happened to see them. Now an observer counts every notification from before Start.
- E1 waited a fixed 4 s per lens, so the Notes and Graph lenses were still loading; it re-timed them with a separate relaunch. Now each lens is polled to a terminal state, and the relaunch is part of every run.
- E1 graded Stop on the time to Ready and on the segment count after Stop. Now f also requires the last live segment to be in the saved transcript, by id.
- E1 did not check the session row after a relaunch, access to the first saved segment, or post-Stop stage states as pass conditions. Now g and h do.
- E1 restored the output device to unmuted at 100 % on whatever endpoint was default at the end. Now the exact saved endpoint is restored to its saved state.
- E1 downloaded the audio from YouTube once per run. Repeated downloads from one machine later made YouTube demand a sign-in. Now the audio comes from the podcast feed, once per kit.
- Up to and including the final run of 2026-11-29 ([`real-session-run-2026-11-29-final.md`](real-session-run-2026-11-29-final.md)), the driver only scrolled the Transcript lens, so check g could not pass for a session over 200 segments. Now it presses "Show N earlier segments" first (#630).
- Up to and including that run, the Transcript lens's `loadMs` also counted the first-segment step (at least 2 s of scrolling and waiting). Now it stops when the lens is loaded, so it reads about 2 s lower for the same load.
- Up to and including the Goal 5 run ([#686](https://github.com/Codeseys-Labs/audio-graph/issues/686)), the driver could read the just-stopped session's resident Transcript lens just before the app replaced it with the Review pane. The first-segment step then found that pane still loading, with no rows and no control, and check g failed on a transcript that was there. Now the driver waits for the Review pane first.
- Up to the app change of [#737](https://github.com/Codeseys-Labs/audio-graph/issues/737), selecting the just-stopped session's row loaded it and replaced its ready lenses with Review panes, and the driver read the Review pane. Now the app keeps the ready lenses on that click, and the driver presses **Saved version** (there is no such control after a relaunch) to read the saved session, as before.
- Up to the Goal 5 runs, check c passed the saved graph when any saved node had the name, check e counted every fall of the saved node count as a loss, and the Stop retry lines counted as unknown Stop codes. Now check c grades the node tied to each renamed speaker in every sample after the rename and after the relaunch, check e allows a fall that the fold of tied nodes accounts for, and the retry lines have their own counts. `run.json` also names the build.
- E1's smoke and long runs shared one data root and one metrics file because variables leaked between shells. Now each run has its own directory and takes no overrides.
- Up to 2026-12-05 the kit clicked Start 3 s after launching the player, kept capturing with no first transcript, and sampled `capture` and `pipeline` stage counts that are always zero. One run captured for 25 minutes from a hung player. Now the explicit route requires progress, a missing first transcript ends the live phase, and those two counts are gone.
- Up to 2026-12-05 the kit counted three shutdown INFO templates and graded no part of the close, and had no check i. Now it counts the app's exit codes, check g fails on an unclean close, and a `reconnect` run drives the restart notice and one re-link.
- Up to the Goal 4 rehearsal of 2026-12-05 the kit scanned the log under `%APPDATA%`, did not count the holdback and Stop codes, filed failed jobs under no lane (the app has named it `lane=` since [#671](https://github.com/Codeseys-Labs/audio-graph/pull/671)), read no cause or token count of a job, recorded no Stop coverage per lane, and always linked at once. `inspect` always wrote into the run folder. Now the log is the run's own, and a run of an app build that does not log there has no log evidence.
- Up to [#772](https://github.com/Codeseys-Labs/audio-graph/issues/772), the kit set only `AUDIOGRAPH_DATA_DIR=<run>\data` and compared two roaming folders one level deep (`cfg_meta`), expecting `config_files_unchanged: false`. Now each run uses an isolated profile (`AUDIOGRAPH_PROFILE_DIR=<run>\profile`, data root `<run>\profile\data`, logs `<run>\profile\data\logs`) with `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, unsets `WEBVIEW2_USER_DATA_FOLDER` and `AUDIOGRAPH_DATA_DIR`, compares all real storage groups with `scripts/real-folder-fingerprint.py` (requiring `config_files_unchanged: true` and `profile_credentials_empty: true`), records `startup_code` on early exit, and stops before playback with `providers_not_ready` when the planned route stays unconfigured.

## Offline kit tests

Run the extracted-kit tests without an app or output device:

```bash
bun run test:kit
bun run verify:fast
```

`test:kit` runs `scripts/real-session-*.test.mjs` with Node and
`scripts/test-notes-fixture.py` with Python. It fails when it finds no test file,
when any file runs no test and, on Windows, when any test or suite is skipped or
marked todo.

They run the kit's own code against a stand-in app, player, device and log; they
play and record nothing. Several read `src-tauri/src` and fail when a log line,
an exit code or the list of staleness codes there no longer matches what the kit
counts; others read the speaker panel and transcript components and their English
strings. The player helper's tests need Python 3.10+, and the owner watcher's run
on Windows only, one of them under Git Bash. CI runs `test:kit` on a Windows
runner (job `Real-session kit tests (Windows)`) for every pull request and every
push to `master`, a change to this runbook alone included.

## Appendix: kit files

The extractor in section 3 writes each block below to the kit directory under the name in the comment above it.

<!-- kit: run.sh -->
```bash
#!/usr/bin/env bash
# Real-session run (#605). From the checkout root, in Git Bash:
#   bash "$KIT/run.sh" preflight   checks only; creates nothing
#   bash "$KIT/run.sh" smoke       3-minute capture
#   bash "$KIT/run.sh" long        25-minute capture
#   bash "$KIT/run.sh" reconnect   long capture with a forced Deepgram reconnect
#   bash "$KIT/run.sh" reconnect-smoke   11-minute dry run of reconnect
# Optional: RS_MUTE=0 keeps the output unmuted (volume 5 %) during the run.
#   RS_RELINK_MIN_S=<s> [RS_RELINK_MAX_S=<s>]  make a reconnect mode's link late
set -Eeuo pipefail

MODE=${1:-}
FORCE_RECONNECT_AT_MIN=0
case "$MODE" in
  preflight) ;;
  smoke) CAPTURE_MIN=3 NAME_AT_MIN=1.5 SAMPLE_S=15 ;;
  long) CAPTURE_MIN=25 NAME_AT_MIN=8 SAMPLE_S=20 ;;
  reconnect) CAPTURE_MIN=25 NAME_AT_MIN=8 SAMPLE_S=20 FORCE_RECONNECT_AT_MIN=12 ;;
  # A dry run of reconnect: long enough for every interface wait to run out.
  reconnect-smoke) CAPTURE_MIN=11 NAME_AT_MIN=1.5 SAMPLE_S=15 FORCE_RECONNECT_AT_MIN=3.5 ;;
  *) echo "usage: bash run.sh preflight|smoke|long|reconnect|reconnect-smoke" >&2; exit 64 ;;
esac
# The show's public podcast feed, read the way a podcast app reads it: no
# cookies, no sign-in, no credentials. The episode is pinned by its feed guid
# (Dwarkesh Patel with Andrej Karpathy, two speakers).
FEED_URL="https://api.substack.com/feed/podcast/69345.rss"
EPISODE_GUID="substack:post:176425744"
CUT_S=2040 # the first 34 minutes serve both modes

die() { echo "run.sh: $*" >&2; exit 1; }
FAIL_REASON=
# A run that cannot start names a closed reason in evidence/run.json.
not_started() { FAIL_REASON=$1; die "run not started: $1 ($2)"; }
note() { echo "run.sh: $*" >&2; }
ps1() { powershell -NoProfile -NonInteractive -Command "$1" | tr -d '\r'; }
lower_win() { cygpath -w -l "$1" | tr '[:upper:]' '[:lower:]' | sed 's/\\$//'; }
# inside CHILD PARENT: CHILD is PARENT or below it (both must exist).
inside() { local c p; c=$(lower_win "$1"); p=$(lower_win "$2"); [[ "$c" == "$p" || "$c" == "$p"\\* ]]; }

# ── Preflight: environment, checkout, tools, temp root ─────────────────────
for v in AUDIOGRAPH_PROFILE_DIR AUDIOGRAPH_DATA_DIR AUDIOGRAPH_E2E_READ_INSTALL; do
  [[ -z "${!v+x}" ]] || die "$v is set (the run sets its own profile and read-only install mode); unset it"
done
unset WEBVIEW2_USER_DATA_FOLDER
for v in $(compgen -v | grep -E '^(E1_|RS_)' || true); do
  [[ "$v" == RS_MUTE || "$v" == RS_AUDIO_SOURCE || "$v" == RS_OUTPUT_ENDPOINT || "$v" == RS_RELINK_MIN_S || "$v" == RS_RELINK_MAX_S ]] \
    || die "$v is set; the run derives every path itself, unset it"
done
# The late re-link of the reconnect modes: both times are seconds since the
# restart notice. Unset (the default), the link is made at once.
RS_RELINK_MIN_S=${RS_RELINK_MIN_S-}
RS_RELINK_MAX_S=${RS_RELINK_MAX_S-}
if [[ -n "$RS_RELINK_MIN_S" ]]; then
  RS_RELINK_MAX_S=${RS_RELINK_MAX_S:-300}
  [[ "$MODE" == reconnect || "$MODE" == reconnect-smoke ]] || die "RS_RELINK_MIN_S is for a reconnect mode"
  [[ "$RS_RELINK_MIN_S" =~ ^[1-9][0-9]{0,2}$ && "$RS_RELINK_MAX_S" =~ ^[1-9][0-9]{0,2}$ ]] \
    && (( RS_RELINK_MIN_S <= RS_RELINK_MAX_S && RS_RELINK_MAX_S <= 600 )) \
    || die "RS_RELINK_MIN_S and RS_RELINK_MAX_S are whole seconds, 1 <= minimum <= maximum <= 600"
else
  [[ -z "$RS_RELINK_MAX_S" ]] || die "RS_RELINK_MAX_S needs RS_RELINK_MIN_S"
fi
RS_MUTE=${RS_MUTE:-1}
[[ "$RS_MUTE" == 0 || "$RS_MUTE" == 1 ]] || die "RS_MUTE must be 0 or 1"
RS_AUDIO_SOURCE=${RS_AUDIO_SOURCE:-podcast}
[[ "$RS_AUDIO_SOURCE" == podcast || ( "$RS_AUDIO_SOURCE" == notes_fixture && ( "$MODE" == reconnect || "$MODE" == reconnect-smoke ) ) ]] \
  || die "RS_AUDIO_SOURCE must be podcast, or notes_fixture in a reconnect mode"

KIT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
# Native tools (bun, python) get Windows paths; not every bash converts /c/... for them.
KITW=$(cygpath -w "$KIT")
CHECKOUT=$(git rev-parse --show-toplevel 2>/dev/null) || die "run from inside the audio-graph checkout"
CHECKOUT=$(cd "$CHECKOUT" && pwd -P)
[[ "$(pwd -P)" == "$CHECKOUT" ]] || die "run from the checkout root ($CHECKOUT)"
[[ -f "$CHECKOUT/src-tauri/tauri.e2e.conf.json" && -f "$CHECKOUT/e2e/dataRoot.ts" && -f "$CHECKOUT/scripts/real-folder-fingerprint.py" && -d "$CHECKOUT/node_modules/@wdio/tauri-service" ]] \
  || die "not an audio-graph checkout with bun install done"
inside "$KIT" "$CHECKOUT" && die "the kit directory is inside the checkout"
for tool in bun node curl ffmpeg ffprobe ffplay powershell cygpath git; do
  command -v "$tool" >/dev/null || die "missing tool: $tool"
done
PY="$KIT/venv/Scripts/python.exe"
[[ -x "$PY" ]] || die "kit venv missing; see the runbook's kit step"
"$PY" -c "import pycaw.pycaw, soundcard, numpy" || die "kit venv lacks pycaw, soundcard or numpy"
SPECIFIC_OUTPUT=false
if [[ -n "${RS_OUTPUT_ENDPOINT+x}" ]]; then
  SPECIFIC_OUTPUT=true
  "$PY" "$KITW\\audio.py" validate || die "specific render endpoint validation failed"
fi
APP="$CHECKOUT/src-tauri/target/release/audio-graph.exe"
[[ -f "$APP" ]] || die "build the app first (runbook section 2)"
APPW=$(cygpath -w -l "$APP")
[[ "$(ps1 '@(Get-Process audio-graph -ErrorAction SilentlyContinue).Count')" == 0 ]] \
  || die "an audio-graph process is running; close it (it shares the single-instance lock)"
TEMPW=$(ps1 '[IO.Path]::GetTempPath()')
[[ -n "$TEMPW" ]] || die "could not resolve %TEMP%"
TEMPU=$(cygpath -u "$TEMPW")
[[ -d "$TEMPU" ]] || die "%TEMP% ($TEMPW) is not a directory"
inside "$TEMPU" "$CHECKOUT" && die "%TEMP% is inside the checkout"
HOMEW=$(ps1 "[Environment]::GetFolderPath('UserProfile')")
REAL_ROOT="$(cygpath -u "$HOMEW")/.audiograph"
if [[ "$MODE" == preflight ]]; then
  note "preflight passed: checkout $CHECKOUT, temp $TEMPW, app present, no app running"
  exit 0
fi

# ── Run directory: fresh, under %TEMP%, outside the checkout ───────────────
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
RUN="$TEMPU/audiograph-real-session-$STAMP-$MODE"
mkdir "$RUN" || die "$RUN already exists"
RUN=$(cd "$RUN" && pwd -P)
inside "$RUN" "$TEMPU" || die "run directory escaped %TEMP%"
inside "$RUN" "$CHECKOUT" && die "run directory is inside the checkout"
mkdir "$RUN/profile" "$RUN/profile/data" "$RUN/download" "$RUN/evidence" "$RUN/private"
RUNW=$(cygpath -w -l "$RUN")
PROFILEW="$RUNW\\profile"
DATAW="$PROFILEW\\data"
check_run_path() {
  local label=$1 dirp=$2 winp=$3
  [[ "$winp" =~ ^[A-Za-z]:\\ ]] || die "$label is not an absolute Windows path"
  inside "$dirp" "$RUN" || die "$label escaped the run directory"
  inside "$dirp" "$TEMPU" || die "$label escaped %TEMP%"
  inside "$dirp" "$CHECKOUT" && die "$label is inside the checkout"
  [[ "$(lower_win "$dirp")" != "$(cygpath -w "$REAL_ROOT" | tr '[:upper:]' '[:lower:]')" ]] || die "$label is the real root"
}
check_run_path "profile" "$RUN/profile" "$PROFILEW"
check_run_path "data root" "$RUN/profile/data" "$DATAW"
inside "$RUN/profile/data" "$RUN/profile" || die "data root escaped the profile"
DRV="$CHECKOUT/e2e/real-session-$STAMP"
RUN_START_MS=$(( $(date +%s) * 1000 ))
EV="$RUN/evidence"
PLAYER_STOP=$(cygpath -w "$RUN/private/player-stop")
REAL_FOLDERS_SCRIPTW=$(cygpath -w "$CHECKOUT/scripts/real-folder-fingerprint.py")
REAL_FOLDERS_SNAPW="$RUNW\\evidence\\real-folders-before.json"
REAL_FOLDERS_SNAP_OK=false
note "run directory $RUNW"

STARTED=false AUDIO_SOURCE=none AUDIO_FIXTURE_HASH=null SETUP_STATUS=0 WDIO_LIVE= WDIO_RELAUNCH= RESTORE_STATUS= TONE_PID= DEFAULT_STATUS= MONITOR_PID= MONITOR_STATUS= DRV_FILES=()
# What this run graded, set before the driver files go into the checkout; null until then.
BUILD_JSON=null
# The build's identity, as closed values: the SHA-256 of the app executable and
# of each kit file, the checkout's commit, and whether its tree was clean.
build_identity() {
  local f h kit= commit clean
  sha() { local s; s=$(sha256sum -- "$1" 2>/dev/null | cut -c1-64) || true; [[ "$s" =~ ^[0-9a-f]{64}$ ]] && echo "\"$s\"" || echo null; }
  for f in run.sh audio.py wdio.conf.ts session.e2e.ts logscan.ts summarize.ts; do
    h=$(sha "$KIT/$f"); kit+="${kit:+,}\"$f\":$h"
  done
  commit=$(git -C "$CHECKOUT" rev-parse HEAD 2>/dev/null) || commit=
  [[ "$commit" =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]] && commit="\"$commit\"" || commit=null
  if clean=$(git -C "$CHECKOUT" status --porcelain 2>/dev/null); then
    [[ -z "$clean" ]] && clean=true || clean=false
  else
    clean=null
  fi
  printf '{"app_sha256":%s,"kit_sha256":{%s},"commit":%s,"tree_clean":%s}' "$(sha "$APP")" "$kit" "$commit" "$clean"
}
snapshot_real_folders() {
  "$PY" -I "$REAL_FOLDERS_SCRIPTW" --snapshot "$REAL_FOLDERS_SNAPW" 2>/dev/null
}
# Compare real per-user folders with scripts/real-folder-fingerprint.py.
# Prints "<unchanged_json>|<changed_group>" (closed values only, never raw stderr).
compare_real_folders() {
  if [[ "$REAL_FOLDERS_SNAP_OK" != true || ! -f "$EV/real-folders-before.json" ]]; then
    echo '"unavailable"|unavailable'
    return 0
  fi
  local err rc=0
  err=$("$PY" -I "$REAL_FOLDERS_SCRIPTW" --compare "$REAL_FOLDERS_SNAPW" 2>&1 >/dev/null) || rc=$?
  err=$(printf '%s' "$err" | tr -d '\r')
  if [[ "$rc" == 0 ]]; then
    echo 'true|none'
    return 0
  fi
  local pat='^AudioGraph storage changed in: (.+)$'
  if [[ "$rc" == 1 && "$err" != *$'\n'* && "$err" =~ $pat ]]; then
    local groups="${BASH_REMATCH[1]}" g ok=true
    local IFS=','
    for g in $groups; do
      g="${g# }"
      case "$g" in
        "session data"|"credentials and logs"|"settings"|"models"|"local app data"|"test identifiers") ;;
        *) ok=false; break ;;
      esac
    done
    if [[ "$ok" == true ]]; then
      printf 'false|%s\n' "$groups"
      return 0
    fi
  fi
  echo '"unavailable"|unavailable'
}
# Check <run>\profile\credentials by listing count only; never open any file.
profile_credentials_empty() {
  bun -e '
    const fs = require("node:fs");
    const p = process.argv.at(-1);
    try {
      const st = fs.lstatSync(p);
      if (st.isSymbolicLink() || !st.isDirectory()) { console.log("false"); process.exit(0); }
      console.log(fs.readdirSync(p).length === 0 ? "true" : "false");
    } catch (e) {
      console.log(e && e.code === "ENOENT" ? "true" : "false");
    }
  ' "$PROFILEW\\credentials" 2>/dev/null || echo false
}
fingerprint() { (cd "$CHECKOUT" && bun -e 'import {realDataFingerprint} from "./e2e/dataRoot.ts"; console.log(realDataFingerprint())'); }
owned_app_pids() {
  ps1 "Get-CimInstance Win32_Process -Filter \"Name='audio-graph.exe'\" | Where-Object { \$_.ExecutablePath -eq '$APPW' } | ForEach-Object { \$_.ProcessId }"
}
stop_owned_app() {
  local pids; pids=$(owned_app_pids)
  [[ -z "$pids" ]] && { echo none; return; }
  for pid in $pids; do
    ps1 "\$p = Get-Process -Id $pid -ErrorAction SilentlyContinue; if (\$p) { [void]\$p.CloseMainWindow(); Wait-Process -Id $pid -Timeout 30 -ErrorAction SilentlyContinue }" || true
  done
  pids=$(owned_app_pids)
  [[ -z "$pids" ]] && { echo graceful; return; }
  for pid in $pids; do ps1 "Stop-Process -Id $pid -Force -ErrorAction SilentlyContinue; Wait-Process -Id $pid -Timeout 15 -ErrorAction SilentlyContinue" || true; done
  [[ -z "$(owned_app_pids)" ]] && echo forced || echo still_running
}
# The spec closes the app itself, so WebdriverIO's own teardown can fail after
# a complete phase. The phase's "done" record decides; the exit status is kept.
phase_done() { grep -q "\"kind\":\"done\",\"phase\":\"$1\"" "$EV/metrics.jsonl" 2>/dev/null; }
stop_player() {
  local pid
  if [[ "$SPECIFIC_OUTPUT" == true ]]; then
    # The targeted player cooperatively stops between PCM blocks. Only a
    # Python process with this run's unique stop-file and helper may be forced.
    touch "$PLAYER_STOP"
    ps1 "\$owned = @(Get-CimInstance Win32_Process -Filter \"Name='python.exe'\" | Where-Object { \$_.CommandLine -and \$_.CommandLine.Contains('$KITW\\audio.py') -and \$_.CommandLine.Contains('$PLAYER_STOP') }); foreach (\$p in \$owned) { Wait-Process -Id \$p.ProcessId -Timeout 15 -ErrorAction SilentlyContinue }; Get-CimInstance Win32_Process -Filter \"Name='python.exe'\" | Where-Object { \$_.CommandLine -and \$_.CommandLine.Contains('$KITW\\audio.py') -and \$_.CommandLine.Contains('$PLAYER_STOP') } | ForEach-Object { Stop-Process -Id \$_.ProcessId -Force; Wait-Process -Id \$_.ProcessId -Timeout 15 -ErrorAction SilentlyContinue }" || true
    return
  fi
  pid=$(sed -n 's/.*"playerPid":\([0-9]*\).*/\1/p' "$RUN/private/state.json" 2>/dev/null | tail -1)
  [[ -n "$pid" ]] && ps1 "\$p = Get-Process -Id $pid -ErrorAction SilentlyContinue; if (\$p -and \$p.ProcessName -eq 'ffplay') { Stop-Process -Id $pid -Force; Wait-Process -Id $pid -Timeout 15 -ErrorAction SilentlyContinue }" || true
}

wait_monitor() {
  local pid=$1 deadline=$((SECONDS + 10))
  while (( SECONDS < deadline )); do
    if ! kill -0 "$pid" 2>/dev/null; then wait "$pid"; return $?; fi
    sleep 0.1
  done
  return 124
}

cleanup() {
  local status=$? app_close player_left targeted_left=null
  set +e
  trap - EXIT INT TERM
  [[ -n "$TONE_PID" ]] && { kill "$TONE_PID" 2>/dev/null; wait "$TONE_PID" 2>/dev/null; }
  stop_player
  app_close=$(stop_owned_app)
  player_left=$(ps1 '@(Get-Process ffplay -ErrorAction SilentlyContinue).Count')
  if [[ "$SPECIFIC_OUTPUT" == true ]]; then
    targeted_left=$(ps1 "@(Get-CimInstance Win32_Process -Filter \"Name='python.exe'\" | Where-Object { \$_.CommandLine -and \$_.CommandLine.Contains('$KITW\\audio.py') -and \$_.CommandLine.Contains('$PLAYER_STOP') }).Count")
  fi
  if [[ -f "$RUN/private/endpoint.json" ]]; then
    "$PY" "$KITW\\audio.py" restore "$(cygpath -w "$RUN/private/endpoint.json")" > "$EV/audio-restore.json"
    RESTORE_STATUS=$?
    if [[ "$SPECIFIC_OUTPUT" == true && "$RESTORE_STATUS" == 0 ]]; then
      DEFAULT_STATUS=${DEFAULT_STATUS:-0}
      "$PY" -c 'import json,sys; sys.exit(0 if json.load(sys.stdin)["default_state_unchanged"] is True else 4)' < "$EV/audio-restore.json" || DEFAULT_STATUS=$?
    fi
    [[ "${DEFAULT_STATUS:-0}" == 0 ]] || note "default endpoint changed or could not be verified"
    [[ "$RESTORE_STATUS" == 0 ]] || note "AUDIO NOT RESTORED (exit $RESTORE_STATUS); restore the output device by hand"
  fi
  if [[ -n "$MONITOR_PID" ]]; then
    touch "$RUN/private/monitor-stop"
    wait_monitor "$MONITOR_PID"
    MONITOR_STATUS=$?
    [[ "$MONITOR_STATUS" == 0 ]] || note "default endpoint monitor failed or observed a change"
  fi
  [[ -n "${PARTIAL:-}" ]] && rm -f -- "$PARTIAL"
  for f in "${DRV_FILES[@]}"; do rm -f -- "$f"; done
  [[ -d "$DRV" ]] && { rmdir -- "$DRV" || note "left $DRV: it holds files this run did not create"; }
  if [[ -d "$RUN/download" ]] && inside "$RUN/download" "$RUN"; then rm -rf -- "$RUN/download"; fi
  local fp_after cfg_cmp cfg_unchanged cfg_changed_group creds_empty
  fp_after=$(fingerprint)
  cfg_cmp=$(compare_real_folders)
  cfg_unchanged=${cfg_cmp%%|*}
  cfg_changed_group=${cfg_cmp#*|}
  creds_empty=$(profile_credentials_empty)
  printf '{"mode":"%s","started":%s,"failure_reason":"%s","audio_source":"%s","audio_fixture_sha256":%s,"specific_output":%s,"default_monitor_status":%s,"default_guard_status":%s,"targeted_players_left":%s,"setup_status":%s,"wdio_live":%s,"wdio_relaunch":%s,"audio_restore":%s,"app_close_at_cleanup":"%s","ffplay_processes_left":%s,"real_root_unchanged":%s,"config_files_unchanged":%s,"config_files_changed_group":"%s","profile_credentials_empty":%s,"startup_code":"none","build":%s}\n' \
    "$MODE" "$STARTED" "${FAIL_REASON:-none}" "$AUDIO_SOURCE" "$AUDIO_FIXTURE_HASH" "$SPECIFIC_OUTPUT" "${MONITOR_STATUS:-null}" "${DEFAULT_STATUS:-null}" "${targeted_left:-null}" "$status" "${WDIO_LIVE:-null}" "${WDIO_RELAUNCH:-null}" "${RESTORE_STATUS:-null}" "$app_close" "${player_left:-null}" \
    "$([[ "$fp_after" == "$FP_BEFORE" ]] && echo true || echo false)" "$cfg_unchanged" "$cfg_changed_group" "$creds_empty" "$BUILD_JSON" \
    > "$EV/run.json"
  bun -e '
      const fs = require("node:fs");
      const path = require("node:path");
      const ev = process.argv.at(-1);
      const rows = (name) => fs.existsSync(path.join(ev, name))
        ? fs.readFileSync(path.join(ev, name), "utf8").split("\n").filter(Boolean).map(JSON.parse) : [];
      const metrics = rows("metrics.jsonl");
      const phases = rows("phases.jsonl");
      const file = path.join(ev, "run.json");
      const run = JSON.parse(fs.readFileSync(file, "utf8"));
      run.player = metrics.filter(r => r.phase === "live" && (["playerExit", "playerStop", "playerError", "playerNotAdvancing"].includes(r.kind)
          || (r.kind === "failure" && r.condition.startsWith("player_"))))
        .map(({kind, result, exitCode, signal, early, specific, condition, retired, attempt, frames, ended}) =>
          ({kind, result, exitCode, signal, early, specific, condition, retired, attempt, frames, ended}));
      // The closed reason that failed the live phase, a player one or not.
      run.live_failure = metrics.find(r => r.phase === "live" && r.kind === "failure")?.condition ?? null;
      if (run.failure_reason === "none" && ["providers_not_ready", "provider_probe_timeout"].includes(run.live_failure)) {
        run.failure_reason = run.live_failure;
      }
      // If a launch exited before the embedded WebDriver was ready, read the single
      // closed storage_root/* code from captured backend stderr; copy no other text.
      const startupCode = (phase) => {
        const wdioDir = path.join(path.dirname(ev), "private", "wdio", phase);
        const files = [];
        if (fs.existsSync(wdioDir)) {
          for (const name of fs.readdirSync(wdioDir).sort()) {
            if (/^wdio-.*\.log$/.test(name)) files.push(path.join(wdioDir, name));
          }
        }
        const readBackend = (filePaths) => {
          const out = [];
          for (const p of filePaths) {
            for (const line of fs.readFileSync(p, "utf8").replace(/\r\n/g, "\n").split("\n")) {
              const m = line.match(/\[Tauri:Backend(?::[^\]]+)?\] (.*)$/);
              if (m && m[1].trim()) out.push(m[1].trim());
            }
          }
          return out;
        };
        let lines = readBackend(files);
        if (lines.length === 0) {
          const fallback = path.join(ev, `wdio-${phase}.log`);
          if (fs.existsSync(fallback)) lines = readBackend([fallback]);
        }
        return lines.length === 1 && /^storage_root\/[a-z][a-z0-9_]*$/.test(lines[0]) ? lines[0] : "unknown";
      };
      const failedStart = ["live", "relaunch"].find((phase) =>
        (phase === "live" ? run.wdio_live : run.wdio_relaunch) !== null &&
        !metrics.some((r) => r.phase === phase),
      );
      run.startup_code = failedStart ? startupCode(failedStart) : "none";
      run.phase_closes = ["live", "relaunch"].map(phase => {
        const row = metrics.find(r => r.phase === phase && r.kind === "appClose");
        const cleanup = phases.find(r => r.phase === phase)?.app_close ?? null;
        return {phase, phaseRan: (phase === "live" ? run.wdio_live : run.wdio_relaunch) !== null,
          result: row?.result ?? null, elapsedMs: row?.elapsedMs ?? null, exitCode: row?.exitCode ?? null,
          captureStoppedBeforeClose: row?.captureStoppedBeforeClose ?? null, closeRequested: row?.closeRequested ?? null,
          exitedOnOwnWithinWait: row?.exitedOnOwnWithinWait ?? null, forceRequested: row?.forceRequested ?? null,
          // A shell cleanup of graceful, forced or still_running ran after WebdriverIO
          // returned and found the app alive: teardown did not end it, and it was not gone before.
          processGoneBeforeWdioTeardown: row?.processGoneBeforeWdioTeardown ?? (["forced", "graceful", "still_running"].includes(cleanup) ? false : null),
          wdioTeardownEnded: row?.wdioTeardownEnded ?? (["forced", "graceful", "still_running"].includes(cleanup) ? false : null),
          endedBy: cleanup === "forced" ? "kit" : row?.endedBy ?? "unknown", cleanup};
      });
      fs.writeFileSync(file, JSON.stringify(run) + "\n");
    ' "$RUNW\evidence" || { note "LIFECYCLE EVIDENCE FAILED"; status=1; }
  if [[ -f "$EV/metrics.jsonl" ]]; then
    bun "$KITW\\summarize.ts" "$RUNW" > "$EV/summary.json" || { rm -f "$EV/summary.json"; note "SUMMARIZE FAILED"; }
  fi
  if [[ -n "$FAIL_REASON" ]]; then
    note "run not started ($FAIL_REASON): no checks ran; see $RUNW\\evidence\\run.json"
  else
    note "evidence in $RUNW\\evidence (export only summary.json)"
  fi
  local p w
  for p in live relaunch; do
    [[ $p == live ]] && w=$WDIO_LIVE || w=$WDIO_RELAUNCH
    [[ -z "$w" ]] && continue
    if ! phase_done "$p"; then
      local sc
      sc=$(bun -e 'const r = JSON.parse(require("node:fs").readFileSync(process.argv.at(-1), "utf8")); console.log(r.startup_code ?? "unknown");' "$RUNW\\evidence\\run.json" 2>/dev/null || echo unknown)
      note "$p phase did not finish (wdio exit $w, startup_code $sc)"
      exit $(( w == 0 ? 1 : w ))
    fi
    [[ "$w" == 0 ]] || note "$p phase finished, but WebdriverIO exited $w; read appClose and phase_closes before interpreting teardown; see wdio-$p.log"
  done
  [[ -f "$EV/summary.json" || ! -f "$EV/metrics.jsonl" ]] || { note "summary.json was not written"; exit 1; }
  [[ "$cfg_unchanged" == true ]] || { note "real folders changed or comparison unavailable ($cfg_changed_group)"; exit 1; }
  [[ "$creds_empty" == true ]] || { note "profile credentials folder is not empty"; exit 1; }
  for s in "${RESTORE_STATUS:-0}" "${MONITOR_STATUS:-0}" "${DEFAULT_STATUS:-0}" "$status"; do [[ "$s" == 0 ]] || exit "$s"; done
  [[ "$targeted_left" == null || "$targeted_left" == 0 ]] || exit 1
  exit 0
}
FP_BEFORE=$(fingerprint)
if snapshot_real_folders; then REAL_FOLDERS_SNAP_OK=true; fi
trap cleanup EXIT
trap 'exit 130' INT TERM

# ── Audio: one cached cut per kit, taken from the podcast feed ─────────────
# Reused by every run of this kit when its length checks out. It lives in the
# kit directory (under %TEMP%, outside the checkout) and goes with the kit.
# Nothing here touches the output device or the app, so a failure means the
# run never started.
NEED_S=$((CAPTURE_MIN * 60 + 120))
AUDIO="$KIT/audio/podcast-first-34min.mp3"
audio_seconds() { ffprobe -v error -show_entries format=duration -of csv=p=0 "$(cygpath -w "$1")" 2>/dev/null | cut -d. -f1; }
long_enough() { local d; d=$(audio_seconds "$1"); [[ -n "$d" ]] && (( d >= NEED_S )); }
if [[ "$RS_AUDIO_SOURCE" == notes_fixture ]]; then
  AUDIO="$KIT/audio/notes-fixture.mp3"
  [[ ! -L "$KIT/audio" && -f "$AUDIO" && ! -L "$AUDIO" ]] \
    || not_started audio_source_unavailable "the prepared two-voice fixture is absent or linked"
  long_enough "$AUDIO" || not_started audio_too_short "the prepared fixture is shorter than $NEED_S s"
  fixture_hash=$(sha256sum -- "$AUDIO" | cut -d' ' -f1)
  [[ "$fixture_hash" =~ ^[0-9a-f]{64}$ ]] || not_started audio_source_unavailable "could not hash the prepared fixture"
  AUDIO_FIXTURE_HASH="\"$fixture_hash\""
  AUDIO_SOURCE=notes_fixture
elif [[ -f "$AUDIO" ]] && long_enough "$AUDIO"; then
  AUDIO_SOURCE=cached
else
  curl -fsSL --proto '=https' --proto-redir '=https' --retry 2 --max-time 60 -o "$(cygpath -w "$RUN/download/feed.xml")" "$FEED_URL" 2>> "$EV/download.log" \
    || not_started audio_source_unavailable "the podcast feed could not be fetched; see $EV/download.log"
  ENCLOSURE=$("$PY" "$KITW\\audio.py" enclosure "$(cygpath -w "$RUN/download/feed.xml")" "$EPISODE_GUID") \
    || not_started audio_source_unavailable "the feed has no audio enclosure for $EPISODE_GUID"
  curl -fsSL --proto '=https' --proto-redir '=https' --retry 2 --max-time 1200 -o "$(cygpath -w "$RUN/download/episode.mp3")" "$ENCLOSURE" 2>> "$EV/download.log" \
    || not_started audio_source_unavailable "the episode audio could not be downloaded; see $EV/download.log"
  mkdir -p "$KIT/audio"
  PARTIAL="$KIT/audio/.partial-$STAMP.mp3"
  ffmpeg -v error -n -i "$(cygpath -w "$RUN/download/episode.mp3")" -t "$CUT_S" -c copy "$(cygpath -w "$PARTIAL")" 2>> "$EV/download.log" \
    || { rm -f -- "$PARTIAL"; not_started audio_source_unavailable "the episode audio could not be cut"; }
  # The cut is cached for every later run of this kit, long ones included, so
  # it must hold the whole 34 minutes, not only what this mode needs.
  CUT_GOT=$(audio_seconds "$PARTIAL")
  [[ -n "$CUT_GOT" ]] && (( CUT_GOT >= CUT_S - 5 )) \
    || { rm -f -- "$PARTIAL"; not_started audio_too_short "the cut is ${CUT_GOT:-unreadable} s, expected $CUT_S s"; }
  mv -f -- "$PARTIAL" "$AUDIO"
  rm -f -- "$RUN/download/episode.mp3"
  AUDIO_SOURCE=downloaded
fi
if [[ "$SPECIFIC_OUTPUT" == true ]]; then
  # Verify the decoded duration before launch without retaining any PCM.
  decoded_us=$(ffmpeg -nostdin -v error -i "$(cygpath -w "$AUDIO")" -map 0:a:0 -ac 2 -ar 48000 -c:a pcm_s16le \
    -progress pipe:1 -f null - 2>> "$EV/download.log" | awk -F= '$1=="out_time_us" { us=$2 } END { printf "%.0f\n",us+0 }') \
    || not_started audio_source_unavailable "could not decode the audio"
  [[ "$decoded_us" =~ ^[0-9]+$ ]] && (( decoded_us >= NEED_S * 1000000 )) || not_started audio_too_short "decoded PCM is too short"
fi

# ── Build identity, then the driver files: a new directory in the checkout ──
# Taken before that directory exists, so `tree_clean` describes the checkout as built.
BUILD_JSON=$(build_identity) || BUILD_JSON=null
mkdir "$DRV" || die "$DRV already exists"
for f in wdio.conf.ts session.e2e.ts; do
  [[ -e "$DRV/$f" ]] && die "refusing to overwrite $DRV/$f"
  cp -- "$KIT/$f" "$DRV/$f"
  DRV_FILES+=("$DRV/$f")
done

# ── Audio: snapshot, lower, prove loopback still hears it ──────────────────
SNAPW=$(cygpath -w "$RUN/private/endpoint.json")
"$PY" "$KITW\\audio.py" snapshot "$SNAPW" > "$EV/audio-before.json" || die "could not read the output endpoint"
if [[ "$SPECIFIC_OUTPUT" == true ]]; then
  # Bash owns the write end. Coprocess descriptors are closed in other children.
  coproc { exec "$PY" "$KITW\\audio.py" monitor "$SNAPW" "$(cygpath -w "$RUN/private/monitor-stop")" > "$EV/default-monitor.json"; }
  MONITOR_PID=$!
fi
"$PY" "$KITW\\audio.py" lower "$SNAPW" "$RS_MUTE" > "$EV/audio-lowered.json" || die "could not lower the output endpoint"
if [[ "$SPECIFIC_OUTPUT" == true ]]; then
  "$PY" "$KITW\\audio.py" tone "$SNAPW" &
else
  ffplay -v quiet -nodisp -autoexit -f lavfi -i "sine=frequency=440:duration=6" &
fi
TONE_PID=$!
sleep 1.5
if [[ "$SPECIFIC_OUTPUT" == true ]]; then
  "$PY" "$KITW\\audio.py" loopback "$SNAPW" 3 > "$EV/loopback.json" || die "selected endpoint loopback recording failed"
  wait "$TONE_PID" || die "selected endpoint tone playback failed"
else
  "$PY" "$KITW\\audio.py" loopback 3 > "$EV/loopback.json" || die "loopback recording failed"
  wait "$TONE_PID" || true
fi
TONE_PID=
RMS=$(sed -n 's/.*"rms": \([0-9.]*\).*/\1/p' "$EV/loopback.json")
awk -v r="$RMS" 'BEGIN { exit !(r >= 0.005) }' \
  || die "loopback is silent with the output lowered (rms $RMS); rerun with RS_MUTE=0, or use another output device"

# ── Phase 1: live session ──────────────────────────────────────────────────
run_phase() {
  local phase=$1 status
  set +e
  unset WEBVIEW2_USER_DATA_FOLDER
  env -u WEBVIEW2_USER_DATA_FOLDER -u AUDIOGRAPH_DATA_DIR -u AUDIOGRAPH_PROFILE_DIR -u AUDIOGRAPH_E2E_READ_INSTALL \
    RS_PHASE="$phase" RS_RUN="$RUNW" RS_PROFILE="$PROFILEW" RS_DATA="$DATAW" RS_APP="$APPW" RS_CHECKOUT="$(cygpath -w -l "$CHECKOUT")" \
    RS_AUDIO="$(cygpath -w "$AUDIO")" RS_CAPTURE_MIN="$CAPTURE_MIN" RS_NAME_AT_MIN="$NAME_AT_MIN" RS_SAMPLE_S="$SAMPLE_S" \
    RS_PYTHON="$(cygpath -w "$PY")" RS_AUDIO_PY="$KITW\\audio.py" RS_PLAYER_STOP="$PLAYER_STOP" \
    RS_FORCE_RECONNECT_AT_MIN="$FORCE_RECONNECT_AT_MIN" \
    RS_RELINK_MIN_S="$RS_RELINK_MIN_S" RS_RELINK_MAX_S="$RS_RELINK_MAX_S" \
    bunx wdio run "$(cygpath -w "$DRV/wdio.conf.ts")" > "$EV/wdio-$phase.log" 2>&1
  status=$?
  set -e
  echo "$status"
}
STARTED=true
WDIO_LIVE=$(run_phase live)
echo "{\"phase\":\"live\",\"app_close\":\"$(stop_owned_app)\"}" >> "$EV/phases.jsonl"
"$PY" "$KITW\\audio.py" same "$SNAPW" > "$EV/default-after-live.json" || {
  same_status=$?
  [[ "$SPECIFIC_OUTPUT" == true ]] && DEFAULT_STATUS=$same_status
  note "the default output device or its guarded state changed during the run"
}
bun "$KITW\\logscan.ts" "$DATAW" "$RUN_START_MS" > "$EV/log-live.json" || { rm -f "$EV/log-live.json"; note "LOG SCAN FAILED for the live phase; check h will read not_testable"; }

# ── Phase 2: relaunch on the same profile, read the stored session ─────────
phase_done live || die "live phase did not finish (wdio exit $WDIO_LIVE); relaunch skipped, see $EV/wdio-live.log"
RELAUNCH_START_MS=$(( $(date +%s) * 1000 ))
WDIO_RELAUNCH=$(run_phase relaunch)
echo "{\"phase\":\"relaunch\",\"app_close\":\"$(stop_owned_app)\"}" >> "$EV/phases.jsonl"
bun "$KITW\\logscan.ts" "$DATAW" "$RELAUNCH_START_MS" > "$EV/log-relaunch.json" || { rm -f "$EV/log-relaunch.json"; note "LOG SCAN FAILED for the relaunch phase"; }
```

<!-- kit: audio.py -->
```python
"""Render-endpoint helper for the real-session run (#605).

  audio.py validate           resolve the optional endpoint, without writing
  audio.py snapshot FILE      save the selected endpoint and default state privately
  audio.py same FILE          exit 0 if the default endpoint is still the saved one
  audio.py lower FILE MUTE    on the saved endpoint: volume 5 %, then mute if MUTE=1
  audio.py restore FILE       on the saved endpoint: saved volume first, then saved mute
  audio.py loopback SECONDS   record default-output loopback, print its level
  audio.py loopback FILE SECONDS  record the selected output's loopback
  audio.py tone FILE          play a six-second tone on the selected output
  audio.py play FILE AUDIO STOP PROGRESS  stream decoded audio until STOP or
                              owner-pipe EOF, keeping PROGRESS current
  audio.py monitor FILE STOP  sample the default endpoint without writing to it
  audio.py enclosure FEED GUID  print the https audio enclosure URL of feed item GUID

Prints only booleans and numbers. The endpoint id stays in FILE. Exit codes:
0 ok, 2 read-back mismatch, 3 saved endpoint not found, 4 default endpoint
changed, 5 FILE already exists, 64 usage.
"""
import json
import os
import sys
import time
import warnings

from pycaw.constants import DEVICE_STATE, EDataFlow
from pycaw.pycaw import AudioUtilities

# pycaw warns on every endpoint property it cannot read; those lines carry device pointers, not results.
warnings.filterwarnings("ignore")


def state(dev):
    vol = dev.EndpointVolume
    return {"muted": bool(vol.GetMute()), "scalar": round(float(vol.GetMasterVolumeLevelScalar()), 4)}


def fail(reason, status=3):
    print(json.dumps({"ok": False, "reason": reason}))
    sys.exit(status)


def active_render():
    return AudioUtilities.GetAllDevices(EDataFlow.eRender.value, DEVICE_STATE.ACTIVE.value)


def selected_endpoint():
    default = AudioUtilities.GetSpeakers()
    match = os.environ.get("RS_OUTPUT_ENDPOINT")
    if match is None:
        return default, default, False
    if match.startswith("="):
        name = match[1:].casefold()
        if not name.strip():
            fail("invalid_endpoint_match")
        devices = [d for d in active_render() if (d.FriendlyName or "").casefold() == name]
    else:
        parts = [p.strip().casefold() for p in match.split(";")]
        if any(not p for p in parts):
            fail("invalid_endpoint_match")
        devices = [d for d in active_render() if all(p in (d.FriendlyName or "").casefold() for p in parts)]
    if len(devices) != 1:
        fail("endpoint_match_not_unique")
    if devices[0].id == default.id:
        fail("selected_endpoint_is_default")
    return devices[0], default, True


def saved_endpoint(path):
    with open(path, encoding="utf-8") as f:
        snap = json.load(f)
    for dev in active_render():
        if dev.id == snap["id"]:
            return snap, dev
    fail("saved_endpoint_missing")


def default_readback(snap):
    default = AudioUtilities.GetSpeakers()
    now = state(default)
    same = default.id == snap["default_id"]
    return {
        "default_is_saved": default.id == snap["id"], "default_id_unchanged": same,
        "default_muted": now["muted"], "default_scalar": now["scalar"],
        "default_state_unchanged": same and now == snap["default_state"],
    }


def apply(dev, scalar, muted, snap, restoring=False):
    vol = dev.EndpointVolume
    vol.SetMasterVolumeLevelScalar(scalar, None)
    vol.SetMute(1 if muted else 0, None)
    now = state(dev)
    ok = now["muted"] == muted and abs(now["scalar"] - scalar) <= 0.005
    try:
        default = default_readback(snap)
    except Exception:
        if not restoring:
            raise
        # Missing default readback cannot invalidate a successful selected-device restore.
        default = {"default_is_saved": None, "default_id_unchanged": None, "default_state_unchanged": None}
    if snap["specific"] and not restoring:
        ok = ok and default["default_id_unchanged"] and default["default_state_unchanged"]
    print(json.dumps({"ok": ok, **now, **default}))
    sys.exit(0 if ok else 2)


def soundcard_endpoint(snap, loopback=False):
    import soundcard as sc

    warnings.filterwarnings("ignore")
    devices = sc.all_microphones(include_loopback=True) if loopback else sc.all_speakers()
    matches = [d for d in devices if d.id == snap["id"] and (not loopback or d.isloopback)]
    if len(matches) != 1:
        fail("soundcard_endpoint_missing")
    return matches[0]


def owner_gone(max_seconds=None):
    import threading

    gone = threading.Event()

    def watch():
        # Poll. A blocking read holds the pipe's lock, and a native library that
        # inspects the standard handles while it loads then waits for it forever.
        try:
            import ctypes
            import msvcrt
            from ctypes import wintypes

            handle = wintypes.HANDLE(msvcrt.get_osfhandle(0))
            peek = ctypes.WinDLL("kernel32").PeekNamedPipe
            peek.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p,
                             ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p]
            peek.restype = wintypes.BOOL
            waiting = wintypes.DWORD(0)
            # The owner holds stdin open and never writes to it.
            while peek(handle, None, 0, None, ctypes.byref(waiting), None) and not waiting.value:
                time.sleep(0.2)
        finally:
            gone.set()

    def enforce():
        gone.wait(max_seconds)
        gone.set()
        # Allow a normal block boundary and decoder cleanup. A device call
        # stuck in native I/O cannot keep this dedicated CLI process alive.
        time.sleep(2)
        os._exit(4)

    threading.Thread(target=watch, daemon=True).start()
    threading.Thread(target=enforce, daemon=True).start()
    return gone


def monitor(path, stop):
    gone = owner_gone(max_seconds=2 * 60 * 60)
    snap, _ = saved_endpoint(path)
    checks = 0
    id_ok = state_ok = True
    while True:
        current = default_readback(snap)
        checks += 1
        id_ok = id_ok and current["default_id_unchanged"]
        state_ok = state_ok and current["default_state_unchanged"]
        if os.path.exists(stop):
            break
        if gone.wait(0.5):
            fail("monitor_lifetime_ended", 4)
    print(json.dumps({"checks": checks, "default_id_unchanged": id_ok, "default_state_unchanged": state_ok}))
    sys.exit(0 if id_ok and state_ok else 4)


def write_progress(path, frames, playing_s, reason=None, attempts=1):
    """Replace PATH in one step with counts and a closed end reason.

    The reader may hold the old file for an instant, which makes a replace fail
    on Windows. A failed write never stops playback: the next one is a second
    away, and a count that stays unwritten reads as a stalled player.
    """
    record = {"frames": frames, "playing_s": round(playing_s, 3), "ended": reason is not None, "reason": reason}
    temporary = path + ".tmp"
    for attempt in range(attempts):
        try:
            with open(temporary, "w", encoding="utf-8") as f:
                json.dump(record, f)
            os.replace(temporary, path)
            return
        except OSError:
            if attempt + 1 < attempts:
                time.sleep(0.05)


def play(path, audio_path, stop, progress):
    gone = owner_gone()
    # Before any import or device call, so "0 frames" and "no file" differ.
    write_progress(progress, 0, 0.0)
    import subprocess
    import numpy as np

    snap, _ = saved_endpoint(path)
    speaker = soundcard_endpoint(snap)
    command = ["ffmpeg", "-nostdin", "-v", "error", "-i", audio_path, "-map", "0:a:0",
               "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1"]
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as decoder:
        try:
            with speaker.player(samplerate=48000, channels=2, blocksize=4800) as player:
                # Written from this thread only: a stuck decoder read or device
                # call stops the count, which is what the driver watches.
                frames, written, began = 0, None, time.monotonic()
                while True:
                    if os.path.exists(stop):
                        reason = "stopped"
                        break
                    if gone.is_set():
                        reason = "owner_gone"
                        break
                    raw = decoder.stdout.read(4800 * 4)
                    if not raw:
                        if decoder.wait() != 0:
                            fail("pcm_decode_failed", 2)
                        reason = "end_of_audio"
                        break
                    player.play(np.frombuffer(raw, dtype="<i2").reshape(-1, 2).astype(np.float32) / 32768)
                    frames += len(raw) // 4
                    now = time.monotonic()
                    if written is None or now - written >= 1.0:
                        write_progress(progress, frames, now - began)
                        written = now
                # Before the device is closed, which can itself block.
                write_progress(progress, frames, time.monotonic() - began, reason, attempts=5)
        finally:
            decoder.kill()


def main(argv):
    if len(argv) < 2:
        sys.exit(64)
    cmd = argv[1]
    if cmd == "validate" and len(argv) == 2:
        dev, default, specific = selected_endpoint()
        if specific:
            soundcard_endpoint({"id": dev.id})
            soundcard_endpoint({"id": dev.id}, loopback=True)
        print(json.dumps({"ok": True, "specific": specific}))
    elif cmd == "snapshot" and len(argv) == 3:
        if os.path.exists(argv[2]):
            sys.exit(5)
        dev, default, specific = selected_endpoint()
        snap = {"id": dev.id, **state(dev), "specific": specific, "default_id": default.id, "default_state": state(default)}
        with open(argv[2], "x", encoding="utf-8") as f:
            json.dump(snap, f)
        print(json.dumps({"ok": True, "specific": specific, "muted": snap["muted"], "scalar": snap["scalar"], **default_readback(snap)}))
    elif cmd == "same" and len(argv) == 3:
        snap, dev = saved_endpoint(argv[2])
        default = default_readback(snap)
        same = default["default_id_unchanged"] and (not snap["specific"] or default["default_state_unchanged"])
        print(json.dumps({"ok": same, **default}))
        sys.exit(0 if same else 4)
    elif cmd == "lower" and len(argv) == 4 and argv[3] in ("0", "1"):
        snap, dev = saved_endpoint(argv[2])
        default = default_readback(snap)
        if not default["default_id_unchanged"] or (snap["specific"] and (not default["default_state_unchanged"] or AudioUtilities.GetSpeakers().id == dev.id)):
            sys.exit(4)
        apply(dev, 0.05, argv[3] == "1", snap)
    elif cmd == "restore" and len(argv) == 3:
        snap, dev = saved_endpoint(argv[2])
        apply(dev, snap["scalar"], snap["muted"], snap, restoring=True)
    elif cmd == "monitor" and len(argv) == 4:
        monitor(argv[2], argv[3])
    elif cmd == "tone" and len(argv) == 3:
        import numpy as np
        snap, _ = saved_endpoint(argv[2])
        speaker = soundcard_endpoint(snap)
        tone = (0.125 * np.sin(2 * np.pi * 440 * np.arange(48000 * 6) / 48000)).astype(np.float32)
        speaker.play(np.column_stack((tone, tone)), samplerate=48000, channels=2, blocksize=4800)
    elif cmd == "play" and len(argv) == 6:
        play(argv[2], argv[3], argv[4], argv[5])
    elif cmd == "enclosure" and len(argv) == 4:
        import xml.etree.ElementTree as ET

        for item in ET.parse(argv[2]).getroot().iter("item"):
            if (item.findtext("guid") or "").strip() == argv[3]:
                enc = item.find("enclosure")
                url = enc.get("url", "") if enc is not None else ""
                if url.startswith("https://") and (enc.get("type", "").startswith("audio/")):
                    print(url)
                    return
        sys.exit(3)
    elif cmd == "loopback" and len(argv) in (3, 4):
        import numpy as np
        import soundcard as sc

        # soundcard re-enables its own warnings on import; its discontinuity notes are not results.
        warnings.filterwarnings("ignore")
        if len(argv) == 4:
            snap, _ = saved_endpoint(argv[2])
            mic = soundcard_endpoint(snap, loopback=True)
        else:
            speaker = sc.default_speaker()
            mic = sc.get_microphone(speaker.id, include_loopback=True)
        with mic.recorder(samplerate=48000) as rec:
            data = rec.record(numframes=int(48000 * float(argv[-1])))
        print(json.dumps({
            "rms": round(float(np.sqrt(np.mean(np.square(data)))), 5),
            "peak": round(float(np.max(np.abs(data))), 4),
        }))
    else:
        sys.exit(64)


if __name__ == "__main__":
    try:
        main(sys.argv)
    except Exception:
        fail("audio_operation_failed", 2)
```

<!-- kit: wdio.conf.ts -->
```ts
/**
 * Real-session WebdriverIO config (#605, #772). run.sh copies it into a fresh
 * e2e/real-session-<stamp>/ directory and passes every path in RS_* variables.
 * It refuses to start unless the profile and data root match the run directory.
 */
import { homedir } from "node:os";
import { join } from "node:path";
import type { TauriCapabilities } from "@wdio/tauri-service";

function required(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set; launch through run.sh`);
  return value;
}
const lower = (p: string) => p.toLowerCase().replace(/\\+$/, "");
const run = required("RS_RUN");
const profile = required("RS_PROFILE");
const data = required("RS_DATA");
const checkout = required("RS_CHECKOUT");
const app = required("RS_APP");
const phase = process.env.RS_PHASE === "relaunch" ? "relaunch" : "live";
const realRoot = lower(join(homedir(), ".audiograph"));
// The wdio-e2e build requires an absolute AUDIOGRAPH_PROFILE_DIR and reads
// install settings/keys read-only behind AUDIOGRAPH_E2E_READ_INSTALL=read-only.
if (!/^[A-Za-z]:\\/.test(profile) || lower(profile) !== lower(`${run}\\profile`)) {
  throw new Error("RS_PROFILE must be the run directory's profile folder");
}
if (lower(profile) === lower(checkout) || lower(profile).startsWith(`${lower(checkout)}\\`)) {
  throw new Error("RS_PROFILE is inside the checkout");
}
if (lower(profile) === realRoot) {
  throw new Error("RS_PROFILE is the real root");
}
if (!/^[A-Za-z]:\\/.test(data) || lower(data) !== lower(`${profile}\\data`)) {
  throw new Error("RS_DATA must be the profile directory's data folder");
}
if (lower(data) === lower(checkout) || lower(data).startsWith(`${lower(checkout)}\\`)) {
  throw new Error("RS_DATA is inside the checkout");
}
if (lower(data) === realRoot) {
  throw new Error("RS_DATA is the real root");
}

const caps: TauriCapabilities = {
  browserName: "tauri",
  "tauri:options": { application: app },
  // Capture backend stderr into private\wdio\<phase>\ so run.sh can read a
  // single closed storage_root/* startup failure code without leaking stderr.
  "wdio:tauriServiceOptions": { captureBackendLogs: true, backendLogLevel: "info" },
};

export const config: WebdriverIO.Config = {
  runner: "local",
  onPrepare() {
    process.env.AUDIOGRAPH_PROFILE_DIR = profile;
    process.env.AUDIOGRAPH_E2E_READ_INSTALL = "read-only";
    delete process.env.WEBVIEW2_USER_DATA_FOLDER;
    delete process.env.AUDIOGRAPH_DATA_DIR;
  },
  specs: ["./session.e2e.ts"],
  maxInstances: 1,
  services: [
    [
      "@wdio/tauri-service",
      {
        appBinaryPath: app,
        env: {
          AUDIOGRAPH_PROFILE_DIR: profile,
          AUDIOGRAPH_E2E_READ_INSTALL: "read-only",
        },
        driverProvider: "embedded",
        startTimeout: 120000,
        captureBackendLogs: true,
        captureFrontendLogs: false,
        backendLogLevel: "info",
      },
    ],
  ],
  capabilities: [caps],
  framework: "mocha",
  reporters: ["spec"],
  mochaOpts: { ui: "bdd", timeout: 3 * 60 * 60 * 1000 },
  outputDir: join(run, "private", "wdio", phase),
  logLevel: "warn",
  bail: 1,
  waitforTimeout: 15000,
  connectionRetryTimeout: 120000,
  connectionRetryCount: 1,
};
```

<!-- kit: session.e2e.ts -->
```ts
/**
 * Real-session driver (#605). run.sh copies it into a fresh
 * e2e/real-session-<stamp>/ directory, runs it twice (RS_PHASE=live, then
 * RS_PHASE=relaunch on the same profile) and deletes it afterwards.
 *
 * Content-bearing fields are reduced inside the WebView. Session and rename
 * target identities and the keyed display digest go only to private state.
 * No transcript, note, node, notice or error text reaches metrics.jsonl.
 * The driver calls no settings or credential command.
 */
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { appendFileSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

// The callbacks passed to browser.execute run inside the WebView.
// biome-ignore lint/suspicious/noExplicitAny: WebView globals, no DOM lib here
declare const document: any;
// biome-ignore lint/suspicious/noExplicitAny: WebView globals, no DOM lib here
declare const window: any;
// biome-ignore lint/suspicious/noExplicitAny: WebView globals, no DOM lib here
declare const CSS: any;

function required(name: string): string {
  const value = process.env[name];
  if (!value) throw new Error(`${name} is not set; launch through run.sh`);
  return value;
}
const RUN = required("RS_RUN");
const PHASE = required("RS_PHASE");
const METRICS = join(RUN, "evidence", "metrics.jsonl");
const STATE = join(RUN, "private", "state.json");
const LABELS = ["E1 Host", "E1 Guest"];
const t0 = Date.now();

// ── Recording: allow-listed string shapes only ─────────────────────────────
const SAFE_STRING = [
  /^\d{4}-\d\d-\d\dT[\d:.]+Z$/, // timestamps
  /^[a-z][A-Za-z0-9_:+-]{0,63}$/, // record keys, enum ids, phases, closed codes
  /^[A-Z][A-Za-z]{0,31}$/, // enum names (SystemDefault, Running, Person)
  /^Speaker \d{1,3}$/, // anonymous diarizer labels
  /^(E1 Host|E1 Guest)$/,
  /^[A-Za-z0-9 .()]{1,32} → [A-Za-z0-9 .()]{1,32}$/, // planned-route provider names
];
let redactions = 0;
function scrub(value: unknown): unknown {
  if (typeof value === "string") {
    if (SAFE_STRING.some((re) => re.test(value))) return value;
    redactions += 1;
    return "<redacted>";
  }
  if (Array.isArray(value)) return value.map(scrub);
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value).map(([k, v]) => [scrub(k) as string, scrub(v)]),
    );
  }
  return value;
}
/** Append one record; returns its `t`, so a private note can be matched to it later. */
function record(kind: string, data: Record<string, unknown> = {}): number {
  const t = (Date.now() - t0) / 1000;
  const line = scrub({ kind, phase: PHASE, at: new Date().toISOString(), t, ...data });
  appendFileSync(METRICS, `${JSON.stringify(line)}\n`);
  return t;
}

// Private phase handoff. Its fields stay out of metrics.
function readState(): Record<string, unknown> {
  try {
    return JSON.parse(readFileSync(STATE, "utf-8"));
  } catch {
    return {};
  }
}
function writeState(patch: Record<string, unknown>): void {
  writeFileSync(STATE, JSON.stringify({ ...readState(), ...patch }));
}

// ── In-page probes ─────────────────────────────────────────────────────────
interface ProbeArgs {
  sessionId: string | null;
  labels: string[];
  checkSaved: boolean;
}
/** One sample: every IPC read and the DOM, reduced inside the WebView. */
async function probe(args: ProbeArgs): Promise<Record<string, unknown>> {
  const observed = (await browser.tauri.execute(async ({ core }, a: ProbeArgs) => {
    const anon = /^Speaker \d+$/;
    const cat = (l: unknown) =>
      typeof l !== "string" ? "none" : anon.test(l) || a.labels.includes(l) ? l : "other";
    const nums = (o: unknown) =>
      Object.fromEntries(Object.entries(o ?? {}).filter(([, v]) => typeof v === "number"));
    const code = (e: unknown) => {
      const c = e !== null && typeof e === "object" ? (e as { code?: unknown }).code : null;
      return typeof c === "string" && /^[a-z][a-z0-9_]{1,63}$/.test(c) ? c : "unclassified";
    };
    // biome-ignore lint/suspicious/noExplicitAny: IPC payloads are reduced below
    const call = async (cmd: string, args?: Record<string, unknown>): Promise<{ v?: any; error?: string }> => {
      try {
        return { v: await core.invoke(cmd, args) };
      } catch (e) {
        return { error: code(e) };
      }
    };
    const out: Record<string, unknown> = {};
    // Diagnostic-only chronology (the grader still uses backwardStarts).
    type Row = { id: string; start_time: number; end_time: number; speaker_id?: string; speaker_label?: string };
    const order = (rows: Row[]) => {
      let backwardStarts = 0, equalStarts = 0;
      const ids = new Set<string>();
      for (let i = 0; i < rows.length; i++) {
        if (i && rows[i].start_time < rows[i - 1].start_time) backwardStarts++;
        if (i && rows[i].start_time === rows[i - 1].start_time) equalStarts++;
        ids.add(rows[i].id);
      }
      return { segments: rows.length, backwardStarts, equalStarts, duplicateSegmentIds: rows.length - ids.size,
        firstStart: rows.length ? Math.min(...rows.map((r) => r.start_time)) : null,
        lastEnd: rows.length ? Math.max(...rows.map((r) => r.end_time)) : null };
    };
    const sockets = (rows: Row[]) => {
      const first = rows.filter((r) => r.speaker_id && !/:connection-\d+$/.test(r.speaker_id));
      const replacement = rows.filter((r) => /:connection-\d+$/.test(r.speaker_id ?? ""));
      const unclassified = rows.filter((r) => !r.speaker_id);
      const describe = (rs: Row[]) => {
        const bySpeaker: Record<string, { segments: number; seconds: number }> = {};
        for (const r of rs) {
          const label = cat(r.speaker_label ?? r.speaker_id);
          bySpeaker[label] ??= { segments: 0, seconds: 0 };
          bySpeaker[label].segments++;
          bySpeaker[label].seconds += Math.max(0, r.end_time - r.start_time);
        }
        for (const v of Object.values(bySpeaker)) v.seconds = Math.round(v.seconds * 1000) / 1000;
        return { ...order(rs), bySpeaker };
      };
      return { first: describe(first), replacement: describe(replacement), unclassified: describe(unclassified) };
    };
    const tr = await call("get_transcript", {});
    if (tr.error) out.transcript = { error: tr.error };
    else {
      const by: Record<string, { segments: number; seconds: number }> = {};
      let lastEnd = 0;
      let previousStart = -Infinity;
      let backwardStarts = 0;
      for (const s of tr.v) {
        const k = cat(s.speaker_label ?? s.speaker_id);
        by[k] ??= { segments: 0, seconds: 0 };
        by[k].segments += 1;
        by[k].seconds += Math.max(0, s.end_time - s.start_time);
        lastEnd = Math.max(lastEnd, s.end_time);
        if (s.start_time < previousStart) backwardStarts += 1;
        previousStart = s.start_time;
      }
      for (const v of Object.values(by)) v.seconds = Math.round(v.seconds);
      out.transcript = { segments: tr.v.length, speakers: Object.keys(by).length, bySpeaker: by, lastEnd, backwardStarts,
        chronology: order(tr.v), sockets: sockets(tr.v) };
    }
    if (a.checkSaved && a.sessionId) {
      const saved = await call("load_session_transcript", { sessionId: a.sessionId });
      if (saved.error) out.saved = { error: saved.error };
      else {
        const rows = saved.v as Row[];
        const live = tr.error ? [] : tr.v as Row[];
        out.saved = { ...order(rows), lastEnd: rows.reduce((max, s) => Math.max(max, s.end_time), 0), sockets: sockets(rows),
          lastSegmentSaved: live.length > 0 && rows.some((s) => s.id === live[live.length - 1].id),
          sameOrderWithLive: live.length > 0 && live.length === rows.length && live.every((s, i) =>
            s.id === rows[i].id && s.start_time === rows[i].start_time && s.end_time === rows[i].end_time) };
        // This digest stays private. It includes only row identities and times.
        const bytes = new TextEncoder().encode(JSON.stringify(rows.map((s) => [s.id, s.start_time, s.end_time])));
        const digest = await window.crypto.subtle.digest("SHA-256", bytes);
        out.savedOrderDigest = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
      }
    }
    const g = await call("get_graph_snapshot");
    if (g.error) out.graph = { error: g.error };
    else {
      const types: Record<string, number> = {};
      for (const n of g.v.nodes) {
        const k = /^[A-Z][a-z]{1,20}$/.test(n.entity_type ?? "") ? n.entity_type : "other";
        types[k] = (types[k] ?? 0) + 1;
      }
      out.graph = {
        nodes: g.v.nodes.length,
        links: g.v.links.length,
        types,
        labelNodes: a.labels.map((l) => g.v.nodes.some((n: { name?: string }) => n.name === l)),
        anonSpeakerNodes: g.v.nodes.filter((n: { name?: string }) => anon.test(n.name ?? "")).length,
      };
    }
    const p = await call("get_pipeline_status");
    if (p.error) out.stages = { error: p.error };
    else {
      const stages: Record<string, unknown> = {};
      for (const k of ["capture", "pipeline", "asr", "diarization", "entity_extraction", "graph"]) {
        const type = /^[A-Z][A-Za-z]+$/.test(p.v[k]?.type ?? "") ? p.v[k].type : "other";
        // The app never raises the capture or pipeline count: both read 0 in a
        // good run too, so they are not recorded.
        stages[k] = k === "capture" || k === "pipeline" ? { type } : { type, count: p.v[k]?.processed_count ?? null };
      }
      stages.transcript_not_saving = typeof p.v.transcript_not_saving === "string" ? p.v.transcript_not_saving : null;
      stages.transcript_finals_refused = p.v.transcript_finals_refused ?? 0; // omitted by IPC when zero
      out.stages = stages;
    }
    const rt = await call("get_projection_runtime_status_cmd");
    // One lane's counters, with its closed staleness code counts. The map is
    // the only nested field kept; an app without it reads null, not empty.
    const lane = (s: { metrics?: { stale_discards_by_code?: unknown } } | undefined) => {
      const byCode = s?.metrics?.stale_discards_by_code;
      return {
        ...nums(s),
        ...nums(s?.metrics),
        stale_discards_by_code: byCode !== null && typeof byCode === "object"
          ? Object.fromEntries(Object.entries(byCode).filter(([k, v]) => /^[a-z][a-z_]{1,63}$/.test(k) && typeof v === "number"))
          : null,
      };
    };
    out.runtime = rt.error
      ? { error: rt.error }
      : {
          transcript_span_count: rt.v.transcript_span_count,
          materialized: nums(rt.v.materialized),
          notes: lane(rt.v.schedulers?.notes),
          graph: lane(rt.v.schedulers?.graph),
        };
    if (a.sessionId) {
      const cl = await call("list_session_speaker_clusters", { sessionId: a.sessionId });
      out.clusters = cl.error
        ? { error: cl.error }
        : cl.v.map((c: { cluster?: { provider?: string; speaker_id?: string }; label?: string; span_count?: number; state?: string }) => ({
            speaker: cat(c.cluster?.speaker_id),
            provider: /^[a-z_]{1,32}$/.test(c.cluster?.provider ?? "") ? c.cluster?.provider : "other",
            label: cat(c.label),
            spans: c.span_count ?? null,
            state: /^[a-z_]{1,32}$/.test(c.state ?? "") ? c.state : "other",
          }));
      const na = await call("load_session_notes_artifacts_cmd", { sessionId: a.sessionId });
      if (na.error) out.notes = { error: na.error };
      else {
        out.notes = {
          notes: na.v.notes?.notes?.length ?? 0,
          // The notes the Notes lens lists: those not invalidated.
          active: (na.v.notes?.notes ?? []).filter((n: { valid_until_ms?: unknown }) => n.valid_until_ms == null).length,
          lastSequence: na.v.notes?.last_sequence ?? null,
          projectionEvents: na.v.projection_events?.length ?? 0,
          basisUnavailable: Boolean(na.v.basis_unavailable),
          coverage: typeof na.v.notes?.transcript_coverage === "string" ? na.v.notes.transcript_coverage : null,
        };
      }
      // The saved graph is read by collectGraphEvidence, after this call.
      if (a.checkSaved) {
        // The fold the Timeline lens shows, capped as the lens caps it (TRANSCRIPT_WINDOW_SIZE).
        const tl = await call("build_session_timeline_cmd", { sessionId: a.sessionId, limit: 200 });
        out.timeline = tl.error ? { error: tl.error } : {
          entries: Array.isArray(tl.v?.entries) ? tl.v.entries.length : null,
          total: typeof tl.v?.total_count === "number" ? tl.v.total_count : null,
        };
      }
      const ls = await call("list_sessions", {});
      if (ls.error) out.sessions = { error: ls.error };
      else {
        const byStatus: Record<string, number> = {};
        for (const r of ls.v) byStatus[/^[a-z]{1,16}$/.test(r.status) ? r.status : "other"] = (byStatus[r.status] ?? 0) + 1;
        const row = ls.v.find((r: { id: string }) => r.id === a.sessionId);
        out.sessions = {
          byStatus,
          row: row
            ? { status: row.status, hasEndedAt: row.ended_at != null, hasDuration: row.duration_seconds != null, segments: row.segment_count, speakers: row.speaker_count, entities: row.entity_count }
            : null,
        };
      }
    }
    const stateText = (document.querySelector(".workspace-switcher__state")?.textContent ?? "").trim();
    const states: Record<string, string> = { Ready: "ready", "Live session": "live", "Loaded session": "loaded" };
    const chips: Record<string, number> = {};
    for (const el of document.querySelectorAll("[data-segment-id] .ag-label")) {
      const k = cat((el.textContent ?? "").trim());
      chips[k] = (chips[k] ?? 0) + 1;
    }
    const visibleToasts: Record<string, number> = {};
    for (const el of document.querySelectorAll(".notifications .notification")) {
      const sev = (String(el.className).match(/notification--(\w+)/) ?? [])[1] ?? "unknown";
      visibleToasts[sev] = (visibleToasts[sev] ?? 0) + 1;
    }
    out.dom = {
      liveState: states[stateText] ?? (stateText ? "other" : "absent"),
      mountedSegments: document.querySelectorAll("[data-segment-id]").length,
      chips,
      visibleToasts,
      alerts: document.querySelectorAll('[role="alert"]').length,
      observedToasts: { ...(window.__rs?.counts ?? {}) },
    };
    return out;
  }, args)) as Record<string, unknown>;
  const digest = observed.savedOrderDigest;
  delete observed.savedOrderDigest;
  if (typeof digest === "string") {
    if (PHASE === "live") writeState({ savedOrderDigest: digest });
    else observed.sameSavedOrderAsStop = digest === readState().savedOrderDigest;
  }
  if (args.sessionId) {
    // While the session is live its groups come from the cluster list; after
    // the relaunch from the verified speaker history in the export.
    const evidence = await browser.tauri.execute(collectGraphEvidence,
      { sessionId: args.sessionId, labels: args.labels, source: PHASE === "live" ? "clusters" : "export" })
      .catch(() => ({ graph: { error: "unclassified" }, groups: null })) as unknown as GraphEvidence;
    latestGraphGroups = evidence.groups;
    observed.materializedGraph = savedGraphRecord(evidence, renameTargetOrigins());
  }
  return observed;
}

interface ClusterRef { provider: string; timeline_id: string; speaker_id: string }

// ── The saved graph per rename target (#735) ───────────────────────────────
/** What one group of speakers has in the saved graph. Numbers only. */
interface GraphSpeakerCounts {
  tiedNodes: number; tiedNamed: number; tiedAnonymous: number; tiedEdges: number; tiedUpdatedBySequence: number | null;
  oldLabelNodes: number; oldLabelEdges: number; oldLabelTied: number; untiedPersonNamed: number;
}
/** `groups[].origins` are origin keys: they stay in this process, never in a record. */
interface GraphEvidence {
  graph: Record<string, unknown> | null;
  groups: { origins: string[]; counts: GraphSpeakerCounts }[] | null;
}
interface GraphProbeArgs { sessionId: string; labels: string[]; source: "clusters" | "export" }
const originKey = (c: ClusterRef) => JSON.stringify([c.provider, c.timeline_id, c.speaker_id]);
/** The groups of the latest saved-graph read; null when it gave none. */
let latestGraphGroups: GraphEvidence["groups"] = null;
/** The rename targets known now, by closed word: the naming step's two, then the
 * speaker renamed before the forced reconnect when that was a third one.
 */
function renameTargetOrigins(): [string, ClusterRef][] {
  const state = readState();
  const words = ["host", "guest"];
  const targets = (Array.isArray(state.renameTargets) ? state.renameTargets as RenameTarget[] : [])
    .flatMap((t): [string, ClusterRef][] => words[t.slot] && t.cluster ? [[words[t.slot], t.cluster]] : []);
  const extra = state.reconnectTarget as ClusterRef | null | undefined;
  return extra ? [...targets, ["kit_speaker", extra]] : targets;
}
/** The group that holds a target's origin; null when the read gave no groups or none holds it. */
function targetCounts(groups: GraphEvidence["groups"], cluster: ClusterRef): GraphSpeakerCounts | null {
  return groups?.find((g) => g.origins.includes(originKey(cluster)))?.counts ?? null;
}
/** The saved-graph part of a sample: the graph's counts and, per target, its group's counts. */
function savedGraphRecord(evidence: GraphEvidence, targets: [string, ClusterRef][]) {
  if (evidence.graph === null || "error" in evidence.graph) return evidence.graph;
  return {
    ...evidence.graph,
    speakers: evidence.groups === null ? null
      : Object.fromEntries(targets.map(([word, cluster]) => [word, targetCounts(evidence.groups, cluster)])),
  };
}
/** Samples of the live loop, kept here so a target's rows from before its rename can be recorded once it is known. */
const graphHistory: { t: number; sinceStartS: number; lastSequence: unknown; tied: unknown; tiedUnknownOrigin: unknown; groups: GraphEvidence["groups"] }[] = [];
const graphBeforeRecorded = new Set<string>();
/** For each target that became known since the last call, its rows from the samples before its rename. */
function recordGraphBefore(): void {
  for (const [word, cluster] of renameTargetOrigins()) {
    if (graphBeforeRecorded.has(word)) continue;
    graphBeforeRecorded.add(word);
    record("graphSpeakerBefore", {
      target: word,
      rows: graphHistory.filter((h) => h.groups !== null).map((h) => ({
        t: h.t, sinceStartS: h.sinceStartS, lastSequence: h.lastSequence, tied: h.tied, tiedUnknownOrigin: h.tiedUnknownOrigin,
        speaker: targetCounts(h.groups, cluster),
      })),
    });
  }
}

/** When Start was clicked (ms since the epoch); null before it. For reads made outside the sample loop. */
let startedAt: number | null = null;
/** One saved-graph read for one speaker's group, outside the sample loop: the
 * group's counts with the graph's, as a row of `graphSpeakerBefore` holds them.
 * Null when the read gave no graph.
 */
async function graphSpeakerRead(sessionId: string, cluster: ClusterRef): Promise<Record<string, unknown> | null> {
  const evidence = await browser.tauri.execute(collectGraphEvidence, { sessionId, labels: LABELS, source: "clusters" })
    .catch(() => null) as unknown as GraphEvidence | null;
  const graph = evidence?.graph;
  if (!evidence || !graph || "error" in graph) return null;
  return {
    t: (Date.now() - t0) / 1000, sinceStartS: startedAt === null ? null : (Date.now() - startedAt) / 1000,
    lastSequence: graph.lastSequence ?? null, tied: graph.tied ?? null, tiedUnknownOrigin: graph.tiedUnknownOrigin ?? null,
    speaker: targetCounts(evidence.groups, cluster),
  };
}
/** The saved graph for one target right before its rename and right after it,
 * so that the change of name is read with no time for a patch in between.
 */
async function recordGraphAtRename(sessionId: string, target: string, cluster: ClusterRef, before: Record<string, unknown> | null): Promise<void> {
  record("graphSpeakerAtRename", { target, before, after: await graphSpeakerRead(sessionId, cluster) });
}

// This function is serialized by WebdriverIO. Graph content, names, labels and
// origins stay in the page; it returns counts, and origin keys the driver keeps
// to itself. Names are compared exactly, as the app compares them.
// biome-ignore lint/suspicious/noExplicitAny: IPC payloads are reduced below
async function collectGraphEvidence({ core }: { core: { invoke: (...args: any[]) => Promise<any> } }, a: GraphProbeArgs) {
  const code = (e: unknown) => {
    const c = e !== null && typeof e === "object" ? (e as { code?: unknown }).code : null;
    return typeof c === "string" && /^[a-z][a-z0-9_]{1,63}$/.test(c) ? c : "unclassified";
  };
  // biome-ignore lint/suspicious/noExplicitAny: IPC payload
  let graph: any;
  try {
    graph = await core.invoke("load_session_graph_artifact_cmd", { sessionId: a.sessionId });
  } catch (e) {
    return { graph: { error: code(e) }, groups: null };
  }
  // A successful read of an absent graph.
  if (graph === null || graph === undefined) return { graph: null, groups: null };
  // biome-ignore lint/suspicious/noExplicitAny: IPC payload
  const key = (c: any) => JSON.stringify([c?.provider, c?.timeline_id, c?.speaker_id]);
  // biome-ignore lint/suspicious/noExplicitAny: IPC payload
  const active = (row: any) => row.valid_until_ms === null || row.valid_until_ms === undefined;
  // One group of speakers: its origins, its confirmed name (null when not
  // confirmed) and the anonymous labels of its origins.
  type Group = { origins: string[]; name: string | null; anon: string[] };
  let groups: Group[] | null = null;
  const known = new Set<string>();
  try {
    if (a.source === "clusters") {
      // biome-ignore lint/suspicious/noExplicitAny: IPC payload
      const list: any[] = await core.invoke("list_session_speaker_clusters", { sessionId: a.sessionId });
      // An origin's anonymous label, as first seen in this page: the label of an
      // anonymous cluster, or a linked speaker's original label.
      const anon: Record<string, string> = (window.__rsAnon ??= {});
      for (const c of list) {
        if (c.state === "anonymous" && typeof c.label === "string") anon[key(c.cluster)] ??= c.label;
        for (const m of c.merged_speakers ?? []) {
          if (typeof m.original_label === "string") anon[key(m.cluster)] ??= m.original_label;
        }
      }
      groups = list.map((c) => {
        // biome-ignore lint/suspicious/noExplicitAny: IPC payload
        const origins = [key(c.cluster), ...(c.merged_speakers ?? []).map((m: any) => key(m.cluster))];
        return {
          origins,
          name: c.state === "user_confirmed" && typeof c.label === "string" ? c.label : null,
          anon: origins.flatMap((o) => typeof anon[o] === "string" ? [anon[o]] : []),
        };
      });
    } else {
      const bundle = await core.invoke("export_session_bundle", { sessionId: a.sessionId });
      if (bundle?.session_id === a.sessionId && Array.isArray(bundle.diarization_events)) {
        const anonymous = new Map<string, string>();
        // biome-ignore lint/suspicious/noExplicitAny: IPC payload
        const latest = new Map<string, any>();
        for (const event of bundle.diarization_events) {
          latest.set(event.span_id, event); // Verified export history is in accepted revision order.
          const label = event.speaker_label?.trim();
          if (event.speaker_id != null && event.identity == null && label && !anonymous.has(key(event))) {
            anonymous.set(key(event), label);
          }
        }
        // A group is the cluster its spans name; an origin whose spans name two is in both.
        const byGroup = new Map<string, { origins: Set<string>; name: string | null }>();
        for (const event of latest.values()) {
          if (event.speaker_id == null) continue;
          const origin = key(event);
          const canonical = event.identity?.cluster_ref ? key(event.identity.cluster_ref) : origin;
          const group = byGroup.get(canonical) ?? { origins: new Set([canonical]), name: null };
          group.origins.add(origin);
          if (event.identity?.state === "user_confirmed" && typeof event.speaker_label === "string") group.name = event.speaker_label;
          byGroup.set(canonical, group);
        }
        groups = [...byGroup.values()].map((g) => ({
          origins: [...g.origins],
          name: g.name,
          anon: [...g.origins].flatMap((o) => anonymous.has(o) ? [anonymous.get(o) as string] : []),
        }));
      }
    }
  } catch {
    groups = null;
  }
  for (const g of groups ?? []) for (const o of g.origins) known.add(o);
  // biome-ignore lint/suspicious/noExplicitAny: IPC payload
  const nodes: any[] = Array.isArray(graph.nodes) ? graph.nodes : [];
  // biome-ignore lint/suspicious/noExplicitAny: IPC payload
  const activeEdges = (Array.isArray(graph.edges) ? graph.edges : []).filter(active) as any[];
  const edgesOn = (ids: Set<unknown>) => activeEdges.filter((e) => ids.has(e.source) || ids.has(e.target)).length;
  const tiedRows = nodes.filter((n) => n.speaker_origin != null);
  const counts = (g: Group) => {
    const members = new Set(g.origins);
    const labels = new Set(g.anon);
    const tiedHere = (n: { speaker_origin?: unknown }) => n.speaker_origin != null && members.has(key(n.speaker_origin));
    const tied = nodes.filter((n) => active(n) && tiedHere(n));
    const old = nodes.filter((n) => active(n) && labels.has(n.name));
    const sequences = tied.map((n) => n.updated_by_sequence).filter((s) => Number.isSafeInteger(s));
    return {
      tiedNodes: tied.length,
      tiedNamed: g.name === null ? 0 : tied.filter((n) => n.name === g.name).length,
      tiedAnonymous: tied.filter((n) => labels.has(n.name)).length,
      tiedEdges: edgesOn(new Set(tied.map((n) => n.id))),
      tiedUpdatedBySequence: sequences.length > 0 ? Math.max(...sequences) : null,
      oldLabelNodes: old.length,
      oldLabelEdges: edgesOn(new Set(old.map((n) => n.id))),
      oldLabelTied: old.filter(tiedHere).length,
      untiedPersonNamed: g.name === null ? 0 : nodes.filter((n) => active(n) && n.speaker_origin == null &&
        String(n.entity_type).toLowerCase() === "person" && n.name === g.name).length,
    };
  };
  return {
    graph: {
      nodes: nodes.length,
      edges: Array.isArray(graph.edges) ? graph.edges.length : 0,
      lastSequence: graph.last_sequence,
      coverage: typeof graph.transcript_coverage === "string" ? graph.transcript_coverage : null,
      labelNodes: a.labels.map((l) => nodes.some((n) => n.name === l)),
      // Rows with a speaker_origin, invalidated ones included, as `nodes` counts rows.
      tied: tiedRows.length,
      tiedUnknownOrigin: groups === null ? null : tiedRows.filter((n) => !known.has(key(n.speaker_origin))).length,
    },
    groups: groups === null ? null : groups.map((g) => ({ origins: g.origins, counts: counts(g) })),
  };
}
interface RenameTarget { slot: number; cluster: ClusterRef }
/** `linked` is the panel's cluster key of the speaker check i linked, if any.
 * `countOnly` is for the counts during capture: only the export is read.
 */
interface NotesProbeArgs { sessionId: string; labels: string[]; targets: RenameTarget[]; key: number[]; linked?: string | null; countOnly?: boolean }

// This function is serialized by WebdriverIO. All content and join keys stay in the page.
async function collectNotesEvidence({ core }: { core: { invoke: (...args: any[]) => Promise<any> } }, a: NotesProbeArgs) {
  const args = { sessionId: a.sessionId };
  const unavailable = { complete: false };
  let bundle;
  try {
    bundle = await core.invoke("export_session_bundle", args);
  } catch {
    return { evidence: unavailable, digest: null };
  }
  if (bundle?.session_id !== a.sessionId || !Array.isArray(bundle.diarization_events)) {
    return { evidence: unavailable, digest: null };
  }
  const artifact = a.countOnly ? null : await core.invoke("load_session_notes_artifacts_cmd", args).catch(() => null);
  const sameNotes = artifact != null && !artifact.basis_unavailable &&
    artifact.notes?.last_sequence === bundle.notes?.last_sequence;
  const labels = sameNotes ? artifact.speaker_labels ?? {} : null;
  const clusterKey = (c: ClusterRef) => JSON.stringify([c.provider, c.timeline_id, c.speaker_id]);
  const anonymous = new Map<string, string>();
  const latest = new Map<string, (typeof bundle.diarization_events)[number]>();
  for (const event of bundle.diarization_events) {
    latest.set(event.span_id, event); // Verified export history is in accepted revision order.
    const label = event.speaker_label?.trim();
    if (event.speaker_id != null && event.identity == null && label && !anonymous.has(clusterKey(event))) {
      anonymous.set(clusterKey(event), label);
    }
  }
  // The fixture performs Rename only. A resolved reference must belong to the
  // recorded cluster, even when another cluster happens to have the same name.
  const confirmed = new Map<string, Set<string>>();
  const prohibited = new Set<string>();
  // Only the speakers the naming step renamed have labels a note must not show.
  // Check i's link also confirms a speaker; notes do not follow a correction
  // (#257), so that speaker's old label is counted apart and not graded.
  const renamed = new Set(a.targets.map((t) => clusterKey(t.cluster)));
  const numbered = /(?<![A-Za-z0-9_])speaker[ \t]+[0-9]+(?![A-Za-z0-9_])/gi;
  const labelKey = (s: string) => s.toLowerCase().replace(/[ \t]+/g, " ");
  for (const event of latest.values()) {
    if (event.speaker_id == null || event.identity?.state !== "user_confirmed") continue;
    const origin = clusterKey(event);
    const cluster = clusterKey(event.identity.cluster_ref);
    if (!confirmed.has(cluster)) confirmed.set(cluster, new Set());
    const name = event.speaker_label?.trim();
    if (event.identity.person_ref != null && name) confirmed.get(cluster)!.add(name);
    const label = anonymous.get(origin);
    if (renamed.has(origin) && label && [...label.matchAll(numbered)].some((m) => m[0] === label)) prohibited.add(labelKey(label));
  }
  // The label the linked speaker had before any edit.
  let linkedLabel: string | null = null;
  for (const [origin, label] of anonymous) {
    if ((JSON.parse(origin) as string[]).join(":") === a.linked) linkedLabel = labelKey(label);
  }
  let notesShowingLinkedLabel = 0;
  const targetKeys = a.labels.map((_, i) => {
    const target = a.targets.find((t) => t.slot === i);
    return target ? clusterKey(target.cluster) : null;
  });
  const namedReferences: (number | null)[] = targetKeys.map((key) => key === null ? null : 0);
  type Ref = { start: number; end: number; fallback: string; k: string; anchor: { origin: ClusterRef } };
  type Field = { text: string; refs: Ref[] };
  // Verify ranges and reconcile the reader's label map with the exact export
  // display before crediting a reference. Grade the export's text below.
  const evidenceForField = ({ text, refs }: Field) => {
    const chars = Array.from(text);
    let end = 0;
    let rendered = "";
    const uses: { slot: number; unresolved: boolean; start: number; end: number }[] = [];
    for (const r of refs) {
      if (r.start < end || r.end <= r.start || r.end > chars.length || r.fallback.includes("\n") ||
          r.fallback !== chars.slice(r.start, r.end).join("")) return { rendered: text, uses: [] };
      rendered += chars.slice(end, r.start).join("");
      const name = labels && Object.hasOwn(labels, r.k) ? labels[r.k] : null;
      const shown = name ?? r.fallback;
      const origin = clusterKey(r.anchor.origin);
      const slot = targetKeys.indexOf(origin);
      uses.push({
        slot: slot >= 0 && name === a.labels[slot] && confirmed.get(origin)?.has(name) ? slot : -1,
        unresolved: labels !== null && name === null,
        start: rendered.length,
        end: rendered.length + shown.length,
      });
      rendered += shown;
      end = r.end;
    }
    return { rendered: rendered + chars.slice(end).join(""), uses };
  };
  const active = (bundle.notes?.notes ?? []).filter((n: any) => n.valid_until_ms == null &&
    ["projection_patch_v2", "projection_patch_repair_v2"].includes(n.provenance?.prompt_id));
  const byId = new Map<string, { title: string; body: string }>();
  for (const display of bundle.notes_display ?? []) byId.set(display.id, display);
  const displayPairs: [string, string][] = [];
  let complete = !bundle.basis_unavailable && !bundle.projection_recovery && !bundle.transcript_recovery;
  let joinsComplete = sameNotes;
  let notesWithNoReference = 0;
  let prohibitedMatches = 0;
  let unresolvedReferenceMatches = 0;
  for (const note of active) {
    const title: Field = { text: note.title, refs: note.title_speaker_refs ?? [] };
    const body: Field[] = note.blocks?.length
      ? note.blocks.filter((b: any) => b.valid_until_ms == null).map((b: any) => ({ text: b.text, refs: b.speaker_refs ?? [] }))
      : [{ text: note.body, refs: [] }];
    const hasRefs = title.refs.length > 0 || body.some((b) => b.refs.length > 0);
    if (!hasRefs) notesWithNoReference += 1;
    // With no display references, §7.7 defines the projection as the unchanged
    // title and active blocks, or the legacy body if there are no blocks.
    const display = byId.get(note.id) ?? (hasRefs ? null : { title: title.text, body: body.map((b) => b.text).join("\n\n") });
    if (typeof display?.title !== "string" || typeof display.body !== "string") {
      complete = false;
      continue;
    }
    displayPairs.push([display.title, display.body]);
    if ([display.title, display.body].some((text) => [...text.matchAll(numbered)].some((m) => labelKey(m[0]) === linkedLabel))) {
      notesShowingLinkedLabel += 1;
    }
    const renderedTitle = evidenceForField(title);
    const renderedBody = { rendered: "", uses: [] as typeof renderedTitle.uses };
    for (const [i, field] of body.entries()) {
      if (i > 0) renderedBody.rendered += "\n\n";
      const offset = renderedBody.rendered.length;
      const part = evidenceForField(field);
      renderedBody.uses.push(...part.uses.map((r) => ({ ...r, start: offset + r.start, end: offset + r.end })));
      renderedBody.rendered += part.rendered;
    }
    for (const field of ["title", "body"] as const) {
      const rendered = field === "title" ? renderedTitle : renderedBody;
      const aligned = display[field] === rendered.rendered;
      if (!aligned) joinsComplete = false;
      if (aligned) {
        for (const r of rendered.uses) {
          if (r.slot >= 0) namedReferences[r.slot] = (namedReferences[r.slot] ?? 0) + 1;
        }
      }
      for (const match of display[field].matchAll(numbered)) {
        if (!prohibited.has(labelKey(match[0]))) continue;
        prohibitedMatches += 1;
        if (aligned && rendered.uses.some((r) => r.unresolved && r.start <= match.index && r.end >= match.index + match[0].length)) {
          unresolvedReferenceMatches += 1;
        }
      }
    }
  }
  // Reduce optional resolver input to §7.1 integers. An absent map of
  // diagnostics is unknown; it is different from a measured zero.
  const resolverKeys = ["spans_visited", "anchors_resolved", "resolved", "no_winner", "moved", "divided", "unconfirmed", "bad_label"];
  const stats = joinsComplete && complete && artifact.speaker_revision === bundle.diarization_events.length
    ? artifact.speaker_resolve_stats : null;
  const resolver = stats && resolverKeys.every((k) => Number.isSafeInteger(stats[k]) && stats[k] >= 0)
    ? Object.fromEntries(resolverKeys.map((k) => [k, stats[k]]))
    : null;
  let digest = null;
  if (complete && a.key.length === 32) {
    try {
      const key = await window.crypto.subtle.importKey("raw", new Uint8Array(a.key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
      const display = displayPairs.map((pair) => pair.map((s) => s.replace(/\r\n?/g, "\n")));
      const signed = await window.crypto.subtle.sign("HMAC", key, new TextEncoder().encode(JSON.stringify(display)));
      digest = Array.from(new Uint8Array(signed), (b) => b.toString(16).padStart(2, "0")).join("");
    } catch {
      // Preserve the observed counts if the private comparison is unavailable.
    }
  }
  return {
    evidence: {
      complete,
      activeV2Notes: active.length,
      notesWithNoReference,
      prohibitedMatches: latest.size > 0 ? prohibitedMatches : null,
      unresolvedReferenceMatches: latest.size > 0 ? unresolvedReferenceMatches : null,
      namedReferences: namedReferences.map((n) => n === 0 &&
        (!complete || (notesWithNoReference !== active.length && (!joinsComplete || latest.size === 0))) ? null : n),
      resolver,
      notesShowingLinkedLabel: linkedLabel === null ? null : notesShowingLinkedLabel,
    },
    digest,
  };
}

async function notesEvidence(sessionId: string) {
  const state = readState();
  const key = typeof state.notesKey === "string" && /^[0-9a-f]{64}$/.test(state.notesKey)
    ? Array.from(Buffer.from(state.notesKey, "hex")) : [];
  const targets = Array.isArray(state.renameTargets) ? state.renameTargets as RenameTarget[] : [];
  const linked = typeof state.linkedCluster === "string" ? state.linkedCluster : null;
  try {
    const { evidence, digest } = await browser.tauri.execute(collectNotesEvidence, { sessionId, labels: LABELS, targets, key, linked });
    const observed = typeof digest === "string" && /^[0-9a-f]{64}$/.test(digest) ? digest : null;
    if (PHASE === "live") {
      writeState({ notesDigest: observed });
      return evidence;
    }
    const prior = typeof state.notesDigest === "string" && /^[0-9a-f]{64}$/.test(state.notesDigest) ? state.notesDigest : null;
    return { ...evidence, displayMatchesStop: observed === null || prior === null ? null : observed === prior };
  } catch {
    return { complete: false };
  }
}

/** Count every notification node the page adds, by severity and kind. */
async function installToastObserver(): Promise<void> {
  await browser.execute((labels: string[]) => {
    if (window.__rs) return;
    const anon = /^Speaker \d+$/;
    const rs = { counts: {} as Record<string, number>, renamed: [] as string[] };
    window.__rs = rs;
    const classify = (el: { className: unknown; querySelector(s: string): { textContent: string | null } | null; textContent: string | null }) => {
      const sev = (String(el.className).match(/notification--(\w+)/) ?? [])[1] ?? "unknown";
      const msg = (el.querySelector(".notification__message")?.textContent ?? el.textContent ?? "").trim();
      const q = msg.match(/^Question from (.+)$/);
      let kind = "other";
      if (q) kind = rs.renamed.includes(q[1]) ? "question_renamed_anon" : anon.test(q[1]) ? "question_anon" : labels.includes(q[1]) ? "question_named" : "question_other";
      const key = `${sev}:${kind}`;
      rs.counts[key] = (rs.counts[key] ?? 0) + 1;
    };
    new window.MutationObserver((muts: { addedNodes: Iterable<{ nodeType: number; classList?: { contains(c: string): boolean }; querySelectorAll?(s: string): Iterable<never> }> }[]) => {
      for (const m of muts) {
        for (const n of m.addedNodes) {
          if (n.nodeType !== 1) continue;
          if (n.classList?.contains("notification")) classify(n as never);
          for (const inner of n.querySelectorAll?.(".notification") ?? []) classify(inner);
        }
      }
    }).observe(document.body, { childList: true, subtree: true });
  }, LABELS);
}

/** Classify one Sessions-detail lens into a terminal state, without its text. */
async function lensState(lens: string) {
  return (await browser.execute((l: string, labels: string[]) => {
    const panel = document.querySelector(`#sessions-lens-panel-${l}`);
    if (!panel) return { state: "absent" };
    const text: string = panel.textContent ?? "";
    const NOTICES: Record<string, string> = {
      loading_transcript: "Loading session transcript…",
      transcript_unavailable: "This session's transcript is missing or could not be read.",
      stale: "may be out of date: the latest refresh failed",
      needs_load: "This view needs the session loaded first.",
      basis_unavailable: "Part of the source for these notes and graph changes is unavailable.",
      behind_transcript: "This view does not yet include all saved transcript revisions.",
      projection_gap: "A saved projection change could not be recovered.",
      empty_notes: "This session has no notes.",
      view_unavailable: "This session could not be loaded.",
      empty_transcript: "This session has no transcript.",
    };
    const notices = Object.entries(NOTICES).filter(([, s]) => text.includes(s)).map(([k]) => k);
    const segments = panel.querySelectorAll("[data-segment-id]").length;
    const canvas = panel.querySelectorAll("canvas").length;
    const alerts = document.querySelectorAll('[role="alert"]').length;
    const stats = text.match(/Nodes: (\d+)\s*\|\s*Edges: (\d+)/);
    const chips: Record<string, number> = {};
    for (const el of panel.querySelectorAll("[data-segment-id] .ag-label")) {
      const t = (el.textContent ?? "").trim();
      const k = /^Speaker \d+$/.test(t) || labels.includes(t) ? t : "other";
      chips[k] = (chips[k] ?? 0) + 1;
    }
    let state = "blank";
    if (/^\s*Loading/.test(text) || notices.includes("loading_transcript")) state = "loading";
    else if (alerts > 0 || notices.some((n) => ["transcript_unavailable", "view_unavailable", "needs_load"].includes(n))) state = "error";
    else if (notices.some((n) => n.startsWith("empty_"))) state = "empty";
    else if (segments > 0 || canvas > 0 || text.trim().length > 0) state = "loaded";
    // Transcript only: whether this is the stored session's Review pane.
    const view = l === "transcript" ? { review: panel.querySelector("[data-review-session-id]") !== null } : {};
    // Notes and Timeline: the items the lens lists (notes shown; timeline entries shown).
    const ITEMS: Record<string, string> = { notes: "[data-note-id]", timeline: '[data-testid="seek-timeline-block"]' };
    const items = l in ITEMS ? { items: panel.querySelectorAll(ITEMS[l]).length } : {};
    return { state, notices, segments, chips, canvas, alerts, graphNodes: stats ? Number(stats[1]) : null, graphEdges: stats ? Number(stats[2]) : null, ...view, ...items };
  }, lens, LABELS)) as unknown as { state: string } & Record<string, unknown>;
}

/**
 * Show the whole transcript lens and report whether the first saved segment is mounted.
 * The lens mounts the last 200 segments; "Show N earlier segments" adds up to 200 per press.
 * Presses it until the first saved segment is mounted, the control is gone, or a bound is hit.
 */
const SHOW_EARLIER_MAX_PRESSES = 25;
async function firstSegmentAccess(sessionId: string) {
  // The first saved segment's id stays in the page.
  const saved = (await browser.tauri.execute(async ({ core }, sid: string) => {
    const segments = (await core.invoke("load_session_transcript", { sessionId: sid })) as { id: string }[];
    window.__rsFirstSaved = segments[0]?.id ?? null;
    return segments.length;
  }, sessionId)) as unknown as number;
  const read = async () =>
    (await browser.execute(() => {
      const panel = document.querySelector("#sessions-lens-panel-transcript");
      const label = (panel?.querySelector('[data-testid="transcript-window-notice"] button')?.textContent ?? "").trim();
      const first = window.__rsFirstSaved;
      return {
        mounted: panel?.querySelectorAll("[data-segment-id]").length ?? 0,
        firstSavedMounted: typeof first === "string" && Boolean(panel?.querySelector(`[data-segment-id="${CSS.escape(first)}"]`)),
        control: /^Show \d+ earlier segments?$/.test(label),
      };
    })) as unknown as { mounted: number; firstSavedMounted: boolean; control: boolean };
  let now = await read();
  const mountedBefore = now.mounted;
  let presses = 0;
  let stopped = "";
  while (!stopped) {
    if (now.firstSavedMounted) stopped = "first_mounted";
    else if (!now.control) stopped = "control_gone";
    else if (presses >= SHOW_EARLIER_MAX_PRESSES) stopped = "press_limit";
    else {
      const mounted = now.mounted;
      await (await $('#sessions-lens-panel-transcript [data-testid="transcript-window-notice"] button')).click();
      presses += 1;
      const grew = await waitFor(async () => {
        now = await read();
        return now.mounted > mounted;
      }, 10000, 100);
      if (grew === null) stopped = "press_no_effect";
    }
  }
  await browser.execute(() => {
    const panel = document.querySelector("#sessions-lens-panel-transcript");
    for (const el of panel?.querySelectorAll("*") ?? []) if (el.scrollHeight > el.clientHeight) el.scrollTop = 0;
  });
  await browser.pause(2000);
  now = await read();
  return { saved, mountedBefore, presses, stopped, mounted: now.mounted, firstSavedMounted: now.firstSavedMounted, controlLeft: now.control };
}

async function reviewLenses(sessionId: string, onTranscript?: () => Promise<void>): Promise<void> {
  await (await $("#workspace-tab-sessions")).click();
  const row = await $(`[data-testid="session-select-${sessionId}"]`);
  await row.waitForDisplayed({ timeout: 30000 });
  await row.click();
  // Right after Stop the row is the just-stopped session's: the app keeps showing it from the
  // data it holds and does not load it, and its Transcript lens holds only the latest 500
  // segments and its Timeline none. "Saved version" switches the lenses to the session as
  // saved, which is what the checks read. After a relaunch no such control exists: selecting
  // the row loads the session and its Review pane opens by itself.
  const savedVersion = await $('[data-testid="sessions-saved-view"]');
  const offered = await savedVersion.waitForExist({ timeout: 5000 }).then(() => true, () => false);
  if (offered && (await savedVersion.getAttribute("aria-pressed")) !== "true") await savedVersion.click();
  for (const lens of ["transcript", "notes", "graph", "timeline"]) {
    const tab = await $(`#sessions-lens-tab-${lens}`);
    if (!(await tab.isExisting())) {
      record("lens", { lens, state: "absent" });
      continue;
    }
    await tab.click();
    const began = Date.now();
    let s = await lensState(lens);
    // The stored session's Review pane loads (rows after a loading text) once the saved version is
    // on, or after a relaunch. Wait for that pane, or the swap can fall between two reads. An
    // app that offers no saved version keeps the resident view, which is read as it is after the bound.
    while ((["loading", "blank", "absent"].includes(s.state) || s.review === false) && Date.now() - began < 90000) {
      await browser.pause(500);
      s = await lensState(lens);
    }
    const loadMs = Date.now() - began;
    const extra = lens === "transcript" && s.state === "loaded" ? { access: await firstSegmentAccess(sessionId) } : {};
    if (extra.access) s = await lensState(lens);
    const state = s.state === "loading" ? "timeout" : s.state;
    record("lens", { lens, ...s, state, loadMs, ...extra });
    if (lens === "transcript" && state === "loaded") await onTranscript?.();
  }
}

/** Close through the window and observe the owned process BEFORE WDIO teardown.
 * On timeout, the kit performs the fallback kill here, not in WDIO's teardown.
 * A failed observation is unknown, never a normal close.
 */
function closeAppNormally() {
  const script = `
$ErrorActionPreference = 'Stop'
$ids = @(Get-CimInstance Win32_Process -Filter "Name='audio-graph.exe'" | Where-Object { $_.ExecutablePath -eq $env:RS_APP } | ForEach-Object { $_.ProcessId })
if ($ids.Count -ne 1) {
  $none = $ids.Count -eq 0
  @{result=$(if ($none) { 'none' } else { 'not_unique' }); closeRequested=$null; elapsedMs=$null; exitCode=$null; exitedOnOwnWithinWait=$null; forceRequested=$null; endedBy='unknown'; processGoneBeforeWdioTeardown=$(if ($none) { $true } else { $null }); wdioTeardownEnded=$(if ($none) { $false } else { $null })} | ConvertTo-Json -Compress
  exit
}
$p = Get-Process -Id $ids[0]
$null = $p.Handle
$sw = [Diagnostics.Stopwatch]::StartNew()
$requested = $p.CloseMainWindow()
# Wait even when the request was not accepted (no visible main window): the
# app keeps its 30 s, and a "timeout" always means a wait really happened.
$own = $p.WaitForExit(30000)
$exitMs = if ($own) { $sw.ElapsedMilliseconds } else { $null }
$result = if ($own) { 'graceful' } else { 'timeout' }
$endedBy = if ($own) { 'app' } else { 'unknown' }
$forceRequested = $false
if (-not $own -and -not $p.HasExited) {
  try {
    $forceRequested = $true
    $p.Kill()
    if ($p.WaitForExit(15000)) { $endedBy = 'kit'; $exitMs = $sw.ElapsedMilliseconds }
  } catch { }
}
$gone = $p.HasExited
$exitCode = $null
if ($gone) {
  if ($null -eq $exitMs) { $exitMs = $sw.ElapsedMilliseconds }
  try { $exitCode = $p.ExitCode } catch { }
}
@{result=$result; closeRequested=$requested; elapsedMs=$exitMs; exitCode=$exitCode; exitedOnOwnWithinWait=$own; forceRequested=$forceRequested; endedBy=$endedBy; processGoneBeforeWdioTeardown=$gone; wdioTeardownEnded=$(if ($gone) { $false } else { $null })} | ConvertTo-Json -Compress
`;
  const r = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], { encoding: "utf-8", timeout: 60000 });
  const unavailable = { result: "error", closeRequested: null, elapsedMs: null, exitCode: null, exitedOnOwnWithinWait: null, forceRequested: null, endedBy: "unknown", processGoneBeforeWdioTeardown: null, wdioTeardownEnded: null };
  try { return r.status === 0 ? JSON.parse(r.stdout) : unavailable; } catch { return unavailable; }
}

async function waitFor(pred: () => Promise<boolean>, timeoutMs: number, stepMs = 500): Promise<number | null> {
  const began = Date.now();
  while (Date.now() - began < timeoutMs) {
    assertPlayerAlive();
    const ready = await pred();
    assertPlayerAlive();
    if (ready) return Date.now() - began;
    await playerPause(stepMs);
  }
  return null;
}

// Resolves to whether the app's startup probe settled within its wait.
async function shellReady(): Promise<boolean> {
  await $("#workspace-tab-capture").waitForDisplayed({ timeout: 90000 });
  // Wait for the app's startup credential/settings probe to settle so the
  // planned-route chip reflects saved keys rather than the empty initial state.
  const settledMs = await waitFor(
    async () => Boolean(await browser.execute(() => !document.querySelector('[data-onboarding-probe="pending"]'))),
    30000,
    250,
  );
  record("shell", { msFromDriverStart: Date.now() - t0 });
  // The `wide` tier (>= 1280 px) pins the Speaker identity panel.
  await browser.setWindowSize(1680, 1050).catch(() => record("note", { setWindowSize: "failed" }));
  await installToastObserver();
  return settledMs !== null;
}

// ── Phase: live ─────────────────────────────────────────────────────────────
let player: ChildProcess | null = null;
let specificPlayer = false;
let playerStopPath: string;
let plannedPlayerStop = false;
let playerFailure: string | null = null;
// Players the kit itself took down before Start; their exit is not a failure.
const retiredPlayers = new WeakSet<ChildProcess>();
// Only the explicit-endpoint helper writes progress; ffplay has none.
let progressSeen: { frames: number; advancedAt: number } | null = null;
const progressPath = () => join(RUN, "private", "player-progress.json");
function readProgress(): { frames: number; playingS: number | null } | null {
  try {
    const p = JSON.parse(readFileSync(progressPath(), "utf-8"));
    if (!Number.isSafeInteger(p.frames) || p.frames < 0) return null;
    return { frames: p.frames, playingS: Number.isFinite(p.playing_s) ? p.playing_s : null };
  } catch {
    return null; // Not written yet, or caught mid-replace.
  }
}
function startPlayer() {
  // A count left by an earlier player must never vouch for this one.
  if (specificPlayer) rmSync(progressPath(), { force: true });
  const spawned = specificPlayer
    ? spawn(required("RS_PYTHON"), [required("RS_AUDIO_PY"), "play", join(RUN, "private", "endpoint.json"), required("RS_AUDIO"), playerStopPath, progressPath()], { stdio: ["pipe", "ignore", "ignore"] })
    : spawn("ffplay", ["-nodisp", "-autoexit", "-loglevel", "error", required("RS_AUDIO")], { stdio: "ignore" });
  watchPlayer(spawned);
  return spawned;
}
function watchPlayer(p: ChildProcess) {
  player = p;
  p.once("exit", (exitCode, signal) => {
    const retired = retiredPlayers.has(p);
    const early = !plannedPlayerStop && !retired;
    if (early) {
      playerFailure = "player_exited_early";
      record("failure", { condition: playerFailure });
    }
    record("playerExit", { early, exitCode, signal, specific: specificPlayer, ...(retired ? { retired } : {}) });
  });
  p.once("error", () => {
    if (!plannedPlayerStop && !retiredPlayers.has(p)) {
      playerFailure = "player_spawn_failed";
      record("failure", { condition: playerFailure });
    }
    record("playerError", { condition: "player_process_error", specific: specificPlayer });
  });
}
/** Wait 3 to 8 s from launch for the frame count to be above zero and rising.
 * One block fits in the output buffer even when the output never drains, so a
 * single non-zero count does not show that audio is moving.
 */
async function playerAdvancing(launchedAt: number) {
  let baseline: number | null = null; let frames: number | null = null;
  for (;;) {
    assertPlayerAlive();
    const waited = Date.now() - launchedAt;
    const read = readProgress()?.frames ?? null;
    frames = read ?? frames;
    // The baseline comes from a read that succeeded at or after the 3 s mark,
    // and only a later, higher count passes. A count kept from before the mark
    // (when that read fails) would let the last write of a player that then
    // froze pass.
    if (waited >= 3000 && read !== null && read > 0) {
      if (baseline !== null && read > baseline) return { advancing: true, frames };
      baseline ??= read;
    }
    if (waited >= 8000) return { advancing: false, frames };
    await playerPause(250);
  }
}
/** Close the player's input (the helper ends itself 2 s later, even from a
 * stuck device call), wait, and only then force it.
 */
async function retirePlayer(p: ChildProcess) {
  retiredPlayers.add(p);
  const goneWithin = async (ms: number) => {
    const end = Date.now() + ms;
    while (p.exitCode === null && p.signalCode === null && Date.now() < end) await delay(100);
    return p.exitCode !== null || p.signalCode !== null;
  };
  p.stdin?.end();
  let ended = "input_closed";
  if (!(await goneWithin(5000))) {
    p.kill();
    ended = (await goneWithin(10000)) ? "forced" : "still_running";
  }
  if (ended !== "still_running") player = null;
  return ended;
}
/** Start playback. On the explicit route, require progress: one restart, then
 * the closed failure player_not_advancing. Returns the launch time.
 */
async function startPlayback(): Promise<number> {
  for (let attempt = 1; ; attempt++) {
    const launchedAt = Date.now();
    const spawned = startPlayer();
    writeState({ playerPid: spawned.pid });
    if (!specificPlayer) {
      await playerPause(3000);
      return launchedAt;
    }
    const seen = await playerAdvancing(launchedAt);
    if (seen.advancing) {
      progressSeen = { frames: seen.frames!, advancedAt: Date.now() };
      return launchedAt;
    }
    const ended = await retirePlayer(spawned);
    record("playerNotAdvancing", { attempt, frames: seen.frames, ended });
    // A player that would not go is never joined by a second one.
    if (attempt >= 2 || ended === "still_running") {
      playerFailure = "player_not_advancing";
      record("failure", { condition: playerFailure });
      throw new Error(playerFailure);
    }
  }
}
/** Fail when the count has not advanced for 30 s while playback is expected. */
function assertPlayerProgress() {
  if (!progressSeen || plannedPlayerStop || playerFailure) return;
  const frames = readProgress()?.frames;
  const now = Date.now();
  if (frames !== undefined && frames > progressSeen.frames) {
    progressSeen = { frames, advancedAt: now };
  } else if (now - progressSeen.advancedAt >= 30000) {
    playerFailure = "player_stalled";
    record("failure", { condition: playerFailure, frames: progressSeen.frames });
    throw new Error(playerFailure);
  }
}
function assertPlayerAlive() {
  if (playerFailure) throw new Error(playerFailure);
  if (!plannedPlayerStop && player && (player.exitCode !== null || player.signalCode !== null)) {
    throw new Error("player_exited_early");
  }
}
async function playerPause(ms: number) {
  const end = Date.now() + ms;
  do {
    assertPlayerAlive();
    assertPlayerProgress();
    await delay(Math.min(250, Math.max(0, end - Date.now())));
  } while (Date.now() < end);
  assertPlayerAlive();
}
async function stopPlayer() {
  if (!player) return { result: "none" };
  const p = player;
  player = null;
  const status = () => ({ exitCode: p.exitCode, signal: p.signalCode });
  // Node encodes a failed spawn as a negative libuv errno in exitCode.
  // No player exited in that case; never report the errno as a process exit.
  if (playerFailure === "player_spawn_failed") return { result: "spawn_failed", exitCode: null, signal: null };
  if (p.exitCode !== null || p.signalCode !== null) return { result: playerFailure ? "exited_early" : "already_exited", ...status() };
  plannedPlayerStop = true;
  if (specificPlayer) writeFileSync(playerStopPath, "");
  else p.kill();
  const deadline = Date.now() + 15000;
  while (p.exitCode === null && p.signalCode === null && Date.now() < deadline) await delay(100);
  return { result: p.exitCode !== null || p.signalCode !== null ? "stopped" : "still_running", ...status() };
}

let startClicked = false;
let stopClicked = false;
let captureReady = false;
// DOM only: polling every IPC read at 250 ms would load the app while it stops.
const captureDom = async () =>
  (await browser.execute(() => {
    const text = (document.querySelector(".workspace-switcher__state")?.textContent ?? "").trim();
    const states: Record<string, string> = { Ready: "ready", "Live session": "live", "Loaded session": "loaded" };
    // The one toggle reads Start and is not busy only when no start or stop is pending.
    const start = document.querySelector('button[aria-label="Start"]');
    return { liveState: states[text] ?? (text ? "other" : "absent"), mountedSegments: document.querySelectorAll("[data-segment-id]").length,
      controlIdle: !!start && start.getAttribute("aria-busy") !== "true" };
  })) as unknown as { liveState: string; mountedSegments: number; controlIdle: boolean };

/** Failure cleanup must not call the player-aware waitFor or playerPause.
 * The strip can read Ready while a Start is still pending or a cancelled one is
 * still stopping, so Ready alone is not "stopped" here: the control must be idle too.
 */
async function stopCaptureBeforeClose(timeoutMs = 60000): Promise<boolean | null> {
  if (!startClicked) return null;
  if (captureReady) return true;
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!stopClicked) {
      try {
        const stop = await $('button[aria-label="Stop"]');
        if (await stop.isExisting() && await stop.isEnabled()) {
          await stop.click();
          stopClicked = true;
        }
      } catch { /* The control may not be usable after a failed Start. */ }
    }
    try {
      const dom = await captureDom();
      if (dom.liveState === "ready" && dom.controlIdle) return true;
    } catch { /* A lost session may not supply a usable Ready observation. */ }
    await delay(Math.min(250, Math.max(0, deadline - Date.now())));
  }
  return false;
}

interface Cluster { speaker: string; label: string; spans: number; state: string }
interface SpeakerCluster { cluster: ClusterRef; label: string; span_count: number; state: string }

async function nameSpeakers(sessionId: string, clusters: Cluster[], playbackAt: number): Promise<void> {
  const panel = 'section[aria-label="Speaker identity"]';
  const pinned = await (await $(panel)).isDisplayed().catch(() => false);
  record("nameStart", { pinned, clusters });
  if (!pinned) return;
  const top = await browser.tauri.execute(async ({ core }, sid: string) => {
    const current = await core.invoke("list_session_speaker_clusters", { sessionId: sid }) as SpeakerCluster[];
    return current.filter((c) => c.state === "anonymous" && c.span_count >= 2)
      .sort((x, y) => y.span_count - x.span_count).slice(0, 2).map((c) => ({
        cluster: c.cluster,
        anon: /^Speaker \d+$/.test(c.label) ? c.label : null,
      }));
  }, sessionId).catch(() => []) as { cluster: ClusterRef; anon: string | null }[];
  const targets: RenameTarget[] = [];
  for (const [i, c] of top.entries()) {
    const index = (await browser.execute((sel: string, cluster: ClusterRef) => {
      const rows = Array.from(document.querySelectorAll(sel + " li[data-cluster-key]")) as { getAttribute(n: string): string }[];
      const key = [cluster.provider, cluster.timeline_id, cluster.speaker_id].join(":");
      return rows.findIndex((r) => r.getAttribute("data-cluster-key") === key);
    }, panel, c.cluster)) as unknown as number;
    if (index < 0) {
      record("nameResult", { label: LABELS[i], outcome: "row_missing", verified: false });
      continue;
    }
    const li = (await $$(`${panel} li[data-cluster-key]`))[index];
    const graphBefore = await graphSpeakerRead(sessionId, c.cluster);
    const began = Date.now();
    await (await li.$("button=Rename")).click();
    const input = await li.$("input");
    await input.clearValue();
    await input.setValue(LABELS[i]);
    const renameClickAt = Date.now();
    await (await li.$("button=Save name")).click();
    let outcome = "none";
    await waitFor(async () => {
      outcome = (await browser.execute((sel: string, label: string) => {
        const status = document.querySelector(`${sel} [role="status"]`)?.textContent ?? null;
        if (document.querySelector(`${sel} [role="alert"]`)) return "alert";
        if (status === null) return "none";
        return status === `Renamed to ${label}` ? "renamed" : "other_status";
      }, panel, LABELS[i])) as unknown as string;
      return outcome === "renamed" || outcome === "alert";
    }, 30000);
    const renameStatusAt = Date.now();
    const verified = await browser.tauri.execute(async ({ core }, args: { sessionId: string; cluster: ClusterRef; label: string }) => {
      const rows = await core.invoke("list_session_speaker_clusters", { sessionId: args.sessionId }) as SpeakerCluster[];
      return rows.some((c) => c.cluster.provider === args.cluster.provider &&
        c.cluster.timeline_id === args.cluster.timeline_id && c.cluster.speaker_id === args.cluster.speaker_id &&
        c.label === args.label && c.state === "user_confirmed");
    }, { sessionId, cluster: c.cluster, label: LABELS[i] }).catch(() => null);
    if (outcome === "renamed" && verified === true) {
      targets.push({ slot: i, cluster: c.cluster });
      writeState({ renameTargets: targets });
    }
    // Question notifications the observer has counted so far, of every kind: the
    // summary reports how many came after this rename.
    const questionToasts = await browser.execute(() => Object.entries(window.__rs?.counts ?? {})
      .filter(([k]) => k.includes(":question_")).reduce((s, [, v]) => s + (v as number), 0)).catch(() => null);
    record("nameResult", {
      label: LABELS[i],
      ms: Date.now() - began,
      outcome,
      verified,
      questionToastsAtRename: typeof questionToasts === "number" ? questionToasts : null,
      audioRenameFromS: (renameClickAt - playbackAt) / 1000,
      audioRenameToS: (renameStatusAt - playbackAt) / 1000,
    });
    if (outcome === "renamed" && verified === true) await recordGraphAtRename(sessionId, ["host", "guest"][i], c.cluster, graphBefore);
    await browser.pause(2000);
  }
  const renamed = top.flatMap((c) => c.anon === null ? [] : [c.anon]);
  await browser.execute((r: string[]) => {
    if (window.__rs) window.__rs.renamed = r;
  }, renamed);
}

// ── The restart notice and one re-link through the interface (reconnect) ───
// Speaker labels stay in this process and in the private state. Records hold
// counts, booleans, milliseconds and closed words.
const IDENTITY_PANEL = 'section[aria-label="Speaker identity"]';
const LIVE_LOG = '[role="log"]';
const REVIEW_LOG = "#sessions-lens-panel-transcript";
// Used only when the run's own naming step has not named the largest speaker.
const KIT_NAME = "Kit Speaker A";

/** One entry of the transcript in display order: a restart marker or a row. */
interface Item { marker: boolean; id: string | null; label: string | null }
/** Rows before and after the last restart marker. A marker is not a row. */
function aroundMarker(items: Item[]) {
  const last = items.reduce((at, item, i) => (item.marker ? i : at), -1);
  const rows = (list: Item[]) => list.filter((item) => !item.marker);
  return {
    markers: items.length - rows(items).length,
    before: rows(last < 0 ? items : items.slice(0, last)),
    after: last < 0 ? [] : rows(items.slice(last + 1)),
  };
}
const labelled = (rows: Item[], label: string) => rows.filter((row) => row.label === label).length;
/** Whether a row from before the restart still shows the name; null if it left the page. */
function stillShows(items: Item[], id: string | null, name: string): boolean | null {
  const row = id === null ? undefined : items.find((item) => item.id === id);
  return row ? row.label === name : null;
}
/** `key` is the card's cluster key. It and `speaker` stay in this process. */
interface QuickLink { key: string; speaker: string; accessible: string }
/** The quick link to the name whose speaker has the most rows after the marker. */
function pickQuickLink(links: QuickLink[], after: Item[], name: string): (QuickLink & { rows: number }) | null {
  return links.filter((link) => link.accessible.startsWith(`Same as ${name}: link `))
    .map((link) => ({ ...link, rows: labelled(after, link.speaker) }))
    .sort((x, y) => y.rows - x.rows)[0] ?? null;
}
/** Of the rows tracked since before a click: how many are still in the page, and how many show the name. */
function trackedState(items: Item[], ids: string[], name: string) {
  const present = items.filter((item) => item.id !== null && ids.includes(item.id));
  return { trackedPresent: present.length, trackedNamed: labelled(present, name) };
}

async function transcriptItems(root: string): Promise<Item[]> {
  return (await browser.execute((sel: string) =>
    Array.from(document.querySelectorAll(`${sel} [data-testid="speaker-restart-marker"], ${sel} [data-segment-id]`))
      // biome-ignore lint/suspicious/noExplicitAny: WebView element
      .map((el: any) => ({
        marker: el.getAttribute("data-testid") === "speaker-restart-marker",
        id: el.getAttribute("data-segment-id"),
        label: (el.querySelector(".ag-label")?.textContent ?? "").trim() || null,
      })), root)) as unknown as Item[];
}
async function identityState() {
  return (await browser.execute((panel: string) => {
    const el = document.activeElement;
    const focus = !el || el === document.body ? "body"
      : el.getAttribute("data-testid") === "speaker-link-undo" ? "undo"
        : el.matches(`${panel} li[data-cluster-key]`) ? "card"
          : el.matches(panel) ? "panel" : "other";
    const undo = document.querySelector(`${panel} [data-testid="speaker-link-undo"]`);
    const cardKeys = Array.from(document.querySelectorAll(`${panel} li[data-cluster-key]`))
      // biome-ignore lint/suspicious/noExplicitAny: WebView element
      .map((card: any) => card.getAttribute("data-cluster-key") as string);
    return {
      notice: Boolean(document.querySelector('[data-testid="speaker-restart-notice"]')),
      cards: cardKeys.length,
      cardKeys,
      undo: Boolean(undo),
      // The panel moves focus only once the edit is over and Undo is enabled.
      busy: Boolean(undo?.disabled),
      focus,
      links: Array.from(document.querySelectorAll(`${panel} [data-testid="speaker-quick-link"]`))
        // biome-ignore lint/suspicious/noExplicitAny: WebView element
        .map((button: any) => ({
          key: button.closest("li[data-cluster-key]")?.getAttribute("data-cluster-key") ?? "",
          speaker: button.closest("li[data-cluster-key]")?.getAttribute("aria-label") ?? "",
          accessible: button.getAttribute("aria-label") ?? "",
        })),
    };
  }, IDENTITY_PANEL)) as unknown as { notice: boolean; cards: number; cardKeys: string[]; undo: boolean; busy: boolean; focus: string; links: QuickLink[] };
}
/** The panel is pinned at the wide tier; otherwise it is in the Speakers drawer. */
async function openIdentityPanel(): Promise<"pinned" | "drawer" | null> {
  const shown = async () => (await $(IDENTITY_PANEL)).isDisplayed().catch(() => false);
  if (await shown()) return "pinned";
  const trigger = await $(".shell-drawer-trigger--aside button");
  if (!(await trigger.isExisting())) return null;
  await trigger.click();
  return (await waitFor(shown, 10000, 250)) === null ? null : "drawer";
}
async function closeSpeakersDrawer(): Promise<void> {
  const close = await $('button[aria-label="Close speakers panel"]');
  if (await close.isExisting()) await close.click();
}
/**
 * Click one button of one speaker's card, found by the card's cluster key and
 * the button's accessible name in the same page call: the panel re-reads its
 * list at any time, so a position read earlier can name another speaker. The
 * key is compared, never written into a selector.
 */
async function pressOnCard(key: string, name: string, timeoutMs = 10000): Promise<boolean> {
  return (await waitFor(async () => ((await browser.execute((panel: string, cluster: string, wanted: string) => {
    // biome-ignore lint/suspicious/noExplicitAny: WebView element
    const card: any = Array.from(document.querySelectorAll(`${panel} li[data-cluster-key]`))
      // biome-ignore lint/suspicious/noExplicitAny: WebView element
      .find((item: any) => item.getAttribute("data-cluster-key") === cluster);
    // biome-ignore lint/suspicious/noExplicitAny: WebView element
    const buttons: any[] = Array.from(card?.querySelectorAll("button") ?? [])
      // biome-ignore lint/suspicious/noExplicitAny: WebView element
      .filter((item: any) => !item.disabled && (item.getAttribute("aria-label") ?? (item.textContent ?? "").trim()) === wanted);
    // None, or two that read alike: nothing is clicked.
    if (buttons.length !== 1) return false;
    const button = buttons[0];
    // As a user's click would: the panel moves focus on from the control that had it.
    button.focus();
    button.click();
    return true;
  }, IDENTITY_PANEL, key, name)) as unknown as boolean) === true, timeoutMs, 250)) !== null;
}

/**
 * The name the re-link uses. When the run's naming step already renamed the
 * largest speaker, through this panel, that name is used and nothing is renamed
 * again: a second rename would take check c's name away. Otherwise the speaker
 * with the most spans is renamed here, through the same controls.
 */
async function renameForReconnect(sessionId: string): Promise<{ result: string; name: string | null; by: string | null }> {
  const list = () => browser.tauri.execute(async ({ core }, sid: string) =>
    await core.invoke("list_session_speaker_clusters", { sessionId: sid }), sessionId) as unknown as Promise<SpeakerCluster[]>;
  const confirmed = async (name: string) => (await list()).some((c) => c.label === name && c.state === "user_confirmed");
  const slot0 = (readState().renameTargets as RenameTarget[] | undefined)?.some((t) => t.slot === 0);
  if (slot0 && await confirmed(LABELS[0])) return { result: "done", name: LABELS[0], by: "run_label" };
  const none = (result: string) => ({ result, name: null, by: null });
  if (!(await openIdentityPanel())) return none("control_missing");
  if ((await waitFor(async () => (await identityState()).cards > 0, 60000, 1000)) === null) return none("no_speaker");
  const largest = [...(await list())].sort((x, y) => y.span_count - x.span_count)[0];
  if (!largest) return none("no_speaker");
  const key = [largest.cluster.provider, largest.cluster.timeline_id, largest.cluster.speaker_id].join(":");
  const graphBefore = await graphSpeakerRead(sessionId, largest.cluster);
  if (!(await pressOnCard(key, "Rename"))) return none("control_missing");
  // Only the card being renamed has an input.
  const input = await $(`${IDENTITY_PANEL} li[data-cluster-key] input`);
  if (!(await input.isExisting())) return none("control_missing");
  await input.clearValue();
  await input.setValue(KIT_NAME);
  if (!(await pressOnCard(key, "Save name"))) return none("control_missing");
  let saved = false;
  await waitFor(async () => (saved = await confirmed(KIT_NAME)), 30000, 1000);
  // A third rename target for the saved-graph part of check c; not a Notes target.
  if (saved) {
    writeState({ reconnectTarget: largest.cluster });
    await recordGraphAtRename(sessionId, "kit_speaker", largest.cluster, graphBefore);
  }
  return saved ? { result: "done", name: KIT_NAME, by: "kit_name" } : none("refused");
}

/** The late re-link (RS_RELINK_MIN_S). Null: off, and the link is made at once. */
function lateRelink(): { minS: number; maxS: number } | null {
  const minS = Number(process.env.RS_RELINK_MIN_S || 0);
  return minS > 0 ? { minS, maxS: Math.max(minS, Number(process.env.RS_RELINK_MAX_S || 300)) } : null;
}
/** Active notes that show the anonymous label of the speaker with this cluster
 * key. Null: the export could not be read, or it has no label for that speaker.
 */
async function notesShowingLabelOf(sessionId: string, key: string): Promise<number | null> {
  try {
    const { evidence } = await browser.tauri.execute(collectNotesEvidence,
      { sessionId, labels: LABELS, targets: [], key: [], linked: key, countOnly: true });
    const n = (evidence as { notesShowingLinkedLabel?: unknown }).notesShowingLinkedLabel;
    return typeof n === "number" ? n : null;
  } catch {
    return null;
  }
}
/** Wait until the minimum time since the notice has passed and a note shows the
 * speaker's anonymous label, or until the maximum time since the notice. The
 * notes are read about every 10 s, and once at each of the two times.
 */
async function waitForNoteWithLabel(sessionId: string, key: string, noticeAt: number, late: { minS: number; maxS: number }) {
  const began = Date.now();
  const minAt = noticeAt + late.minS * 1000;
  const maxAt = noticeAt + late.maxS * 1000;
  let read = false;
  for (;;) {
    assertPlayerAlive();
    const notes = await notesShowingLabelOf(sessionId, key);
    read ||= notes !== null;
    const now = Date.now();
    const done = (reason: string) => ({ reason, waitedMs: now - began, notes });
    if (now >= minAt && (notes ?? 0) > 0) return done("note_shows_label");
    if (now >= maxAt) return done(read ? "max_wait" : "notes_unreadable");
    const next = Math.min(now + 10000, now < minAt ? minAt : maxAt);
    await playerPause(Math.max(0, next - now));
  }
}

/** Steps after the forced reconnect. Each wait is bounded; each result is recorded. */
async function relinkThroughInterface(name: string | null, forcedAt: number, step: (name: string) => void, sessionId: string): Promise<void> {
  step("notice");
  // The notice and the links are in the panel: without it there is nothing to wait for.
  if (!(await openIdentityPanel())) {
    record("reconnectLink", { result: "panel_unavailable" });
    return;
  }
  let noticeMs: number | null = null;
  let noticeAt: number | null = null;
  let markerMs: number | null = null;
  let markers = 0;
  await waitFor(async () => {
    const { notice } = await identityState();
    markers = aroundMarker(await transcriptItems(LIVE_LOG)).markers;
    if (notice) {
      noticeAt ??= Date.now();
      noticeMs ??= noticeAt - forcedAt;
    }
    if (markers > 0) markerMs ??= Date.now() - forcedAt;
    return noticeMs !== null && markerMs !== null;
  }, Math.max(0, forcedAt + 120000 - Date.now()), 1000);
  record("reconnectNotice", { noticeSeen: noticeMs !== null, noticeMs, markerSeen: markerMs !== null, markerMs, markers });
  if (name === null) {
    record("reconnectLink", { result: "no_test_name" });
    return;
  }

  step("link");
  let items: Item[] = [];
  let pick: ReturnType<typeof pickQuickLink> = null;
  const look = async () => {
    const state = await identityState();
    items = await transcriptItems(LIVE_LOG);
    pick = pickQuickLink(state.links, aroundMarker(items).after, name);
    return state;
  };
  // Prefer a speaker that already has a row after the marker.
  await waitFor(async () => (await look(), (pick?.rows ?? 0) > 0), 120000, 1000);
  await look();
  const chosen = pick as ReturnType<typeof pickQuickLink>;
  if (!chosen) {
    record("reconnectLink", { result: "no_quick_link" });
    return;
  }
  // The late re-link: the same link, only later. Everything read for it below is
  // read after the wait.
  const late = lateRelink();
  let lateRow: Record<string, unknown> | null = null;
  if (late) {
    const waited = noticeAt === null ? { reason: "no_notice", waitedMs: 0, notes: null }
      : await waitForNoteWithLabel(sessionId, chosen.key, noticeAt, late);
    items = await transcriptItems(LIVE_LOG);
    lateRow = {
      minS: late.minS,
      maxS: late.maxS,
      reason: waited.reason,
      waitedMs: waited.waitedMs,
      notesAtLink: noticeAt === null ? await notesShowingLabelOf(sessionId, chosen.key) : waited.notes,
      rowsAtLink: labelled(items.filter((item) => !item.marker), chosen.speaker),
      sinceNoticeMs: noticeAt === null ? null : Date.now() - noticeAt,
    };
  }
  const around = aroundMarker(items);
  const witness = around.before.filter((row) => row.label === name).at(-1)?.id ?? null;
  // The rows this link is about, taken before the click: the chosen speaker's
  // rows after the marker. Every step is judged on these and no others, because
  // rows keep arriving and old ones leave the page. Ids stay in this process.
  const tracked = around.after.flatMap((row) => row.label === chosen.speaker && row.id !== null ? [row.id] : []);
  const before = {
    labelCategory: /^Speaker \d+$/.test(chosen.speaker) ? "anonymous" : "named",
    trackedRows: tracked.length,
  };
  const pressed = await pressOnCard(chosen.key, chosen.accessible);
  if (lateRow) record("reconnectLateLink", { ...lateRow, linked: pressed });
  if (!pressed) {
    record("reconnectLink", { result: "link_gone" });
    return;
  }
  const linkedAt = Date.now();
  // Check c reads how often a note still shows this speaker's old label.
  writeState({ linkedCluster: chosen.key });
  // 30 s after the click that made the link that stays, read the notes once more.
  const countAfterLink = async (since: number) => {
    if (!late) return;
    await playerPause(Math.max(0, since + 30000 - Date.now()));
    const notes = await notesShowingLabelOf(sessionId, chosen.key);
    record("reconnectLateLinkAfter", { notes, sinceLinkMs: Date.now() - since });
  };
  let state = await identityState();
  let rows = trackedState(items, tracked, name);
  const follow = async () => {
    state = await identityState();
    rows = trackedState(await transcriptItems(LIVE_LOG), tracked, name);
  };
  const named = () => rows.trackedNamed === rows.trackedPresent;
  await waitFor(async () => (await follow(), state.undo && !state.busy && named()), 30000, 500);
  items = await transcriptItems(LIVE_LOG);
  record("reconnectLink", {
    result: state.undo ? "done" : "undo_missing",
    ...before,
    ...rows,
    undoPresent: state.undo,
    focusAfterLink: ["undo", "body"].includes(state.focus) ? state.focus : "other",
    beforeMarkerKept: stillShows(items, witness, name),
  });
  if (!state.undo) {
    await countAfterLink(linkedAt);
    return;
  }

  step("undo");
  const cardsBefore = state.cards;
  const cardBack = () => state.cardKeys.includes(chosen.key);
  await (await $(`${IDENTITY_PANEL} [data-testid="speaker-link-undo"]`)).click();
  await waitFor(async () => (await follow(), !state.undo && cardBack() && rows.trackedNamed === 0), 30000, 500);
  record("reconnectUndo", {
    undoGone: !state.undo,
    // The separated speaker's own card, not only one card more.
    cardBack: cardBack(),
    cardsBefore,
    cardsAfter: state.cards,
    focusAfterUndo: ["card", "panel", "body"].includes(state.focus) ? state.focus : "other",
    ...rows,
  });

  step("relink");
  // The same link again, so the session ends linked: what the relaunch reads.
  if (!(await pressOnCard(chosen.key, chosen.accessible, 30000))) {
    await follow();
    record("reconnectRelink", { result: "no_quick_link", ...rows });
    // The link was taken back and not made again: nothing to count after it.
    return;
  }
  const relinkedAt = Date.now();
  await waitFor(async () => (await follow(), state.undo && !state.busy && named()), 30000, 500);
  record("reconnectRelink", { result: state.undo ? "done" : "undo_missing", ...rows });
  await countAfterLink(relinkedAt);
}

/** Run one interface step. It never costs the capture; a player failure still ends it. */
async function interfaceStep<T>(first: string, work: (step: (name: string) => void) => Promise<T>): Promise<T | null> {
  let at = first;
  try {
    return await work((name) => { at = name; });
  } catch {
    assertPlayerAlive();
    record("reconnectInterfaceError", { step: at });
    return null;
  } finally {
    await closeSpeakersDrawer().catch(() => {});
  }
}

/** In review: show earlier rows up to a marker, then read what the saved session shows. */
async function reviewRestart(name: string | null): Promise<void> {
  const { speakerIdentity } = JSON.parse(readFileSync(join(required("RS_CHECKOUT"), "src", "i18n", "locales", "en.json"), "utf-8"));
  let items = await transcriptItems(REVIEW_LOG);
  let presses = 0;
  while (aroundMarker(items).markers === 0 && presses < SHOW_EARLIER_MAX_PRESSES) {
    const more = await $(`${REVIEW_LOG} [data-testid="transcript-window-notice"] button`);
    if (!(await more.isExisting())) break;
    const mounted = items.length;
    await more.click();
    presses += 1;
    if ((await waitFor(async () => (items = await transcriptItems(REVIEW_LOG)).length > mounted, 10000, 100)) === null) break;
  }
  const around = aroundMarker(items);
  const page = (await browser.execute((root: string, expected: string) => {
    const markers = document.querySelectorAll(`${root} [data-testid="speaker-restart-marker"]`);
    return {
      textEqual: markers.length > 0 && (markers[markers.length - 1].textContent ?? "").trim() === expected,
      quickLinks: document.querySelectorAll('[data-testid="speaker-quick-link"]').length,
      notices: document.querySelectorAll('[data-testid="speaker-restart-notice"]').length,
    };
  }, REVIEW_LOG, speakerIdentity.reconnect.reviewMarker as string)) as unknown as { textEqual: boolean; quickLinks: number; notices: number };
  record("reconnectReview", {
    markers: around.markers,
    namedAfterMarker: name === null ? null : labelled(around.after, name),
    presses,
    ...page,
  });
}

/** What the app's own Stop pass says about each lane, from the scheduler
 * snapshot it saves in the run's data root (`stop_coverage`, notes then graph).
 * Only the two closed words leave the file.
 */
function stopCoverage(sessionId: string): { result: string; notes: string | null; graph: string | null } {
  const none = (result: string) => ({ result, notes: null, graph: null });
  if (!/^[A-Za-z0-9_-]{1,128}$/.test(sessionId)) return none("no_session");
  let text: string;
  try {
    text = readFileSync(join(required("RS_DATA"), "projections", `${sessionId}.scheduler_queue.json`), "utf-8");
  } catch {
    return none("no_snapshot");
  }
  try {
    const lanes = (JSON.parse(text) as { stop_coverage?: unknown }).stop_coverage;
    if (lanes === undefined || lanes === null) return none("no_stop_pass");
    if (!Array.isArray(lanes) || lanes.length !== 2) return none("unreadable");
    const [notes, graph] = lanes.map((v) =>
      ["pending", "covered", "job_failed", "deadline_exceeded", "superseded"].includes(v) ? (v as string) : "unknown");
    return { result: "read", notes, graph };
  } catch {
    return none("unreadable");
  }
}

describe(`real session (${PHASE})`, () => {
  after(async () => {
    try { record("playerStop", await stopPlayer()); }
    finally {
      const captureStoppedBeforeClose = await stopCaptureBeforeClose();
      record("appClose", { ...closeAppNormally(), captureStoppedBeforeClose });
    }
  });

  if (PHASE === "live") {
    it("captures, names speakers, stops and reviews", async () => {
      const CAPTURE_MIN = Number(required("RS_CAPTURE_MIN"));
      const NAME_AT_MIN = Number(required("RS_NAME_AT_MIN"));
      const SAMPLE_S = Number(required("RS_SAMPLE_S"));
      const FORCE_RECONNECT_AT_MIN = Number(required("RS_FORCE_RECONNECT_AT_MIN"));
      if (!(await shellReady())) {
        // The probe is still running, so the route chip says nothing yet: an
        // unsettled route must not read as a missing provider.
        record("failure", { condition: "provider_probe_timeout" });
        throw new Error("provider_probe_timeout");
      }
      const route = (await browser.execute(() => {
        for (const el of document.querySelectorAll('.ag-chip[data-tone="neutral"]')) {
          const t = (el.textContent ?? "").trim();
          if (t.startsWith("planned: ")) return t === "planned: not configured" ? { configured: false } : { configured: true, route: t.slice(9) };
        }
        return { configured: false };
      })) as unknown as { configured: boolean; route?: string };
      record("route", route);
      if (!route.configured) {
        record("failure", { condition: "providers_not_ready" });
        throw new Error("providers_not_ready");
      }

      // In the optional route, bind the app's Device source to the exact
      // privately resolved render endpoint id, not a second name match.
      const endpoint = JSON.parse(readFileSync(join(RUN, "private", "endpoint.json"), "utf-8")) as { id: string; specific: boolean };
      specificPlayer = endpoint.specific === true;
      if (specificPlayer) {
        playerStopPath = required("RS_PLAYER_STOP");
        for (const group of await $$('button[aria-expanded="false"]')) {
          if ((await group.getText()).trim().startsWith("Output Devices")) await group.click();
        }
      }
      const pick = (await browser.tauri.execute(async ({ core }, target: string | null) => {
        const sources = (await core.invoke("list_audio_sources")) as { name: string; source_type?: { type?: string; device_id?: string }; device_kind?: string; capabilities?: { capture_supported?: boolean } }[];
        const system = sources.filter((s) => target === null ? s.source_type?.type === "SystemDefault" :
          s.source_type?.type === "Device" && s.source_type.device_id?.toLowerCase() === target.toLowerCase() &&
          s.device_kind === "Output" && s.capabilities?.capture_supported === true);
        const rows = Array.from(document.querySelectorAll('[role="checkbox"]')) as { textContent: string | null; querySelectorAll(selector: string): ArrayLike<{ textContent: string | null }> }[];
        const matches = system.length === 1 ? rows.map((r, i) => {
          const matched = target === null ? (r.textContent ?? "").includes(system[0].name) :
            Array.from(r.querySelectorAll("span")).some((span) => span.textContent === system[0].name);
          return matched ? i : -1;
        }).filter((i) => i >= 0) : [];
        return { sources: sources.length, systemSources: system.length, sourceType: target === null ? "SystemDefault" : "Device", rowIndex: matches.length === 1 ? matches[0] : -1 };
      }, specificPlayer ? endpoint.id : null)) as { sources: number; systemSources: number; sourceType: string; rowIndex: number };
      record("sources", pick);
      if (pick.rowIndex < 0) throw new Error("expected exactly one supported capture source and one matching row");
      const rows = await $$('[role="checkbox"]');
      if ((await rows[pick.rowIndex].getAttribute("aria-checked")) !== "true") await rows[pick.rowIndex].click();
      const selection = (await browser.execute((i: number) => {
        const rs = Array.from(document.querySelectorAll('[role="checkbox"]')) as { getAttribute(n: string): string | null }[];
        return { checked: rs.filter((r) => r.getAttribute("aria-checked") === "true").length, systemChecked: rs[i]?.getAttribute("aria-checked") === "true" };
      }, pick.rowIndex)) as unknown as { checked: number; systemChecked: boolean };
      record("selection", selection);
      if (selection.checked !== 1 || !selection.systemChecked) throw new Error("the matched source must be the only selected source");

      // Play, then Start. Start is not clicked unless playback is under way.
      writeState({ notesKey: randomBytes(32).toString("hex"), notesDigest: null, renameTargets: [], reconnectTarget: null, linkedCluster: null });
      const playbackAt = await startPlayback();
      const start = await $('button[aria-label="Start"]');
      await start.waitForEnabled({ timeout: 30000 });
      assertPlayerAlive();
      const startAt = Date.now();
      startedAt = startAt;
      // A remote click may have taken effect even if its reply is lost.
      startClicked = true;
      await start.click();
      const toLive = await waitFor(async () => (await captureDom()).liveState === "live", 60000, 250);
      const liveAt = Date.now();
      record("live", { msFromStart: toLive, audioCaptureFromS: (startAt - playbackAt) / 1000 });
      if (toLive === null) throw new Error("never reached Live session");
      const sessionId = (await browser.tauri.execute(({ core }) => core.invoke("get_session_id"))) as string;
      writeState({ sessionId });
      const firstMs = await waitFor(async () => ((await captureDom()).mountedSegments ?? 0) > 0, 180000, 250);
      // msFromStart counts from the Start click; msFromLive from the moment the strip read Live session.
      record("firstTranscript", { msFromStart: firstMs === null ? null : Date.now() - startAt, msFromLive: firstMs === null ? null : Date.now() - liveAt });
      // No transcript, no run: a full capture would only grade an empty session.
      if (firstMs === null) {
        record("failure", { condition: "no_first_transcript" });
        throw new Error("no_first_transcript");
      }

      let named = false;
      let reconnectRequested = false;
      while (Date.now() - startAt < CAPTURE_MIN * 60000) {
        const s = await probe({ sessionId, labels: LABELS, checkSaved: false });
        const progress = specificPlayer ? readProgress() : null;
        const sinceStartS = (Date.now() - startAt) / 1000;
        const sampledAt = record("sample", { stage: "live", sinceStartS, ...s, player: progress });
        const graph = s.materializedGraph as { lastSequence?: unknown; tied?: unknown; tiedUnknownOrigin?: unknown } | null | undefined;
        graphHistory.push({ t: sampledAt, sinceStartS, lastSequence: graph?.lastSequence ?? null, tied: graph?.tied ?? null,
          tiedUnknownOrigin: graph?.tiedUnknownOrigin ?? null, groups: latestGraphGroups });
        assertPlayerAlive();
        assertPlayerProgress();
        const minutes = (Date.now() - startAt) / 60000;
        const clusters = (Array.isArray(s.clusters) ? s.clusters : []) as Cluster[];
        const eligible = clusters.filter((c) => c.state === "anonymous" && c.spans >= 2).length;
        if (FORCE_RECONNECT_AT_MIN > 0 && !reconnectRequested && minutes >= FORCE_RECONNECT_AT_MIN) {
          reconnectRequested = true;
          // A naming step still pending goes first when it has its two speakers:
          // the rename below would take one of them from it.
          if (!named && eligible >= 2) {
            named = true;
            await nameSpeakers(sessionId, clusters, playbackAt);
          }
          // A name confirmed before the restart, for the re-link after it.
          const renamed = await interfaceStep("rename", () => renameForReconnect(sessionId));
          record("reconnectRename", { renameBeforeReconnect: renamed?.result ?? "control_missing", testName: renamed?.by ?? null });
          recordGraphBefore();
          writeState({ reconnectName: renamed?.name ?? null });
          const forcedAt = Date.now();
          const accepted = await browser.tauri.execute(async ({ core }) => {
            try {
              await core.invoke("force_deepgram_reconnect");
              return true;
            } catch {
              return false;
            }
          });
          // When it was forced, not when this loop turn began: the rename took time.
          record("forcedReconnect", { accepted, sinceStartS: (forcedAt - startAt) / 1000 });
          if (accepted) {
            await interfaceStep("notice", (step) => relinkThroughInterface(renamed?.name ?? null, forcedAt, step, sessionId));
          }
        }
        // Wait for a second speaker until 30 s before Stop; giving up earlier made short runs untestable.
        if (!named && minutes >= NAME_AT_MIN && (eligible >= 2 || minutes >= Math.max(NAME_AT_MIN, CAPTURE_MIN - 0.5))) {
          named = true;
          if (eligible >= 2) await nameSpeakers(sessionId, clusters, playbackAt);
          else record("nameStart", { notTestable: "fewer_than_two_clusters", eligible });
        }
        recordGraphBefore();
        await playerPause(SAMPLE_S * 1000);
      }

      // Stop: pass needs the strip back at Ready and the last live segment saved.
      const stop = await $('button[aria-label="Stop"]');
      assertPlayerAlive();
      const stopAt = Date.now();
      await stop.click();
      stopClicked = true;
      assertPlayerAlive();
      plannedPlayerStop = true;
      // The player's position at Stop, with its own playing time at that count.
      const atStop = specificPlayer ? readProgress() : null;
      const position = atStop
        ? { frames: atStop.frames, positionS: atStop.frames / 48000, playingS: atStop.playingS }
        : null;
      const toReady = await waitFor(async () => (await captureDom()).liveState === "ready", 60000, 250);
      captureReady = toReady !== null;
      // toReadyMs counts from when the Stop click returned; toReadyFromStopClickMs from just before it began.
      record("stop", { toReadyMs: toReady, toReadyFromStopClickMs: toReady === null ? null : Date.now() - stopAt,
        captureS: (stopAt - startAt) / 1000, audioCaptureToS: (stopAt - playbackAt) / 1000, player: position });
      record("playerStop", await stopPlayer());
      for (const waitS of [5, 15, 30, 60, 120]) {
        await browser.pause(Math.max(0, waitS * 1000 - (Date.now() - stopAt)));
        const s = await probe({ sessionId, labels: LABELS, checkSaved: true });
        const notesSpeakerRefs = waitS === 120 ? await notesEvidence(sessionId) : undefined;
        record("sample", { stage: `post-stop+${waitS}s`, sinceStartS: (Date.now() - startAt) / 1000, ...s, notesSpeakerRefs });
      }
      record("stopCoverage", stopCoverage(sessionId));
      await reviewLenses(sessionId);
      record("done");
    });
  } else {
    it("relaunches on the same profile and reviews the stored session", async () => {
      const sessionId = readState().sessionId;
      if (typeof sessionId !== "string") throw new Error("no session id from the live phase");
      await shellReady();
      const s = await probe({ sessionId, labels: LABELS, checkSaved: true });
      const notesSpeakerRefs = await notesEvidence(sessionId);
      record("relaunchRow", { sessions: s.sessions, clusters: s.clusters, notes: s.notes, materializedGraph: s.materializedGraph, notesSpeakerRefs,
        saved: s.saved, sameSavedOrderAsStop: s.sameSavedOrderAsStop, timeline: s.timeline });
      const name = (readState().reconnectName as string | null | undefined) ?? null;
      // A reconnect run also reads the restart marker in review.
      await reviewLenses(sessionId, Number(process.env.RS_FORCE_RECONNECT_AT_MIN) > 0
        ? async () => { await interfaceStep("review", () => reviewRestart(name)); }
        : undefined);
      record("done");
    });
  }
});
```

<!-- kit: logscan.ts -->
```ts
/**
 * Count the app log of one run (#605): levels, WARN/ERROR by target and known
 * message template, closed codes, ASR reconnects, whether audio reached the
 * pipeline, stale projection discards (#665) and the numbers of the
 * projection coverage-latency lines. Message bodies are never
 * printed; a WARN or ERROR whose message matches no template counts as
 * "unlisted" under its target. It reads the log in the run's own data root and
 * no other; when that log cannot be counted it prints {"unavailable": reason}.
 *   bun logscan.ts <run data root> <phase start, epoch ms>
 */
import { existsSync, readdirSync, readFileSync, realpathSync } from "node:fs";
import { join, relative } from "node:path";

const [dataRoot, since] = process.argv.slice(2);
if (!dataRoot || !since) {
  console.error("usage: bun logscan.ts <run data root> <since-ms>");
  process.exit(64);
}
// Where the app writes its log under its profile data root (<profile>\data\logs).
// The names are the app's, and this scan is where they are matched.
const LOG_FOLDER = "logs";
const LOG_NAME = "audio-graph.log";
// A launch renames the log it finds to this. Counted, never read.
const ARCHIVED_LOG = /^audio-graph-\d{8}-\d{6}(?:_\d{10})?\.log$/;
// The logs earlier launches left on this data root; null when not counted.
let archivedLogs: number | null = null;
/** No evidence, with a closed reason. The summary reads it as no log scan. */
function unavailable(reason: string): never {
  console.log(JSON.stringify({ unavailable: reason, archivedLogs }));
  console.error(`log scan: not available (${reason})`);
  process.exit(0);
}
function runLog(): string {
  const folder = join(dataRoot, LOG_FOLDER);
  // An app build that logs outside its data root leaves no such folder. The kit
  // does not look for its log anywhere else.
  if (!existsSync(folder)) unavailable("no_run_logs_folder");
  const countNow = () => readdirSync(folder).filter((name) => ARCHIVED_LOG.test(name)).length;
  // Every refusal once the folder has been counted counts it again: a launch
  // since then has moved the log aside. The reason stays the one found, and a
  // count that cannot be taken again stays as it was.
  const refuse = (reason: string): never => {
    if (archivedLogs !== null) {
      try {
        archivedLogs = countNow();
      } catch {}
    }
    unavailable(reason);
  };
  // Where a path really lies, as it reads from `base`. A path that cannot be
  // resolved is a closed reason: the error would name a local path.
  const resolved = (path: string): string => {
    try {
      return realpathSync(path);
    } catch {
      refuse("run_log_unreadable");
    }
  };
  const liesAt = (base: string, path: string) => relative(base, path).replaceAll("\\", "/").toLowerCase();
  // The folder must be the data root's own before anything in it is looked at,
  // a count of its archived logs included.
  const root = resolved(dataRoot);
  const real = resolved(folder);
  if (liesAt(root, real) !== LOG_FOLDER) unavailable("log_outside_run_data_root");
  const countArchived = () => {
    try {
      archivedLogs = countNow();
    } catch {
      unavailable("run_log_unreadable");
    }
  };
  countArchived();
  const path = join(folder, LOG_NAME);
  if (!existsSync(path)) refuse("no_run_log_file");
  // Nor may the log be a link that leads elsewhere.
  if (liesAt(real, resolved(path)) !== LOG_NAME) refuse("log_outside_run_data_root");
  let text = "";
  try {
    text = readFileSync(path, "utf-8");
  } catch {
    refuse("run_log_unreadable");
  }
  // Counted again after the read: a launch since the first count has moved the
  // log aside, and what was read may be that launch's.
  countArchived();
  return text;
}
const content = runLog();
const EXPORT_BUNDLE_COUNTS =
  "live_graph_bytes=\\d+ diarization_events_bytes=\\d+ projection_events_bytes=\\d+ materialized_notes_bytes=\\d+ materialized_graph_bytes=\\d+ response_bytes=\\d+ elapsed_ms=\\d+";
const TEMPLATES: [string, RegExp][] = [
  ["projection_apply_failed", /^Projection job apply failed/],
  ["projection_generation_failed", /^Projection job generation failed/],
  ["credential_store_warning", /^credential [a-z_]+: /],
  ["asr_reconnecting", /^\w+ session: reconnecting \(attempt \d+\)/],
  ["asr_keepalive_failed", /^[\w ]+: failed to send keepalive/],
  ["session_export_bundle.response_large", new RegExp(`^session_export_bundle\\.response_large ${EXPORT_BUNDLE_COUNTS}$`)],
  ["session_export_bundle", new RegExp(`^session_export_bundle ${EXPORT_BUNDLE_COUNTS}$`)],
  // A saved graph with tied nodes was read without the session's speaker history (#735), from graph_speakers.rs.
  ["graph_speaker_labels_unavailable", /^graph_speaker_labels_unavailable$/],
];
const LINE = /^\[(\d{4}-\d\d-\d\d) (\d\d:\d\d:\d\d\.\d{3}) (TRACE|DEBUG|INFO|WARN|ERROR)\s+([A-Za-z0-9_:]+)\] (.*)$/;
const bump = (o: Record<string, number>, k: string) => {
  o[k] = (o[k] ?? 0) + 1;
};
// The fixed codes the app logs while it closes, from src-tauri/src/lib.rs and
// shutdown.rs, and the Stop codes from commands.rs. A line is one code, whole.
const EXIT_STEPS = [
  "pre_exit_analytics",
  "process_services",
  "capture",
  "status",
  "session_workers",
  "transcript_producers",
  "transcript_writer",
  "transcript_event_writer",
  "projection_event_writer",
  "autosave_join",
  "graph_save",
  "finalize",
  "card_summary",
  "app_workers",
  "analytics",
];
// Every step may log every one of these, so that a step gaining the late codes
// graph_save has needs no change here.
const STEP_OUTCOMES = ["done", "timeout", "failed", "absent", "late", "late_done", "late_failed", "abandoned"];
const EXIT_CODES = [
  "close.hidden_capturing",
  "close.capturing_no_tray",
  "close.exit_requested",
  "close.hide_failed",
  "shutdown.begin",
  "shutdown.exit",
  "shutdown.exit.deadline",
  "shutdown.watchdog_unavailable",
  "shutdown.capture_ledger_uncertain",
  "shutdown.capture_ledger_failed",
  "capture_stop.transcript_tail_unconfirmed",
  "capture_stop.session_workers_pending",
];
// The closed codes the app logs for its projection holdback and Stop, from
// src-tauri/src. A line is one code, whole. `projection_dispatch.stopped` is
// logged at DEBUG, so a saved level of INFO hides it.
const PROJECTION_CODES = [
  "projection_stop.waiting_for_transcript_tail",
  "projection_stop.transcript_tail_unconfirmed",
  "projection_stop.policy_refused",
  "projection_stop.superseded",
  "projection_capture.coverage_unverified",
  "projection_observation.clock_spawn_failed",
  "projection_dispatch.stopped",
];
const projectionCodes: Record<string, number> = Object.fromEntries(PROJECTION_CODES.map((code) => [code, 0]));
let unknownProjectionCodes = 0;
// The one retry a lane may take at Stop, from projection_scheduler/stop_coverage.rs.
// Each line is read whole; a value outside its closed set is counted under
// `unlisted_value`, never copied, and a line with a marker but another form is malformed.
const RETRY_MARK = /^projection_stop\.(retry_started|retry_outcome|not_retried)(?![a-z0-9_])/;
const RETRY_LANES = ["notes", "graph"];
const RETRY_OUTCOMES = ["covered", "deadline_exceeded", "superseded"];
const RETRY_REASONS = ["cause_never_retried", "attempts_used_up", "too_little_time_left", "basis_no_longer_current",
  "cause_unknown", "retry_already_used"];
// The cause of the failure a retry follows, or of the retry's own failure: a
// generation cause, an apply cause, an apply code, or one of these.
const RETRY_OTHER_CAUSES = ["stale_basis", "executor_unavailable", "unknown"];
const RETRY_STARTED = /^projection_stop\.retry_started lane=([a-z_]{1,40}) cause=([a-z_]{1,63})$/;
const RETRY_OUTCOME = /^projection_stop\.retry_outcome lane=([a-z_]{1,40}) outcome=([a-z_]{1,63})$/;
const RETRY_FAILED = /^projection_stop\.retry_outcome lane=([a-z_]{1,40}) outcome=failed cause=([a-z_]{1,63})$/;
const NOT_RETRIED = /^projection_stop\.not_retried lane=([a-z_]{1,40}) reason=([a-z_]{1,63})$/;
const retryRows = { started: new Map<string, number>(), outcomes: new Map<string, number>(), notRetried: new Map<string, number>() };
let retryMalformed = 0;
function countRetry(msg: string) {
  const closed = (value: string, values: string[]) => (values.includes(value) ? value : "unlisted_value");
  const causes = [...GENERATION_CAUSES, ...APPLY_CAUSES.filter((c) => c !== "none"), ...APPLY_CODES, ...RETRY_OTHER_CAUSES];
  const add = (rows: Map<string, number>, key: string[]) => rows.set(key.join(" "), (rows.get(key.join(" ")) ?? 0) + 1);
  let m = msg.match(RETRY_STARTED);
  if (m) return add(retryRows.started, [closed(m[1], RETRY_LANES), closed(m[2], causes)]);
  m = msg.match(RETRY_FAILED);
  if (m) return add(retryRows.outcomes, [closed(m[1], RETRY_LANES), "failed", closed(m[2], causes)]);
  m = msg.match(RETRY_OUTCOME);
  if (m && m[2] !== "failed") return add(retryRows.outcomes, [closed(m[1], RETRY_LANES), closed(m[2], RETRY_OUTCOMES), "none"]);
  m = msg.match(NOT_RETRIED);
  if (m) return add(retryRows.notRetried, [closed(m[1], RETRY_LANES), closed(m[2], RETRY_REASONS)]);
  retryMalformed += 1;
}
const retryTable = (rows: Map<string, number>, names: string[]) => [...rows].sort(([x], [y]) => x.localeCompare(y))
  .map(([key, count]) => ({ ...Object.fromEntries(key.split(" ").map((value, i) => [names[i], value])), count }));
// One INFO line per accepted Graph job (#735), from llm/projection_job_log.rs.
const ORIGINS_MARK = "projection.graph_speaker_origins";
const ORIGINS_LINE = /^projection\.graph_speaker_origins lane=graph tied=(\d{1,15}) shared_label_untied=(\d{1,15}) tied_merges_refused=(\d{1,15})$/;
const originCounts = { lines: 0, malformed: 0, tied: 0, shared_label_untied: 0, tied_merges_refused: 0 };
// The file logger's own lines, from logging/mod.rs.
const LOGGING_MODES = ["archive", "overwrite"];
const LOGGING_LEVELS = ["OFF", "ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
const loggingLines = {
  fileEnabled: { lines: 0, mode: Object.fromEntries([...LOGGING_MODES, "unlisted_value"].map((v) => [v, 0])) },
  levelApplied: { lines: 0, level: Object.fromEntries([...LOGGING_LEVELS, "unlisted_value"].map((v) => [v, 0])) },
  archivesPurged: 0,
  malformed: 0,
};
function countLogging(msg: string) {
  const mode = msg.match(/^logging\/file_enabled mode=([a-z_]{1,40})$/);
  const level = msg.match(/^logging\/level_applied level=([A-Za-z_]{1,40})$/);
  if (mode) {
    loggingLines.fileEnabled.lines += 1;
    loggingLines.fileEnabled.mode[LOGGING_MODES.includes(mode[1]) ? mode[1] : "unlisted_value"] += 1;
  } else if (level) {
    loggingLines.levelApplied.lines += 1;
    loggingLines.levelApplied.level[LOGGING_LEVELS.includes(level[1]) ? level[1] : "unlisted_value"] += 1;
  } else if (msg === "logging/archives_purged") loggingLines.archivesPurged += 1;
  else if (/^logging\/(file_enabled|level_applied|archives_purged)\b/.test(msg)) loggingLines.malformed += 1;
}
const STEP_CODE = new RegExp(`^shutdown\\.(${EXIT_STEPS.join("|")})\\.(${STEP_OUTCOMES.join("|")})$`);
const ROWS_UNWRITTEN = /^shutdown\.transcript_rows_unwritten count=(\d{1,15})$/;
const exitCodes: Record<string, number> = {};
// First time each end of a duration was logged.
const exitAt: Record<string, number> = {};
let unknownExitCodes = 0;
let rowsUnwritten = 0;
let lastMs: number | null = null;
// Did audio flow from the capture into the pipeline? The pipeline creates its
// resampler when the first chunk that needs one arrives.
const CAPTURE_FLOW: [string, RegExp][] = [
  ["capture_committed", /^Committed a capture of \d+ source/],
  ["capture_receiving", /^\[capture .*\] Receiving audio buffers/],
  ["pipeline_started", /^AudioPipeline: starting processing loop/],
  ["pipeline_first_chunk", /^AudioPipeline: created a resampler/],
  ["capture_recoverable_error", /^\[capture .*\] Recoverable stream error/],
  ["capture_stream_ended", /^\[capture .*\] Audio stream ended/],
];
const captureFlow = Object.fromEntries(CAPTURE_FLOW.map(([code]) => [code, 0]));
// The twelve codes of ProjectionBasisStaleness::code() in src-tauri/src/projections.rs.
const STALENESS_CODES = [
  "non_tail_span_inserted",
  "missing_current_span",
  "unknown_basis_span",
  "stale_span_revision",
  "transcript_hash_mismatch",
  "covered_span_count_mismatch",
  "covered_span_order_mismatch",
  "diarization_basis_unavailable",
  "missing_current_diarization_span",
  "unknown_diarization_basis_span",
  "stale_diarization_span_revision",
  "summary_window_mismatch",
];
const STALE = new RegExp("^Projection stale discard lane=(notes|graph) phase=(before_prompt|apply|scheduler_completion_recheck)" +
  ` error_code=stale_basis staleness_code=(${STALENESS_CODES.join("|")})(?: late_by_speech_ms=(-?\\d+) late_by_arrival_ms=(-?\\d+))?$`);
const staleRows = new Map<string, number>();
let staleLines = 0;
let staleMalformed = 0;
const lateBySpeech: number[] = [];
const lateByArrival: number[] = [];
const GAP_BOUNDS_MS = [0, 1000, 2000, 3000, 4000, 6000, 8000];
/** Nearest-rank statistics. With no values, every statistic is null: not measured. */
function rankStats(values: number[]) {
  const sorted = [...values].sort((x, y) => x - y);
  const rank = (p: number) => sorted.length ? sorted[Math.ceil((p * sorted.length) / 100) - 1] : null;
  return { count: sorted.length, min: sorted[0] ?? null, median: rank(50), p90: rank(90), max: sorted.at(-1) ?? null };
}
const gapStats = (values: number[]) => ({
  ...rankStats(values),
  atOrBelow: values.length ? Object.fromEntries(GAP_BOUNDS_MS.map((ms) => [`ms${ms}`, values.filter((v) => v <= ms).length])) : null,
});
// One line per accepted projection patch: the lane, then `key=integer` pairs.
// The keys are not listed here, so a field the app adds or renames is counted.
const LATENCY_MARK = "projection.coverage_latency ";
const LATENCY_PAIR = /^([a-z][a-z0-9_]{0,39})=(\d{1,15})$/;
const latency = { notes: { lines: 0, keys: new Map<string, number[]>() }, graph: { lines: 0, keys: new Map<string, number[]>() } };
let latencyLines = 0;
let latencyMalformed = 0;
function countLatency(msg: string) {
  latencyLines += 1;
  const [first, ...rest] = msg.slice(LATENCY_MARK.length).split(" ");
  const lane = first === "lane=notes" ? latency.notes : first === "lane=graph" ? latency.graph : null;
  const pairs = rest.map((entry) => entry.match(LATENCY_PAIR));
  // A line counts whole or not at all: no value is taken from a malformed one.
  if (!lane || pairs.some((p) => p === null || p[1] === "lane") || new Set(pairs.map((p) => p?.[1])).size !== pairs.length) {
    latencyMalformed += 1;
    return;
  }
  lane.lines += 1;
  for (const pair of pairs as RegExpMatchArray[]) {
    const values = lane.keys.get(pair[1]) ?? [];
    values.push(Number(pair[2]));
    lane.keys.set(pair[1], values);
  }
}
const latencyLane = ({ lines, keys }: { lines: number; keys: Map<string, number[]> }) => lines === 0 ? null : {
  lines,
  keys: Object.fromEntries([...keys].sort(([x], [y]) => x.localeCompare(y)).map(([key, values]) => [key, rankStats(values)])),
};
// What a failed Notes or Graph job says it failed on, and what each job spent
// (#614, #613). Three lines, each a fixed list of `key=value` fields in a fixed
// order. A line is read whole or not at all: one that is not exactly that is
// counted under a finding code, and nothing else is taken from it.
const LANES = ["notes", "graph"];
const GENERATION_CAUSES = ["route_refused", "client_unavailable", "client_refused", "request_build_failed",
  "prompt_build_failed", "provider_call_failed", "local_engine_failed", "completion_truncated", "completion_refused",
  "completion_failed", "completion_transport_lost", "repair_prompt_failed", "repair_exhausted", "draft_unusable",
  "executor_unavailable", "executor_mismatch"];
const CALL_PHASES = ["draft", "repair", "none"];
const PROVIDER_CODES = ["rate_limited", "network_unreachable", "timeout", "provider_unavailable", "protocol_error",
  "invalid_response", "request_rejected", "credential_rejected", "credential_expired", "permission_denied",
  "invalid_configuration", "capacity_exhausted", "local_vram_exhausted", "local_resource_busy", "policy_blocked", "unsupported", "cancelled", "internal",
  "credential_store", "none"];
const STATUS_CLASSES = ["redirect", "client_error", "server_error", "none"];
const APPLY_CODES = ["patch_apply_failed", "rotation_in_progress", "session_mismatch", "patch_basis_mismatch",
  "save_notes_failed", "save_graph_failed", "projection_save_confirmation_pending", "projection_storage_full",
  "projection_invalid_history", "projection_commit_refused", "projection_uncommitted_attempt",
  "projection_write_failed", "event_writer_unavailable", "event_enqueue_failed", "session_changed_during_apply"];
const APPLY_CAUSES = ["wrong_kind", "stale_sequence", "graph_operation_in_notes_patch", "note_operation_in_graph_patch",
  "unsupported_operation", "missing_edge_endpoint", "missing_graph_node", "missing_graph_edge",
  "invalid_edge_weight_delta", "merge_into_self", "split_too_few_nodes", "split_reuses_node_id", "invalid_split",
  "missing_note_to_reorder", "missing_reorder_anchor", "missing_note", "missing_note_block",
  "note_text_anchor_missing", "note_text_anchor_ambiguous", "none"];
const APPLY_OPERATIONS = ["upsert_graph_edge", "invalidate_graph_node", "invalidate_graph_edge", "strengthen_graph_edge",
  "weaken_graph_edge", "merge_graph_nodes", "split_graph_node", "reorder_note", "upsert_note_block", "invalidate_note",
  "invalidate_note_block", "replace_note_text", "other", "none"];
const JOB_OUTCOMES = ["accepted", "superseded", "stale_before_prompt", "stale_at_apply", "generation_failed", "apply_failed", "unfinished"];
const TOKEN_COUNTS = ["input_tokens", "output_tokens", "total_tokens", "cached_input_tokens"];
const CALL_COUNTS = ["calls", "repair_calls", "usage_reports"];
type FieldRule = [string, string[] | "count" | "count_or_unknown"];
type JobLine = "generation" | "apply" | "tokens";
const JOB_LINES: { line: JobLine; mark: string; fields: FieldRule[] }[] = [
  { line: "generation", mark: "Projection job generation failed", fields: [["lane", LANES],
    ["error_code", GENERATION_CAUSES], ["phase", CALL_PHASES], ["provider_code", PROVIDER_CODES],
    ["status_class", STATUS_CLASSES]] },
  { line: "apply", mark: "Projection job apply failed", fields: [["lane", LANES], ["error_code", APPLY_CODES],
    ["apply_cause", APPLY_CAUSES], ["operation", APPLY_OPERATIONS]] },
  { line: "tokens", mark: "projection.job_tokens", fields: [["lane", LANES], ["outcome", JOB_OUTCOMES],
    ...CALL_COUNTS.map((name): FieldRule => [name, "count"]),
    ...TOKEN_COUNTS.map((name): FieldRule => [name, "count_or_unknown"])] },
];
// Any line that shows a projection job ran, in this build's form or an older one.
const JOB_EVIDENCE = /^(Projection job |projection\.job_tokens|projection\.coverage_latency |Projection stale discard )/;
const COUNT = /^(0|[1-9]\d{0,14})$/;
const jobLines: Record<JobLine, number> = { generation: 0, apply: 0, tokens: 0 };
let jobsInLog = false;
const jobFindings = new Map<string, number>();
const generationRows = new Map<string, number>();
const applyRows = new Map<string, number>();
const jobTotals = Object.fromEntries(LANES.map((lane) => [lane, {
  lines: 0,
  byOutcome: Object.fromEntries(JOB_OUTCOMES.map((outcome) => [outcome, 0])),
  calls: Object.fromEntries(CALL_COUNTS.map((name) => [name, 0])),
  tokens: Object.fromEntries(TOKEN_COUNTS.map((name) => [name, { sum: 0, knownJobs: 0, unknownJobs: 0 }])),
}]));
/** The first way the fields are not the fixed ones, as [finding, field], or null. */
function jobFinding(pairs: [string, string][], rules: FieldRule[]): [string, string] | null {
  const names = pairs.map(([name]) => name);
  const missing = rules.find(([name]) => !names.includes(name));
  if (missing) return ["missing_field", missing[0]];
  // Anything beside the fixed fields: an added or repeated field, or loose text.
  if (pairs.length !== rules.length) return ["unexpected_text", "none"];
  const moved = rules.find(([name], i) => names[i] !== name);
  if (moved) return ["field_order", moved[0]];
  const unlisted = rules.find(([, rule], i) => {
    const value = pairs[i][1];
    if (rule === "count") return !COUNT.test(value);
    if (rule === "count_or_unknown") return value !== "unknown" && !COUNT.test(value);
    return !rule.includes(value);
  });
  return unlisted ? ["unlisted_value", unlisted[0]] : null;
}
function countJobLine(msg: string) {
  const known = JOB_LINES.find(({ mark }) => msg.startsWith(mark));
  if (!known) return;
  const { line, mark, fields } = known;
  jobLines[line] += 1;
  const rest = msg.slice(mark.length);
  const pairs = rest.split(" ").slice(1).map((entry): [string, string] => {
    const at = entry.indexOf("=");
    return at < 0 ? ["", entry] : [entry.slice(0, at), entry.slice(at + 1)];
  });
  const finding = rest.startsWith(" ") || rest === "" ? jobFinding(pairs, fields) : ["unexpected_text", "none"];
  if (finding) {
    const lane = pairs.find(([name]) => name === "lane")?.[1] ?? "";
    const key = [line, LANES.includes(lane) ? lane : "unknown", ...finding].join(" ");
    jobFindings.set(key, (jobFindings.get(key) ?? 0) + 1);
    return;
  }
  const values = pairs.map(([, value]) => value);
  if (line !== "tokens") {
    const rows = line === "generation" ? generationRows : applyRows;
    const key = values.join(" ");
    rows.set(key, (rows.get(key) ?? 0) + 1);
    return;
  }
  const [lane, outcome] = values;
  const total = jobTotals[lane];
  total.lines += 1;
  total.byOutcome[outcome] += 1;
  fields.forEach(([name], i) => {
    if (CALL_COUNTS.includes(name)) total.calls[name] += Number(values[i]);
    if (!TOKEN_COUNTS.includes(name)) return;
    // An unknown count is counted as a job without one, never as zero tokens.
    if (values[i] === "unknown") total.tokens[name].unknownJobs += 1;
    else {
      total.tokens[name].knownJobs += 1;
      total.tokens[name].sum += Number(values[i]);
    }
  });
}
/** The rows of one lane, named by the line's own fields. */
const failureRows = (rows: Map<string, number>, line: JobLine, lane: string) => {
  const names = JOB_LINES.find((known) => known.line === line)!.fields.map(([name]) => name);
  return [...rows].sort(([x], [y]) => x.localeCompare(y)).flatMap(([key, count]) => {
    const values = key.split(" ");
    return values[0] === lane ? [{ ...Object.fromEntries(names.slice(1).map((name, i) => [name, values[i + 1]])), count }] : [];
  });
};
/** A lane with no job_tokens line has no job counts: not measured, never zero. */
function jobLane(lane: string) {
  const { lines, byOutcome, calls, tokens } = jobTotals[lane];
  return {
    generationFailures: failureRows(generationRows, "generation", lane),
    applyFailures: failureRows(applyRows, "apply", lane),
    jobs: lines === 0 ? null : {
      lines, byOutcome, ...calls,
      // A sum of no known count is null, not zero.
      tokens: Object.fromEntries(Object.entries(tokens).map(([name, t]) => [name, { ...t, sum: t.knownJobs === 0 ? null : t.sum }])),
    },
  };
}
const levels: Record<string, number> = {};
const problems: Record<string, number> = {};
const codes: Record<string, number> = {};
let firstMs: number | null = null;
let reconnectAttempts = 0;
let forcedReconnects = 0;
let forcedReconnectMs: number | null = null;
let forcedReconnectLevel: string | null = null;
let dropDisconnectLevel: string | null = null;
let firstReplacementResultMs: number | null = null;
let firstReplacementFinalMs: number | null = null;
const projectionProblemsBefore: Record<string, number> = {};
const projectionProblemsAfter: Record<string, number> = {};
let receiverDisconnects = 0;
let networkUnreachable = 0;
const writerKeys = ["references_stored", "speaker_repairs", "clamped_atoms",
  "numbered_labels_accepted", "first_draft_kept", "offer_collisions"] as const;
const writerTotals = Object.fromEntries(writerKeys.map((k) => [k, 0]));
let notesMovementLines = 0;
let jobsWithDiagnostics = 0;
let repairsSuspended = false;
const movement = /^Projection job movement counts (?:job_id=[^ ]+ )?kind=Notes no_op_filtered=\d+ notes_outline_entries=\d+(.*)$/;
for (const raw of content.split(/\r?\n/)) {
  const m = raw.match(LINE);
  // A line with the marker is either counted by its fields or counted as malformed.
  if (raw.includes("Projection stale discard")) {
    const s = m?.[5].match(STALE);
    // The two timing numbers belong to a late insertion and to nothing else.
    if (!m || !s || (s[4] !== undefined && s[3] !== "non_tail_span_inserted")) staleMalformed += 1;
    else {
      staleLines += 1;
      const key = [s[1], s[2], s[3], m[3]].join(" ");
      staleRows.set(key, (staleRows.get(key) ?? 0) + 1);
      if (s[4] !== undefined) {
        lateBySpeech.push(Number(s[4]));
        lateByArrival.push(Number(s[5]));
      }
    }
  }
  if (!m) continue;
  const [, day, time, level, target, msg] = m;
  if (msg.startsWith(LATENCY_MARK)) countLatency(msg);
  jobsInLog ||= JOB_EVIDENCE.test(msg);
  countJobLine(msg);
  const atMs = new Date(`${day}T${time}`).getTime();
  firstMs ??= atMs;
  bump(levels, level);
  for (const [code, pattern] of CAPTURE_FLOW) {
    if (pattern.test(msg)) bump(captureFlow, code);
  }
  lastMs = atMs;
  const unwritten = msg.match(ROWS_UNWRITTEN);
  const exitCode = unwritten ? "shutdown.transcript_rows_unwritten"
    : EXIT_CODES.includes(msg) || STEP_CODE.test(msg) ? msg : null;
  if (exitCode) {
    bump(exitCodes, exitCode);
    exitAt[exitCode] ??= atMs;
    if (unwritten) rowsUnwritten += Number(unwritten[1]);
  } else if (/^(close|shutdown)\./.test(msg)) {
    // A renamed or new code shows up here instead of vanishing.
    unknownExitCodes += 1;
  }
  const projectionCode = PROJECTION_CODES.includes(msg) ? msg : null;
  if (projectionCode) bump(projectionCodes, projectionCode);
  else if (RETRY_MARK.test(msg)) countRetry(msg);
  // A renamed or new code shows up here instead of vanishing.
  else if (/^projection_(stop|capture|observation|dispatch)\./.test(msg)) unknownProjectionCodes += 1;
  if (msg.startsWith(ORIGINS_MARK)) {
    const o = msg.match(ORIGINS_LINE);
    if (!o) originCounts.malformed += 1;
    else {
      originCounts.lines += 1;
      originCounts.tied += Number(o[1]);
      originCounts.shared_label_untied += Number(o[2]);
      originCounts.tied_merges_refused += Number(o[3]);
    }
  }
  if (msg.startsWith("logging/")) countLogging(msg);
  if (/ session: reconnecting \(attempt \d+\)/.test(msg)) reconnectAttempts += 1;
  if (msg === "Deepgram test hook: forced reconnect") {
    forcedReconnects += 1;
    forcedReconnectMs ??= atMs;
    forcedReconnectLevel ??= level;
  }
  if (forcedReconnectMs !== null) {
    if (msg.startsWith("Deepgram session: disconnected")) dropDisconnectLevel ??= level;
    const interim = msg.startsWith("Deepgram: interim transcript metadata provider=deepgram ");
    const final = msg.startsWith("Deepgram event receiver: emitted transcript metadata provider=deepgram ");
    if ((interim || final) && /\bspan_id=\S+:connection-1\s/.test(msg)) {
      firstReplacementResultMs ??= atMs - forcedReconnectMs;
      if (final) firstReplacementFinalMs ??= atMs - forcedReconnectMs;
    }
  }
  if (/event receiver: disconnected; waiting for reconnect or stop/.test(msg)) receiverDisconnects += 1;
  if (/\bnetwork_unreachable\b/.test(msg)) networkUnreachable += 1;
  if (/(^|::)llm::executor$/.test(target) && msg === "speaker_ref_repair_suspended") repairsSuspended = true;
  if (/(^|::)speech$/.test(target)) {
    const row = msg.match(movement);
    if (row) {
      notesMovementLines += 1;
      const entries = row[1].trim().split(" ");
      const values = writerKeys.map((k, i) => entries[i]?.match(new RegExp("^" + k + "=(\\d+)$"))?.[1]);
      if (entries.length === writerKeys.length && values.every((v) => v !== undefined && Number.isSafeInteger(Number(v))) &&
          Number(values[1]) <= 1 && Number(values[4]) <= 1) {
        jobsWithDiagnostics += 1;
        writerKeys.forEach((k, i) => { writerTotals[k] += Number(values[i]); });
      }
    }
  }
  if (level !== "WARN" && level !== "ERROR") continue;
  // A slow but healthy close logs known codes at WARN. They are counted and
  // graded under `exit`, so they are not unexplained problems.
  if (level === "WARN" && exitCode) continue;
  const template = projectionCode ?? TEMPLATES.find(([, re]) => re.test(msg))?.[0] ?? "unlisted";
  // The projection failure lines name the lane (`lane=notes`); older ones `kind=Notes`.
  const named = msg.match(/\b(?:kind=(Notes|Graph)|lane=(notes|graph))\b/);
  const kind = named?.[1] ?? (named?.[2] === "notes" ? "Notes" : named?.[2] === "graph" ? "Graph" : undefined);
  bump(problems, `${level} ${target} ${template}${kind ? ` kind=${kind}` : ""}`);
  if (template === "projection_apply_failed" || template === "projection_generation_failed") {
    const closedCode = msg.match(/\berror_code=([a-z][a-z0-9_]{1,63})\b/)?.[1] ?? "none";
    bump(forcedReconnectMs === null ? projectionProblemsBefore : projectionProblemsAfter,
      `${template} kind=${kind ?? "unknown"} error_code=${closedCode}`);
  }
  for (const c of msg.matchAll(/\b(error_code|reason)=([a-z][a-z0-9_]{1,63})\b/g)) bump(codes, `${c[1]}=${c[2]}`);
  if (msg === "transcript commit refused code=transcript_final_refused") bump(codes, "code=transcript_final_refused");
}
if (firstMs === null) unavailable("no_log_lines");
if (firstMs < Number(since) - 5000) unavailable("log_starts_before_phase");
const notesWriter = {
  notesMovementLines, jobsWithDiagnostics,
  totals: jobsWithDiagnostics > 0 ? writerTotals : null,
  repairsSuspended: repairsSuspended ? true : jobsWithDiagnostics > 0 && jobsWithDiagnostics === notesMovementLines ? false : null,
};
// Null means an end was not logged: not measured, never zero.
const msBetween = (from: number | undefined, to: number | null | undefined) =>
  from === undefined || to === null || to === undefined ? null : to - from;
const exit = {
  codes: exitCodes,
  unknown_exit_code: unknownExitCodes,
  transcriptRowsUnwritten: rowsUnwritten,
  closeRequestedToBeginMs: msBetween(exitAt["close.exit_requested"], exitAt["shutdown.begin"]),
  beginToExitMs: msBetween(exitAt["shutdown.begin"], exitAt["shutdown.exit"]),
  closeRequestedToLastLineMs: msBetween(exitAt["close.exit_requested"], lastMs),
};
const staleDiscards = {
  lines: staleLines,
  malformed: staleMalformed,
  counts: [...staleRows].sort(([x], [y]) => x.localeCompare(y)).map(([key, count]) => {
    const [lane, phase, code, level] = key.split(" ");
    return { lane, phase, code, level, count };
  }),
  lateByArrivalMs: gapStats(lateByArrival),
  lateBySpeechMs: gapStats(lateBySpeech),
};
// Null means no such line, as from an app build without it: not measured, never zero.
const coverageLatency = latencyLines === 0 ? null
  : { malformed: latencyMalformed, notes: latencyLane(latency.notes), graph: latencyLane(latency.graph) };
const projectionJobs = {
  jobsInLog,
  lines: jobLines,
  findings: [...jobFindings].sort(([x], [y]) => x.localeCompare(y)).map(([key, count]) => {
    const [line, lane, finding, field] = key.split(" ");
    return { line, lane, finding, field, count };
  }),
  lanes: Object.fromEntries(LANES.map((lane) => [lane, jobLane(lane)])),
};
const stopRetry = {
  started: retryTable(retryRows.started, ["lane", "cause"]),
  outcomes: retryTable(retryRows.outcomes, ["lane", "outcome", "cause"]),
  notRetried: retryTable(retryRows.notRetried, ["lane", "reason"]),
  malformed: retryMalformed,
};
// A sum over no well-formed line is null: not measured, never zero.
const graphSpeakerOrigins = {
  lines: originCounts.lines,
  malformed: originCounts.malformed,
  ...Object.fromEntries((["tied", "shared_label_untied", "tied_merges_refused"] as const)
    .map((k) => [k, originCounts.lines === 0 ? null : originCounts[k]])),
};
console.log(JSON.stringify({ archivedLogs, levels, problems, codes, reconnectAttempts, forcedReconnects, receiverDisconnects, networkUnreachable, notesWriter,
  forcedReconnectLevel, dropDisconnectLevel, firstReplacementResultMs, firstReplacementFinalMs,
  // Failed projection jobs before and after the forced reconnect (all of them
  // "before" in a run without one). The two shorter names are the same counts,
  // kept for one release of the kit so that earlier readers still find them.
  projectionProblemsBeforeForcedReconnect: projectionProblemsBefore, projectionProblemsAfterForcedReconnect: projectionProblemsAfter,
  projectionProblemsBefore, projectionProblemsAfter,
  projectionStop: { codes: projectionCodes, unknown: unknownProjectionCodes, retry: stopRetry },
  graphSpeakerOrigins, logging: loggingLines,
  exit, captureFlow, staleDiscards, coverageLatency, projectionJobs }, null, 2));
```

<!-- kit: summarize.ts -->
```ts
/**
 * Turn one run's evidence into the check table (#605). The output is the only
 * file meant to leave the machine: it names each field it copies.
 *   bun summarize.ts <run directory>
 */
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

// biome-ignore lint/suspicious/noExplicitAny: metrics records are reduced and scrubbed by the driver
type Rec = Record<string, any>;
const run = process.argv[2];
if (!run) {
  console.error("usage: bun summarize.ts <run directory>");
  process.exit(64);
}
const ev = join(run, "evidence");
const json = (f: string) => (existsSync(join(ev, f)) ? JSON.parse(readFileSync(join(ev, f), "utf-8")) : null);
const lines = (f: string): Rec[] =>
  existsSync(join(ev, f)) ? readFileSync(join(ev, f), "utf-8").split("\n").filter(Boolean).map((l) => JSON.parse(l)) : [];
const m = lines("metrics.jsonl");
const live = m.filter((r) => r.phase === "live");
const relaunch = m.filter((r) => r.phase === "relaunch");
const one = (rs: Rec[], kind: string) => rs.find((r) => r.kind === kind);
const samples = live.filter((r) => r.kind === "sample");
const liveSamples = samples.filter((r) => r.stage === "live");
const post = (s: number) => samples.find((r) => r.stage === `post-stop+${s}s`);
const last = post(120) ?? samples.at(-1);
const lens = (rs: Rec[], name: string) => rs.find((r) => r.kind === "lens" && r.lens === name);
const half = liveSamples[Math.floor(liveSamples.length / 2)];
const grew = (f: (r: Rec) => number | undefined) =>
  liveSamples.every((r, i) => i === 0 || (f(r) ?? 0) >= (f(liveSamples[i - 1]) ?? 0)) && (f(liveSamples.at(-1) ?? {}) ?? 0) > (f(half ?? {}) ?? 0);
const verdict = (ok: boolean | null) => (ok === null ? "not_testable" : ok ? "pass" : "fail");
// A check that reads the +120 s sample, the relaunch or the log has no evidence without them.
const needs = (ok: boolean, ...evidence: unknown[]) => (evidence.every((x) => x !== null && x !== undefined) ? ok : null);
const allObserved = (checks: (boolean | null)[]) =>
  checks.includes(false) ? false : checks.includes(null) ? null : true;
const count = (n: unknown): number | null => typeof n === "number" && Number.isSafeInteger(n) && n >= 0 ? n : null;
const flag = (v: unknown): boolean | null => typeof v === "boolean" ? v : null;
const numberFields = (row: Rec | null | undefined, fields: readonly string[]): Record<string, number> | null =>
  row && fields.every((k) => count(row[k]) !== null) ? Object.fromEntries(fields.map((k) => [k, row[k]])) : null;

// a. Live transcript, saved
const first = one(live, "firstTranscript")?.msFromStart ?? null;
const segs = last?.transcript?.segments ?? null;
const saved = last?.saved?.segments ?? null;
const captureS = one(live, "stop")?.captureS ?? null;
const savedLastEnd = last?.saved?.lastEnd ?? null;
const orderedSamples = samples.filter((r) => Number.isFinite(r.transcript?.backwardStarts));
const maxBackwardStarts = orderedSamples.length > 0
  ? Math.max(...orderedSamples.map((r) => r.transcript.backwardStarts))
  : null;
const timelineOk = maxBackwardStarts === 0 && Math.abs(savedLastEnd - captureS) <= Math.max(15, captureS * 0.1);
// The closed reason that failed the live phase, if one did.
const liveFailure: string | null = one(live, "failure")?.condition ?? null;
// Each launch's log scan. One that could not be made names a closed reason and
// is no evidence: every check that reads the log then has none.
function logScanOf(f: string): { log: Rec | null; state: string } {
  const log = json(f);
  if (log === null) return { log: null, state: "no_scan" };
  if (log.unavailable === undefined) {
    // A scan by an earlier kit has only the two shorter names of the counts split at the forced reconnect.
    if (log.projectionProblemsBeforeForcedReconnect === undefined && log.projectionProblemsBefore !== undefined) {
      log.projectionProblemsBeforeForcedReconnect = log.projectionProblemsBefore;
      log.projectionProblemsAfterForcedReconnect = log.projectionProblemsAfter ?? null;
    }
    return { log, state: "scanned" };
  }
  const reason = /^[a-z_]{1,40}$/.test(String(log.unavailable)) ? String(log.unavailable) : "no_scan";
  return { log: null, state: reason };
}
// A run starts with an empty data root, so the live launch finds no archived
// log and the relaunch finds one, the live launch's. More means another copy
// used the same data root, and then neither count can be told to be this run's.
const archivedLogs = {
  live: count(json("log-live.json")?.archivedLogs),
  relaunch: count(json("log-relaunch.json")?.archivedLogs),
};
const extraRunLog = (archivedLogs.live ?? 0) > 0 || (archivedLogs.relaunch ?? 0) > 1;
function ownScan(f: string): { log: Rec | null; state: string } {
  const scan = logScanOf(f);
  return extraRunLog && scan.log !== null ? { log: null, state: "extra_run_log" } : scan;
}
const scanLive = ownScan("log-live.json");
const scanRelaunch = ownScan("log-relaunch.json");
// Whether audio reached the app's pipeline, from the live launch's log. Null
// without a scan, without INFO lines, or when rows arrived although no
// resampler was needed (a 16 kHz source never writes that line).
const logLive = scanLive.log;
const logHasInfo = (logLive?.levels?.INFO ?? 0) > 0;
const firstChunks = logHasInfo ? count(logLive.captureFlow?.pipeline_first_chunk) : null;
const sawRows = first !== null || samples.some((r) => (r.transcript?.segments ?? 0) > 0);
const audioReachedPipeline: boolean | null = firstChunks === null ? null : firstChunks > 0 ? true : sawRows ? null : false;
const a = {
  // From the Start click. Reported beside it: from the moment the strip read Live session.
  firstTranscriptMs: first, firstTranscriptFromLiveMs: one(live, "firstTranscript")?.msFromLive ?? null,
  segments: segs, savedSegments: saved,
  minutesCovered: savedLastEnd === null ? null : +(savedLastEnd / 60).toFixed(1),
  captureS, maxBackwardStarts, liveFailure, audioReachedPipeline,
};

// Player: restarts before Start, and its position at Stop. Reported, not graded.
const atStop = one(live, "stop")?.player ?? null;
const playback = {
  notAdvancingStarts: live.filter((r) => r.kind === "playerNotAdvancing").length,
  positionAtStopS: Number.isFinite(atStop?.positionS) ? atStop.positionS : null,
  playingS: Number.isFinite(atStop?.playingS) ? atStop.playingS : null,
  sinceLaunchS: one(live, "stop")?.audioCaptureToS ?? null,
  // 1.0 is real time; below 1 the player hands audio over slower than the clock.
  positionPerPlayingSecond: Number.isFinite(atStop?.positionS) && atStop?.playingS > 0
    ? +(atStop.positionS / atStop.playingS).toFixed(4) : null,
};

// Stale projection discards (#665): runtime counters per lane, log counts.
const percent = (n: number | null, of: number | null): number | null =>
  n === null || of === null || of === 0 ? null : +((100 * n) / of).toFixed(1);
const staleLog = logHasInfo ? logLive.staleDiscards ?? null : null;
const runtimeSample = post(120)?.runtime?.notes ? post(120) : samples.filter((r) => r.runtime?.notes).at(-1);
function staleLane(lane: "notes" | "graph") {
  const row = runtimeSample?.runtime?.[lane];
  const jobsStarted = count(row?.jobs_started);
  const repairJobsStarted = count(row?.repair_jobs_started);
  const byCode: Record<string, number> | null = row?.stale_discards_by_code ?? null;
  const total = byCode === null ? null : Object.values(byCode).reduce((s, v) => s + v, 0);
  const share = (code: string) => percent(byCode === null ? null : byCode[code] ?? 0, total);
  const logged = staleLog === null ? null : (staleLog.counts as Rec[]).filter((r) => r.lane === lane);
  const sum = (rows: Rec[]) => rows.reduce((s, r) => s + r.count, 0);
  return {
    jobsStarted,
    repairJobsStarted,
    staleDiscards: count(row?.stale_discards),
    // A repair is the second generation for its job; one refused before its
    // prompt was never generated the first time (beforePromptDiscards).
    generatedTwicePercent: percent(repairJobsStarted, jobsStarted),
    beforePromptDiscards: logged === null ? null : sum(logged.filter((r) => r.phase === "before_prompt")),
    loggedDiscards: logged === null ? null : sum(logged),
    discardsByCode: byCode,
    // Of the discards counted by code. The third is ambiguous (a late result or
    // a replaced interim in the compacted prefix): never add it to the others.
    codeSharePercent: {
      non_tail_span_inserted: share("non_tail_span_inserted"),
      stale_span_revision: share("stale_span_revision"),
      covered_span_count_mismatch: share("covered_span_count_mismatch"),
    },
  };
}
const staleness = {
  runtimeFrom: runtimeSample?.stage ?? null,
  notes: staleLane("notes"),
  graph: staleLane("graph"),
  log: staleLog === null ? null : {
    lines: staleLog.lines, malformed: staleLog.malformed, counts: staleLog.counts,
    lateByArrivalMs: staleLog.lateByArrivalMs, lateBySpeechMs: staleLog.lateBySpeechMs,
  },
};

// b. Diarization
const by: Record<string, { segments: number; seconds: number }> = last?.transcript?.bySpeaker ?? {};
const total = Object.values(by).reduce((s, v) => s + v.seconds, 0) || 1;
const shares = Object.fromEntries(Object.entries(by).map(([k, v]) => [k, { ...v, share: +((100 * v.seconds) / total).toFixed(1) }]));
const b = { labels: Object.keys(by).length, shares };
// A run the kit ended before any row says nothing about speakers or notes:
// checks b and d are then not testable, and check a is the one that fails.
const neverCaptured = (json("run.json")?.live_failure ?? liveFailure) !== null && !sawRows;

// c. Speaker identification
const names = live.filter((r) => r.kind === "nameResult");
const nameAt = one(live, "nameResult")?.t ?? null;
const afterName = nameAt === null ? [] : liveSamples.filter((r) => r.t > nameAt + 5);
const firstAfter = afterName[0];
const toastsAt = (r: Rec | undefined) => r?.dom?.observedToasts ?? {};
// The observer starts counting renamed clusters' anonymous labels only after the rename.
const qAnonAfter = last?.dom?.observedToasts == null ? null : Object.entries(toastsAt(last))
  .filter(([k]) => k.endsWith(":question_renamed_anon"))
  .reduce((s, [, v]) => s + (v as number), 0);
const relaunchTranscript = lens(relaunch, "transcript");
const runLabels = ["E1 Host", "E1 Guest"];
const namedChips = (chips: Record<string, number> | undefined) => (chips ? runLabels.every((l) => (chips[l] ?? 0) > 0) : null);
const renameOk = allObserved(runLabels.map((label) => {
  const row = names.find((n) => n.label === label);
  if (!row) return null;
  return allObserved([typeof row.outcome === "string" ? row.outcome === "renamed" : null, flag(row.verified)]);
}));
const notesResolverFields = ["spans_visited", "anchors_resolved", "resolved", "no_winner", "moved", "divided", "unconfirmed", "bad_label"];
function notesPhase(row: Rec | undefined) {
  const resolver = numberFields(row?.resolver, notesResolverFields);
  const prohibitedMatches = count(row?.prohibitedMatches);
  const unresolved = count(row?.unresolvedReferenceMatches);
  const resolverFailures = ["no_winner", "moved", "divided", "unconfirmed", "bad_label"].filter((k) => (resolver?.[k] ?? 0) > 0);
  return {
    complete: flag(row?.complete),
    activeV2Notes: count(row?.activeV2Notes),
    notesWithNoReference: count(row?.notesWithNoReference),
    prohibitedMatches,
    namedReferences: runLabels.map((_, i) => count(row?.namedReferences?.[i])),
    resolver,
    prohibitedMatchCauses: prohibitedMatches !== null && prohibitedMatches > 0 ? {
      unresolvedReference: unresolved,
      otherOrUnattributed: unresolved === null ? null : prohibitedMatches - unresolved,
      resolverClass: unresolved !== null && unresolved > 0 && resolverFailures.length === 1 ? resolverFailures[0] : null,
    } : null,
  };
}
const stopNotes = notesPhase(post(120)?.notesSpeakerRefs);
const reloadNotes = notesPhase(one(relaunch, "relaunchRow")?.notesSpeakerRefs);
const displayMatchesReload = flag(one(relaunch, "relaunchRow")?.notesSpeakerRefs?.displayMatchesStop);
const writerLog = logLive?.notesWriter;
const writerFields = ["references_stored", "speaker_repairs", "clamped_atoms",
  "numbered_labels_accepted", "first_draft_kept", "offer_collisions"];
const writer = {
  notesMovementLines: count(writerLog?.notesMovementLines),
  jobsWithDiagnostics: count(writerLog?.jobsWithDiagnostics),
  totals: numberFields(writerLog?.totals, writerFields),
  repairsSuspended: flag(writerLog?.repairsSuspended),
};
const writerComplete = writer.totals !== null && writer.repairsSuspended !== null &&
  (writer.jobsWithDiagnostics ?? 0) > 0 && writer.jobsWithDiagnostics === writer.notesMovementLines;
const runInfo = json("run.json");
// Both reconnect modes force the drop and drive the interface steps. Only
// `reconnect` is a full run: nothing else may qualify the fixture's counts.
const reconnectRun = (mode: unknown) => mode === "reconnect" || mode === "reconnect-smoke";
const audioCaptureFromS = one(live, "live")?.audioCaptureFromS ?? null;
const audioCaptureToS = one(live, "stop")?.audioCaptureToS ?? null;
const audioRenameWindows = runLabels.map((label) => {
  const row = names.find((n) => n.label === label);
  return Number.isFinite(row?.audioRenameFromS) && Number.isFinite(row?.audioRenameToS)
    ? { fromS: row!.audioRenameFromS, toS: row!.audioRenameToS } : null;
});
let coverage: Rec | null = null;
try {
  coverage = JSON.parse(readFileSync(join(run, "private", "corpus-coverage.json"), "utf-8"));
} catch {
  // Counts are optional input when recreating a summary or resuming an old run.
}
const commitments = runLabels.map((_, i) => ({ before: count(coverage?.before?.[i]), after: count(coverage?.after?.[i]) }));
const corpusQualified = ["long", "reconnect"].includes(runInfo?.mode) &&
  audioRenameWindows.every((r) => r !== null && Number.isFinite(audioCaptureFromS) && Number.isFinite(audioCaptureToS) &&
    audioCaptureFromS <= r.fromS && r.fromS <= r.toS && r.toS <= audioCaptureToS) &&
  commitments.every((row) => (row.before ?? 0) >= 2 && (row.after ?? 0) >= 2);
function notesPhaseOk(phase: ReturnType<typeof notesPhase>) {
  const eligible = (phase.activeV2Notes ?? 0) > 0 || writerComplete;
  return allObserved([
    phase.complete === true && phase.notesWithNoReference !== null && phase.resolver !== null && eligible ? true : null,
    phase.prohibitedMatches === null || (phase.prohibitedMatches === 0 && phase.complete !== true) ? null : phase.prohibitedMatches === 0,
    ...phase.namedReferences.map((n) => n === null || (n === 0 && (!eligible || !corpusQualified)) ? null : n > 0),
  ]);
}
const notesOk = allObserved([
  notesPhaseOk(stopNotes), notesPhaseOk(reloadNotes), displayMatchesReload,
  writerComplete && corpusQualified ? true : null,
]);
// The saved graph per rename target (#735): the node tied to the target's
// speakers shows the confirmed name in every sample after the rename.
const speakerFields = ["tiedNodes", "tiedNamed", "tiedAnonymous", "tiedEdges", "oldLabelNodes", "oldLabelEdges",
  "oldLabelTied", "untiedPersonNamed"];
/** One target's counts in one sample; null when that sample did not measure them. */
function speakerCounts(row: Rec | null | undefined): Rec | null {
  const counts = numberFields(row, speakerFields);
  return counts === null ? null : { ...counts, tiedUpdatedBySequence: count(row?.tiedUpdatedBySequence) };
}
/** When the target was renamed and read back as user_confirmed (driver seconds); null when it was not. */
function renamedAt(word: string): number | null {
  if (word === "kit_speaker") {
    const row = one(live, "reconnectRename");
    return row?.renameBeforeReconnect === "done" && row?.testName === "kit_name" && Number.isFinite(row?.t) ? row.t : null;
  }
  const row = names.find((n) => n.label === runLabels[word === "host" ? 0 : 1]);
  return row?.outcome === "renamed" && row?.verified === true && Number.isFinite(row?.t) ? row.t : null;
}
const relaunchGraph = one(relaunch, "relaunchRow")?.materializedGraph;
function savedGraphTarget(word: string) {
  const renameAt = renamedAt(word);
  if (renameAt === null) return null;
  const graphRow = (graph: Rec | null | undefined) => ({ lastSequence: count(graph?.lastSequence), tied: count(graph?.tied),
    tiedUnknownOrigin: count(graph?.tiedUnknownOrigin) });
  const before = (live.find((r) => r.kind === "graphSpeakerBefore" && r.target === word)?.rows ?? []) as Rec[];
  // The two reads the driver makes around the rename itself: reported, and
  // read for `followedWithoutPatch`. The verdict reads the samples.
  const atRename = live.find((r) => r.kind === "graphSpeakerAtRename" && r.target === word);
  const around = ([["before_rename", atRename?.before], ["after_rename", atRename?.after]] as [string, Rec | null | undefined][])
    .flatMap(([stage, r]) => {
      const counts = speakerCounts(r?.speaker);
      return r && counts && Number.isFinite(r.t) ? [{ stage, t: r.t, sinceStartS: r.sinceStartS ?? null, ...graphRow(r), ...counts }] : [];
    });
  const isAround = (r: Rec) => r.stage === "before_rename" || r.stage === "after_rename";
  // A successful read of an absent graph (null) has no node of any speaker: a
  // row of zeros, so a tied node seen before it reads as lost. A failed read,
  // or one that gave no groups, is no row.
  const countsIn = (graph: Rec | null | undefined): Rec | null => graph === null
    ? { ...Object.fromEntries(speakerFields.map((k) => [k, 0])), tiedUpdatedBySequence: null }
    : speakerCounts(graph?.speakers?.[word]);
  const rows: Rec[] = [
    ...before.flatMap((r) => {
      const counts = speakerCounts(r.speaker);
      return counts && Number.isFinite(r.t) ? [{ stage: "live", t: r.t, sinceStartS: r.sinceStartS ?? null,
        ...graphRow(r), ...counts }] : [];
    }),
    ...around,
    ...samples.flatMap((r) => {
      const counts = countsIn(r.materializedGraph);
      return counts && Number.isFinite(r.t) ? [{ stage: r.stage, t: r.t, sinceStartS: r.sinceStartS ?? null,
        ...graphRow(r.materializedGraph), ...counts }] : [];
    }),
  ].sort((x, y) => x.t - y.t);
  const reload = countsIn(relaunchGraph);
  if (reload) rows.push({ stage: "relaunch", t: null, sinceStartS: null, ...graphRow(relaunchGraph), ...reload });
  const after = rows.filter((r) => !isAround(r) && (r.stage === "relaunch" || r.t > renameAt));
  const failures = new Set<string>();
  let seen = false;
  for (const r of after) {
    if (r.tiedNodes > 0) {
      seen = true;
      if (r.tiedNamed < r.tiedNodes) failures.add("tied_node_not_named");
      if (r.tiedNodes > 1) failures.add("fold_did_not_hold");
    } else if (seen) failures.add("tied_node_lost");
  }
  const atReload = after.find((r) => r.stage === "relaunch");
  // The name came from the read: it changed between two samples, and no patch wrote the node in between.
  const changes = rows.slice(1).map((r, i) => [rows[i], r])
    .filter(([p, r]) => p.tiedNodes > 0 && p.tiedAnonymous > 0 && p.tiedNamed === 0 && r.tiedNodes > 0 && r.tiedNamed > 0);
  const unwritten = changes.find(([p, r]) => p.tiedUpdatedBySequence !== null && p.tiedUpdatedBySequence === r.tiedUpdatedBySequence);
  const pair = unwritten ?? changes[0];
  const most = (k: string) => (after.length === 0 ? null : Math.max(...after.map((r) => r[k])));
  const measured = rows.length > 0;
  return {
    result: failures.size > 0 ? "fail" : seen && (atReload?.tiedNodes ?? 0) > 0 ? "pass" : "not_testable",
    failures: [...failures],
    reloadSample: atReload !== undefined,
    samplesAfterRename: measured ? after.length : null,
    samplesWithTiedNode: measured ? after.filter((r) => r.tiedNodes > 0).length : null,
    firstSampleWithTiedNode: after.find((r) => r.tiedNodes > 0)?.sinceStartS ?? null,
    // Reported, never graded.
    followedWithoutPatch: changes.length === 0 ? null : unwritten !== undefined,
    followedPair: pair ? {
      fromStage: pair[0].stage, toStage: pair[1].stage, fromS: pair[0].sinceStartS, toS: pair[1].sinceStartS,
      lastSequenceMoved: pair[0].lastSequence === null || pair[1].lastSequence === null ? null : pair[1].lastSequence !== pair[0].lastSequence,
    } : null,
    // Findings for the report, never graded.
    oldLabelNodesMax: most("oldLabelNodes"),
    oldLabelEdgesMax: most("oldLabelEdges"),
    untiedPersonNamedMax: most("untiedPersonNamed"),
    rows: rows.map(({ t, ...r }) => ({ ...r,
      afterRename: isAround(r) ? r.stage === "after_rename" : r.stage === "relaunch" || t > renameAt })),
  };
}
const savedGraphTargets = Object.fromEntries(["host", "guest", "kit_speaker"].map((word) => [word, savedGraphTarget(word)]));
const savedGraphResults = Object.values(savedGraphTargets).filter((x) => x !== null).map((x) => x!.result);
const savedGraphOk = savedGraphResults.length === 0 ? null
  : allObserved(savedGraphResults.map((r) => (r === "fail" ? false : r === "pass" ? true : null)));
// Question notifications of any kind after each rename, beside the graded zero for old labels.
const questionsAt = (r: Rec | undefined) => r?.dom?.observedToasts == null ? null : Object.entries(r.dom.observedToasts as Record<string, number>)
  .filter(([k]) => k.includes(":question_")).reduce((s, [, v]) => s + v, 0);
const questionToastsAfterRename = runLabels.map((label) => {
  const at = count(names.find((n) => n.label === label)?.questionToastsAtRename);
  // The 120 s sample itself: an earlier sample may be from before the rename.
  const end = questionsAt(post(120));
  return at === null || end === null ? null : Math.max(0, end - at);
});
const c = {
  notTestable: one(live, "nameStart")?.notTestable ?? null,
  renames: names.map((r) => ({ label: r.label, outcome: r.outcome, verified: r.verified, ms: r.ms })),
  chipsNamedAfter: namedChips(firstAfter?.dom?.chips),
  liveGraphNamed: last?.graph?.labelNodes ?? null,
  // Reported, no longer graded: whether any saved node has the name at the last sample.
  materializedGraphNamed: last?.materializedGraph?.labelNodes ?? null,
  savedGraph: { result: verdict(savedGraphOk), ...savedGraphTargets },
  reloadChipsNamed: namedChips(relaunchTranscript?.chips),
  questionToastsWithRenamedAnonLabel: qAnonAfter,
  questionToastsAfterRename,
  notesSpeakerRefs: {
    result: verdict(notesOk),
    stopPlus120: stopNotes, reload: reloadNotes, displayMatchesReload, writer,
    corpus: { audioCaptureFromS, audioCaptureToS, audioRenameWindows, commitments, qualified: corpusQualified },
  },
  clustersAfterRelaunch: one(relaunch, "relaunchRow")?.clusters ?? null,
};
const graphNamesOk = (v: unknown) => Array.isArray(v) && v.length === runLabels.length ? allObserved(v.map(flag)) : null;
const cOk = allObserved([
  renameOk,
  renameOk === true ? allObserved([c.chipsNamedAfter, c.reloadChipsNamed,
    graphNamesOk(c.liveGraphNamed), savedGraphOk, qAnonAfter === null ? null : qAnonAfter === 0]) : null,
  notesOk,
]);

// d, e. Notes and graph
const d = { notes: last?.notes?.notes ?? null, lastSequence: last?.notes?.lastSequence ?? null, keptGrowing: grew((r) => r.notes?.notes) };
function graphGrowth(key: "graph" | "materializedGraph") {
  const counts = liveSamples.map((r): number | null => {
    if (key === "materializedGraph" && r[key] === null) return 0;
    return typeof r[key]?.nodes === "number" ? r[key].nodes : null;
  });
  // Saved graph only: its tied rows (with a speaker_origin) at each read. A
  // resolved read folds the tied nodes of linked speakers into one.
  const tied = liveSamples.map((r): number | null => key !== "materializedGraph" ? null : r[key] === null ? 0 : count(r[key]?.tied));
  const reads = counts.flatMap((n, i) => (n === null ? [] : [{ n, tied: tied[i] }]));
  // Between two consecutive successful reads the count may fall by at most as
  // much as the tied rows fell. A fall of untied nodes is a loss.
  const allowed = (p: { tied: number | null }, x: { tied: number | null }) =>
    p.tied === null || x.tied === null ? 0 : Math.max(0, p.tied - x.tied);
  const falls = reads.flatMap((x, i) => (i > 0 && x.n < reads[i - 1].n ? [{ by: reads[i - 1].n - x.n, allowed: allowed(reads[i - 1], x) }] : []));
  const declined = falls.some((f) => f.by > f.allowed);
  const mid = counts[Math.floor(counts.length / 2)];
  const end = counts.at(-1);
  const grew = declined ? false : mid == null || end == null ? null : end > mid;
  return { grew, missing: counts.length - observed(counts), foldFalls: key === "materializedGraph" ? falls.filter((f) => f.by <= f.allowed).length : null };
}
function observed(counts: (number | null)[]) {
  return counts.filter((n) => n !== null).length;
}
const liveGraph = graphGrowth("graph");
const savedGraph = graphGrowth("materializedGraph");
const e = {
  liveNodes: last?.graph?.nodes ?? null,
  liveLinks: last?.graph?.links ?? null,
  materializedNodes: last?.materializedGraph?.nodes ?? null,
  materializedEdges: last?.materializedGraph?.edges ?? null,
  missingLiveSamples: liveGraph.missing,
  missingMaterializedSamples: savedGraph.missing,
  // Falls of the saved count that the fold of tied nodes accounts for. Reported.
  materializedFoldFalls: savedGraph.foldFalls,
  materializedTied: count(last?.materializedGraph?.tied),
  keptGrowing: liveGraph.grew === false || savedGraph.grew === false ? false : liveGraph.grew && savedGraph.grew,
};

// f. Stop
const stop = one(live, "stop");
// toReadyMs starts when the Stop click returned; toReadyFromStopClickMs, reported, just before it began.
const f = { toReadyMs: stop?.toReadyMs ?? null, toReadyFromStopClickMs: stop?.toReadyFromStopClickMs ?? null, lastSegmentSaved: last?.saved?.lastSegmentSaved ?? null, segmentsAtPlus5: post(5)?.transcript?.segments ?? null };

// g. Reload
const lensSummary = (rs: Rec[]) =>
  Object.fromEntries(["transcript", "notes", "graph", "timeline"].map((l) => [l, { state: lens(rs, l)?.state ?? "absent", notices: lens(rs, l)?.notices ?? [], loadMs: lens(rs, l)?.loadMs ?? null,
    ...(l === "notes" || l === "timeline" ? { items: count(lens(rs, l)?.items) } : {}) }]));
// The items a lens lists against the saved data's count: reported, not graded (no run has measured it yet).
const itemsMatch = (shown: unknown, stored: unknown) => count(shown) === null || count(stored) === null ? null : shown === stored;
const access = lens(live, "transcript")?.access ?? null;
const rowAfterStop = last?.sessions?.row ?? null;
const rowAfterRelaunch = one(relaunch, "relaunchRow")?.sessions?.row ?? null;
const phases = lines("phases.jsonl");
const closedNormally = one(live, "appClose")?.result === "graceful";
const relaunchRow = one(relaunch, "relaunchRow");
// The relaunch reads the same stored session from a fresh process; its counts must match the live end state.
const sameAfterRelaunch = relaunchRow
  ? {
      segments: rowAfterRelaunch?.segments === last?.sessions?.row?.segments && lens(relaunch, "transcript")?.access?.saved === last?.saved?.segments,
      notes: relaunchRow.notes?.notes === last?.notes?.notes,
      materializedNodes: relaunchRow.materializedGraph?.nodes === last?.materializedGraph?.nodes,
      materializedEdges: relaunchRow.materializedGraph?.edges === last?.materializedGraph?.edges,
    }
  : null;
const g = {
  rowAfterStop,
  rowAfterRelaunch,
  liveAppClose: one(live, "appClose")?.result ?? null,
  cleanupAppClose: phases.map((p) => p.app_close),
  lensesAfterStop: lensSummary(live),
  lensesAfterRelaunch: lensSummary(relaunch),
  firstSegmentAccess: access,
  firstSegmentAccessRelaunch: lens(relaunch, "transcript")?.access ?? null,
  graphLensCounts: { nodes: lens(live, "graph")?.graphNodes ?? null, edges: lens(live, "graph")?.graphEdges ?? null },
  sameAfterRelaunch,
  notesLensMatchesSaved: {
    afterStop: itemsMatch(lens(live, "notes")?.items, last?.notes?.active),
    afterRelaunch: itemsMatch(lens(relaunch, "notes")?.items, relaunchRow?.notes?.active),
  },
  timelineLensMatchesSaved: {
    afterStop: itemsMatch(lens(live, "timeline")?.items, last?.timeline?.entries),
    afterRelaunch: itemsMatch(lens(relaunch, "timeline")?.items, relaunchRow?.timeline?.entries),
  },
};
const lensesOk = (rs: Rec[]) => ["transcript", "notes", "graph", "timeline"].every((l) => lens(rs, l)?.state === "loaded" && (lens(rs, l)?.notices ?? []).length === 0);
const gOk =
  rowAfterStop?.status === "complete" &&
  rowAfterStop?.hasDuration === true &&
  (!closedNormally || rowAfterRelaunch?.status === "complete") &&
  lensesOk(live) &&
  lensesOk(relaunch) &&
  access?.firstSavedMounted === true &&
  g.graphLensCounts.nodes === e.materializedNodes &&
  Object.values(sameAfterRelaunch ?? {}).every(Boolean);

// Failed projection jobs and what each job spent (#614, #613), from the live
// launch's log. Reported, never part of a check. `format` says whether every
// such line had the fixed shape; `tokens` whether the job_tokens lines could be
// read, and is not_testable when the log has none (an older app build, or a
// saved level without INFO).
function projectionJobsOf(log: Rec | null) {
  const jobs = log?.projectionJobs;
  if (!jobs) return null;
  const lines = Object.values(jobs.lines as Record<string, number>).reduce((s, n) => s + n, 0);
  const findings = jobs.findings as { line: string }[];
  return {
    format: findings.length > 0 ? "fail" : lines === 0 ? "not_testable" : "pass",
    tokens: jobs.lines.tokens === 0 ? "not_testable" : findings.some((f) => f.line === "tokens") ? "fail" : "pass",
    ...jobs,
  };
}

// Exit: the app's fixed close codes, per launch. Graded with check g.
// Every step lib.rs registers with save_step. A failed one is lost user data.
const SAVE_STEPS = ["transcript_writer", "transcript_event_writer", "projection_event_writer", "graph_save", "finalize"];
function launchExit(log: Rec | null, rows: Rec[]) {
  const driverClose: string | null = one(rows, "appClose")?.result ?? null;
  const scan = log?.exit ?? null;
  const codes: Record<string, number> = scan?.codes ?? {};
  const knownLine = Object.keys(codes).some((k) => /^(close|shutdown)\./.test(k));
  const anyLine = knownLine || (scan?.unknown_exit_code ?? 0) > 0;
  // With no such line and no INFO line either, the saved log level may have hidden them.
  const measured = scan !== null && (anyLine || (log?.levels?.INFO ?? 0) > 0);
  const n = (code: string) => codes[code] ?? 0;
  const stepsWith = (outcome: string) => Object.keys(codes)
    .flatMap((k) => k.match(new RegExp(`^shutdown\\.([a-z_]+)\\.${outcome}$`))?.[1] ?? []).sort();
  const lateCodes: Record<string, Record<string, number>> = {};
  for (const [code, times] of Object.entries(codes)) {
    const late = code.match(/^shutdown\.([a-z_]+)\.(late|late_done|late_failed|abandoned)$/);
    if (late) (lateCodes[late[1]] ??= {})[late[2]] = times;
  }
  // Everything else about a close is reported and not graded.
  const logged = (failed: boolean) => measured && failed;
  const failures = ([
    // The driver asked this launch to close and the process was still there.
    // That is observed without any log.
    [driverClose === "timeout", "close_timed_out"],
    // The driver closed this launch and the app logged nothing about it.
    [logged(!anyLine && (driverClose === "graceful" || driverClose === "timeout")), "exit_codes_missing"],
    [logged(n("shutdown.exit.deadline") > 0), "exit_deadline"],
    // A close or shutdown line, and the exit never finished. The watchdog ending
    // the process is why shutdown.exit is missing after a deadline: one failure.
    [logged(knownLine && n("shutdown.exit") + n("shutdown.exit.deadline") === 0), "exit_not_reached"],
    [logged(stepsWith("late_failed").some((step) => step !== "app_workers")), "late_save_failed"],
    [logged(stepsWith("abandoned").some((step) => step !== "app_workers")), "late_save_abandoned"],
    [logged(["failed", "late_failed", "abandoned"].some((outcome) => n(`shutdown.app_workers.${outcome}`) > 0)), "worker_drain_incomplete"],
    [logged((scan?.transcriptRowsUnwritten ?? 0) > 0), "transcript_rows_unwritten"],
    [logged(stepsWith("failed").some((step) => SAVE_STEPS.includes(step))), "save_step_failed"],
  ] as [boolean, string][]).filter(([failed]) => failed).map(([, reason]) => reason);
  const seen = <T>(value: T) => (measured ? value : null);
  return {
    driverClose,
    // A pass needs both: the log shows the exit, and the driver saw the process
    // go by itself. Unknown codes alone mean the kit is behind the app.
    result: verdict(failures.length > 0 ? false : measured && knownLine && driverClose === "graceful" ? true : null),
    failures,
    closeRequestedToBeginMs: scan?.closeRequestedToBeginMs ?? null,
    beginToExitMs: scan?.beginToExitMs ?? null,
    closeRequestedToLastLineMs: scan?.closeRequestedToLastLineMs ?? null,
    shutdownExitSeen: seen(n("shutdown.exit") > 0),
    timeoutSteps: seen(stepsWith("timeout")),
    failedSteps: seen(stepsWith("failed")),
    absentSteps: seen(stepsWith("absent")),
    deadline: seen(n("shutdown.exit.deadline")),
    watchdogUnavailable: seen(n("shutdown.watchdog_unavailable")),
    lateCodes: seen(lateCodes),
    transcriptRowsUnwritten: seen<number>(scan?.transcriptRowsUnwritten ?? 0),
    transcriptTailUnconfirmed: seen(n("capture_stop.transcript_tail_unconfirmed")),
    unknown_exit_code: seen<number>(scan?.unknown_exit_code ?? 0),
    codes: seen(codes),
  };
}
const logRelaunch = scanRelaunch.log;
// WARN lines `graph_speaker_labels_unavailable` of one launch (#735). Null
// without a counted log, and for a scan by a kit that did not know the line.
const labelsUnavailable = (log: Rec | null): number | null => log === null || log.graphSpeakerOrigins === undefined ? null
  : Object.entries((log.problems ?? {}) as Record<string, number>)
    .filter(([key]) => key.split(" ").at(-1) === "graph_speaker_labels_unavailable").reduce((sum, [, n]) => sum + n, 0);
const exit = { live: launchExit(logLive, live), relaunch: launchExit(logRelaunch, relaunch) };
const exitOk = Object.values(exit).map((launch) => launch.result === "not_testable" ? null : launch.result === "pass");

// h. Errors and stuck state
const forcedReconnect = one(live, "forcedReconnect");
const stages = last?.stages ?? {};
const errorToasts = Object.entries(toastsAt(last)).filter(([k]) => k.startsWith("error:")).reduce((s, [, v]) => s + (v as number), 0);
const maxAlerts = Math.max(0, ...samples.map((r) => r.dom?.alerts ?? 0));
const h = {
  stagesAtPlus120: { entity_extraction: stages.entity_extraction?.type ?? null, graph: stages.graph?.type ?? null },
  observedToasts: toastsAt(last),
  errorToasts,
  maxAlertsInSamples: maxAlerts,
  logLive,
  logRelaunch,
  forcedReconnect: reconnectRun(runInfo?.mode)
    ? { accepted: forcedReconnect?.accepted ?? false, observed: logLive?.forcedReconnects ?? null }
    : null,
  refusedFinals: logLive?.codes?.["code=transcript_final_refused"] ?? 0,
};
const hOk =
  stages.entity_extraction?.type !== "Running" &&
  stages.graph?.type !== "Running" &&
  errorToasts === 0 &&
  maxAlerts === 0 &&
  h.refusedFinals === 0 &&
  (h.forcedReconnect === null || (h.forcedReconnect.accepted && h.forcedReconnect.observed === 1 && logLive?.reconnectAttempts > 0)) &&
  (logLive?.levels?.ERROR ?? 0) === 0;

// i. The restart notice and one re-link through the interface (reconnect only)
/** Verdict of check i from the records of the interface steps. Focus is not graded. */
function interfaceVerdict(
  mode: unknown,
  { rename, notice, link, undo, relink, review }: Record<string, Rec | undefined>,
): string {
  if (!reconnectRun(mode)) return "not_applicable";
  // No speaker to name before the restart: the panel has no earlier speaker to
  // offer, so it shows no notice, and nothing here is measured.
  if (link?.result === "no_test_name" && rename?.renameBeforeReconnect === "no_speaker") return "not_measured";
  if (!notice) return "not_testable";
  if (!notice.noticeSeen || !notice.markerSeen) return "fail";
  // One speaker, or none to name: no fault of the app, so no verdict on it.
  if (link?.result === "no_quick_link") return "not_measured";
  if (link?.result === "no_test_name") return "not_testable";
  // The button left the page before it could be clicked: nothing was exercised.
  if (!link || link.result === "link_gone") return "not_testable";
  // Each step is judged on the rows tracked from before the first click. When
  // none of them is left in the page, that step's rows are not measured.
  const rows = (row: Rec | undefined, held: (row: Rec) => boolean) =>
    !row || !(row.trackedPresent > 0) ? null : held(row);
  const named = (row: Rec) => row.trackedNamed === row.trackedPresent;
  const offered = link.undoPresent === true;
  return verdict(allObserved([
    rows(link, named),
    link.beforeMarkerKept ?? null,
    offered,
    // Without Undo there was nothing to take back or put back.
    ...(!offered ? [] : [
      undo ? undo.undoGone === true && undo.cardBack === true : null,
      rows(undo, (row) => row.trackedNamed === 0),
      relink ? relink.result === "done" : null,
      rows(relink, named),
    ]),
    !review ? null : review.markers > 0 && review.textEqual === true,
    review?.namedAfterMarker === null || review?.namedAfterMarker === undefined ? null : review.namedAfterMarker > 0,
  ]));
}
const without = (row: Rec | undefined) => {
  if (!row) return null;
  const { kind, phase, at, t, ...rest } = row;
  return rest;
};
const steps = {
  rename: one(live, "reconnectRename"),
  notice: one(live, "reconnectNotice"),
  link: one(live, "reconnectLink"),
  undo: one(live, "reconnectUndo"),
  relink: one(live, "reconnectRelink"),
  review: one(relaunch, "reconnectReview"),
};
// The late re-link, when the run asked for it. Numbers and a closed reason;
// reported for #257, never graded.
const lateRow = without(one(live, "reconnectLateLink"));
const lateAfter = without(one(live, "reconnectLateLinkAfter"));
const i = {
  ...Object.fromEntries(Object.entries(steps).map(([name, row]) => [name, without(row)])),
  lateLink: lateRow === null ? null : { ...lateRow, after: lateAfter },
  // Observed for #257, never graded.
  notesShowingLinkedLabel: {
    stopPlus120: count(post(120)?.notesSpeakerRefs?.notesShowingLinkedLabel),
    reload: count(one(relaunch, "relaunchRow")?.notesSpeakerRefs?.notesShowingLinkedLabel),
  },
  errors: m.filter((r) => r.kind === "reconnectInterfaceError").map((r) => r.step),
};

const isolationFailures: string[] = [];
if (runInfo?.real_root_unchanged === false) isolationFailures.push("real_root_changed");
if (runInfo?.config_files_unchanged === false) isolationFailures.push("real_folders_changed");
else if (runInfo?.config_files_unchanged === "unavailable") isolationFailures.push("real_folders_unavailable");
if (runInfo?.profile_credentials_empty === false) isolationFailures.push("profile_credentials_not_empty");
const isolation = {
  result: verdict(
    isolationFailures.length > 0 ? false
      : runInfo?.real_root_unchanged === true &&
        runInfo?.config_files_unchanged === true &&
        runInfo?.profile_credentials_empty === true ? true
      : null,
  ),
  failures: isolationFailures,
  realRootUnchanged: flag(runInfo?.real_root_unchanged),
  configFilesUnchanged: runInfo?.config_files_unchanged === true || runInfo?.config_files_unchanged === false || runInfo?.config_files_unchanged === "unavailable"
    ? runInfo.config_files_unchanged : null,
  configFilesChangedGroup: typeof runInfo?.config_files_changed_group === "string" ? runInfo.config_files_changed_group : null,
  profileCredentialsEmpty: flag(runInfo?.profile_credentials_empty),
};

console.log(
  JSON.stringify(
    {
      route: one(live, "route")?.route ?? null,
      run: runInfo,
      isolation,
      redactedStrings: m.filter((r) => JSON.stringify(r).includes("<redacted>")).length,
      audioReachedPipeline,
      playback,
      staleness,
      // What the app's Stop pass says about each lane. Reported, never graded.
      stopCoverage: without(one(live, "stopCoverage")),
      logScan: { live: scanLive.state, relaunch: scanRelaunch.state },
      // Archived logs in the run's data root at each scan: 0, then 1.
      archivedLogs,
      // The live launch's projection coverage latency. Reported, never graded.
      coverageLatency: logLive?.coverageLatency ?? null,
      // The live launch's failed projection jobs and token counts. Reported.
      projectionJobs: projectionJobsOf(logLive),
      // Per launch, reported: Graph jobs' speaker-origin counts, the one retry at
      // Stop, and the file logger's own lines. Null without a counted log or
      // from a scan by an earlier kit.
      graphSpeakerOrigins: { live: logLive?.graphSpeakerOrigins ?? null, relaunch: logRelaunch?.graphSpeakerOrigins ?? null },
      stopRetry: { live: logLive?.projectionStop?.retry ?? null, relaunch: logRelaunch?.projectionStop?.retry ?? null },
      logging: { live: logLive?.logging ?? null, relaunch: logRelaunch?.logging ?? null },
      // Per launch, reported: saved graph reads made without the session's
      // speaker history. Such a read shows tied nodes under their fallback labels.
      graphSpeakerLabelsUnavailable: { live: labelsUnavailable(logLive), relaunch: labelsUnavailable(logRelaunch) },
      exit,
      checks: {
        a: {
          // A waited-out first transcript is an observed failure of this check,
          // although the run ended before the evidence the pass needs.
          result: verdict(liveFailure === "no_first_transcript" ? false
            : needs(first !== null && (segs ?? 0) > 0 && saved === segs && timelineOk,
              post(120), savedLastEnd, captureS, maxBackwardStarts)),
          ...a,
        },
        b: { result: verdict(neverCaptured ? null : Object.values(shares).filter((s) => s.share >= 5).length >= 2), ...b },
        c: { result: verdict(cOk), ...c },
        d: { result: verdict(neverCaptured ? null : (d.notes ?? 0) > 0 && d.keptGrowing), ...d },
        e: { result: verdict(e.keptGrowing), ...e },
        f: { result: verdict(needs(f.toReadyMs !== null && f.lastSegmentSaved === true, stop, post(120))), ...f },
        g: {
          result: verdict(allObserved([needs(gOk, post(120), relaunchRow), ...exitOk])),
          ...g,
          exitFailures: { live: exit.live.failures, relaunch: exit.relaunch.failures },
        },
        h: { result: verdict(needs(hOk, post(120), logLive)), ...h },
        i: reconnectRun(runInfo?.mode)
          ? { result: interfaceVerdict(runInfo.mode, steps), ...i }
          : { result: "not_applicable" },
      },
    },
    null,
    2,
  ),
);
```
