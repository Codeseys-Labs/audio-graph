# Goal 3 fixture acceptance, 2026-12-05 UTC

**Result: 8 pass, 0 fail, 0 not_testable.** One qualified, locally synthesized two-voice rehearsal went through the actual desktop app and provider route, including one forced Deepgram reconnect. It complements the [podcast acceptance](real-session-run-2026-12-05-goal3-acceptance.md), whose Notes corpus could not qualify, and exercises the reorder condition behind [#657](https://github.com/Codeseys-Labs/audio-graph/issues/657). Between the two runs every sub-condition of c was exercised, but no single run exercised all of them: the fixture qualified Notes and produced no question notifications, while the podcast exercised the question-notification condition. [Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646)

## Setup

| Item | Evidence |
|---|---|
| Build | Reused the `215faccf3be20950c9fd7fa35989a1d76c05a8fa` Windows release `cloud,wdio-e2e` executable; SHA-256 verified unchanged: `0e9c77ead98738d3fc1fefc5f01cfd24601ed156ff24d726869ec94e9509e838`. No rebuild. |
| Fixture | Generated locally from the new authored two-role dialogue and fixed schedule using two different enabled English Windows speech voices; 16 kHz PCM clips, fixed 13-second slots, MP3 encoded by ffmpeg. Offline duration 2,040.000 s; SHA-256 `df8f2da22899283d200f2b174033c36cf2abdfb76f3973666dbc47c958525fc8`. 136 slots, both voices in every minute; measured clip durations 567.120 and 545.845 s (50.96% / 49.04%, including short engine pauses). |
| Providers and source | Deepgram streaming → OpenRouter. A second virtual output device that is not the system default; exactly one matching supported `Device` capture source and one selected row. Targeted preflight passed; tone and loopback RMS 0.04419. SoundCard plays run-local decoded PCM directly on that endpoint. No smoke or second fixture capture. |
| Timing | One 1,505.875 s capture, first row 1.809 s, forced request +737.903 s, Stop + 120 s and fresh-process reads. |
| Kit revision | Extracted from `d3a6d2f02f88257504962827dfac082fc9cf43a4` (before the last two review-fix commits of #661). The extracted baseline `summarize.ts` and `logscan.ts` match the merged runbook at `f48476dc`; fixture instrumentation added the log-tail diagnostic only. |

**Dialogue provenance correction.** The initial commit normalized one CRLF line ending to LF: its dialogue blob had SHA-256 `400c4aa5adec07dc743ceab7ef2e28d6588b35f909b9675f8d3e7726395079cc`. The retained build-time working file remained byte-identical to the metadata's `de763c557e5d9a93cd444b60e4a5268c8b4b398ccd3bc7f17178545b9cc289e0`; decoded lines, all 136 slots and all 32 commitment sentences were unchanged. This fix preserves the exact build-time bytes in Git with a file-specific no-text-normalization attribute, rather than substituting or reconstructing dialogue. `verify` passed on the retained kit and `coverage --read-only` reproduced the saved counts. No retained fixture, timing metadata or run evidence was changed. The schedule is deterministic; encoded audio bytes depend on the installed speech engine and encoder.

## Eight checks

| Check | Podcast acceptance | Fixture |
|---|---|---|
| a. Transcript and save | pass: 369, zero backward starts | **pass:** 273 live/saved, first row 1.809 s, 25.1 min covered, zero backward starts |
| b. Diarization | pass: four labels | **pass:** six labels; 24.1 / 21.3 / 0.7 / 27.2 / 25.0 / 1.7% |
| c. Speaker identification | not_testable: unqualified corpus | **pass:** both names confirmed, both Notes references and zero prohibited labels, qualified corpus |
| d. Notes | pass: 314 | **pass:** 258 at sequence 204, grew monotonically |
| e. Knowledge graph | pass: 361/434 live, 510/1,138 saved | **pass:** 301/300 live, 516/742 saved, zero missing samples |
| f. Stop | pass: 555 ms | **pass:** Ready in 642 ms, last segment saved |
| g. Reload | pass | **pass:** complete row with duration in both processes, four loaded lenses with no notices, equal counts, one earlier-row press in each |
| h. Errors/reconnect | pass | **pass:** one accepted and observed forced drop, one reconnect attempt, zero refused finals, ERROR, error notifications or alert regions; Idle at +120 s |

## Check c: qualified corpus and Notes

The schedule has no commitment in the first 30 seconds, 455–515 s, 700–760 s, or after 1,440 s. The measured capture window was 3.087–1,508.962 s relative to player launch; rename windows were 489.124–489.875 s and 492.328–493.156 s. The forced request was at +737.903 s after Start. The initial time-overlap role-matching heuristic refused ambiguous mapping because fixture position advances approximately 3.2% more slowly than transcript time: the measured clock offset grows to about 16 s at rename, 24 s at the drop and 48 s at Stop. The cause is not established ([#663](https://github.com/Codeseys-Labs/audio-graph/issues/663)). The corrected private reducer identifies the confirmed original clusters from role-unique four-word phrases of the authored script in pre-rename final spans; shared phrases do not count. It measured role-match counts 195/0 and 0/176. No words or identities were exported. Both roles have identical commitment counts, and the distinct cluster mapping was verified independently of the counts.

The read-only recount fits 97 uniquely identified slot midpoints, giving fixture position `2.308 + 0.968382 × transcript seconds` (maximum observed residual 2.289 s). The original and replacement fits had slopes 0.966585 and 0.969565. All actual boundaries still fall inside commitment-free bands, with the following fitted margins (seconds); neither the original count nor any verdict changes.

| Boundary | Fitted fixture position | Margin from band start / to band end |
|---|---:|---:|
| Capture start | 2.308 | 2.308 / 27.692 |
| First rename, click / acknowledgement | 472.977 / 473.704 | 17.977 / 42.023; 18.704 / 41.296 |
| Second rename, click / acknowledgement | 476.080 / 476.882 | 21.080 / 38.920; 21.882 / 38.118 |
| Forced drop | 716.879 | 16.879 / 43.121 |
| Stop | 1,460.570 | 20.570 / 579.430 |

| Run label | Before rename | After rename, original connection | After forced drop | Grader before / after |
|---|---:|---:|---:|---:|
| `E1 Host` | 6 | 4 | 6 | 6 / 10 |
| `E1 Guest` | 6 | 4 | 6 | 6 / 10 |

The generator supplied the unchanged run-local `corpus-coverage.json` count-only shape, then the original summarizer was rerun on the same saved evidence. No new app session or capture was needed; the original live and reload display samples remain unchanged.

- Both renames verified `user_confirmed` (1,023 / 1,196 ms); both first post-rename transcript chips and graph name pairs observed. Reloaded Transcript chips: 66 and 60 named, 147 anonymous (273 total). The dialogue has no questions, and no question notifications of any kind were produced, so the question-notification condition was not exercised here despite its zero old-label count. The podcast on the same build produced 17 question notifications, none using an old label.
- Writer: 204/204 movement records with diagnostics, 591 stored references; zero repairs, clamped atoms, bare numbered labels accepted, faulty first drafts kept or offer collisions; repair not suspended.
- Resolver at both reads: 546 spans visited, 181 anchors, 72 resolved, 109 unconfirmed, zero moved, divided, no winner or bad label.
- Notes at Stop + 120 s and reload: 258 active v2 notes, 28 without a reference, 46 and 42 displayed confirmed-name references; zero prohibited labels; display digest matched. `corpus.qualified` true; Notes and check c **pass**.

## Chronology and reconnect

Across 72 live samples and both saved reads there were zero adjacent backward/equal starts or duplicate segment ids. At completion, live and saved readback in both processes each had 128 original-socket and 145 replacement-socket rows, no unclassified rows; the live/saved order and fresh-process digest matched. The canonical stream contains 273 first-final spans. Taking each span's first final in append order, **45 adjacent starts go backwards**, versus zero in the ordered views. Thus this run exercised the reordering fixed by #659, unlike the podcast capture; the producer arrival order was not silently assumed to be speech order.

The hook was accepted and logged at `INFO`; disconnect at `WARN`. First replacement result at +7.155 s from the hook, first replacement final +9.799 s. Original last end 735.540 s, replacement first start 740.748 s; final saved end 1,505.856 s. One reconnect attempt, two disconnect records including normal Stop, zero `network_unreachable`; both the sampled refused-final counter and the `transcript_final_refused` WARN-template count were zero. At first post-drop sample (+758.534 s) there were 132 segments. The six resulting clusters include two confirmed original names, one small original anonymous cluster and three replacement anonymous clusters. The confirmed names did not automatically transfer to speech on the new connection (not graded).

| Socket | Speaker shares within socket by speech seconds |
|---|---|
| Original | `E1 Host`: 254.260 s (52.3%); `E1 Guest`: 224.706 s (46.2%); `Speaker 2`: 7.030 s (1.4%) |
| Replacement | `Speaker 3`: 286.514 s (50.5%); `Speaker 4`: 262.612 s (46.3%); `Speaker 5`: 18.400 s (3.2%) |

The live log had 65 WARN, 0 ERROR: credential-store warning 1, Notes apply 36, Graph apply 19, Notes generation 7, Deepgram disconnect 1 and unlisted command warning 1. Before the drop: 14 Notes and 6 Graph apply failures (`stale_basis`), 3 Notes generation failures without a closed code. After: 22 Notes and 11 Graph apply failures (`stale_basis`), 2 Graph apply failures (`patch_apply_failed`), 4 Notes generation failures without a closed code. A late final that sorts inside a prefix already covered by a projection patch invalidates its basis; the stale patch is discarded and regenerated. Notes recorded 38 stale discards and 38 repair jobs (38 of 247 jobs, about 15%); Graph 17 and 17 (17 of 266, about 6%). No job exhausted its attempt budget. Both graph counts grew and all stages settled; the wasted LLM generation work is tracked in [#665](https://github.com/Codeseys-Labs/audio-graph/issues/665). Reload had 2 WARN (credential store and unlisted command), 0 ERROR. LLM token count: 5,668,587.

## App close (#662)

The extracted driver made the close request and measured owned-process disappearance **inside its spec before WebdriverIO teardown**. Live exit: graceful, 0.522 s; fresh-process exit: graceful, 0.775 s. Both phase `done` records were present; WebdriverIO exited 1 in each phase (expected teardown after app disappearance), wrapper exited 0, cleanup found no app. No force stop. The matching archived live log was scanned in place, its level counts and forced marker matched the kit extract. Closed INFO counts: `window_close_intercepted` 0, `shutdown_begin` 1, `transcript_writer_flush` 1. Final recognized templates include `transcript_writer_flush`, `sentry_flush`, `shutdown_complete`, `session_finalized` (target `audio_graph`); other tail records were `unlisted` under persistence, analytics, main and card telemetry targets. No raw log lines were copied.

Flat transcript rows 273 and canonical spans 273 (read after both phases). The last sampled capture stage at Stop + 120 s was Idle. The exact internal capturing flag immediately before the request was not sampled, since the extra requirement arrived during the capture; it is not inferred from Idle. The shutdown failure reported in [#662](https://github.com/Codeseys-Labs/audio-graph/issues/662) **did not reproduce in this one fixture run**. This does not establish a fix or identify the cause of the podcast close timeout.

The close measurement lives in `notes-fixture.py instrument` for now; moving it into the kit itself is part of #662.

## Isolation, kit and boundaries

`real_root_unchanged: true`; `config_files_unchanged: false`; session data, settings, models and test identifiers all equal, only credentials/logs changed. Exactly two archives added. Default endpoint before and after 100% unmuted, all 3,249 read-only monitor samples matched identity and state; selected endpoint lowered to 5% muted and restored to 100% unmuted. `audio_restore: 0`, `default_monitor_status: 0`, zero targeted/ffplay players left, `redactedStrings: 0`. No settings/credential contents were read by the kit.

The new generator, dialogue and offline test are checked in; audio, measured timing metadata and all run data stay private. The only extracted-kit changes are the measured five-minute close wait and closed-template log-tail reduction; supplementary inspection checks first-final arrival order and closed shutdown counts from saved artifacts. The grader is unchanged. The single run is retained for independent regrade, alongside the kit fixture and the earlier podcast evidence. This locally synthesized corpus establishes the named-reference condition and exercises arrival-order reordering through real cloud ASR and projection services, not natural spontaneous conversation or general diarization robustness. Not verified: exact close-time capturing flag, every intermediate frontend DOM order, other routes/platforms, or automatic cross-socket identity linking. No new issue filed; #662 remains open.

Local gates: initial fixture tests 5/5, then fix-round fixture tests 9/9 (including undertaking rejection, fitted boundaries, hash-check distinction and no mutation on refused instrumentation); existing offline runkit tests 27/27 and endpoint tests 22/22. `bun run verify:fast` passed, including Biome, TypeScript, generated contracts, native evidence static check, docs secret scan (0 findings) and diff check. The scanner fixture self-test passed in the initial delivery. The fix round was strictly offline: no synthesis, playback, app launch or device access; `coverage --read-only` checked the retained data without rewriting it. No Rust test suite was run.
