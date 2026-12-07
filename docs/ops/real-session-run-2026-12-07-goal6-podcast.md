# Goal 6 podcast run, 2026-12-07 UTC

**Result: checks a, b, d, e, f, g, h and i pass. Check c is `not_testable` through its Notes part only, and its saved-graph condition passes for both renamed speakers. Nothing fails.** That is the condition [Goal 6](https://github.com/Codeseys-Labs/audio-graph/issues/748) set for one real conversation: 25 minutes of a two-speaker podcast through the real desktop app and the real provider route, with both speakers renamed at minute 8, a forced provider reconnect at minute 12 and a re-link of the returning speaker two minutes after it.

It took one graded run of the two the goal allowed. The goal's one repair pull request was used before it: the first smoke run could not start a session at all. The section "One graded run" says what happened.

What this goal added, read from the run's own folder:

- **The saved graph follows a rename, and not by chance ([#735](https://github.com/Codeseys-Labs/audio-graph/issues/735)).** For each renamed speaker one node tied to that speaker showed the confirmed name in all 40 samples after the rename and after the relaunch. No node or edge stayed under the old label. The name was there 1.5 s after the rename, before any patch wrote that node. In Goal 5 the same condition failed in one run and passed after two minutes in the other.
- **A real run in an isolated profile ([#772](https://github.com/Codeseys-Labs/audio-graph/issues/772)).** The app read the saved keys and the install's settings read-only. The real folders were unchanged after the run, and the profile's credential folder stayed empty.
- **Question notifications after a rename were counted.** Eight came after each rename and none used an old label. Goal 5 could not say whether that rule had been exercised.
- **The Stop retry did not run ([#679](https://github.com/Codeseys-Labs/audio-graph/issues/679)).** Both lanes covered the whole transcript at Stop, so there was nothing to retry.
- **A second reading.** A reviewer from a different lab regraded check c from the run's own folder. See "Regrade".

This is one conversation, run once. The section "What this run does not show" lists the limits.

## Setup

| Item | Evidence |
|---|---|
| Build | `master` at `0db1942c4ebc0b67dad56edb3be2c772c24251da`: everything Goal 6 merged ([#753](https://github.com/Codeseys-Labs/audio-graph/pull/753), [#754](https://github.com/Codeseys-Labs/audio-graph/pull/754), [#757](https://github.com/Codeseys-Labs/audio-graph/pull/757), [#761](https://github.com/Codeseys-Labs/audio-graph/pull/761), [#763](https://github.com/Codeseys-Labs/audio-graph/pull/763), [#765](https://github.com/Codeseys-Labs/audio-graph/pull/765), [#767](https://github.com/Codeseys-Labs/audio-graph/pull/767), [#768](https://github.com/Codeseys-Labs/audio-graph/pull/768)) and the repair ([#775](https://github.com/Codeseys-Labs/audio-graph/pull/775)). A Windows release build with `cloud,wdio-e2e`, built new with nothing reused. Executable SHA-256 `cd6953c1…61ba`. Nothing was patched by hand. `master`'s own CI is green on this commit. |
| Kit | Extracted fresh from the [runbook](real-session-runbook.md) at that commit (`run.sh` `300c8552…`, `audio.py` `b5a0d4a4…`, `wdio.conf.ts` `9ea0728d…`, `session.e2e.ts` `f143e5af…`, `logscan.ts` `ca6f4682…`, `summarize.ts` `d9d32b6e…`). Offline kit tests 378 of 378 in 12 files, fixture tests 26 of 26, none skipped. |
| Audio | The pinned public two-speaker podcast of the runbook, in the kit's cached cut of its first 34 minutes. It is cached outside the checkout and never committed. |
| Providers and source | Deepgram streaming → OpenRouter. A second virtual output device that is not the system default; the default was not changed, lowered or muted, and the kit's monitor confirms it over 3,336 checks. |
| Profile | The kit's isolated profile with the app's read-only install mode. See "The isolated profile". |
| Dry run | A `reconnect-smoke` run came first, with the link 60 s after the notice. It is not graded. It met every precondition: the app started, its startup probe settled, the route was read, the real folders were unchanged, the player advanced, both logs were scanned, both exits passed, both lanes read `covered` after Stop, and check i passed. Its saved graph passed for both speakers over 34 samples each. |
| Graded run | 04:57:32 to 05:27:10 UTC. Capture 1,511.9 s. First row 1,504 ms after the Start click, 1,117 ms after the app showed Live. Both speakers named at minute 8.2. Forced reconnect 728.7 s after Start: one drop, one reconnect attempt, first replacement final 5,416 ms later. Link 120.6 s after the restart notice. One start, no retry. |

## One graded run

The goal allowed two graded runs with at most one repair pull request between them, and a smoke run first.

**The first smoke run ended after 73 s, on `7f001f9e`.** Since [#755](https://github.com/Codeseys-Labs/audio-graph/pull/755) an end-to-end build starts only in an isolated profile. The kit did not set one. An isolated profile also has neither the provider settings nor the saved keys the kit used to take from the install. That is [#772](https://github.com/Codeseys-Labs/audio-graph/issues/772).

**The repair was decided by a panel and built by two labs.** Four models from four labs answered alone; the [record](../reviews/2026-12-07-panel-real-provider-runs-under-profile-isolation.md) says what was decided. The app got a read-only install mode and the kit got the profile, the switch and a comparison of the real folders ([#775](https://github.com/Codeseys-Labs/audio-graph/pull/775)). No test can turn the mode on, by design. So the change was read twice before any process ran with it: a model from a lab that built neither side found two routes around the reader, and CodeRabbit a third. All three were closed before the merge.

**The dry run and the graded run then passed on `0db1942c`.** The second graded run was not used.

## Nine checks

| Check | Verdict | Numbers |
|---|---|---|
| a. Transcript and save | pass | 404 segments live and 404 saved; 25.2 minutes covered; no backward start in any sample. |
| b. Diarization | pass | Four display labels. Three hold at least 5 % of the speech time: 74.3 %, 14.8 % and 10.7 %, the two confirmed names and one anonymous label. The anonymous one exists only after the drop; the kit links one speaker only. A fourth label holds 0.2 %. |
| c. Speaker identification | not testable | By sub-condition below. Every part that can be graded on this audio passed. |
| d. Notes | pass | 298 notes at sequence 370; the count never fell and kept growing. |
| e. Knowledge graph | pass | 363 nodes and 432 links live; 511 nodes and 1,038 edges saved; no missing sample; no fall of the saved node count. |
| f. Stop | pass | Ready 629 ms after the Stop click returned, 720 ms after it began; last segment saved. |
| g. Reload | pass | Complete session row with duration in both launches; the four views loaded with no notice after Stop and after relaunch; the first saved segment reached in both; saved counts equal; both exits pass. |
| h. Errors and reconnect | pass | Both lanes idle 120 s after Stop; no ERROR line, error notification or refused final; the forced reconnect accepted and observed once. |
| i. Reconnect interface | pass | See below. |

**Check c by sub-condition.**

| Sub-condition | Result |
|---|---|
| Both renames made and read back | pass (1,240 and 1,229 ms) |
| The first transcript sample after the rename shows both names | pass |
| The live graph shows both names | pass |
| The saved graph shows each renamed speaker under the confirmed name | pass for both: 40 of 40 samples each, relaunch included |
| The relaunched Transcript view shows both names | pass |
| No question notification uses a renamed speaker's old label | pass: 0, with 8 question notifications after each rename |
| Notes commitments before and after the rename | `not_testable` |

The Notes part cannot be graded on this audio: it needs commitments by each speaker before and after the rename, and this podcast has none ([acceptance report](real-session-run-2026-12-05-goal3-acceptance.md)). The rehearsal fixture exists for that part and passed it in the [Goal 4 rehearsal](real-session-run-2026-12-05-goal4-rehearsal.md). What can be read here was read: 298 active notes, 127 and 93 references showing the two confirmed names, no prohibited label, and the same display after the relaunch.

## The saved graph after a rename

Since [#765](https://github.com/Codeseys-Labs/audio-graph/pull/765) a `person` node is tied to the speaker it stands for when its Graph patch is accepted. Since [#767](https://github.com/Codeseys-Labs/audio-graph/pull/767) every read of the saved graph shows a tied node under the speaker's current name. The kit samples the saved graph through that read, and since [#768](https://github.com/Codeseys-Labs/audio-graph/pull/768) it grades the condition for each renamed speaker over every sample.

| | `E1 Host` | `E1 Guest` |
|---|---:|---:|
| Verdict | pass | pass |
| Samples after the rename, relaunch included | 40 | 40 |
| Samples with exactly one tied node, shown under the confirmed name | 40 | 40 |
| Samples with no tied node, or more than one | 0 | 0 |
| Nodes under the old anonymous label, maximum over the samples | 0 | 0 |
| Edges of such nodes, maximum | 0 | 0 |
| Untied `person` nodes carrying the confirmed name, maximum | 0 | 0 |
| Edges of the tied node, before the rename and after the relaunch | 36 and 76 | 15 and 16 |

**The name came from the read.** The driver reads the saved graph right before and right after each rename. Each node records the sequence of the last patch that wrote it.

| | `E1 Host` | `E1 Guest` |
|---|---|---|
| Read before the rename | 489.7 s: one tied node, anonymous, 36 edges | 493.7 s: one tied node, anonymous, 15 edges |
| Read after the rename | 491.2 s: the same node, named, 36 edges | 495.2 s: the same node, named, 15 edges |
| Last patch that wrote the node, before and after | 58 and 58 | 57 and 57 |
| Newest patch of the graph, before and after | 119 and 120 | 120 and 120 |

For `E1 Guest` no patch was accepted between the two reads, so nothing but the read can have changed the name. For `E1 Host` one patch was accepted in between, and it did not write that node.

**The model wrote the names later, after the read had shown them.** The regrade read the accepted patches of the run. A patch carries the name the model wrote, so the stored node holds a confirmed name only from the first patch that wrote one.

| Tied node | Read that first showed the confirmed name, by newest patch | First patch that wrote the confirmed name into the node |
|---|---:|---:|
| The host's node | 120 | 121 |
| The guest's node | 120 | 160 |
| The host's second node, made after the reconnect and joined by the late link | 227 | 229 |

In each case the read came first. For the guest's node the stored name stayed anonymous for 40 more patches while every read showed `E1 Guest`.

**The stored file against the read.** After the run the stored graph holds 512 nodes and 1,040 edges, and the read shows 511 and 1,038. Five stored nodes are tied to a speaker: 3 carry a confirmed name and 2 still carry an anonymous label of the form `Speaker <number>`. The read shows 4 tied nodes, because the host's two stored nodes are shown as one. The regrade found no other fold and no tied node whose speaker is unknown. The two edges fewer are what the fold does to an edge it turns into a duplicate or a loop; which of the two it was here was not examined.

**At the late link the saved node count did not fall.** It went from 266 in the last sample before the interface steps to 318 in the first after them, while the tied count went from 2 to 3. Check e's allowance for a fall that the fold explains was not needed. The interface steps left no sample for about 185 s, so the graph during the link, the Undo and the second link was not sampled.

**The log agrees.** The capture launch logged 377 `projection.graph_speaker_origins` lines, one per accepted Graph job: 75 node writes tied to a speaker, 0 left untied because different speakers shared the label, 0 merges of nodes tied to different speakers refused. No read logged `graph_speaker_labels_unavailable` in either launch.

**Against Goal 5.** On the same audio the second speaker's name was absent from the saved graph in all 41 samples of the first Goal 5 run, and in the first 6 samples of the second. It appeared when the model wrote it. Here both names were present in every sample from the first read after the rename.

## The isolated profile

The app ran in a profile the kit made for the run, with the read-only install mode of [#775](https://github.com/Codeseys-Labs/audio-graph/pull/775). [`docs/STORAGE.md`](../STORAGE.md) describes the mode.

| What | Dry run | Graded run |
|---|---|---|
| The app's startup code | `none` | `none` |
| Provider route | read after the startup probe settled | read after the startup probe settled |
| The real data root | unchanged | unchanged |
| The real settings and credential folders | unchanged, no group changed | unchanged, no group changed |
| The profile's credential folder | empty | empty |
| The kit's verdict (`isolation.result`) | pass | pass |
| `storage_root/read_install_write_refused` lines in the two logs | 0 | 0 |

Four launches started this way: a capture launch and a fresh launch in each run. The driver called no settings or credential command, and the app tried no settings write of its own, so no refusal was logged.

## The close

| Launch | Close request to `shutdown.begin` | `shutdown.begin` to `shutdown.exit` | Close request to last log line | Who ended it |
|---|---:|---:|---:|---|
| Capture launch | 69 ms | 223 ms | 292 ms | the app |
| Fresh launch | 22 ms | 111 ms | 133 ms | the app |
| Dry run, capture launch | 35 ms | 491 ms | 526 ms | the app |
| Dry run, fresh launch | 24 ms | 385 ms | 409 ms | the app |

In all four launches every exit step logged `done`, with no step `timeout`, `late`, `late_done`, `failed` or absent, no unknown exit code, no transcript row left unwritten, and exit code 0. The driver saw the process gone 567 ms and 157 ms after its close request in the graded run. The longest close of a real session on this exit path is now 526 ms; in Goal 5 it was 451 ms.

## Stale work and the holdback

| Lane | Jobs started | Repair jobs | Stale discards |
|---|---:|---:|---:|
| Notes | 371 | 0 | 0 |
| Graph | 380 | 0 | 0 |

Neither log holds a stale-discard line. **This audio still does not test the holdback.** The read-only inspection of the saved transcript found 404 first finals and none that arrived before a span preceding it in speech order. What the run gives is the holdback's cost.

| Lane | Patches | Minimum | Median | 90th percentile | Maximum |
|---|---:|---:|---:|---:|---:|
| Notes | 370 | 4,581 ms | 7,112 ms | 9,542 ms | 11,482 ms |
| Graph | 377 | 3,190 ms | 5,875 ms | 8,782 ms | 11,507 ms |
| Goal 5, Notes | 362 | 5,112 ms | 7,091 ms | 9,478 ms | 12,700 ms |
| Goal 5, Graph | 378 | 4,368 ms | 5,642 ms | 8,903 ms | 11,957 ms |

Each accepted patch logs how long ago its newest covered final arrived. The covered count never fell on either lane. None of the holdback and Stop codes the kit knows appeared in either launch.

## Tokens per lane

This is a record and not a target: reducing it is [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613) and out of this goal's scope.

| Lane | Jobs | Outcomes | Calls | Of which repair calls | Input | Output | Total | Cached input |
|---|---:|---|---:|---:|---:|---:|---:|---:|
| Notes | 371 | 370 accepted, 1 generation failed | 383 | 12 | 5,173,418 | 566,108 | 5,739,526 | 3,608,064 |
| Graph | 380 | 377 accepted, 1 generation failed, 2 apply failed | 391 | 11 | 3,774,489 | 665,482 | 4,439,971 | 3,080,576 |
| Goal 5, Notes | 368 | 362 accepted, 6 generation failed | 387 | 19 | 5,163,919 | 659,108 | 5,823,027 | 3,697,920 |
| Goal 5, Graph | 379 | 378 accepted, 1 apply failed | 394 | 15 | 3,833,193 | 686,332 | 4,519,525 | 3,139,456 |

- Every call returned a usage report, and no job has an `unknown` count, so each sum is the whole lane's.
- Both lanes together: 10.18 million tokens for 25 minutes of speech, against 10.34 million in Goal 5. Input is 88 % of it, and 75 % of the input was served from the provider's cache (70 % for Notes, 82 % for Graph).
- Input per accepted job: 13,935 tokens for Notes and 9,887 for Graph (Goal 5: 14,265 and 10,141).
- Jobs that were not accepted cost 0.34 % of the Notes input and 1.24 % of the Graph input.
- This goal changed no prompt, and the numbers say the same: tying nodes to speakers and resolving names at the read cost no tokens.

## Failure causes

| Lane | Line | Cause | Count |
|---|---|---|---:|
| Notes | generation failed | `completion_truncated` in the draft step | 1 |
| Graph | generation failed | `repair_exhausted` in the repair step | 1 |
| Graph | apply failed | `patch_apply_failed`, cause `missing_edge_endpoint`, operation `upsert_graph_edge` | 2 |

Four of 751 jobs failed, each with a closed cause, and none because of the provider. Two came before the forced reconnect and two after it. Each lane went on with its next job. The two apply failures are the case [#750](https://github.com/Codeseys-Labs/audio-graph/issues/750) would send to the repair call.

## Coverage after Stop

Both lanes read `covered` after Stop: the last job of each lane covered the last final. So the one retry that Stop now gives a failed last job ([#763](https://github.com/Codeseys-Labs/audio-graph/pull/763)) did not run: the log holds no retry line of any kind in either launch. Its fifteen offline tests are the evidence for it. No view showed a notice after Stop or after the relaunch.

## The reconnect interface and the late link

| Step | Result |
|---|---|
| Rename before the reconnect | done |
| Notice and transcript marker | both seen 6,470 ms after the forced reconnect (the first final on the new connection came after 5,416 ms); one marker |
| The wait | the kit waited until at least 120 s had passed since the notice and a note showed the returning speaker's anonymous label; it linked 120.6 s after the notice |
| Link the speaker to the confirmed name | done; 22 tracked rows from after the drop, all present and named; Undo offered and focused; a named row from before the marker kept its name |
| Undo | the control gone, the speaker card back (3 to 4 cards), focus on the card; the 22 rows present and none named |
| Link again | done; the 22 rows present and named |
| Fresh launch | one marker in the review view, 138 named rows after it, the same text as before the relaunch, no notice |

**Notes followed the late link, as in Goal 5.**

| Notes showing the anonymous label | Count |
|---|---:|
| At the link | 20 |
| 31 s after the second link, the one that stays | 0 |
| At Stop + 120 s | 0 |
| After the relaunch | 0 |

## Reopening

| View | After Stop | After relaunch |
|---|---|---|
| Transcript | loaded as the review pane, no notice, 607 ms | loaded as the review pane, no notice, 19 ms |
| Notes | loaded, no notice, 6,594 ms | loaded, no notice, 25 ms |
| Graph | loaded, no notice, 5,841 ms | loaded, no notice, 4,253 ms |
| Timeline | loaded, no notice, 539 ms | loaded, no notice, 542 ms |

After Stop the kit pressed the "Saved version" control of [#753](https://github.com/Codeseys-Labs/audio-graph/pull/753) on the stopped session's row and read the Transcript view as the review pane. Saved segments, notes, graph nodes and graph edges are equal at both reads (404 segments; 298 notes; 511 nodes and 1,038 edges), and the Graph view showed the same 511 and 1,038. In both launches the Transcript view showed its last 200 rows and reached the first saved segment after two presses of the control that shows earlier ones.

## The logs

| Launch | INFO | DEBUG | TRACE | WARN | ERROR |
|---|---:|---:|---:|---:|---:|
| Capture launch | 2,909 | 6,779 | 171 | 7 | 0 |
| Fresh launch | 53 | 545 | 14 | 2 | 0 |

The 7 warnings of the capture launch: the 2 Graph apply failures and the 2 generation failures above, 2 notices of a session export larger than 4 MiB, and 1 from the streaming client at the forced drop. The relaunch has 2 export notices. The export notice now has its own closed code and carries no session identity ([#761](https://github.com/Codeseys-Labs/audio-graph/pull/761)), and the kit classifies it; in Goal 5 these were the unclassified lines. The logging module's own lines ([#754](https://github.com/Codeseys-Labs/audio-graph/pull/754)) were counted and well formed in both launches. After the relaunch the query for the active speaker clusters refused a session that is not the current one with a closed code, `speaker_session_changed`; in Goal 5 it was a bare string.

## What this run does not show

- **One conversation, one graded run.** The same 25 minutes of one podcast as in Goal 5, on one machine and one provider route. The dry run on the same build agrees with it and is not graded.
- **The saved graph: a rename of a speaker whose node was already tied.** That is the case the run had. It did not have a split, a person written under a name before a speaker carried it (the count of such nodes was 0 in every sample), a refused merge of two tied nodes, or a read that could not get the speaker history. The Undo of check i fell into the 185 s without samples. A session saved before this change has no tied nodes and opens as it did; the run does not test that either.
- **The fold of linked speakers, in one case.** One speaker was linked, so one pair of nodes was folded. The saved node count never fell, so check e's allowance for such a fall was not exercised.
- **Nothing about late finals.** No final arrived out of speech order.
- **Check c's Notes part.** Not testable on this audio. The rehearsal fixture is the evidence for it, on an earlier build.
- **No coverage gap at Stop, and no Stop retry.** Both lanes finished.
- **No provider failure.** No job failed because of the provider.
- **The read-only mode's refusals.** Every launch started. No launch stopped with a closed startup code, no key read as missing, no probe failed to settle and no write was refused. The offline tests are the evidence for those paths.
- **One linked speaker, one late link.** The kit linked one of the two voices, once, 120 s after the notice. The other voice stayed anonymous after the drop, as designed.
- **Token counts are the provider's.** They were not compared with a bill.
- **The player clock.** The player advanced 0.9698 seconds of audio per second of playing ([#663](https://github.com/Codeseys-Labs/audio-graph/issues/663)).
- **Seen and not investigated.** The session row counts 5 speakers where the transcript shows 4 labels, which fits 5 clusters of which two share a name after the link.

## Regrade

A reviewer from a different lab than the operator regraded check c, and what it rests on, from the run's own folder with its own scripts. It computed first and read the operator's numbers afterwards. **Every verdict was reproduced, and so was every number it recomputed**: the sub-conditions of check c, the 40 rows of each speaker, the reads around each rename, the rows around the late link and after the relaunch, the counts of the stored file, check e's series, the log lines of this goal in both launches, and the isolation values. Everything it needed was inside the run folder. The first regrader, from a third lab, stopped on its provider's quota before it wrote a result; the second started again from the brief and did not read the first one's scripts.

What it added:

- **The order of read and write, from the patches.** The table above is the regrade's. The operator had read the order from the samples only; the patches show it directly, and for all three tied nodes that carry a confirmed name.
- **Which voice the late link joined.** On the first connection the transcript has two speaker labels, with 77.8 % and 22.2 % of the speech time. On the replacement connection it has three, with 71.1 %, 28.6 % and 0.3 %. The link joined the largest of these to `E1 Host`. That is the one fold, and it accounts for the read showing one tied node fewer than the file holds. The second voice stayed under its new anonymous label, which is the 14.8 % of check b.
- **Neither pass is thin.** Every one of the 40 rows of each speaker has exactly one tied, named node. The counts of each speaker at Stop + 120 s equal those after the relaunch. Saved nodes and edges are 511 and 1,038 at both reads, and the Graph view shows the same.
- **The kit's grouping held.** The host stayed one node in the kit's count while two stored nodes stood for that speaker, and no `person` node carried a confirmed name without being tied.
- **The isolation, by its own count.** The profile holds no credential folder and no settings folder, the two logs hold no refused write, and the six kit files hash to the values the run recorded.

It found no defect of the app or of the kit in what it read.

What it could not check is what a graded folder does not hold: the build, the preflight, the dry run and the offline test counts rest on the operator's report. It ran no app and looked at no screen, so the driver's records stand for what the interface showed. It did not listen to the audio: which voice is which rests on the saved transcript and the speaker history. The checks other than c and the fold rule of check e were not regraded this time: their verdicts are the kit's, read by the operator. Goal 5's regrade covered all nine on the same audio.

## What is kept

No settings or credential file was opened by the kit or the operator. The summary redacted no string. No app, player or driver process was left running, and the checkout was clean afterwards. After the capture two things were run against the graded folder: the read-only inspection of the saved transcript, and one count of the stored graph file that printed numbers only.

The run folders and the kit folders stay on the test machine until this report has merged, then they are removed. The audio and all run data are never committed.
