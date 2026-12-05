# Goal 3 reconnect acceptance run, 2026-12-05 UTC

**Result: 7 pass, 0 fail, 1 not_testable.** The single completed acceptance run on merged `master` passed the transcript chronology check ([#657](https://github.com/Codeseys-Labs/audio-graph/issues/657)) and the forced reconnect check ([#643](https://github.com/Codeseys-Labs/audio-graph/issues/643)). The Notes part of c had both renamed-name references, no prohibited labels and identical display on reload, but the pinned podcast's commitment coverage was not independently qualified. The unchanged runbook grader therefore returns `not_testable` for c; the eight-check goal is not complete. [Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646)

## Run setup

| Item | Evidence |
|---|---|
| Code and build | `215faccf3be20950c9fd7fa35989a1d76c05a8fa`, including merged writer `4d292e93` (#656) and chronology #659. Windows release test build, Rust 1.95.0, `cloud,wdio-e2e`, locked dependencies, `VITE_WDIO_E2E=1` and `tauri.e2e.conf.json` overlay. Executable SHA-256 `0e9c77ead98738d3fc1fefc5f01cfd24601ed156ff24d726869ec94e9509e838`. |
| Provider route | Deepgram streaming → OpenRouter, as shown by the planned-route chip. A single supported `Device` output source was matched to the privately resolved endpoint, and it was the only selected row. |
| Audio | The pinned public two-speaker podcast from the runbook's feed, downloaded by the fresh kit in the first smoke, cut to 2,040.020 s (first 34 min) and cached outside the checkout. Acceptance used the cached cut; SHA-256 `4d3007c07f926983ff669e60f49d7376f4b93cd031a89b41f9be49ec14d68a2a`. For explicit-device playback, ffmpeg decoded the cut to run-local stereo 48 kHz PCM; SoundCard opened the exact selected render endpoint directly. |
| Timing | Capture 1,503.707 s, Stop + 120 s reads and a fresh-process reload. Start to Live 289 ms. Forced drop requested at +723.303 s. |
| Isolation | The real session-root metadata fingerprint matched and four of the five profile groups matched (session data, settings, models, test identifiers). Only credentials and logs changed, consistent with startup and logging. Two archives added, one per launch. |

### Route change and smoke

The owner changed the desired audio route after the first system-default acceptance attempt began, and explicitly asked to cut that test short and restart. The initial attempt was interrupted after the last live sample at +988.568 s (267 segments); no Stop or completion record, no grade, and no use of its data for the restarted grade. The owned app did not close within the normal wait, so it was stopped; the original endpoint was restored with read-back, no app or player remained, and the driver files were removed. No second completed long capture was made.

| Run | App capture source and player | Default endpoint before → after | Route/isolation observations |
|---|---|---|---|
| Original 3-minute smoke | `SystemDefault`, ffplay | 100% unmuted → 100% unmuted | Temporarily lowered to 5%, muted; restored on the same endpoint, RMS 0.03124. No continuous default-state monitor. |
| Interrupted attempt | `SystemDefault`, ffplay | 100% unmuted → 100% unmuted | Temporarily lowered to 5%, muted; interrupted cleanup restored the same endpoint. Continuous default identity/state not measured. |
| Targeted smoke | `Device`, SoundCard; a second virtual output device that is not the system default | 100% unmuted → 100% unmuted | 702 default-monitor checks all matched id and state. Selected device lowered to 5%, muted and restored to 100%, unmuted. RMS 0.04419, peak 0.125. |
| Acceptance | `Device`, SoundCard; a second virtual output device that is not the system default | 100% unmuted → 100% unmuted | 3,332 default-monitor checks all matched id and state. Selected device lowered to 5%, muted and restored to 100%, unmuted. RMS 0.04419, peak 0.125. |

The revised kit never sets the system default or a persisted per-app preference. The targeted checks sampled the default device read-only approximately every 0.5 s; no change was observed, but an arbitrarily brief external change between samples is not ruled out. Both targeted runs matched exactly one active render endpoint and its exact-id loopback, proved the tone, and selected exactly one supported app source (`Device`). The old default-path smoke had already demonstrated both phases (49 segments, zero backward starts, first row 1.541 s, Ready 842 ms). The targeted smoke completed both phases (50 segments, zero backward/equal starts or duplicate segment ids, same ordered saved readback, first row 1.534 s, Ready 619 ms). Both had a/f/g/h pass and `redactedStrings` 0; b/c/d/e from either smoke are not app acceptance results. A negative unmatched-endpoint preflight refused before launch; targeted preflight passed. The build and runs used a Git Bash login shell.

## Results compared with earlier runs

Counts in the earlier columns are as reported in the respective runs, not recomputed against this kit. E1 used the earlier procedure and Goal 3 used the qualified synthetic fixture rather than the podcast.

| Check | [E1 baseline](real-session-run-2026-11-28-baseline.md) (5/8) | [Final](real-session-run-2026-11-29-final.md) (6/8) | [Goal 2](real-session-run-2026-11-29-goal2.md) (5/8) | [Goal 3](real-session-run-2026-11-30-goal3.md) (7/8) | Acceptance |
|---|---|---|---|---|---|
| a. Transcript and save | pass: 388, 2.70 s | pass: 382, 1.55 s | pass: 397, 1.53 s (then-grader) | fail: 372, 26 backward starts | **pass:** 369 live/saved, first row 1.261 s, 25.1 min covered; 0 backward starts |
| b. Diarization | pass: 74.9 / 24.8% | pass: 75.6 / 24.4% | pass: 75.1 / 24.7% | pass: 26.3 / 21.3 / 29.1 / 23.3% | **pass:** 38.1 / 9.9 / 37.0 / 15.0% |
| c. Speaker identification | fail | fail | fail | pass after readback | **not_testable:** both confirmed names, all non-Notes conditions pass; Notes corpus unqualified |
| d. Notes | pass: 331 | pass: 278 | pass: 236 | pass: 521 | **pass:** 314 at sequence 349, count grew monotonically after midpoint |
| e. Knowledge graph | pass: 392/452 live; 607/1,200 saved | pass: 387/448 live; 577/1,226 saved | fail: missing read, 385/443 live; 374/862 saved | pass: 245/378 live; 235/961 saved | **pass:** 361/434 live; 510/1,138 saved, both grew with zero missing samples |
| f. Stop | pass: 2.57 s | pass: 0.50 s | pass: 0.48 s | pass: 633 ms | **pass:** 555 ms to Ready, last segment saved by id |
| g. Reload | fail | fail | pass | pass | **pass:** complete row with duration in both processes; four loaded lenses with no notices, all counts match; close qualification below |
| h. Errors/reconnect | fail | pass | fail: one ERROR | pass: forced reconnect | **pass:** accepted and observed one drop, one reconnect attempt; zero ERROR, refused finals, error notifications or alert regions; Idle at +120 s |

## Transcript order (#657) and forced reconnect (#643)

Across 69 live samples (36 before the requested drop, 33 after), the maximum adjacent backward starts, adjacent equal starts and repeated segment ids were each zero. At Stop + 120 s the original and replacement socket groups were identified by the speaker-id connection suffix (no unclassified rows). The saved transcript read through the production IPC was sampled in the live process and then in a fresh process. Each showed the same order of all 369 ids and exact start/end times; the live-to-saved equality flag and fresh-process digest match are both true.

| View at end | Original socket rows / backward / equal / duplicate ids | Replacement socket rows / backward / equal / duplicate ids | Total rows / backward / equal / duplicate ids |
|---|---|---|---|
| Live `get_transcript` | 178 / 0 / 0 / 0 | 191 / 0 / 0 / 0 | 369 / 0 / 0 / 0 |
| Saved readback in live process | 178 / 0 / 0 / 0 | 191 / 0 / 0 / 0 | 369 / 0 / 0 / 0 |
| Saved readback in fresh process | 178 / 0 / 0 / 0 | 191 / 0 / 0 / 0 | 369 / 0 / 0 / 0 |

A separate read-only, count-only reducer of the isolated canonical transcript stream validated frame lengths and record sequence, selected the latest revision per span and sorted by the display comparator. It found 1,909 revision records, 369 unique latest span ids, all final, with 349 spans having multiple revisions. There were zero repeated segment ids among winners, and the ordered id/time digest matched the production saved readback. Therefore the final live and both saved views have one row per final span, not repeated revisions. This does not directly measure every intermediate DOM row order; both Transcript lenses mounted all 369 rows after one press.

At +723.302 s, just before the request, 177 segments were visible and the last end was 720.140 s. The hook was accepted at +723.303 s, with one `INFO` forced-drop marker and `WARN` disconnect, one reconnect attempt, two receiver disconnect records (including normal Stop), and zero `network_unreachable`. The first replacement-socket result was logged 2.037 s after the hook, the first final at 5.240 s. The final original-socket end was 722.368 s; the first replacement-socket start was 723.168 s (0.800 s later). At the first post-drop sample (+744.497 s), there were 178 original and 4 replacement rows, last end 738.338 s. The full saved last end was 1,503.936 s. The sampled refused-finals counter was always 0, including Stop + 120 s, and the corresponding WARN template count was 0.

### Speaker continuity across the drop (not graded)

| Group | Label | Segments | Speech seconds | Share of group speech |
|---|---|---:|---:|---:|
| Original socket | `E1 Host` | 139 | 572.218 | 79.3% |
| Original socket | `E1 Guest` | 39 | 149.430 | 20.7% |
| Replacement socket | `Speaker 2` | 131 | 555.098 | 71.1% |
| Replacement socket | `Speaker 3` | 60 | 225.350 | 28.9% |

Four clusters at Stop: two confirmed original names and two anonymous replacement clusters. The pre-drop names remain on original speech (including one additional original-socket row after the request), but do not appear on speech from the replacement socket. This is consistent with socket-scoped speaker identity, not evidence of automatic cross-socket re-linking. No merge was exercised.

## Check c in parts: speaker identification and Notes

| Sub-condition | Observation |
|---|---|
| Rename both eligible clusters | `E1 Host` renamed in 1,243 ms, `E1 Guest` in 1,150 ms; both verified `user_confirmed`. |
| First transcript chip sample after rename | Both present. |
| Live and materialized graph | Both confirmed names present in each. |
| Transcript after revealing earlier rows | Both live-process and fresh-process lenses: 139 and 39 named chips, 131 and 60 replacement-socket anonymous chips; 369 rows total. |
| Question notifications | Zero using a renamed cluster's anonymous label after rename. |
| Writer diagnostics | All 349 Notes movement records had diagnostics: 1,314 references stored; 0 repairs, 0 clamped atoms, 0 accepted bare numbered labels, 0 retained faulty first drafts, 0 offer collisions. Repair not suspended. |
| Resolver (both reads) | 738 spans visited, 305 anchors resolved; 135 resolved, 170 unconfirmed, 0 moved, 0 divided, 0 no winner, 0 bad label. |
| Display at Stop + 120 s | 314 active v2 notes, 29 without a reference, 232 and 79 displayed confirmed-name references, 0 prohibited displayed labels. Complete evidence. |
| Display after reload | Same 314 / 29, same 232 and 79 named reference occurrences, same 0 prohibited labels, same resolver counts. Display digest matched. |
| Corpus | Capture bounds +3.117 to +1,506.824 s relative to player launch. Rename windows +490.434–491.432 s and +493.886–494.672 s. Commitment counts for both speakers on both sides of their rename are unavailable, so the podcast is not qualified. |
| Notes verdict | **not_testable** as required by the unchanged grader: no observed violation, but the corpus-level prerequisite is missing. No synthetic fixture run or additional capture was attempted. |

The active-cluster IPC read in a fresh process returned `unclassified` (the IPC is scoped to the active session). The verified stored speaker history, display and chips provide the reload evidence rather than an active-cluster query.

## Projection, Stop and readback

| Observation | Evidence |
|---|---|
| Notes lane | 351 started, 349 completed and accepted, 2 generation failures (1 before, 1 after drop), 0 apply failures; final 314 notes. |
| Graph lane | 359 started, 355 completed and accepted, 1 generation failure before drop, 3 apply failures after drop (`patch_apply_failed`), no earlier apply failure; final live nodes/links 361/434 and saved nodes/edges 510/1,138. |
| Projection log split | Before: Notes generation 1, Graph generation 1, both with no closed error code logged. After: Notes generation 1, no closed error code logged; Graph apply 3, `patch_apply_failed`. No missing graph samples. |
| LLM tokens | 9,516,158 (sum of the two lane counters at Stop + 120 s). |
| Stop | Ready 555 ms; 369 segments at +5 s and +120 s, last live segment found in saved transcript. All six sampled stages Idle at +120 s. |
| Saved row and lenses | `complete`, duration and end present in live process and fresh process; transcript/notes/graph counts match. Transcript, Notes, Graph, Timeline loaded without notices in both processes. First saved segment mounted after one press in each (200 → 369). Graph lens counts 510/1,138 match the artifact. |
| Phase close | Live driver recorded `done`, `appClose: timeout` (30-second wait); WebdriverIO returned 0 and wrapper found no app to close. Fresh process recorded `done`, `appClose: graceful`; WebdriverIO returned 1 as the runbook describes for teardown after normal close. Wrapper returned 0, no forced close recorded. The normal-live-close-specific condition of g is not qualified; row completion was directly observed in both processes anyway. |
| Warning and error counts | Live: 9 WARN, 0 ERROR: credential-store warning 1; Notes generation 2; Graph generation 1; Graph apply 3 (`patch_apply_failed`); Deepgram unlisted 1 (disconnect); commands unlisted 1. Reload: 2 WARN (credential-store 1, commands unlisted 1), 0 ERROR. No error toast or alert regions. No raw log message quoted. |

## Kit changes, isolation and verification boundary

The owner requested explicit non-default routing. This change is opt-in via a semicolon-separated friendly-name fragment match from the environment. Matching fails closed unless exactly one active non-default render endpoint exists and SoundCard can match both render and loopback by its exact id. The snapshot, volume/mute, tone, loopback, media player and `Device` source bind to that id; the default/ffplay path remains available if the option is unset. Neither a system-default switch nor a per-app device preference is used. The target player cooperatively stops; cleanup verifies no owned player left, restores the same endpoint, removes the decoded PCM and driver, and checks the read-only monitor. Diagnostic-only additions record ordered ids/times by socket (masked to counts and equality), the refused-final counter, and closed log timing/phase counts. The eight-check summarizer and all pass criteria are unchanged. The change preceded the targeted smoke and restarted acceptance, not a regrade to obtain a better outcome.

| Isolation reading | Original smoke | Targeted smoke | Acceptance |
|---|---|---|---|
| `real_root_unchanged` | true | true | true |
| `config_files_unchanged` | false | false | false |
| Five profile groups | 4 equal; credentials/logs changed | 4 equal; credentials/logs changed | 4 equal; credentials/logs changed |
| Archived logs added | 2 | 2 | 2 |
| `audio_restore` | 0 | 0 | 0 |
| `ffplay_processes_left` | 0 | 0 | 0 |
| `targeted_players_left` | not applicable | 0 | 0 |
| `default_monitor_status` | not applicable | 0 | 0 |
| `redactedStrings` | 0 | 0 | 0 |

The interrupted attempt was not a completed kit run; its before/after fingerprint and grader are unavailable. Both completed smokes and the interrupted run are removed after reporting; the completed acceptance run is retained privately for independent regrading, with the kit and cached podcast outside the checkout. For regrade read `evidence/summary.json`, `evidence/metrics.jsonl` (Stop + 120 s and `relaunchRow`, including saved transcript/order counters and Notes display samples), `evidence/log-live.json`, `evidence/log-relaunch.json`, `evidence/run.json`, `evidence/phases.jsonl`, and the numeric audio state/monitor evidence listed in the runbook. The private canonical transcript stream remains in the isolated data root; no content or private identity is exported.

**Not verified:** the corpus qualification and therefore c as a whole; live close within the 30-second window; every intermediate frontend row order; missed speech in the last seconds before Stop; automatic cross-socket identity merging; the original system-default path under the revised kit (the default-path smoke preceded the change); other platforms, local ASR/LLM routes or packaging. No new app defect was established: the three Graph apply failures have the previously observed closed code and both graph series grew. The live-close timeout is a single bounded observation, not a demonstrated app defect. No other issue was filed. Goal 3 remains open.

**Local gates:** frozen Bun install and locked release app build passed; extracted kit passed Bash syntax and Python compilation, 27 existing offline runkit tests, and 10 mocked endpoint-resolution checks (including ambiguous, missing, default and empty matches, and no fuzzy SoundCard fallback). `bun run verify:fast` passed (Biome, TypeScript, generated contracts, static native evidence contract, docs secret scan with 0 findings, and diff check). The docs scanner fixture self-test passed. No Rust test suite was run for this docs/kit-only change.
