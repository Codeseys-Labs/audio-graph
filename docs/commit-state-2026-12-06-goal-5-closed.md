# Goal 5 closed, 2026-12-06 UTC

[Goal 5](https://github.com/Codeseys-Labs/audio-graph/issues/686) was: a long real conversation with a dropped connection in the middle comes out right on today's build, and a second party can check the run from its own evidence. It is met, with the limits stated below. The snapshot before it is [Goal 4 closed](commit-state-2026-12-05-goal-4-closed.md). The scope was chosen by a panel of four models from four labs; its record is [`docs/reviews/2026-12-05-panel-goal-5-scope.md`](reviews/2026-12-05-panel-goal-5-scope.md).

## What was done

| Item | Result | Where |
|---|---|---|
| P1. A holdback wake-up that crosses Stop no longer leaves both lanes marked failed | Done. The holdback timer takes the session lifecycle lock from its token check through worker admission. The tests go through the real Stop commands in four cases, and each fails with both lanes marked failed when the lock is removed. Items 2 to 4 of the issue stay open. | [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684), [#689](https://github.com/Codeseys-Labs/audio-graph/pull/689) `2922046d` |
| P2. The kit's offline tests run in CI | Done. A Windows job runs `bun run test:kit` on every pull request and push, with no path filter, and is required. The command fails when it finds no test file, when a file it found runs no test, and on Windows when any test is skipped. It does not hold a list of expected files, so a deleted test file is not noticed. | [#682](https://github.com/Codeseys-Labs/audio-graph/issues/682), [#687](https://github.com/Codeseys-Labs/audio-graph/pull/687) `cb92cebd` |
| Q1. A stopped session shows its saved coverage gap before a relaunch | Done. The notice is hidden only during an active capture or a pending Stop pass, and the pane Stop lands on shows it too. The run did not exercise it: both lanes finished. Whether Stop retries a failed last job is still an open decision. | [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679), [#726](https://github.com/Codeseys-Labs/audio-graph/pull/726) `4dd4b43d` |
| Q2. What a run records | Done in two pull requests. A failed Notes or Graph job logs a closed cause. Each job that reached generation logs one line with its calls and token counts, as a record and not a target. With a data-root override the app writes its logs under that root. | [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614), [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613), [#727](https://github.com/Codeseys-Labs/audio-graph/pull/727) `97a79a2a`, [#724](https://github.com/Codeseys-Labs/audio-graph/pull/724) `a652027d` |
| Q3. The kit reads it | Done. The kit scans the run's own logs and nothing else, knows the holdback and Stop codes and the new causes, reports job outcomes and tokens per lane and the coverage of each lane after Stop, has a read-only inspection, and can make the re-link late. | [#725](https://github.com/Codeseys-Labs/audio-graph/pull/725) `a3775a60` |
| Q4. One podcast run with a forced reconnect and a late re-link | Done on the second of the two graded runs the goal allowed, with one repair of the kit between them. See the next section. | [report](ops/real-session-run-2026-12-06-goal5-podcast.md), [#738](https://github.com/Codeseys-Labs/audio-graph/pull/738) `dc2c86ac` |
| Q5. A regrade by a different lab from the run's own evidence, logs included | Done. | [report](ops/real-session-run-2026-12-06-goal5-podcast.md#regrade) |
| Q6. Every defect the run showed is fixed or filed | Done: one fixed in the kit, three filed. | [#738](https://github.com/Codeseys-Labs/audio-graph/pull/738), [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735), [#736](https://github.com/Codeseys-Labs/audio-graph/issues/736), [#737](https://github.com/Codeseys-Labs/audio-graph/issues/737) |

## The proof run

Twenty-five minutes of the runbook's two-speaker podcast, with a forced provider reconnect at minute 12 and the returning speaker linked to the confirmed name two minutes later, on `master` at `dc2c86ac`, through the real provider route. [Its report](ops/real-session-run-2026-12-06-goal5-podcast.md) has the numbers; in short:

| Question | Answer |
|---|---|
| The nine checks | a, b, d, e, f, g, h and i pass. c is `not_testable` through its Notes part only: this podcast has no commitments to check. Nothing fails. |
| Close request to last log line | 164 ms after the capture, 153 ms after the relaunch; the app ended itself; every exit step `done` |
| Stale work | 0 discards on both lanes. No final arrived out of speech order, so this audio does not test the holdback. |
| What the holdback costs | A patch covered its newest final a median of 7.1 s (Notes) and 5.6 s (Graph) after it arrived; 90th percentile 9.5 s and 8.9 s. |
| Tokens | 10.3 million for both lanes in 25 minutes: Notes 5.16 million input over 368 jobs, Graph 3.83 million over 379. 76 % of the input came from the provider's cache. No count unknown. |
| Failed jobs | 7 of 747, each with a closed cause: 6 Notes jobs whose draft and repair both did not validate, 1 Graph patch with a link to a missing node. None from the provider. |
| After Stop | Both lanes covered the whole transcript. |
| The late link | 20 notes showed the anonymous label at the link; 0 thirty seconds later, at Stop + 120 s and after a relaunch, and all 20 then showed the linked name. |

**Two graded runs.** The first, on `97a79a2a`, failed check g and one sub-condition of check c. Check g was the kit reading the Transcript view in the moment the app replaced it with the review pane; the kit now waits for that pane, and the app was not changed. Check c's sub-condition, the saved graph showing a renamed speaker's new name, depends on what the model writes: it never did in the first run and did after two minutes in the second, on the same app source ([#735](https://github.com/Codeseys-Labs/audio-graph/issues/735)). The cost, latency and close numbers of the two runs are close: input per accepted job within 2.1 %, the latency medians within 40 ms.

**The regrade.** A reviewer from a different lab than the operator regraded the second run from its own folder with its own scripts, and ran them over the first run too. It reproduced every verdict of both runs and every number the folder can give, token sums and log counts included. Everything it needed was in the run folder, both application logs among them, which the Goal 4 regrade could not say. It corrected three readings of the operator that change no verdict, and it followed the 20 notes of the late link one by one: all 20 showed the linked name afterwards. What a graded folder does not hold (the build, the preflight, the dry run) rests on the operator's report.

**What it does not show.** It is one conversation on one machine and one provider route. It says nothing about late finals. Check c's Notes part rests on the rehearsal fixture, on an earlier build. The saved graph followed the rename in one run of two. One speaker was linked, once, two minutes after the notice. No lane was behind at Stop and no job failed because of the provider, so the notice of Q1 and the provider fields of the new failure line were not exercised. Token counts are the provider's own and were not compared with a bill.

## Found on the way, and open

| Issue | What |
|---|---|
| [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735) | New. The saved graph does not follow a speaker rename: the old anonymous node stays, and the new name appears only if the model writes it. A design question. |
| [#736](https://github.com/Codeseys-Labs/audio-graph/issues/736) | New. Two closed-code gaps: the speaker-cluster query refuses with a bare string; the export's log line carries the session's identity. |
| [#737](https://github.com/Codeseys-Labs/audio-graph/issues/737) | New. Clicking the just-stopped session's row reloads it: ready views turn into loading panes. This is what the kit tripped over in the first run. |
| [#723](https://github.com/Codeseys-Labs/audio-graph/issues/723) | New, from the review of P1. The blocking chat command holds the session lifecycle lock across the model call, so Stop and the holdback timer wait behind it. |
| [#728](https://github.com/Codeseys-Labs/audio-graph/issues/728) | New, from the review of the log change. The logging module writes a path and operating-system error text into log lines; archive names can collide. |
| [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679) | The hidden coverage gap is fixed. Open: whether Stop retries a failed last job once. |
| [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684) | Item 1 is fixed. Items 2 to 4, three narrower Stop and Start interleavings of the holdback, are open. |
| [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613) | Token use is now measured by the app's own lines: about 10.3 million per 25 minutes, 87 % of it input. Reducing it was not in scope. |
| [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614) | Items 1 and 2 are done: failed jobs carry causes. The other items are open. |
| [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257), [#618](https://github.com/Codeseys-Labs/audio-graph/issues/618) | Measured, not built. After a late link no note in the Notes view still showed the old label, in both runs. Followed one by one, all 20 notes that had shown it showed the linked name in the second run, and 19 of 23 in the first; what became of the other 4 is not established. Stored note text and the saved graph are not covered by that. |
| [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663) | Open for the player that runs about 3 % slow, and for small kit items recorded there during this goal. |
| [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636) | The logs now follow the data-root override. Settings and credentials do not, by design of that change. |
| [#674](https://github.com/Codeseys-Labs/audio-graph/issues/674), [#678](https://github.com/Codeseys-Labs/audio-graph/issues/678), [#673](https://github.com/Codeseys-Labs/audio-graph/issues/673), [#672](https://github.com/Codeseys-Labs/audio-graph/issues/672), [#660](https://github.com/Codeseys-Labs/audio-graph/issues/660), [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639) | Unchanged from Goal 4. |
| [#640](https://github.com/Codeseys-Labs/audio-graph/issues/640) | The two quarantine folders may be deleted from 2026-12-13, not before. |

Dated decisions still ahead: ADR-0056's freeze check fails from 2027-02-01 unless a decision is recorded; ADR-0055's layout is frozen on 2027-03-01 if nothing reopens it.

## The test kit after this goal

- **A run can be regraded from its own folder.** The app's logs are in the run's data root, and the kit scans those two files and nothing else; a link in that folder is refused before anything is read. Do not launch the app on a finished run's data root again: a new launch archives a log there.
- **Read-only inspection.** `scripts/notes-fixture.py inspect --run <run> --read-only` counts the saved transcript's rows, spans and out-of-order arrivals and writes nothing.
- **What every run now reports.** Job outcomes, calls and token sums per lane; failure causes per lane; what each lane's last job did at Stop; the holdback and Stop codes. All reported, none graded.
- **A late re-link.** With `RS_RELINK_MIN_S` set, check i waits before it links: until the minimum has passed and a note shows the anonymous label, or until `RS_RELINK_MAX_S`, where it links anyway. So the settings alone do not make a link late in the sense that matters. The recorded reason says whether a note was seen with the label in the last read before the attempt (`note_shows_label`) or not (`max_wait`, `notes_unreadable`). Whether the link took effect is read from the tracked rows of the link step, present and named; the step's result `done` only says that Undo was offered, and its other result words say why the step stopped. The count 30 s later follows the click whose link stays: the second one, when the driver links, undoes and links again. The [runbook](ops/real-session-runbook.md) describes the fields under check i and "Late re-link".
- **The stopped session is read as the review pane.** The Transcript record carries `review`; a load time near the 90 s bound means the pane never came.
- **Offline tests.** 319 kit tests in 10 files and 25 fixture tests, none needing an audio device, run by CI on a Windows runner on every pull request.
- **Nothing is kept for long.** Run and kit folders live under the temporary directory until the run's report has merged, then they are removed.

## Review record

Every change went through a pull request, a rebase or merge of `master`, and a squash merge. The installed bots (CodeRabbit and Greptile) reviewed first; a later round went to one delegated reviewer from a different lab than the author, with at most two rounds per pull request. What was found after the cap was fixed if small or recorded on an issue (#723, #728, #663). The second-lab re-check of [#727](https://github.com/Codeseys-Labs/audio-graph/pull/727) reproduced two defects the first round had missed, and both were fixed with tests against the behaviour of `master` before the merge. The run was operated by one lab, its two failures were diagnosed by two models from two labs, and it was regraded by a lab that was not the operator's. After every merge `master`'s own CI was checked, because pull requests skip the optional-feature jobs.

## How to resume

There is no open goal. The two decisions this goal left for someone to make are [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735) (should the saved graph follow a rename by itself) and [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679) (should Stop retry a failed last job). [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613) can now be worked with numbers. A new run of work should open its own tracking issue with exit criteria, as #605, #632, #646, #667 and #686 did.
