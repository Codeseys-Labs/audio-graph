# Real-session run, 2026-11-29: E3 final

E3 of [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605). This is the final long real session on final `master`. A 25-minute stretch of a two-speaker podcast was played through the desktop app as system audio on Windows. The app was driven through its own UI with the unmodified kit from [`real-session-runbook.md`](real-session-runbook.md) (`run.sh long`), so the run can be compared with the E1 baseline, [`real-session-run-2026-11-28-baseline.md`](real-session-run-2026-11-28-baseline.md). This report holds counts, durations, closed codes, provider names and pass or fail only; no transcript, note or graph text.

**Result: 6 pass, 2 fail, as the kit reports them.** All five baseline defects (#607 to #611) are fixed in a real long session.

- Check c fails only on notes written before the speaker rename, which are never re-attributed (#257, open).
- Check g fails on two things neither of which is a baseline defect:
  - the Transcript lens did not open for the just-stopped session in the live app process (new, #629);
  - the kit cannot see segments past the 200-row window, because it scrolls instead of pressing "Show earlier" (kit gap, #630).
  A separate read-only check after the run showed that the first of 382 saved segments is reachable and readable after reload.

## Baseline and final

| Check | E1 baseline (`216148c`) | E3 final (`624f8bf`) |
|---|---|---|
| a. Live transcript, saved | Pass: first row 2.70 s; 388 segments, all saved | Pass: first row 1.55 s; 382 segments, all saved |
| b. Diarization | Pass: 74.9 % / 24.8 %, plus a 1 s stray third label | Pass: 75.6 % / 24.4 %; 2 labels, no stray third |
| c. Speaker identification | Fail (#610, #257) | Fail (#257 only); #610 fixed |
| d. Notes | Pass: 331 notes, growing | Pass: 278 notes, growing |
| e. Knowledge graph | Pass: 392 / 452 live, 607 / 1,200 saved | Pass: 387 / 448 live, 577 / 1,226 saved |
| f. Stop | Pass (counted by segments): 2.57 s | Pass: 0.50 s, last segment saved by id |
| g. Reload | Fail (#607, #608, #611) | Fail (#629, #630); #607, #608, #611 fixed |
| h. No crash, error toast or stuck state | Fail (#609) | Pass; #609 fixed |

## Setup

| Item | Value |
|---|---|
| Code | `master` `624f8bf6` (after #563 merged as `180a0019`). `master` moved to `1163ed5c` (#628) before this report; that commit changes test-only code (`#[cfg(test)]` observers in `speech/mod.rs`), so the tested build stands |
| Build | `VITE_WDIO_E2E=1 bun run tauri build --no-bundle --ci --config src-tauri/tauri.e2e.conf.json -- --locked --no-default-features --features cloud,wdio-e2e`, in a fresh detached worktree. Build took 8 min 49 s |
| Kit | Extracted from the runbook on `624f8bf6`; byte-identical to the kit used for the #621 and #563 smokes. The audio cut came from the kit's cache (`audio_source: cached`), taken from the show's podcast feed |
| Providers | From the planned-route chip: Deepgram streaming → OpenRouter. The saved settings were not changed |
| Machine | Windows 11, x64. Default output: a virtual output device, muted at 5 % during the run, restored exactly |
| Source | `SystemDefault`, the only selected source |
| Data root | A fresh run directory under `%TEMP%`, outside the checkout (`AUDIOGRAPH_DATA_DIR` set by `run.sh` only) |
| Runs | One `run.sh long`: live phase (25.4 min capture, rename at 8.2 min, Stop, 120 s of post-Stop samples, Sessions lenses), then a relaunch on the same data root. After the run, one read-only add-on launch on the same data root for the 200-row window (see g) |
| Load | First transcript 1.55 s, in line with the smokes (1.5 s). No sign of timing distorted by other work on the machine |

## Checks

| Check | Result | Numbers |
|---|---|---|
| a. Live transcript appears and is saved | **Pass** | Start to "Live session" 0.30 s; Start to first transcript row 1.55 s. 382 segments covering 25.4 min of a 25.4-min capture. The saved transcript held all 382 at Stop + 120 s, and the relaunch read the same 382 |
| b. Diarization | **Pass** | 2 labels. `E1 Host`: 279 segments, 1,151 s (75.6 %). `E1 Guest`: 103 segments, 371 s (24.4 %). Two speakers by about 2 min. No stray third label |
| c. Speaker identification | **Fail** ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)) | Both renames succeeded at 8.2 min. After the rename every question notification carried a name, and the names reached the transcript, the saved transcript, both graphs and the relaunch. 9 notes still cite an anonymous label; all 9 were written before the rename and never re-attributed. Details below |
| d. Notes | **Pass** | 278 notes at Stop; the count never fell across the live samples. Notes lane: 366 jobs started, 364 completed, 364 patches accepted, 1 generation failure, 0 apply failures |
| e. Knowledge graph | **Pass** | Live graph 387 nodes, 448 links; materialized graph 577 nodes, 1,226 edges. Neither count fell. Graph lane: 373 jobs started, 364 completed, 3 generation failures, 5 apply failures (`patch_apply_failed`) |
| f. Stop | **Pass** | Back at "Ready" 0.50 s after Stop. The app logged `Ended a capture` 0.19 s after `stop_capture called`; Deepgram's close finished in 0.13 s. The live transcript's last segment was in the saved transcript by id, and no segment arrived after Stop |
| g. Reload | **Fail** ([#629](https://github.com/Codeseys-Labs/audio-graph/issues/629), [#630](https://github.com/Codeseys-Labs/audio-graph/issues/630)) | Session row `complete` with end time and duration after Stop and after the relaunch. The relaunch read the same segments, notes and graph counts. No lens showed a coverage notice. Graph lens counts equal the materialized graph. The two failing parts are described below |
| h. No crash, error toast or stuck state | **Pass** | `entity_extraction` and `graph` Idle from Stop + 5 s through + 120 s. 0 error notifications seen by the observer, 0 alert regions, 0 `ERROR` log lines |

### The five baseline defects

| Defect | Verdict | Evidence |
|---|---|---|
| #611 (fixed by #615): earlier segments past the 200-row window | **Fixed** | 382 saved segments. After reload the Transcript lens mounted the latest 200, with one "Show 182 earlier segments" control. A read-only add-on launch on the run's data root pressed it once: all 382 rows mounted, the first saved segment (matched by id) present with text, no control left. The kit itself cannot see this (#630). Not measured in the live process: there the Sessions Transcript lens never opened (#629). The live capture view itself, by design after #615, keeps only the latest segments and points to Sessions for the full transcript, so reachability is a Sessions-lens property |
| #610 (fixed by #619): renamed speakers in labels | **Fixed** | Rename at 8.2 min. Question notifications after it: 9 with a run label, 0 with the renamed speakers' anonymous labels. All 13 anonymous ones came before the rename. Saved transcript after reload: 279 `E1 Host` and 103 `E1 Guest` chips over all 382 rows, 0 `Speaker N`, including segments from before the rename. Notes: see c |
| #608: final spans projected after Stop | **Fixed** | At the last live sample, 21 s before Stop, notes and graph jobs were in flight. By Stop + 5 s both lanes were idle at the same patch sequence (364), nothing pending. No lens showed "behind the transcript", after Stop or after the relaunch |
| #607: session row finalized at Stop | **Fixed** | Stop + 120 s, app still running: row `complete`, end time and duration set. After the relaunch: still `complete` with duration. One row for the session |
| #609: no stage left running after Stop | **Fixed** | `entity_extraction` and `graph` read Idle at Stop + 5 s and stayed Idle. The catch-up settled within 5 s, inside its 60 s limit |

### c. Speaker identification: what was exercised

| Step | Result |
|---|---|
| Clusters at 8.2 min | 2 anonymous clusters |
| **Rename** → `E1 Host`, **Save name** | "Renamed to E1 Host" in 2.12 s; read back with that label and `user_confirmed` |
| **Rename** → `E1 Guest`, **Save name** | "Renamed to E1 Guest" in 1.86 s; read back with that label and `user_confirmed` |
| Live transcript chips | Both names from the first sample after the rename |
| Live and materialized graphs | Nodes carry both names |
| Question notifications | Before the rename: 13, all anonymous. After: 9, all named; 0 with a renamed speaker's anonymous label |
| Saved transcript after reload | All 382 rows carry a run label; 0 `Speaker N` |
| Notes | 278 notes. 0 name either run label. 9 cite an anonymous label; the count was 9 at the last sample before the rename and never changed, so all 9 predate it and were not re-attributed (#257). Notes written after the rename attribute no speaker, so the run cannot show whether new notes would use the name |

Not exercised: **This is me**, **Same as…** and **Not this person**.

### g. The two failing parts

1. **Transcript lens in the live process ([#629](https://github.com/Codeseys-Labs/audio-graph/issues/629)).**
   - In the live app process, 120 s after Stop, the driver selected the session's row and then clicked the Transcript tab. The Transcript panel did not appear in the 90 s it waited; no alert and no error toast.
   - The Notes, Graph and Timeline lenses then loaded at once. After the relaunch the Transcript lens loaded in 2.7 s.
   - The app log shows the tab click between two `load_session` calls for the session. [INFERENCE] The click is lost or undone while the long session is still loading.
   - Not seen in any three-minute smoke.
2. **The kit's first-segment test ([#630](https://github.com/Codeseys-Labs/audio-graph/issues/630)).** The kit scrolls the Transcript lens to the top and looks for the first saved segment. Since #615 the lens keeps 200 rows until "Show earlier" is pressed, so the kit reads `firstSavedMounted: false` on any session over 200 segments (here: 200 of 382 mounted after the relaunch). The app behaves as designed (see #611 above); the kit needs to press the control.

### h. Warnings and errors

| Source | Count | Closed code or kind |
|---|---|---|
| Error notifications (observer, whole run) | 0 | |
| Other notifications | 25 | 22 question cards (`info`), 3 `success` |
| `role="alert"` regions | 0 | |
| Log `ERROR` | 0 | live and relaunch |
| Log `WARN`, `audio_graph::speech` | 5 | `Projection job apply failed`, `kind=Graph`, `error_code=patch_apply_failed` |
| Log `WARN`, `audio_graph::speech` | 4 | `Projection job generation failed`, `kind=Notes` ×1, `kind=Graph` ×3; no error code |
| Log `WARN`, `audio_graph::llm::openrouter` | 1 | Transient HTTP failure, retried (attempt 1 of 3) |
| Log `WARN`, `audio_graph::credentials` | 1 | One known credential-store warning (#416) |
| ASR reconnect attempts | 0 | |
| `network_unreachable` | 0 | |
| Receiver disconnects | 1 | The normal close at Stop |
| Refused commands | 1 | The relaunch's speaker-cluster read; clusters are listed only for the active session (expected) |

The relaunch logged only the credential-store warning. The app also logged question-card `answer.refused reason=interval` events; that is the card answer interval, not a refused command.

### Timing, load and tokens

| Measure | Value |
|---|---|
| Shell displayed after the WebDriver session started | 0.14 s (relaunch 0.13 s) |
| Stop to Ready | 0.50 s (baseline 2.57 s) |
| Post-Stop catch-up to idle | under 5 s |
| Projection generation latency (max) | Notes 5.4 s, Graph 6.1 s |
| Projection job lag (max) | Notes 5.5 s, Graph 6.2 s |
| Notes lens on reload | 3.2 s |
| Graph lens on reload | 3.7 s |
| LLM tokens for the session (#613) | Notes lane 4,874,156; Graph lane 4,333,938; total 9,208,094 over 25.4 min, about 362,000 per minute (baseline 9.39 M) |

## Issues

| Issue | Check | Summary |
|---|---|---|
| [#629](https://github.com/Codeseys-Labs/audio-graph/issues/629) (new) | g | Transcript lens did not open for a just-stopped long session. Seen once; the suspected cause is a tab click lost while the session loads |
| [#630](https://github.com/Codeseys-Labs/audio-graph/issues/630) (new) | g | Real-session kit: check g cannot pass for sessions over 200 segments |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) (existing, commented) | c | Notes are not re-attributed after a speaker rename |

## What this run does not show

- Whether notes written after a rename would use the bound name: this run's notes attribute no speaker after the rename.
- **This is me**, **Same as…** and **Not this person**, voiceprints, or automatic suggestions.
- More than one source, a microphone, or another provider route than Deepgram → OpenRouter.
- Speaker separation with more than two speakers, or overlapping speech.
- Whether #629 reproduces: it was seen once, in this run.
- The kit's own first-segment step on a long session (#630); the reachability result above comes from a separate read-only check outside the kit, after the relaunch only. First-segment reachability in the live process was not measured (#629).
- A run longer than 25 minutes, or a Stop while the provider is reconnecting.
- macOS or Linux.

## Left on the machine

- This run's directory under `%TEMP%` (data root, private, evidence), kept until this report merges.
- The kit with its cached audio, under `%TEMP%`.
- The E3 build worktree under `%TEMP%`.
- One archived app log per launch (three: live, relaunch, add-on).
- Real data root `~\.audiograph`: unchanged; the kit's metadata fingerprint read the same before and after.
- Output device back to its saved state (`audio_restore` 0). No `ffplay` or `audio-graph` process left.
