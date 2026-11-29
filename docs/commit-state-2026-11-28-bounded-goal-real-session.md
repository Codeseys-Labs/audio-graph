# Commit state, 2026-11-28: a bounded goal, and a real session as the test

- **Base `master` HEAD:** `216148c` (after #604).
- **Live tracker:** [#605](https://github.com/Codeseys-Labs/audio-graph/issues/605). This file is a snapshot of it; when they disagree, the issue is right.
- **Why this file exists:** the run that started on 2026-11-27 had no end condition. Pull requests went through many review rounds, and the state lived in chat. From here the work has a goal, a cap on review rounds, and a tracker.

## The goal

A real, long, two-speaker podcast played through the app on `master`, with the owner's saved provider keys, produces a correct live session: transcript, diarization, speaker identification, notes and knowledge graph. The pull requests open when the goal was set are each merged or parked with an issue.

The full "done means" checklist is on #605. In short:

| Id | Item |
|---|---|
| E1 | Baseline run on today's `master`: at least 20 minutes of system-audio capture, each check recorded content-free |
| E2 | Every check E1 fails is fixed and merged, or shown to be a provider or environment fault |
| E3 | Final run on final `master` passes every check; report committed under `docs/ops/` |
| P1–P4 | #602, #603, #563, #584 each merged or parked |
| P5 | #599's design document corrected once more and merged; implementation stays on #598 |
| D1 | Stray test files in the real `.audiograph` folders moved to a dated quarantine folder with a manifest |
| T1 | #605, this file and every issue touched are current |

When every item is done the run stops.

## Rules for this run

- Pull request, rebase onto `master`, squash-merge. Nothing lands another way.
- One reviewer per pull request at a time, alternating between rounds. CodeRabbit is the only review bot installed on this repository; Codex and Claude reviewers are run as delegated reviews and their findings are posted on the pull request. No two reviews of the same pull request run in parallel.
- After the round in progress on 2026-11-28, each pull request gets at most two more review rounds. Then it is split or parked with an issue that lists what remains.
- A finding that is already true on `master` does not hold a pull request. It goes to an issue.
- No new backlog items are started. They stay as issues.
- Real provider calls with the saved keys are allowed for testing. Keys are used through the app's credential store and never printed, copied or committed. Reports carry no transcript text, audio or key material. The podcast audio is not stored in the repository (see `docs/research/ci-build-test-architecture-2026-08-19.md`, "Dwarkesh Patel podcast decision").

## Landed since 2026-11-27

| PR | `master` SHA | Scope | Issue |
|---|---|---|---|
| #579 | `89a79ef` | ASR: reconnecting is a stage, not a terminal failure | #528 |
| #580 | `0f1b703` | Persistence: release retired writer actions and terminal recovery leases | #559 |
| #570 | `5631134` | Credential v2 (dormant): hold and qualify journal roots | #521 |
| #575 | `0f6e3fa` | Readiness: typed causes on every readiness surface | closed #148 |
| #581 | `8783a92` | Persistence: serve verified projections when a historical basis disappears | #559 |
| #573 | `8f48b11` | Credential v2 (dormant): scope recovery refusals | #521 |
| #582 | `a8b93b5` | Persistence: keep repair and basis evidence in partial projection views | #559 |
| #586 | `4b671cd` | Tests: isolate flaky analytics, session and log fixtures | #523 |
| #587 | `f180312` | CI: compile release-only test targets | closed #585 |
| #583 | `90c4be9` | Credential v2 (dormant): fence a superseded activation's settings write | #521 |
| #588 | `da28706` | LLM: recover local engine slots after a job panic | closed #561; rest on #589 |
| #591 | `f0fb1b0` | Playback: revoke timed-out opens, release unowned streams | closed #532 |
| #593 | `42f5bf1` | Tests: keep session artifacts out of the real data directory | #523 |
| #594 | `e636ca8` | Tests: remove the libtest fallback root at process exit | #523 |
| #596 | `37c7af3` | Playback: stop offering retries for a stalled driver | closed #592 |
| #600 | `a98f58f` | ASR: confirm Deepgram Flux sessions before resetting reconnects | #528 |
| #590 | `a74114c` | Legacy credentials: tombstone-first delete; keychain-unavailable notice | #546; follow-up #601 |
| #604 | `216148c` | LLM: Bedrock usage after `messageStop`; in-band status diagnostics; token-budget clamp | closed #542; #544 |

## In progress when this file was written

| PR | What it is | State | Next step |
|---|---|---|---|
| #602 | Bounded ASR WebSocket writes; stalled-socket detection | Fix round for six CodeRabbit threads; one delegated re-check running | One alternate review of the final head, then merge or park |
| #603 | Keychain failure codes on Linux, macOS and files (#541) | Fix round for two review findings | One alternate review, then merge. Windows stays as it is: the keychain library hides the Win32 code |
| #563 | One all-or-nothing capture start, controlled by capture identity (#141) | 39 CodeRabbit threads being worked, after seven failed re-checks | One alternate review. If it still fails on what the pull request adds: split (backend first, renderer ordering second) and park the rest on #560 |
| #584 | Chat lifecycle: Clear cancels requests, bounded card saves (#550) | Round 3 queued behind #563 | One alternate review, then merge or park |
| #599 | Design only: save and unlock protocol for the legacy credential backend (#598) | Redrawn with no new on-disk field; a model of about 2.6 million paired cases finds no safety problem outside one accepted residual. Code-side review says "change first"; model-side review running | One consolidated correction, merge as documentation. Implementation is out of scope here |

## To do in this goal

- **E1 baseline run.** Not yet run. No run against a real provider has been made in this whole wave; every review so far used loopback peers and fakes.
- **D1 quarantine.** About 15,700 files written by tests between 2026-11-26 and 2026-11-28 sit in the Windows `.audiograph` folder (more in the WSL one), from tests that resolved the data root to the real home before #593. They are to be moved, with a manifest, not deleted.

## Things learned that the next session needs

- **Windows test runs** need `AUDIOGRAPH_EMBED_WINDOWS_TEST_MANIFEST=1` at build time, or the test binary exits with `0xC0000139`. CI sets it.
- **`AUDIOGRAPH_DATA_DIR` isolates session data, not credentials.** Credentials live under the OS config directory (`dirs::config_dir()/audio-graph`). Credential tests stay out of it only by constructing their stores with explicit temporary paths.
- **Tests no longer write to the real data folder** (#593): in a test build the home data root resolves to the variable or to a per-process temporary directory. CI asserts the runner's folder stays empty.
- **CodeRabbit reaches its spending cap** from time to time and then posts only a notice. A notice is not a review.
- **A design table for a multi-store protocol is cheap to check before any code exists.** The first table for #598 failed an executable model in minutes after three code rounds had each moved the failure. The model is in `docs/designs/legacy-credential-save-protocol-model/` on #599's branch.

## Out of scope, by issue

- #598 implementation; #521 credential v2 cutover and its design decisions.
- #516, #517, #534: wait for #563.
- #589, #597: wait for #584.
- #601 (Express Setup presence reads), #595, #568, #544 items 1 and 4, #546 residuals, #528 residuals, #541 on Windows.

## How to resume

Read #605. Compare the open pull requests with its table. Do the next unticked item. Do not start work that is not on the list; file an issue for it.
