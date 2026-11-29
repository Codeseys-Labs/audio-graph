# Real-session run, 2026-11-28: E1 baseline

E1 of [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605). A 25-minute, two-speaker podcast was played through the desktop app as system audio on Windows and driven through the app's own UI. The procedure, revised after this run, is [`real-session-runbook.md`](real-session-runbook.md); its section 9 lists what E1's driver did differently. This report holds counts, durations, closed codes, provider names and pass or fail only; no transcript, note or graph text.

**Result: 5 pass, 3 fail.** Capture, transcription, diarization, notes, graph growth and Stop work. Speaker naming works in the transcript, speaker list and graphs, but not in question notifications or notes. The final words at Stop never reach notes or the graph. A reloaded session shows only its last 200 transcript segments. Stage status stays "Running" after Stop. Five bugs were filed (#607–#611) and one existing issue was updated (#257).

## Setup

| Item | Value |
|---|---|
| Code | `7865043e` (`master` `216148c` plus the #605 commit-state document; same tree as `7f5c64b2`, #606). #603 merged to `master` after the run and is not in this build |
| Build | `bun run tauri build --no-bundle --ci --config src-tauri/tauri.e2e.conf.json -- --locked --no-default-features --features cloud,wdio-e2e`, `VITE_WDIO_E2E=1`. Cold build 12 min 07 s |
| Why these features | The saved settings use cloud ASR with provider diarization (`diarization.mode: provider`) and a cloud LLM. Speaker identification is not feature-gated. `wdio-e2e` links the embedded WebDriver used to drive the UI |
| Providers | STT and diarization: Deepgram, `nova-3-general`, provider diarization on. LLM (notes, graph, extraction, question cards): OpenRouter, `openai/gpt-oss-120b`, with the saved provider allow-list. All from the owner's saved settings; nothing was changed. E1's driver read these through `load_settings_cmd`; the revised runbook records only the provider names the strip shows |
| Machine | Windows 11 (`win32 10.0.22631`), x64 |
| Audio | Dwarkesh Patel podcast, episode with Andrej Karpathy, first 34 min downloaded to `%TEMP%` and played with `ffplay`. Default output: a virtual output device, muted at 5 % volume during the run; loopback still received the full signal. Restored to unmuted, 100 % |
| Source | `System Default` (`SystemDefault`), the only source selected |
| Data root | `AUDIOGRAPH_DATA_DIR` = an isolated folder under `%TEMP%` (see "Left on the machine"). Settings and credentials stayed in their normal locations; the driver did not save them; the app's own startup reads them, and E1 did not measure whether that startup wrote them |
| Driver | WebdriverIO with `@wdio/tauri-service`'s embedded provider; one sample every 20 s, speakers named at 8 min, Stop at 25 min |
| Runs | A 3-minute smoke (`smoke`), then the 25-minute run (`long`), then a relaunch on the same data root that reopened `long` to time its lenses (`relaunch`) |

## Checks

| Check | Result | Numbers |
|---|---|---|
| a. Live transcript appears and is saved | **Pass** | Start to "Live session" 0.37 s; Start to first transcript row 2.70 s (smoke 1.98 s). 388 segments covering 25.3 min of a 25.3-min capture. Reload returned the same 388 segments |
| b. Diarization separates two or more speakers | **Pass** | 3 labels. Speaker 0: 281 segments, 1,137 s (74.9 %). Speaker 1: 105 segments, 377 s (24.8 %). Speaker 2: 2 segments, 1 s (0.1 %). The second speaker was present by 63 s, the stray third label by 15.9 min |
| c. Speaker identification as designed | **Fail** ([#610](https://github.com/Codeseys-Labs/audio-graph/issues/610), [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)) | Both renames succeeded (details below). The name reached the transcript, the speaker list and both graphs, and survived reload. A question notification 9.7 min after the rename still used `Speaker 1`. 0 of 331 notes name either speaker; the one note that cites an anonymous label kept it |
| d. Notes produced | **Pass** | First notes within 22 s of Start. 331 notes at Stop; across the 63 live samples the count never fell and rose at all but one. Notes lane: 374 jobs started, 372 completed, 372 patches accepted, 1 generation failure, 0 apply failures |
| e. Knowledge graph built | **Pass** | Live graph: 392 nodes and 452 edges at Stop (from 3 and 2 at 22 s). Materialized graph: 607 nodes and 1,200 edges. Neither count fell at any of the 63 live samples. Graph lane: 378 jobs started, 372 completed, 2 generation failures, 3 apply failures (`patch_apply_failed`) |
| f. Stop is clean | **Pass** (counted by segments) | Back at "Ready" 2.57 s after Stop (smoke 1.34 s). The saved transcript holds the same 388 segments as the live transcript after Stop (387 at the click, 388 five seconds later). E1 compared segment counts, not the last segment's id, which the revised runbook requires. The last saved segment ends 2.0 s before the click; whether the last seconds of speech were transcribed was not measured. That segment's projection is missing (see g) |
| g. Session reloads with the same content | **Fail** ([#608](https://github.com/Codeseys-Labs/audio-graph/issues/608), [#611](https://github.com/Codeseys-Labs/audio-graph/issues/611), [#607](https://github.com/Codeseys-Labs/audio-graph/issues/607)) | Stored counts match the end of the live session exactly: 388 segments, 331 notes, 607 / 1,200 materialized graph, 392 / 452 live graph, 512 speaker revisions. But the Transcript lens mounts only 200 of the 388 segments, with no way to reach the first half (#611). The Graph lens says "This view does not yet include all saved transcript revisions", because the final spans were never projected (#608). The session row read `active` with no duration after Stop, then `crashed` after the harness ended the app (#607) |
| h. No crash, error toast or stuck state | **Fail** ([#609](https://github.com/Codeseys-Labs/audio-graph/issues/609)) | No crash; 0 error toasts and 0 alerts seen in the 20 s samples (E1 had no notification observer, so a toast shown and dismissed between samples would be missed); no stuck live state. `entity_extraction` and `graph` stage status stayed `Running` for the 120 s watched after Stop. Full log tally below |

### c. Speaker identification: what was exercised

Exercised, through the Speaker identity panel (pinned at the `wide` layout tier):

| Step | Result |
|---|---|
| Clusters listed at 8.3 min | 2 clusters, `deepgram:mixed:Speaker 0` (97 spans) and `Speaker 1` (25 spans), both `anonymous` |
| **Rename** → `E1 Host`, **Save name** | "Renamed to E1 Host" in 1.49 s, state `user_confirmed` |
| **Rename** → `E1 Guest`, **Save name** | "Renamed to E1 Guest" in 1.07 s, state `user_confirmed` |
| Forward spans | Spans kept accruing to the named clusters: 281 and 105 at the end, still `user_confirmed` |
| Live transcript chips | Every visible chip showed the new names from the next sample on (first sample after the rename: 100 `E1 Host`, 30 `E1 Guest`, 0 `Speaker N`) |
| Live graph | Nodes carry both names from the next sample on; 0 `Speaker N` nodes left |
| Materialized graph | Nodes carry both names from the next sample on |
| Reload | Transcript lens chips show the names (198 of 200 mounted rows; 2 rows are the unnamed third cluster). Cluster list after reload: both names, `user_confirmed` |
| Question notifications | Still `Speaker N` after the rename: "Question from Speaker 1" at 18.0 min (#610) |
| Notes | 0 of 331 notes mention either name. 1 note from before the rename cites `Speaker N` and was not re-projected (#257, existing). Notes after the rename attribute no speaker, so this run cannot show whether new notes would use the name |
| Raw transcript records | `get_transcript` and `load_session` keep the ingestion-time `Speaker N` in `speaker_label` for every segment, including those after the rename. The design keeps past inline labels and has readers resolve through the timeline; the UI does. Recorded under #610 because the notification reads this field |

Not exercised: **This is me** (needs a configured display name and a microphone source; this run captured system audio only), **Same as…** (merge) and **Not this person** (unbind). The automatic suggestion and binding phases (P2 and later) are not built.

### h. Warnings and errors

| Source | Count | Closed code or kind |
|---|---|---|
| Error toasts (`notification--error`) seen in samples | 0 | |
| Other toasts seen in samples | 2 | `notification--info`, question cards |
| `role="alert"` regions | 0 | |
| Log `ERROR` | 0 | |
| Log `WARN`, `audio_graph::speech` | 3 | `Projection job apply failed`, `kind=Graph`, `error_code=patch_apply_failed` |
| Log `WARN`, `audio_graph::speech` | 3 | `Projection job generation failed`, `kind=Notes` ×1, `kind=Graph` ×2; the line carries no error code |
| Log `WARN`, `audio_graph::credentials` | 1 | One known credential-store warning (#416) |
| ASR reconnects | 0 | The one Deepgram `disconnected` line is the Stop close-drain |
| Stage status after Stop | `entity_extraction` and `graph` `Running` | #609 |

The smoke run logged 2 WARN (the credentials one and one `patch_apply_failed`) and 0 ERROR. The relaunch logged only the credentials WARN. The log was at `trace` level (saved setting) and is quoted here only by level, target and code.

### Timing and start-up

| Measure | Value |
|---|---|
| Process start to the shell being displayed | 12.8 s (smoke 13.9 s). This includes the embedded WebDriver attach, so it overstates a normal launch |
| Notes lens on reload | Between 5 and 15 s showing "Loading…" |
| Graph lens on reload | Between 5 and 15 s showing "Loading…" |
| Projection generation latency (max) | Notes 4.6 s, Graph 4.6 s |
| Projection job lag (max) | Notes 4.8 s, Graph 4.6 s |
| LLM tokens, 25 min | Notes lane 4.97 M, Graph lane 4.42 M |

## Issues

| Issue | Check | Summary |
|---|---|---|
| [#607](https://github.com/Codeseys-Labs/audio-graph/issues/607) | g | Stop leaves the session active with no duration until app exit; a harness exit then marks it crashed |
| [#608](https://github.com/Codeseys-Labs/audio-graph/issues/608) | f, g | Final words at Stop are never projected into notes or graph; the reloaded graph says it is behind the transcript |
| [#609](https://github.com/Codeseys-Labs/audio-graph/issues/609) | h | Pipeline status keeps `entity_extraction` and `graph` Running after Stop |
| [#610](https://github.com/Codeseys-Labs/audio-graph/issues/610) | c | Question notifications keep the anonymous speaker label after a rename |
| [#611](https://github.com/Codeseys-Labs/audio-graph/issues/611) | g | Transcript view mounts only the last 200 segments, live and on reload |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) (existing, commented) | c | Notes are not re-attributed after a speaker rename |

## Suggestions (no issue filed)

- The two lanes used about 9.4 M LLM tokens in 25 minutes, roughly one job per final segment per lane. Worth a look before long sessions are common.
- `Projection job generation failed` carries no closed code, so the 3 failures cannot be classified from the log.
- The Capture destination has no way to ask for a prose summary during the session; it is only in the Sessions detail.
- A stray third diarization label (2 segments, 1 s) shows up as its own speaker in the panel and in the sessions index's speaker count (3).
- Each app launch registers a new, empty `active` session row.
- Notes and Graph lenses take 5–15 s to load a 25-minute session, with only "Loading…" as feedback.

## What blocked, and what was worked around

Nothing blocked the run. Worked around:

- `yt-dlp` returned `HTTP Error 403: Forbidden` until it was given a JavaScript runtime (`--js-runtimes node`), and `--download-sections` did not finish in 10 minutes; the full download took about 25 seconds.
- From Git Bash, an absolute `-o` path for `yt-dlp` was written to `C:\c\Users\...`. The stray folder was deleted.
- The long run inherited `E1_DATA` and `E1_METRICS` from the smoke run's shell, so both sessions share one data root and one raw metrics file. The metrics were split by timestamp afterwards. The revised runbook gives each run its own directory and accepts no overrides.
- The driver waited a fixed 4 s per lens on reload, too short for Notes and Graph on this session. A relaunch on the same data root re-timed the lenses; the revised driver polls each lens to a terminal state and makes the relaunch part of every run.

## Left on the machine

- Evidence folder `%TEMP%\audiograph-e1-20261128\` (about 17 MB): data root `smoke-data\` holding the `smoke` and `long` sessions and an empty session created by `relaunch`; `metrics-smoke.jsonl`, `metrics-run.jsonl`, `metrics-reload.jsonl`; app and WebDriver logs under `logs\` and `wdio-logs\` (the app logs are trace level and stay local); issue drafts; the endpoint helper scripts. The podcast audio, its partial downloads and the Python environment were deleted.
- Real data root `~\.audiograph`: untouched. The metadata fingerprint from `e2e/dataRoot.ts` was identical before and after.
- `%APPDATA%\audio-graph\logs\`: three more archived logs (44 files before, 47 after), one per app launch.
- Audio: default output unmuted at 100 %, as before. No `ffplay`, `yt-dlp` or `audio-graph` process left running.
- The driver files were removed from the checkout. The runbook now holds the revised driver; the driver E1 actually ran is in the runbook as of commit `b9dd261`.
