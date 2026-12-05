# Goal 4 closed, 2026-12-05 UTC

[Goal 4](https://github.com/Codeseys-Labs/audio-graph/issues/667) was: after a provider reconnect, and when its window is closed, a long session behaves as its user expects; and one real run shows it. It is met, with the limits stated below. The snapshot before it is [Goal 3 closed](commit-state-2026-12-05-goal-3-closed.md).

## What was done

| Item | Result | Where |
|---|---|---|
| C1. A window close after Stop ends the app within a bounded time | Done. One exit pass is bounded at 18.5 s under a 20 s watchdog; every exit step logs a closed code; the transcript tail is flushed; a step that saves user data and is late is waited for again under the watchdog. The cause of the close of 2026-12-05 that did not end was **not found**: that run kept no close evidence. | [#662](https://github.com/Codeseys-Labs/audio-graph/issues/662), [#669](https://github.com/Codeseys-Labs/audio-graph/pull/669) `d58d5d73`, [#680](https://github.com/Codeseys-Labs/audio-graph/pull/680) `ee22a4e1` |
| C2. After a reconnect the user is told that speaker identities were reset and is offered the re-link | Done in two pull requests: a marker in the transcript, a notice, one-click links to the names confirmed before, Undo, and a way to separate a linked speaker; two languages. | [#666](https://github.com/Codeseys-Labs/audio-graph/issues/666), [#670](https://github.com/Codeseys-Labs/audio-graph/pull/670) `69c7006c`, [#675](https://github.com/Codeseys-Labs/audio-graph/pull/675) `84b10ac1`, [panel record](reviews/2026-12-05-panel-speaker-names-after-a-reconnect.md) |
| C3. Late results no longer discard Notes and Graph work they do not affect | Done in two pull requests. First the kind of staleness got closed codes and handled discards stopped being warnings. A measurement then showed all 65 discards of one run were late insertions, the latest 3,026 ms late. So a final now enters a Notes or Graph job only after 4,000 ms in the transcript; Stop and resume repair do not wait. | [#665](https://github.com/Codeseys-Labs/audio-graph/issues/665), [#671](https://github.com/Codeseys-Labs/audio-graph/pull/671) `2f924b18`, [#683](https://github.com/Codeseys-Labs/audio-graph/pull/683) `4d62cf09`, [panel record](reviews/2026-12-05-panel-late-finals-and-stale-projections.md), [ADR-0045](adr/0045-schedule-projections-on-per-kind-coalescing-slots-with-derived-coverage-heads.md) |
| C4. The test kit fails a run whose player died, and says who ended the app | Done, then extended for the proof run: the player that never started on an explicit output device is fixed; a run with no audio stops early; the app's exit codes are graded under check g; the speaker interface after a reconnect is driven as a ninth check, `i`. | [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663), [#668](https://github.com/Codeseys-Labs/audio-graph/pull/668) `b00563e3`, [#676](https://github.com/Codeseys-Labs/audio-graph/pull/676) `d65d0f03`, [#681](https://github.com/Codeseys-Labs/audio-graph/pull/681) `827280c8` |
| C5. One rehearsal run with a forced reconnect on the final build | Done, see the next section. | [report](ops/real-session-run-2026-12-05-goal4-rehearsal.md) |
| M0. The pending dependency bump | Merged. | [#658](https://github.com/Codeseys-Labs/audio-graph/pull/658) `c2c31628` |

## The proof run

One 25-minute two-voice rehearsal with a forced provider reconnect, on `master` at `4d62cf09`, through the real provider route. [Its report](ops/real-session-run-2026-12-05-goal4-rehearsal.md) has the numbers; in short:

| Question | Answer |
|---|---|
| The eight checks and check `i` | 9 pass, 0 fail, 0 not testable |
| Close request to process gone | 226 ms after the capture, 413 ms after the relaunch; the app ended itself; every exit step `done` |
| Notes and Graph jobs repeated because of stale work | 0 of 228 and 0 of 232. Before the holdback: 43 of 249 (17.3 %) and 22 of 266 (8.3 %). 45 finals arrived out of speech order, as before. |
| What the holdback costs | A patch covered its newest final a median of 7.3 s (Notes) and 5.7 s (Graph) after it arrived; 90th percentile 9.9 s and 8.4 s. |
| The reconnect notice | Seen, with the transcript marker, 10.5 s after the forced reconnect |
| One re-link through the interface | Linked, undone, linked again; speech from after the drop then showed the confirmed name, also after a relaunch (77 named rows after the marker) |

A reviewer from a different lab regraded the run from its saved evidence with its own scripts and reproduced every verdict and every number it could recompute. It could not re-read the app's logs, which are written outside the run's data root; it confirmed the holdback and the job counts from the saved data instead. The limits it added are in the report.

**What it does not show.** It is one run of synthesized speech; zero stale discards is a measurement, not a bound, and a final more than four seconds late can still make the patch of a running job stale. The podcast was not run on this build. The wake-up without new speech was seen across two pauses of about 11 s (one quiet stretch, one the reconnect outage), not a minute. Check `i` followed one row and linked one speaker within about a second of the notice; a link made late in a session, and notes following it (#257), were not exercised. The first real closes on the new exit path were fast, which does not explain the one close that hung.

## Found on the way, and open

| Issue | What |
|---|---|
| [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684) | Four narrow Stop and Start interleavings in the holdback, found by the last bot pass after the review cap. The first (a holdback wake-up crossing Stop can leave both lanes marked failed at Stop) is the one to fix first. Not observed in the run. |
| [#674](https://github.com/Codeseys-Labs/audio-graph/issues/674) | Flat transcript file: two remaining cases where a row can miss it or stay buffered. |
| [#678](https://github.com/Codeseys-Labs/audio-graph/issues/678) | Speaker interface after a reconnect: four residual edge cases. |
| [#673](https://github.com/Codeseys-Labs/audio-graph/issues/673) | Stop and Start in one session: speech time restarts near zero on most provider paths. |
| [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679) | A stopped session's Graph or Notes review hides a verified coverage gap until relaunch. |
| [#672](https://github.com/Codeseys-Labs/audio-graph/issues/672) | The session report shows replay errors as debug dumps, not closed codes. |
| [#682](https://github.com/Codeseys-Labs/audio-graph/issues/682) | CI does not run the kit's offline tests (248 of them); they need a Windows job. |
| [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663) | Still open for two residuals: the player runs about 3 % slow against the capture clock and the cause is not known; one boundary case in the check that the player moves before Start. |
| [#662](https://github.com/Codeseys-Labs/audio-graph/issues/662) | Closed as bounded and measured. If a close hangs again, the exit steps now log closed codes and the kit keeps them, so there will be evidence. |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) | Notes and graph do not follow a re-link or a speaker correction. The run did not exercise this: the link was made before any note carried the speaker's anonymous label, so 0 notes showed that label. |
| [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613), [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614) | Token use per session; graph `patch_apply_failed`. The holdback removes the repeated jobs; token use was not measured again. |
| [#660](https://github.com/Codeseys-Labs/audio-graph/issues/660), [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636), [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639) | Unchanged from Goal 3: ordering residuals; storage isolation part 2; the ADR-0055 preparation. |
| [#640](https://github.com/Codeseys-Labs/audio-graph/issues/640) | The two quarantine folders may be deleted from 2026-12-13, not before. |

Dated decisions still ahead: ADR-0056's freeze check fails from 2027-02-01 unless a decision is recorded; ADR-0055's layout is frozen on 2027-03-01 if nothing reopens it.

## The test kit after this goal

- **Modes.** `preflight`, `smoke`, `long`, `reconnect` and the new `reconnect-smoke`: 11 minutes with a rename and a forced reconnect, for trying the kit's mechanics against the real app before a graded run. It is never graded as a rehearsal.
- **Nine checks.** a to h as before, and `i` for the speaker interface after a reconnect. A rehearsal is graded "8 of 8 plus i". Check g now also grades the app's exit of both launches from its closed exit codes.
- **A dead run stops early.** The driver stops with a closed reason when the player does not advance for 30 s or no transcript arrives within 180 s.
- **Numbers kept by every run.** The player's position against its clock; stale discards by lane, phase and code; the coverage-latency lines per lane (reported, not graded).
- **Fixture coverage.** `scripts/notes-fixture.py coverage` fits the player clock and requires a margin only towards fixture speech; it qualified this run without help.
- **Offline tests.** 248 kit tests and 12 fixture tests, none needing an audio device. They are not in CI yet ([#682](https://github.com/Codeseys-Labs/audio-graph/issues/682)).
- **Nothing is kept for long.** Run and kit folders live under the temporary directory until the run's report has merged and its regrade is finished, then they are removed.

## Review record

Every change went through a pull request, a rebase or merge of `master`, and a squash merge. Review rounds alternated: the installed bots first (CodeRabbit and Greptile; CodeRabbit reached its spending cap during #676), then one delegated reviewer from a different lab than the author, capped at two rounds. What a later bot pass found after the cap was fixed if small or filed as an issue (#678, #684). The two design questions went to panels of three models from different labs; their records are under [`docs/reviews/`](reviews/). After every merge `master`'s own CI was checked, because pull requests skip the optional-feature jobs.

## How to resume

There is no open goal. Start from the open issues above; [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684) item 1 and [#682](https://github.com/Codeseys-Labs/audio-graph/issues/682) are the two that protect what this goal built. A new run of work should open its own tracking issue with exit criteria, as #605, #632, #646 and #667 did.
