# Goal 3 closed, 2026-12-05 UTC

[Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646) was: a real session with a provider reconnect passes all eight checks of the [real-session runbook](ops/real-session-runbook.md), and the three data-safety defects found under Goal 2 are fixed. It is met, with the limits stated below. The earlier snapshots are [Goal 2 closed](commit-state-2026-11-29-goal-2-closed.md) and [Goal 3 resumed](commit-state-2026-11-30-goal-3-resumed.md).

## What was done

| Item | Result | Where |
|---|---|---|
| A1, A3. Reconnect: the timeline continues, no final is refused, a recovered send failure is not an error | Done | [#643](https://github.com/Codeseys-Labs/audio-graph/issues/643), [#649](https://github.com/Codeseys-Labs/audio-graph/pull/649) `e0001fef` |
| A2. A graph read during projection succeeds or fails with a retryable closed code | Done | [#644](https://github.com/Codeseys-Labs/audio-graph/issues/644), [#652](https://github.com/Codeseys-Labs/audio-graph/pull/652) `cb2aa039` |
| A4. Speaker references in notes are marked when written and resolved from the mark | Done in two pull requests; the rest stays on #257 | [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257), [#655](https://github.com/Codeseys-Labs/audio-graph/pull/655) `2065ad80`, [#656](https://github.com/Codeseys-Labs/audio-graph/pull/656) `4d292e93`, [design](designs/note-speaker-references.md), [ADR-0057](adr/0057-resolve-anchored-note-speaker-references.md) |
| Transcript views ordered by speech time (found by the 2026-11-30 run) | Done | [#657](https://github.com/Codeseys-Labs/audio-graph/issues/657), [#659](https://github.com/Codeseys-Labs/audio-graph/pull/659) `215faccf` |
| A5. One long real run with a forced reconnect passes 8 of 8 | Done, see the next section | [#661](https://github.com/Codeseys-Labs/audio-graph/pull/661) `f48476dc`, [#664](https://github.com/Codeseys-Labs/audio-graph/pull/664) |
| B1. Index retention | Done | [#637](https://github.com/Codeseys-Labs/audio-graph/issues/637), [#647](https://github.com/Codeseys-Labs/audio-graph/pull/647) `41cb2e46` |
| B2. A session opens under a moved data root; delete validates before it unlinks | Done | [#638](https://github.com/Codeseys-Labs/audio-graph/issues/638), [#648](https://github.com/Codeseys-Labs/audio-graph/pull/648) `c896968e` |
| B3. One resolver for the four storage roots; tests are isolated from the real ones | Part 1 done; part 2 stays on #636 | [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636), [#654](https://github.com/Codeseys-Labs/audio-graph/pull/654) `d85e9647` |

## The acceptance runs

Both ran on 2026-12-05 on the same Windows build of `215faccf`, through the real provider route, for 25 minutes with one forced provider reconnect. Each was then regraded from its saved evidence by a reviewer from a different lab than the one that ran it, with the reviewer's own scripts; both regrades reproduced every verdict and every number.

| Check | [Podcast](ops/real-session-run-2026-12-05-goal3-acceptance.md) | [Two-voice rehearsal](ops/real-session-run-2026-12-05-goal3-fixture.md) |
|---|---|---|
| a. Transcript and save | pass | pass |
| b. Diarization | pass | pass |
| c. Speaker identification | not testable | pass |
| d. Notes | pass | pass |
| e. Knowledge graph | pass | pass |
| f. Stop | pass | pass |
| g. Reload | pass | pass |
| h. Errors and reconnect | pass | pass |

The four earlier runs, for the trend: 5, 6 and 5 of 8 on the podcast (2026-11-28 and 2026-11-29), 7 of 8 on the first rehearsal (2026-11-30), then these two.

**Why two runs.** The Notes part of check c needs each speaker to make at least two commitments on each side of the rename. The podcast is an interview and contains none: two readers from two labs, with a definition and a rule fixed beforehand, each found zero in all four cells. So the podcast cannot grade that part, whatever the app does. The rehearsal is two synthesized voices reading a checked-in dialogue with a fixed schedule of commitments (6 before the rename, 4 after it on the original connection, 6 after the reconnect, for each voice), built by a generator that is now in the repository.

**What "8 of 8" does and does not mean.**
- The rehearsal passed all eight checks in one run. The podcast passed seven and could not grade one.
- No single run exercised every sub-condition of check c. The rehearsal has no questions in it, so the rule about question notifications was only exercised by the podcast (17 notifications, none using an old label). Between the two runs every sub-condition was exercised and held.
- The rehearsal is synthesized speech. It shows the named-reference rule and the reordering path through the real services; it says nothing about natural conversation or diarization in general.
- The transcript-order fix (#659) was exercised by the rehearsal (45 results arrived out of order; every view showed none) and not by the podcast (its results arrived in order).

## Found on the way, and open

| Issue | What |
|---|---|
| [#662](https://github.com/Codeseys-Labs/audio-graph/issues/662) | After the podcast capture the app did not exit within 30 s of a window close and was most likely ended by the test harness; the legacy flat transcript lost its last buffer. The saved session was intact. It did not recur in the rehearsal (exit in 0.5 s). Cause unknown. |
| [#665](https://github.com/Codeseys-Labs/audio-graph/issues/665) | Results that arrive late make Notes and Graph patches stale; they are discarded and regenerated. No content is lost; about 15 % of Notes and 6 % of Graph generations were paid for twice in the rehearsal. |
| [#666](https://github.com/Codeseys-Labs/audio-graph/issues/666) | After a reconnect, confirmed speaker names stop (by decision); nothing tells the user or offers the re-link. |
| [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663) | Test kit: an early player exit should fail the run; the device-targeted player runs about 3 % slow against the capture clock. |
| [#660](https://github.com/Codeseys-Labs/audio-graph/issues/660) | Three residuals of the ordering change that no real session is known to hit. |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) | Four writer notes from the last review, correction-driven re-attribution, body-preview carry-over. |
| [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636), [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639) | Storage: packaged end-to-end isolation; the rest of the ADR-0055 preparation. |
| [#640](https://github.com/Codeseys-Labs/audio-graph/issues/640) | The two quarantine folders may be deleted from 2026-12-13, not before. |
| [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613), [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614) | Token use per session (9.5 M and 5.7 M in these runs); graph `patch_apply_failed`. |

Dated decisions still ahead: ADR-0056's freeze check fails from 2027-02-01 unless a decision is recorded; ADR-0055's layout is frozen on 2027-03-01 if nothing reopens it.

## The test kit after this goal

- **Output device.** `RS_OUTPUT_ENDPOINT` points a run at an output device that is not the system default; the default is then never lowered, muted or changed, and a monitor checks that. The runbook section is "Optional non-default render endpoint". Tests with fake devices are in `scripts/real-session-audio.test.mjs`.
- **Rehearsal audio.** `scripts/notes-fixture.py` builds the two-voice rehearsal from `scripts/notes-fixture-dialogue.txt` with local speech voices; the audio and its timing data are never committed. `RS_AUDIO_SOURCE=notes_fixture` in `reconnect` mode uses it.
- **Forced reconnect.** `reconnect` mode, test builds only.
- **Nothing is kept for long.** Run folders and kit folders live under the temporary directory. A run folder, and the kit folder its audio came from, stay until that run's report has merged and its regrade is finished: the rehearsal's schedule check reads the kit's audio metadata. After that both are removed. A later run starts from a new kit: the podcast cut is downloaded again, and the rehearsal is rebuilt by the generator.

## Review record

Every change went through a pull request, a rebase and a squash merge. Review rounds alternated: the installed bots first (CodeRabbit, and Greptile from 2026-12-04; CodeRabbit reached its usage cap on the last pull request), then one delegated reviewer from a different lab than the author, capped at two rounds. Open design questions went to panels of models from several labs; their records are under [`docs/reviews/`](reviews/) and the ADRs.

## How to resume

There is no open goal. Start from the open issues above; #662 is the one a user would notice first. A new run of work should open its own tracking issue with exit criteria, as #605, #632 and #646 did.
