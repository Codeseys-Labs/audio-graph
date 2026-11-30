# Real-session run, 2026-11-29: goal 2

The long real session of [#632](https://github.com/Codeseys-Labs/audio-graph/issues/632), on `master` `6357c530`. A 25-minute stretch of a two-speaker podcast was played through the desktop app as system audio on Windows, and the app was driven through its own UI with the kit in [`real-session-runbook.md`](real-session-runbook.md) as changed for [#630](https://github.com/Codeseys-Labs/audio-graph/issues/630) (`run.sh long`). It is compared with the final run of 2026-11-29, [`real-session-run-2026-11-29-final.md`](real-session-run-2026-11-29-final.md), and the baseline, [`real-session-run-2026-11-28-baseline.md`](real-session-run-2026-11-28-baseline.md). This report holds counts, durations, closed codes, provider names and pass or fail only; no transcript, note or graph text.

**Result: 5 pass, 3 fail, as the kit reports them.** The target was 7 of 8, with c failing only for the parked #257. It was not met.

- Check g passes for the first time: #629 and #630 are both confirmed in a real long session.
- Check c fails only on notes written before the rename (#257, parked). Every other part of c passes.
- The speech provider's connection dropped once, 11.6 min in, and reconnected. The app carried on, but:
  - check h fails on the one `ERROR` line of that drop;
  - the transcript timeline restarted at zero, one final segment was refused and 78 projection jobs failed to apply ([#643](https://github.com/Codeseys-Labs/audio-graph/issues/643), new). The eight checks do not measure this.
- Check e fails because one of 67 graph reads during the session returned an error, not because a graph shrank ([#644](https://github.com/Codeseys-Labs/audio-graph/issues/644), new).

There was one long run. It was not repeated to get a better result.

## Baseline, final and this run

| Check | Baseline (`216148c`) | Final, 2026-11-29 (`624f8bf`) | This run (`6357c530`) |
|---|---|---|---|
| a. Live transcript, saved | Pass: first row 2.70 s; 388 segments, all saved | Pass: 1.55 s; 382, all saved | **Pass**: 1.53 s; 397 segments, all saved. One further final was refused before it became a segment (#643) |
| b. Diarization | Pass: 74.9 % / 24.8 %, 1 s stray third label | Pass: 75.6 % / 24.4 %, 2 labels | **Pass**: 75.1 % / 24.7 %, 4 s (0.3 %) stray third label |
| c. Speaker identification | Fail (#610, #257) | Fail (#257) | **Fail** (#257 only) |
| d. Notes | Pass: 331 | Pass: 278 | **Pass**: 236 |
| e. Knowledge graph | Pass: 392 / 452 live, 607 / 1,200 saved | Pass: 387 / 448 live, 577 / 1,226 saved | **Fail** (#644): 385 / 443 live, 374 / 862 saved; one read error |
| f. Stop | Pass: 2.57 s | Pass: 0.50 s | **Pass**: 0.48 s, last segment saved by id |
| g. Reload | Fail (#607, #608, #611) | Fail (#629, #630) | **Pass** |
| h. No crash, error toast or stuck state | Fail (#609) | Pass | **Fail**: 1 `ERROR` line (the connection drop). No error toast, no alert, no stuck stage |

## Setup

| Item | Value |
|---|---|
| Code | `master` `6357c530` |
| Build | `VITE_WDIO_E2E=1 bun run tauri build --no-bundle --ci --config src-tauri/tauri.e2e.conf.json -- --locked --no-default-features --features cloud,wdio-e2e`, with no earlier build in the worktree. 7 min 40 s |
| Kit | Extracted from the runbook in this pull request. Against the final run's kit, `session.e2e.ts` and `summarize.ts` differ; the other four files are byte-identical. The audio cut was copied from the earlier kit (same bytes, 2,040 s; `audio_source: cached`) |
| Providers | From the planned-route chip: Deepgram streaming → OpenRouter. The saved settings were not changed |
| Machine | Windows 11, x64. Default output: a virtual output device, muted at 5 % during the run, restored exactly (`audio_restore` 0) |
| Source | `SystemDefault`, the only selected source |
| Data root | A fresh run directory under `%TEMP%`, outside the checkout |
| Runs | One 3-minute smoke, then one long run (started 2026-11-29T23:40:50Z; 25.1 min capture, rename at 8.2 min, Stop, 120 s of post-Stop samples, Sessions lenses), then the relaunch on the same data root |
| `real_root_unchanged` | `true` (smoke and long) |
| `config_files_unchanged` | `false` (smoke and long), the expected reading on this machine: the app writes its own state file at launch |
| `redactedStrings` | 0 (smoke and long) |
| App logs | One archived log per launch (71 files before the smoke, 73 after it, 75 after the long run), so no other copy of the app ran during the phases |

**Smoke.** a, b, d, e, f, g and h passed; c failed on notes only. 46 segments, so it cannot exercise the new "Show earlier" step: 0 presses, stopped at `first_mounted`. It shows only that the changed kit works end to end.

## Checks

| Check | Result | Numbers |
|---|---|---|
| a. Live transcript appears and is saved | **Pass** | Start to "Live session" 0.28 s; to the first row 1.53 s. 397 segments live at Stop + 120 s, 397 saved, 397 after the relaunch. `minutesCovered` reads 13.6, not 25.1, because the timeline restarted (#643) |
| b. Diarization | **Pass** | `E1 Host`: 282 segments, 1,125 s (75.1 %). `E1 Guest`: 105, 370 s (24.7 %). `Speaker 2`: 10, 4 s (0.3 %), all before the reconnect |
| c. Speaker identification | **Fail** ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)) | In parts below |
| d. Notes | **Pass** | 236 notes at Stop; the count never fell. Notes lane: 360 jobs started, 307 completed, 308 patches accepted, 6 generation failures, 45 apply failures |
| e. Knowledge graph | **Fail** ([#644](https://github.com/Codeseys-Labs/audio-graph/issues/644)) | Live graph 385 nodes, 443 links; materialized 374 nodes, 862 edges. No count that was read ever fell. One of 67 materialized-graph reads (at 18.3 min) returned the code `unknown`; the kit counts a missing number as 0, so growth reads false. Graph lane: 366 started, 332 completed, 0 generation failures, 33 apply failures |
| f. Stop | **Pass** | "Ready" 0.48 s after Stop; `Ended a capture` 0.34 s after `stop_capture called`. The last live segment was in the saved transcript by id; no segment arrived after Stop + 5 s |
| g. Reload | **Pass** | Row `complete` with end time and duration after Stop and after the relaunch; live app close `graceful`. All four lenses `loaded` with no notice in both phases; first saved segment mounted; Graph lens counts equal the materialized graph; segments, notes, nodes and edges identical after the relaunch |
| h. No crash, error toast or stuck state | **Fail** | 1 `ERROR` log line: the send failure at the connection drop, `runtime/network_unreachable`. Error notifications 0, alert regions 0; `entity_extraction` and `graph` Idle from Stop + 5 s through + 120 s |

### #629: the Transcript lens of the just-stopped long session

**It opened.** In the live app process, after Stop plus the kit's wait, the driver selected the session's row and clicked the Transcript tab at once. The lens read `loaded` 0.56 s after the click, with 200 rows and no notice (0.55 s after the relaunch).

`load_session` was logged twice around the selection, 0.29 s apart (163 ms and 178 ms each), as when #629 was found. The click returned between the two. Three more calls followed, one each around the Notes, Graph and Timeline steps.

One run is one observation. The condition that lost the click before (a click inside the first load) was present, and the click was kept.

### #630: the first saved segment

| | Live phase (graded) | Relaunch (reported) |
|---|---|---|
| Saved segments | 397 | 397 |
| Rows mounted before | 200 | 200 |
| Presses of "Show N earlier segments" | 1 | 1 |
| Stopped because | `first_mounted` | `first_mounted` |
| Rows mounted at the end | 397 | 397 |
| First saved segment present | yes | yes |

The control was gone afterwards. The bound of 25 presses was not approached. The kit needed no change after the long run.

### c. Speaker identification, in parts

| Sub-condition | Result | Evidence |
|---|---|---|
| Two eligible clusters | Met | 3 anonymous clusters at 8.2 min (96, 29 and 5 spans); the two largest were named |
| Renames accepted and read back | **Pass** | `E1 Host` in 2.23 s, `E1 Guest` in 1.96 s; both "Renamed to …", both read back as `user_confirmed` |
| Names on live transcript chips | **Pass** | Both from the first sample after the rename (104 and 29 chips; the third, unnamed label kept its 5) |
| Names in the live graph | **Pass** | Both |
| Names in the saved (materialized) graph | **Pass** | Both |
| Names in the relaunched Transcript lens | **Pass** | Both, on the 200 rows first mounted (142, 50, and 8 of the unnamed label) |
| Question notifications after the rename | **Pass** | 7 named, 0 with any anonymous label; all 12 anonymous ones came before it |
| Notes | **Fail** | Below |

Notes:

- At the last sample before the rename, 8 of 66 notes cited an anonymous label.
- At the first sample after it, 4 cited a renamed speaker's anonymous label. At Stop + 120 s, 3 did. A fourth note cites the unnamed third label, which was never renamed, so it is correct.
- The 3 were last written 2.5 to 3.5 min into the session, about 5 min before the rename, and were not rewritten. No note present at the end and written after the rename cites a renamed label.
- 0 of 236 notes show either new name.

So the notes part fails for the parked #257 and nothing else in check c fails. The read-time overlay tried in #635 is not in this build.

### The reconnect (#643)

The provider connection failed once, at 11.6 min. The app logged a send failure (`runtime/network_unreachable`), then `reconnecting (attempt 1)`; the first revision of the new connection arrived 7.4 s after the last one of the old. Model-provider responses kept arriving 3 and 5 s after the drop, so the machine did not look wholly offline; what closed the connection is not known. Stop was normal.

| Measure | Before the reconnect | After it |
|---|---|---|
| Segments saved | 193 | 204 |
| Time stamps | 0 to 693.1 s | 3.3 to 813.1 s (they restart) |
| Segments that start inside the other part's time range | | 173 of 204 |
| Transcript revisions refused (`EventIdConflict`, logged at `DEBUG` only) | 0 | 5: four interims and one final, all of span `start-0` |
| Projection apply failures | 0 | 78: 45 notes, 33 graph, all `stale_basis` |
| `E1 Host` / `E1 Guest` share | 76.9 % / 22.4 % | 73.3 % / 26.7 % |

The refused final covers the first 3.3 s of the new connection; that speech is not in the saved transcript. [INFERENCE] Segments stamped from zero are the reason for the `stale_basis` failures. The materialized graph is smaller than in the final run (374 nodes against 577) and notes are fewer (236 against 278); this run cannot say how much of that comes from the failed jobs.

### #641: saved keys, first real use

The app read the saved keys and reached both providers as before: the strip showed the same route, the run started and transcribed, and projections and question cards ran. The log scan found one `credential_store_warning` in each launch (the known #416 warning, also in the final run), and no credential-related closed code.

This does not show what the new Windows failure codes do: no keychain failure happened.

### h. Warnings and errors

| Source | Count | Closed code or kind |
|---|---|---|
| Error notifications (observer, whole run) | 0 | |
| Other notifications | 22 | 19 question cards (`info`), 3 `success` |
| `role="alert"` regions | 0 | |
| Log `ERROR`, `audio_graph::asr::deepgram` | 1 | Audio send failure, `runtime/network_unreachable` |
| Log `WARN`, `audio_graph::asr::deepgram` | 1 | Session disconnected (the same event) |
| Log `WARN`, `audio_graph::speech` | 78 | `Projection job apply failed`: `kind=Notes` ×45, `kind=Graph` ×33, all `error_code=stale_basis` |
| Log `WARN`, `audio_graph::speech` | 6 | `Projection job generation failed`, `kind=Notes`; no error code |
| Log `WARN`, `audio_graph::graph::temporal` | 1 | A relation whose target entity was not found |
| Log `WARN`, `audio_graph::credentials` | 1 | `credential_store_warning` (#416) |
| ASR reconnect attempts | 1 | |
| Lines mentioning `network_unreachable` | 1 | |
| Receiver disconnects | 2 | The drop, and the normal close at Stop |
| Refused commands | 1 | The relaunch's speaker-cluster read (expected) |

The relaunch logged only the credential-store warning.

### Timing, load and tokens

| Measure | This run | Final run |
|---|---|---|
| Shell displayed after the WebDriver session started | 0.15 s (relaunch 0.18 s) | 0.14 s (0.13 s) |
| Stop to Ready | 0.48 s | 0.50 s |
| Post-Stop catch-up to idle | under 5 s | under 5 s |
| Projection generation latency (max) | Notes 9.4 s, Graph 8.4 s | Notes 5.4 s, Graph 6.1 s |
| Projection job lag (max) | Notes 9.4 s, Graph 8.5 s | Notes 5.5 s, Graph 6.2 s |
| Lens load, live / relaunch | Transcript 0.56 / 0.55 s, Notes 4.8 / 4.2 s, Graph 4.8 / 4.3 s, Timeline 0.5 / 0.5 s | Relaunch: Transcript 2.7 s, Notes 3.2 s, Graph 3.7 s |
| LLM tokens for the session | Notes 4,735,938; Graph 4,245,837; total 8,981,775 (about 358,000 per minute) | 9,208,094 |

The Transcript lens time is not comparable across the two runs: up to the final run the kit's number also counted at least 2 s of the first-segment step (now excluded, runbook section 9).

## Kit changes (#630)

- `firstSegmentAccess` in `session.e2e.ts` presses the control (`[data-testid="transcript-window-notice"] button`, label "Show N earlier segment(s)", added in #615) until the first saved segment is mounted or the control is gone. At most 25 presses. It stops with a closed reason: `first_mounted`, `control_gone`, `press_limit`, or `press_no_effect` when a press mounts nothing within 10 s. Only then does it scroll to the top. It records presses, rows mounted before and after, and the reason.
- The Transcript lens's `loadMs` no longer includes that step.
- `summarize.ts` also reports the relaunch's first-segment step. No pass criterion changed, check c's included; check g still grades the live phase's first-segment step.

## Issues

| Issue | Check | Summary |
|---|---|---|
| [#643](https://github.com/Codeseys-Labs/audio-graph/issues/643) (new) | none (seen beside a, e and h) | A Deepgram reconnect restarts the transcript timeline at zero: the first final is refused, times overlap, projections hit `stale_basis` |
| [#644](https://github.com/Codeseys-Labs/audio-graph/issues/644) (new) | e | One materialized-graph read failed with the untyped code `unknown` during the session |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) (parked) | c | Notes are not re-attributed after a rename |
| [#629](https://github.com/Codeseys-Labs/audio-graph/issues/629) (closed) | g | Confirmed fixed in one long run |
| [#630](https://github.com/Codeseys-Labs/audio-graph/issues/630) | g | Fixed by this pull request |

## Noticed, no issue filed

- The checks did not measure the reconnect damage: a, f and g compare saved counts with live counts, and both sides agree. A check that the saved time stamps rise and cover the capture would have caught it.
- Check h grades every `ERROR` line, so any reconnect fails it, even one the app recovers from. Whether a recovered send failure should log at `ERROR` is a question for the app.
- A stray third diarization label (10 segments, 4 s), as in the baseline and unlike the final run.

## What this run does not show

- Whether check e and h pass on this build without a connection drop. They passed in the 3-minute smoke, which had none.
- What closed the provider connection.
- #629 beyond one observation.
- The #630 bound, and more than one press (a session over 400 segments).
- The new Windows keychain failure codes (#641).
- Whether speaker numbers can swap across a reconnect: the shares look the same on both sides, but nothing in the run tests it.
- Whether notes written after a rename would use the bound name: none attribute a speaker.
- **This is me**, **Same as…** and **Not this person**; another source, provider route or platform; more than two speakers.

## Left on the machine

- The kit with its cached audio, under `%TEMP%` (`audiograph-real-session-kit-20261129T232648Z`), and the build in the worktree.
- One archived app log per launch (four: two for the smoke, two for the long run).
- Removed after this report was written: this run's smoke and long run directories, and the older kit folder the audio was copied from (`audiograph-real-session-kit-20261129T095547Z`).
- Real data root `~\.audiograph`: unchanged. Output device restored. No `ffplay` or `audio-graph` process left.
