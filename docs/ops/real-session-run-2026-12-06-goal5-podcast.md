# Goal 5 podcast run, 2026-12-06 UTC

**Result: checks a, b, d, e, f, g, h and i pass. Check c is `not_testable` through its Notes part only. Nothing fails.** That is the condition [Goal 5](https://github.com/Codeseys-Labs/audio-graph/issues/686) set for one real conversation: 25 minutes of a two-speaker podcast through the real desktop app and the real provider route, with a forced provider reconnect at minute 12 and a re-link of the returning speaker made late, two minutes after the reconnect, when notes already carried that speaker's anonymous label.

It took two graded runs to get there, which is all the goal allowed. The first failed check g and one sub-condition of check c. Check g was a fault of the test kit and was repaired between the runs; the app was not changed. The section "Two graded runs" says what happened. Unless a table says otherwise, the numbers below are the second run's.

What this goal added, read from the run's own folder:

- **The close.** The app ended its own process both times. Its last log line came 164 ms and 153 ms after the close request, with every exit step `done`.
- **Tokens ([#613](https://github.com/Codeseys-Labs/audio-graph/issues/613)).** Notes used 5.16 million input tokens over 368 jobs and Graph 3.83 million over 379. No count was unknown on any job.
- **Failure causes ([#614](https://github.com/Codeseys-Labs/audio-graph/issues/614)).** Seven jobs failed, each with a closed cause: six Notes jobs whose repair call did not produce a valid answer, and one Graph patch that named a missing edge endpoint.
- **After Stop.** Both lanes covered the whole transcript.
- **The late link ([#257](https://github.com/Codeseys-Labs/audio-graph/issues/257)).** 20 notes showed the anonymous label when the link was made. Thirty seconds later none did, nor at Stop + 120 s, nor after a relaunch, and the same 20 notes then showed the linked name.
- **A second reading.** A reviewer from a different lab regraded the run from its own folder, the app's logs included, and reproduced every verdict. See "Regrade".

This is one conversation, run twice. The section "What this run does not show" lists the limits.

## Setup

| Item | Evidence |
|---|---|
| Build | `master` at `dc2c86ac2b64ed63b7bc5cc5619e150f13505a6f`: everything Goal 5 merged before the run ([#689](https://github.com/Codeseys-Labs/audio-graph/pull/689), [#724](https://github.com/Codeseys-Labs/audio-graph/pull/724), [#726](https://github.com/Codeseys-Labs/audio-graph/pull/726), [#727](https://github.com/Codeseys-Labs/audio-graph/pull/727), [#725](https://github.com/Codeseys-Labs/audio-graph/pull/725)) and the kit repair ([#738](https://github.com/Codeseys-Labs/audio-graph/pull/738)). A Windows release build with `cloud,wdio-e2e`. Nothing was patched by hand. `master`'s own CI was green on this commit before the graded run started. |
| Kit | Extracted fresh from the [runbook](real-session-runbook.md) at that commit (`run.sh` `15fe898d…`, `audio.py` `b5a0d4a4…`, `wdio.conf.ts` `f7ea9d80…`, `session.e2e.ts` `daef0f3e…`, `logscan.ts` `fc7415a0…`, `summarize.ts` `450edd4a…`). Offline kit tests 319 of 319, fixture tests 25 of 25, none skipped. |
| Audio | The pinned public two-speaker podcast of the runbook, fetched by the kit from the show's feed and cut to its first 34 minutes. It is cached outside the checkout and never committed. |
| Providers and source | Deepgram streaming → OpenRouter. A second virtual output device that is not the system default; the default was not changed, lowered or muted, and the kit's monitor confirms it over 3,300 samples. |
| Dry run | An 11-minute `reconnect-smoke` run came first, with the link 60 s after the notice. It is not graded. It met every precondition: the player advanced, both logs were scanned from the run's own folder, both exits passed, the job and token lines were well formed, both lanes read `covered` after Stop, check i passed with a late link, and the Transcript lens was read as the review pane in both launches. |
| Graded run | 02:30:09 to 02:59:00 UTC. Capture 1,518.49 s. First row 1,234 ms after the Start click, 864 ms after the app showed Live. Both speakers named at minute 8.2. Forced reconnect 725.20 s after Start: one drop, one reconnect attempt, first replacement final 5,142 ms later. Link 120.1 s after the restart notice. One start, no retry. |

## Two graded runs

The goal allowed two graded runs with at most one repair pull request between them, and used both.

| | Run 1 | Run 2 |
|---|---|---|
| Build | `97a79a2a` | `dc2c86ac`: the same app source; only the kit and tests differ |
| a, b, d, e, f, h, i | pass | pass |
| c | fail, on one sub-condition: the saved graph lacked the second speaker's name in all 41 samples after the rename | `not_testable`, through the Notes part only: the saved graph lacked that name in 6 samples, then showed it in the remaining 36 and after the relaunch |
| g | fail, on one read | pass |
| Capture, segments | 1,503.43 s, 402 | 1,518.49 s, 400 |

Two reviewers diagnosed the first run before anything was changed, one failure each: a second model of the operator's lab took check g, a model from another lab took check c. The regrade below, by that other lab, looked at check g again.

**Check g was the kit's fault.** After Stop the kit selects the stopped session's row and then reads the Transcript view. Selecting that row makes the app load the session again and replace the view it already shows with a review pane, which loads once more. For a moment that pane has no rows. In run 1 the kit took the old view as loaded after 21 ms and looked for the first saved segment exactly in that moment: it found no rows and no control to show earlier ones. Two seconds later 200 rows were there, and the same step worked after the relaunch. The run's own log shows the two loads on either side of the kit's read. The race is older than this goal; a longer session made the first load slow enough to lose it (248 ms here against about 55 ms in the dry run).

The repair, [#738](https://github.com/Codeseys-Labs/audio-graph/pull/738), changes the kit and its tests and no app code: the driver waits, within the same 90 s bound, until the Transcript view is the review pane. What check g requires is the same. In run 2 the view was read as the review pane after 545 ms and the first saved segment was reached with one press. What a user sees of this, a view that reloads when the stopped session's row is clicked, is [#737](https://github.com/Codeseys-Labs/audio-graph/issues/737).

**Check c's saved-graph condition depends on the model.** A rename re-attributes the live graph. The saved graph is built from patches the model writes, and nothing re-attributes it: the renamed speaker's old anonymous node stays, and the confirmed name appears there only when the model writes it. So the same build can give either result, and it did: never in run 1, after about two minutes in run 2. This is not a regression of this goal and not a misgrade. It is filed as [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735), a design question that one repair pull request does not answer.

## Nine checks

| Check | Verdict | Numbers |
|---|---|---|
| a. Transcript and save | pass | 400 segments live and 400 saved; 25.3 minutes covered; no backward start in any sample. |
| b. Diarization | pass | Five display labels. Three hold at least 5 % of the speech time: 74.5 %, 14.6 % and 10.5 %, the two confirmed names and one anonymous label. The anonymous one exists only after the drop; the kit links one speaker only. Two more anonymous labels hold 0.3 % and 0.1 %. |
| c. Speaker identification | not testable | By sub-condition below. Every part that can be graded on this audio passed. |
| d. Notes | pass | 283 notes at sequence 362; the count never fell and kept growing. |
| e. Knowledge graph | pass | 359 nodes and 410 links live; 524 and 1,153 saved; no missing sample. |
| f. Stop | pass | Ready 678 ms after the Stop click returned, about 795 ms after it began; last segment saved. |
| g. Reload | pass | Complete session row with duration in both launches; the four views loaded with no notice after Stop and after relaunch; the first saved segment reached in both; saved counts equal; both exits pass. |
| h. Errors and reconnect | pass | Both lanes idle 120 s after Stop; no ERROR line, error notification or refused final; the forced reconnect accepted and observed once. |
| i. Reconnect interface | pass | See below. |

**Check c by sub-condition.**

| Sub-condition | Run 2 | Run 1 |
|---|---|---|
| Both renames made and read back | pass (1,179 and 1,214 ms) | pass |
| The first transcript sample after the rename shows both names | pass | pass |
| The live graph shows both names | pass | pass |
| The saved graph shows both names | pass at the end and after the relaunch; the second name absent in the first 6 samples after the rename | fail: the second name absent in all 41 samples |
| The relaunched Transcript view shows both names | pass | pass |
| No question notification uses a renamed speaker's old label | pass (0) | pass (0) |
| Notes commitments before and after the rename | `not_testable` | `not_testable` |

The Notes part cannot be graded on this audio: it needs commitments by each speaker before and after the rename, and two readers established on 2026-12-05 that this podcast has none ([acceptance report](real-session-run-2026-12-05-goal3-acceptance.md)). The rehearsal fixture exists for that part and passed it in the [Goal 4 rehearsal](real-session-run-2026-12-05-goal4-rehearsal.md). What can be read here was read: 283 active notes, 70 and 43 references showing the two confirmed names, no prohibited label, and the same display after reload.

## The close

| Launch | Close request to `shutdown.begin` | `shutdown.begin` to `shutdown.exit` | Close request to last log line | Who ended it |
|---|---:|---:|---:|---|
| Capture launch | 7 ms | 157 ms | 164 ms | the app |
| Fresh launch | 7 ms | 146 ms | 153 ms | the app |
| Run 1, capture launch | 9 ms | 175 ms | 184 ms | the app |
| Run 1, fresh launch | 8 ms | 443 ms | 451 ms | the app |

In all four launches each of the twelve exit steps logged exactly one `done`, between one `shutdown.begin` and one `shutdown.exit`. No step was `timeout`, `late`, `late_done`, `failed` or absent; no unknown exit code; no transcript row left unwritten; exit code 0. The driver saw the process gone 191 ms and 177 ms after its close request in run 2. With the dry runs that is eight closes of a real session on this exit path, the longest 451 ms.

## Stale work and the holdback

| Lane | Jobs started | Repair jobs | Stale discards | Run 1 |
|---|---:|---:|---:|---|
| Notes | 368 | 0 | 0 | 366 jobs, 0 discards |
| Graph | 379 | 0 | 0 | 377 jobs, 0 discards |

Neither log of either run holds a stale-discard line of any lane, phase, code or level.

**This audio does not test the holdback.** The read-only inspection of the saved transcript found 400 first finals and none that arrived before a span preceding it in speech order (0 in run 1 as well; 45 in the Goal 4 rehearsal). The condition that used to make work stale did not occur, so zero discards is what any build would show here. What the podcast adds is the other half: on a real conversation the holdback did no harm, and this is what it costs.

| Lane | Patches | Minimum | Median | 90th percentile | Maximum |
|---|---:|---:|---:|---:|---:|
| Notes | 362 | 5,112 ms | 7,091 ms | 9,478 ms | 12,700 ms |
| Graph | 378 | 4,368 ms | 5,642 ms | 8,903 ms | 11,957 ms |
| Run 1, Notes | 364 | 5,576 ms | 7,057 ms | 9,618 ms | 13,078 ms |
| Run 1, Graph | 372 | 4,348 ms | 5,624 ms | 8,410 ms | 11,114 ms |

Medians and percentiles are nearest-rank. Each accepted patch logs how long ago its newest covered final arrived. That time includes the four-second holdback, any wait behind a running job, and the generation itself. The covered count never fell on either lane in either run. The medians are within 40 ms between the runs, and close to the rehearsal's (7,281 and 5,739 ms).

None of the holdback and Stop codes the kit knows appeared in either launch of run 2. Run 1 logged one `projection_dispatch.stopped`, a DEBUG line: a follow-up job refused at Stop before it reached generation, which is the design. Run 1 also started 377 Graph jobs and logged 376 token lines. The diagnosis of run 1 puts the two together from the order of the log lines and the code; the counters alone do not prove it.

## Tokens per lane

Each job that reaches generation now logs one line with its calls and token counts ([#727](https://github.com/Codeseys-Labs/audio-graph/pull/727)). This is a record and not a target: reducing it is [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613) and out of this goal's scope.

| Lane | Jobs | Outcomes | Calls | Of which repair calls | Input | Output | Total | Cached input |
|---|---:|---|---:|---:|---:|---:|---:|---:|
| Notes | 368 | 362 accepted, 6 generation failed | 387 | 19 | 5,163,919 | 659,108 | 5,823,027 | 3,697,920 |
| Graph | 379 | 378 accepted, 1 apply failed | 394 | 15 | 3,833,193 | 686,332 | 4,519,525 | 3,139,456 |
| Run 1, Notes | 366 | 364 accepted, 2 generation failed | 384 | 18 | 5,300,159 | 603,947 | 5,904,106 | 3,712,640 |
| Run 1, Graph | 376 | 372 accepted, 4 apply failed | 384 | 8 | 3,696,779 | 668,885 | 4,365,664 | 3,029,120 |

- Every call returned a usage report (387 of 387 and 394 of 394), and no job has an `unknown` count, so each sum is the whole lane's.
- Both lanes together: 10.34 million tokens in run 2 and 10.27 million in run 1, for 25 minutes of speech. Input is 87 % of it, and 76 % of the input was served from the provider's cache (72 % for Notes, 82 % for Graph).
- Input per accepted job: 14,265 tokens for Notes and 10,141 for Graph (run 1: 14,561 and 9,938).
- Jobs that were not accepted cost little: 1.97 % of the Notes input and 0.16 % of the Graph input (run 1: 1.48 % and 1.69 %).
- The job counts the scheduler reports equal the token lines in both lanes.

## Failure causes

| Lane | Line | Cause | Run 2 | Run 1 |
|---|---|---|---:|---:|
| Notes | generation failed | `repair_exhausted` in the repair step | 6 | 1 |
| Notes | generation failed | `completion_truncated` in the repair step | 0 | 1 |
| Graph | apply failed | `patch_apply_failed`, cause `missing_edge_endpoint`, operation `upsert_graph_edge` | 1 | 4 |

Every failed job has a line with a closed cause, and the failed lines equal the token lines with a failed outcome in both lanes. No failure came from the provider: no status class and no provider code on any line. Seven of the eight Notes failures are a draft and a repair that both did not validate; the eighth is a repair reply cut off at its length limit. All five Graph failures are a link to a node that does not exist. Each lane went on with its next job, and both covered the transcript at Stop. In run 2 six of the seven came before the renames and one Notes failure 159 s after them, all before the forced reconnect; in run 1 all six came after it.

Before this goal these lines read "generation failed" and `patch_apply_failed` with no cause. Items 1 and 2 of [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614) asked for exactly this, and the answer for this audio is now on that issue.

## Coverage after Stop

Both lanes read `covered` after Stop in both runs: the last job of each lane covered the last final. Neither read `job_failed` or `deadline_exceeded`, so no review had a coverage gap to show, and no view showed a notice after Stop or after the relaunch. The notice that [#726](https://github.com/Codeseys-Labs/audio-graph/pull/726) made visible before a relaunch was therefore not exercised by this run; its tests are the evidence for it.

## The reconnect interface and the late link

| Step | Result |
|---|---|
| Rename before the reconnect | done |
| Notice and transcript marker | both seen 5,352 ms after the forced reconnect (the first final on the new connection came after 5,142 ms); one marker |
| The wait | the kit waited until at least 120 s had passed since the notice and a note showed the returning speaker's anonymous label; it linked 120.1 s after the notice |
| Link the speaker to the confirmed name | done; 21 tracked rows from after the drop, all present and named; Undo offered and focused; a named row from before the marker kept its name |
| Undo | the control gone, the speaker card back (5 to 6 cards), focus on the card; the 21 rows present and none named |
| Link again | done; the 21 rows present and named |
| Fresh launch | one marker in the review view, 139 named rows after it, the same text as before the relaunch, no notice |

**Notes followed the late link.**

| Notes showing the anonymous label | Run 2 | Run 1 |
|---|---:|---:|
| At the link | 20 | 23 |
| 30 s after the second link, the one that stays | 0 | 0 |
| At Stop + 120 s | 0 | 0 |
| After the relaunch | 0 | 0 |

The regrade replayed the accepted Notes patches and the speaker corrections from the saved data and followed those notes one by one: of the 20 that showed the anonymous label before the link, 1 also showed the linked name already, and all 20 showed it at each later read. In run 1, 19 of its 23 showed the linked name afterwards and none showed the old label; the replay does not say what became of the other 4.

The Goal 4 rehearsal could not say this, because its link was made about a second after the notice, before any note carried the label. This is a measurement for [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257) and not a verdict. It follows what the Notes view displays through a link, an Undo and a second link while new notes kept arriving; it does not isolate one click, and it does not look at stored note text. Notes without a speaker reference are outside it (32 of 283). The saved graph is a different matter: [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735).

## Reopening

| View | After Stop | After relaunch |
|---|---|---|
| Transcript | loaded as the review pane, no notice, 545 ms | loaded as the review pane, no notice, 551 ms |
| Notes | loaded, no notice, 3,190 ms | loaded, no notice, 3,191 ms |
| Graph | loaded, no notice, 3,180 ms | loaded, no notice, 3,186 ms |
| Timeline | loaded, no notice, 544 ms | loaded, no notice, 526 ms |

Saved segments, notes, graph nodes and graph links are equal at both reads (400 segments; 283 notes; 524 nodes and 1,153 links). In both launches the Transcript view showed its last 200 rows and reached the first saved segment after one press of the control that shows earlier ones.

## The logs

With a data-root override the app now writes its logs under that root ([#724](https://github.com/Codeseys-Labs/audio-graph/pull/724)), so the kit scanned this run's own two logs and nothing else. The live launch found no earlier log to archive; the relaunch archived one, the live launch's.

| Launch | INFO | DEBUG | TRACE | WARN | ERROR |
|---|---:|---:|---:|---:|---:|
| Capture launch | 2,503 | 6,643 | 122 | 11 | 0 |
| Fresh launch | 55 | 439 | 13 | 2 | 0 |

The 11 warnings of the capture launch: the 6 Notes generation failures and the 1 Graph apply failure above; 1 for the forced disconnect; 1 credential-store warning; and 2 from the commands module that the kit does not classify. The relaunch has the credential-store warning and 1 unclassified command warning. Run 1 had the same three command warnings, and its diagnosis identified them: each is a session export that succeeded with a response larger than 4 MiB. The kit exports the session to read how notes are displayed. The line carries the session's identity, which a log line should not, and that is one half of [#736](https://github.com/Codeseys-Labs/audio-graph/issues/736). The other half was seen again too: after the relaunch the query for the active speaker clusters refuses a session that is not the current one, rightly, but with an error that has no closed code.

## What this run does not show

- **One conversation, two runs.** The same 25 minutes of one podcast, on one machine and one provider route.
- **Nothing about late finals.** No final arrived out of speech order, so the run does not test the holdback, only what it costs.
- **Check c's Notes part.** Not testable on this audio. The rehearsal fixture is the evidence for it, on an earlier build.
- **The saved graph after a rename.** It passed in one run and failed in the other on the same app source. A single verdict hides that; read it per sample ([#735](https://github.com/Codeseys-Labs/audio-graph/issues/735)).
- **One linked speaker, one late link.** The kit linked one of the two voices, once, 120 s after the notice. The other voice stayed anonymous after the drop, as designed. A link made much later, or a correction of a wrong name, was not tried.
- **No coverage gap at Stop.** Both lanes finished, so the notice for a lane that is behind the transcript did not appear and was not tested here.
- **No provider failure.** No job failed because of the provider, so the status class and provider code of the new failure line were never anything but `none`.
- **Token counts are the provider's.** They are summed from the usage reports of the replies. They were not compared with a bill.
- **The executable.** The two runs used two builds of the same app source whose bytes differ. Why was not examined; the diagnosis of check g rests on the log and on an offline reproduction, not on the builds being identical.
- **The player clock.** The player advanced 0.9714 seconds of audio per second of playing. The cause is still not known ([#663](https://github.com/Codeseys-Labs/audio-graph/issues/663)).
- **Question notifications.** None used a renamed speaker's old label. The run does not show that any was produced after the rename, so that rule may have passed without being exercised.
- **Notes and Timeline views.** The kit takes them as loaded when the panel shows text. It asserts no item count there; the notes themselves were counted from the saved data.
- **Seen and not investigated.** The session row counts 6 speakers where the transcript shows 5 labels, which fits 6 clusters of which two share a name after the link. The live graph ended at 359 nodes in both runs; the two series grow differently and neither levels off before Stop, so this looks like chance. Each launch registers a session of its own, so the relaunch's index holds a second, empty session row beside the graded one (a known item on [#614](https://github.com/Codeseys-Labs/audio-graph/issues/614)).

## Regrade

A reviewer from a different lab than the operator regraded the second run from its own folder with its own scripts, computing first and reading the operator's numbers afterwards. It then ran the same scripts over the first run. **Every verdict was reproduced in both runs, and so was every number of this report that the folder can give**: the counts of segments, notes and graph, the speaker shares, both closes with their twelve exit steps, the job counts, the coverage latency, every token sum, the failure causes, the Stop coverage, the steps of check i, the late-link counts and the log levels.

**Everything it needed was inside the run folder, both application logs included.** That is what the Goal 4 regrade could not do. Here the two log files were counted line by line and matched the kit's scan at every level, with no third file and no line left over. All 754 failure and token lines of the capture launch matched the documented form: target, level, field order, names and value sets. Each lane's last saved patch covers all 400 spans, which confirms `covered` from the saved data and not only from the log.

The regrade differed from the operator's reading in three places. None changes a verdict, and this report follows the regrade in each:

- **When the failures happened.** The operator read the kit's before and after counters as before and after the rename. They split at the forced reconnect. Aligned with the renames, six failures came before them and one after.
- **First row.** The kit's 1,234 ms counts from the Start click; the Live and first-row records are 864 ms apart.
- **Ready.** The kit's 678 ms starts when the Stop click returns; from the start of the click it is about 795 ms. Both pass with a wide margin.

What it added:

- **The late link, note by note.** The replay described above: the same 20 notes that showed the anonymous label showed the linked name afterwards (19 of 23 in run 1).
- **The warnings.** All 11 and 2 WARN lines are accounted for. It matched the three unclassified ones against the source, as the earlier diagnosis had: the export's size warning.
- **Check g.** Run 1's records are direct evidence of a view that changed under an early read: no rows and no control at first, 200 rows and the control two seconds later. Which pane the driver first read was never recorded, so that part of the diagnosis rests on the log's timing and on the offline reproduction. Run 2 recorded the review pane and its first row in both launches.
- **Thin evidence.** A check of the saved graph's final state passes although the name was missing for six samples. One reconnect and one row from before the marker carry check i's claim that earlier speech kept its name; 21 rows carry the rest. The two points on question notifications and on the Notes and Timeline views in the list above are the regrade's.

What it could not check is what a graded folder does not hold: the build and the executable's identity at launch, the preflight, the dry run, the offline test counts, the process inventories, and the operator's fingerprint of the folder before and after the inspection. Those rest on the operator's report. It ran no app and looked at no screen, so the driver's records stand for what the interface showed.

## Isolation and what is kept

Each run used its own data root, and the app's logs were inside it. The real data root was unchanged. No settings or credential file was opened by the kit or the operator. The summary redacted no string. No app, player or driver process was left running, and the checkout was clean afterwards. After the capture the only command run against the graded folder was the read-only inspection; a fingerprint of every file's path, size and modification time was the same before and after it.

The run folders and the kit folders stay on the test machine until this report has merged, then they are removed. The audio and all run data are never committed.
