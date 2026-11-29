# Commit state, 2026-11-29: the bounded goal is closed

- **Base `master` HEAD:** `1163ed5c` (after #628).
- **Tracker:** [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605). This file is its closing snapshot; when they disagree, the issue is right.
- **Previous snapshot:** [`commit-state-2026-11-28-bounded-goal-real-session.md`](commit-state-2026-11-28-bounded-goal-real-session.md), which set the goal and the rules.

## Outcome

The goal was: a real, long, two-speaker podcast played through the app on `master` produces a correct live session, and every pull request open when the goal was set is merged or parked.

- **Every pull request that was open is merged.** None was split or parked.
- **The five defects the baseline run found are fixed**, and the final long run on `master` confirms each one in a real 25-minute session.
- **The final run does not pass every check.** The kit reports 6 of 8. Check c fails only on notes written before a speaker was renamed (#257, known before this run and outside it). Check g fails on one new defect (#629) and one gap in the test kit (#630). Details are below and in [`ops/real-session-run-2026-11-29-final.md`](ops/real-session-run-2026-11-29-final.md).
- **`master`'s own CI is green** at `1163ed5c`, on the first attempt. It is the first green run on a change that touches Rust since #575.

| Item | Result |
|---|---|
| E1 baseline run | Done. 5 of 8 checks passed; five defects filed (#607 to #611). Report: `ops/real-session-run-2026-11-28-baseline.md` |
| E2 fix what E1 broke | Done. #611 by #615; #607, #608, #609 by #617; #610 by #619 |
| E3 final run on final `master` | Run and reported; 6 of 8 checks pass. All five E2 fixes confirmed. Two failures remain, neither a baseline defect: #257 (c), and #629 with #630 (g) |
| P1 #602 bounded ASR writes | Merged `9beedaa6` |
| P2 #603 keychain failure codes | Merged `2e5419be`; Windows unchanged, recorded on #541 |
| P3 #563 capture start | Merged `180a0019`, whole |
| P4 #584 chat lifecycle | Merged `d11a2298` |
| P5 #599 save and unlock design | Merged `49d8d327` as documentation; implementation stays on #598 |
| D1 stray test files | Done on Windows and WSL. Moved, not deleted |
| M1 `master` CI green (added during the run) | Done at `1163ed5c` |
| T1 tracking current | #605, this file and the issues below |

## The final run in numbers

`master` `624f8bf6`, Deepgram streaming and OpenRouter from the saved settings, system audio, an isolated data root, the unmodified kit from [`ops/real-session-runbook.md`](ops/real-session-runbook.md). `1163ed5c` differs from the tested commit in test code only.

| Measure | Baseline (`216148c`) | Final (`624f8bf6`) |
|---|---|---|
| First transcript row | 2.70 s | 1.55 s |
| Segments, all saved | 388 | 382 |
| Stop to Ready | 2.57 s | 0.50 s |
| Session row after Stop | `active`, no duration (#607) | `complete`, with end time and duration |
| Notes and graph after Stop | behind the transcript (#608) | both lanes idle at the same sequence within 5 s |
| Stages after Stop | two left running (#609) | idle from 5 s after Stop |
| Question notifications after a rename | anonymous label (#610) | 9 of 9 named |
| First segment of a long session after reload | not reachable (#611) | reachable through "Show earlier" (382 rows) |
| LLM tokens for the session | 9.39 million | 9.21 million (#613, unchanged by this run) |

What still fails:
- **Check c, #257.** Nine notes written before the rename still cite the anonymous label. Notes are not rewritten after a rename; that was known when the goal was set.
- **Check g, #629 (new).** In the same app process, the Transcript lens of the just-stopped long session did not open when its tab was clicked straight after selecting the session; Notes, Graph and Timeline opened, and after a relaunch Transcript opened in 2.7 s. Seen once. The log shows the click between two loads of the session, about 90 ms after the row was selected, so the likely cause is a click undone while a long session loads. Not reproduced on purpose and not checked against a human-speed click.
- **Check g, #630 (kit).** Since #615 the Transcript lens mounts 200 rows until "Show earlier" is pressed. The kit scrolls instead of pressing it, so its first-segment step fails on any session over 200 segments. A separate read-only check pressed the control and found the first segment.

## Landed since the previous snapshot

| PR | `master` SHA | Scope | Issue |
|---|---|---|---|
| #606 | `7f5c64b2` | Docs: the previous commit-state snapshot | #605 |
| #603 | `2e5419be` | Credentials: platform keychain and file failures mapped to actionable codes | #541 |
| #599 | `49d8d327` | Design: save and unlock protocol table for the legacy backend, with its executable model | #598 |
| #602 | `9beedaa6` | ASR: bounded writes, stalled-socket detection | #528 |
| #615 | `e8975b20` | Transcript: earlier segments reachable past the 200-row window | closed #611 |
| #612 | `654a5022` | Docs: real-session runbook and baseline report | #605 |
| #617 | `266f8f2a` | Capture: Stop finalizes the session and settles the last projections | closed #607, #608, #609; rest on #620 |
| #619 | `eb6cc63e` | Speakers: renamed speakers resolved in every label reader | closed #610; gap on #618 |
| #621 | `b86d49b2` | Docs: real-session audio from the podcast feed, cached per kit | #605 |
| #584 | `d11a2298` | Chat: Clear cancels requests; bounded card-answer saves; notes off the lifecycle lock | closed #550; rest on #616, #624 |
| #623 | `a2a85bdc` | Tests: typed readiness causes in the optional runtime profiles | closed #622 |
| #563 | `180a0019` | Capture: one all-or-nothing start, controlled by capture identity | closed #141; rest on #560, #140 |
| #626 | `624f8bf6` | Tests: proposal tests read committed proposals, not the shared event bus | closed #625 |
| #628 | `1163ed5c` | Tests: Deepgram turn publications observed at the emit | #523 |

## Found during the run and recorded, not fixed

| Issue | What |
|---|---|
| #629 | Transcript lens did not open for a just-stopped long session. Seen once; the suspected cause is a tab click lost while the session loads |
| #630 | Real-session kit: check g cannot pass for sessions over 200 segments |
| #613 | Notes and graph projection use about 9.2 million LLM tokens in a 25-minute session |
| #614 | Smaller observations from the baseline run |
| #618 | An extraction batch already waiting at a rename keeps the old label in its prompt |
| #620 | After #617: optimistic duration on a reopened session, a failed Start moving the end time, an index read failure failing Stop, a capture-only Stop waiting on catch-up threads |
| #616, #624 | After #584: card-write and Clear races that need a stalled disk write or a window of milliseconds |
| #627 | Tauri may keep contended event payloads in memory for the whole session (inferred from its source, not measured) |
| #523 | Five tests in `speech::tests_status` still wait on Tauri's Rust-side event bus; listed there with what a held-back event does to each |
| #601 | Express Setup reads credential presence without diagnostics |

## Things learned that the next session needs

- **Pull request checks do not compile the optional features.** The `Optional feature smoke` jobs (`asr-moonshine`, `diarization-clustering`, `sherpa-streaming`, `llm-llama`, `llm-mistralrs`) run only on pushes to `master` and on manual runs. #575 broke two of them and `master` stayed red for about 15 hours and twelve merges while every pull request was green (#622). After a merge that touches Rust, read the push run on `master`. For a change to types that feature-gated code uses, run the full matrix on the branch first: `gh workflow run ci.yml --ref <branch>`.
- **A merge without a text conflict can still fail to compile.** #619 added a test that calls a function whose signature #584 changed; the merged branch built the app and not the tests. Wait for CI on the merged head, not the head before it.
- **Tests must not observe events through Tauri's Rust-side bus on the shared test handle.** Its listener map is taken with `try_lock`; a listen or emit that meets another thread's emit is queued and replayed only by a later emit that reaches a handler, so it may never arrive. A listener that panics poisons the map, and every later listener in that test process stops receiving. Read committed state, or observe at the emit (`PublicationCapture`). Production code is not affected: the window is delivered to first and nothing in the app listens on that bus.
- **The real-session kit is the test that found everything the reviews did not.** A smoke takes 3 minutes of capture and answers checks a, f, g and h; its b to e depend on the window. Only the long run exercises a rename early in a session and a transcript over 200 segments. The audio comes from the podcast's own feed and is cached per kit.
- **The real data folders are clean now.** Tests no longer write there (#593); nothing was created or written in either folder between the quarantine and the end of this run, through a few thousand test runs and the final real session. A count of files does not detect an append to an existing file, so compare write times as well.
- **CodeRabbit is rate limited** to roughly one included review an hour for this organization; in between it posts a notice. A notice is not a review. When it did review (#619, #584, #626) it was worth having.
- **The review cap held.** #563 had failed seven open-ended re-checks. With one capped review, one fix round, one review of that fix only, a read of the hand-made merge, a full-matrix CI run and two real sessions on the branch, it merged the same day.
- **Stop is fast now and the catch-up runs after it.** A transcribing Stop returns in about half a second; the last notes and graph work settles afterwards, within a 60-second limit, and each lane records a closed outcome.

## Stray test files (D1)

Tests that resolved the data root to the real home before #593 had left files in the real `.audiograph` folders. With the app closed they were moved, not deleted, to `~/.audiograph-quarantine/2026-11-29/` beside each data root, with a manifest, a README with restore steps and the script used.

| | Moved | Left |
|---|---|---|
| Windows | 16,528 | 169 |
| WSL | 38,178 | 175 |

Rule: every file whose session is listed in `sessions.json` stays. Moved: files for unlisted session ids (none over 64 KB, almost all empty), files with test names, and empty lock files whose source file was not kept. Some paths the session index points at did not exist before the move (20 on Windows, 57 on WSL); the same ones are missing after it, and nobody has looked at why.

## Decisions for the owner

- **#629 and #630.** Fix both, then repeat check g with a long session. Until then the one thing the final run did not show working is opening the Transcript lens of a long session in the process that recorded it.
- **#613.** About 9 million tokens for 25 minutes of audio is a cost decision, not a defect this run could settle.
- **The quarantine folders.** Keep, restore from, or delete.
- **Still open from before:** whether to ask the Windows keychain library's maintainers to expose the error code (#541); who makes the design calls for the credential v2 cutover (#521).

## Out of scope, unchanged

#598 implementation; #521; #516, #517, #534; #589, #597; #595, #568, #544 items 1 and 4, #546 residuals, #528 residuals; #257.

## How to resume

Read #605 and this file. Nothing is in progress and no pull request is open. Start from "Decisions for the owner" and the issue table; do not reopen #605, open a new tracker for the next goal.
