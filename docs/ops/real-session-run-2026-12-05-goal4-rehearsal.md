# Goal 4 rehearsal, 2026-12-05 UTC

**Result: 8 of 8 plus i. Nine checks pass, none fail, none is not testable.** One two-voice rehearsal went through the real desktop app and the real provider route for 25 minutes with one forced provider reconnect, on the build that holds everything [Goal 4](https://github.com/Codeseys-Labs/audio-graph/issues/667) changed. Besides the eight checks of the [runbook](real-session-runbook.md) and the new check `i`, it measured the three things Goal 4 was about:

- **Close ([#662](https://github.com/Codeseys-Labs/audio-graph/issues/662)).** The app was gone 226 ms after the close request in the capture launch and 413 ms in the fresh launch. It ended its own process both times; every exit step logged `done`.
- **Stale work ([#665](https://github.com/Codeseys-Labs/audio-graph/issues/665)).** No Notes or Graph patch was discarded as stale: 0 against 65 in the measurement run on the build before the holdback, with 45 finals again arriving out of speech order. The cost is delay: a patch covered its newest final a median of 7.3 s (Notes) and 5.7 s (Graph) after that final arrived.
- **After the reconnect ([#666](https://github.com/Codeseys-Labs/audio-graph/issues/666)).** The notice and the transcript marker appeared, the kit linked a new speaker to a confirmed name through the interface, undid it and linked it again, and speech from after the drop then showed the name, also after a relaunch.

This is one run of a synthesized rehearsal. The section "What this run does not show" lists its limits.

## Setup

| Item | Evidence |
|---|---|
| Build | `master` at `4d62cf098bed272b1015ffd4f793616482d92879`: the holdback ([#683](https://github.com/Codeseys-Labs/audio-graph/pull/683)), the kit ([#676](https://github.com/Codeseys-Labs/audio-graph/pull/676)) and the coverage rule ([#681](https://github.com/Codeseys-Labs/audio-graph/pull/681)). A new Windows release build with `cloud,wdio-e2e`. Nothing was patched by hand. `master`'s own CI was green on this commit before the graded run started. |
| Kit | Extracted from the runbook at that commit. The six extracted files had the same SHA-256 before and after both runs (`run.sh` `c3f175c3…`, `audio.py` `b5a0d4a4…`, `wdio.conf.ts` `f7ea9d80…`, `session.e2e.ts` `92254f7b…`, `logscan.ts` `89b7c83d…`, `summarize.ts` `cd99591f…`). Offline kit tests 248 of 248, fixture tests 12 of 12. |
| Fixture | The same audio as the [Goal 3 rehearsal](real-session-run-2026-12-05-goal3-fixture.md): SHA-256 `df8f2da22899283d200f2b174033c36cf2abdfb76f3973666dbc47c958525fc8`, 2,040 s, 136 slots, and for each voice 6 commitments before the rename, 4 after it on the first connection and 6 after the reconnect. |
| Providers and source | Deepgram streaming → OpenRouter. A second virtual output device that is not the system default; the default was not changed, lowered or muted, and the kit's monitor confirms it. |
| Dry run | An 11-minute `reconnect-smoke` run on the same fixture came first, because nothing in the new kit had met the real app. It is not graded (its check c is `not_testable` by design). It met its four conditions: the player advanced, both exits passed, check `i` passed, no error. Every other check passed too. |
| Graded run | 17:44:30 to 18:13:04 UTC. Capture 1,518.067 s. First row after 1,535 ms. Forced reconnect 736.449 s after Start: one drop, one reconnect attempt, first replacement final 9,697 ms later. One start, no retry. |

## Nine checks

| Check | Verdict | Numbers |
|---|---|---|
| a. Transcript and save | pass | 278 segments live and 278 saved; 25.3 minutes covered; no backward start in any sample. |
| b. Diarization | pass | Three display labels with 52.6 %, 21.4 % and 26.0 % of the speech time: the two confirmed names and one anonymous label. The anonymous one is the second voice after the drop; the kit links one speaker only. |
| c. Speaker identification | pass | Both renames confirmed (996 and 1,212 ms). 197 active notes, 38 and 32 references showing the confirmed names, no prohibited label, the same display after reload. Corpus qualified: 6 commitments before and 10 after the rename for each voice. |
| d. Notes | pass | 197 notes at sequence 225; kept growing. |
| e. Knowledge graph | pass | 294 nodes and 287 links live; 501 and 704 saved; no missing sample. |
| f. Stop | pass | Ready after 354 ms; last segment saved. |
| g. Reload | pass | Complete session row with duration in both launches; the four views loaded with no notice after Stop and after relaunch; saved counts equal; both exits pass. |
| h. Errors and reconnect | pass | Both lanes idle 120 s after Stop; no ERROR line, error notification or refused final; the forced reconnect accepted and observed once. |
| i. Reconnect interface | pass | See below. |

The coverage step qualified the corpus by itself this time: the clock fit over 98 matched slots has slope 0.967801 and a largest residual of 2.310 s, and every boundary lies inside its commitment-free band with the required margin. The saved transcript holds 278 first-final spans, and **45 of them arrived before a span that precedes them in speech order** (46 in the measurement run, 45 in the Goal 3 rehearsal). So the condition that used to cause stale work was present.

## The close (#662)

| Launch | Close request to `shutdown.begin` | `shutdown.begin` to `shutdown.exit` | Close request to process gone | Who ended it |
|---|---:|---:|---:|---|
| Capture launch | 7 ms | 195 ms | 226 ms | the app |
| Fresh launch | 8 ms | 382 ms | 413 ms | the app |

In both launches each exit step logged exactly one `done` (analytics before exit, capture, status, transcript producers, the three writers, the autosave join, the graph save, session finalization, the card summary, analytics), followed by `shutdown.exit`. No step was `timeout`, `late`, `late_done`, `failed` or absent; no unknown exit code; no transcript row left unwritten; exit code 0. The dry run's two closes took 421 ms and 97 ms.

This is the first real use of the exit path that [#669](https://github.com/Codeseys-Labs/audio-graph/pull/669) and [#680](https://github.com/Codeseys-Labs/audio-graph/pull/680) introduced. It shows that path working on four real closes. It does not explain the close of 2026-12-05 that did not end within 30 s: that run kept no close evidence, and its cause was not found.

## Stale work (#665)

| Lane | Jobs started | Repair jobs | Stale discards | Share repeated | Before the holdback | Goal 3 rehearsal |
|---|---:|---:|---:|---:|---:|---:|
| Notes | 228 | 0 | 0 | 0 % | 43 of 249, 17.3 % | about 15 % |
| Graph | 232 | 0 | 0 | 0 % | 22 of 266, 8.3 % | about 6 % |

Neither log holds a stale-discard line of any lane, phase, code or level. Insertion discards went from 65 to 0. The panel's test was a fall of at least 80 % (13 or fewer); the run would have counted as a failure above 16. Reopening found no invalid patch, and both lanes ended idle with all 278 finals covered.

**What the holdback costs.** Each accepted patch logs how long ago its newest covered final arrived. That time includes the four-second holdback, any wait behind a running job, and the generation itself.

| Lane | Patches | Minimum | Median | 90th percentile | Maximum |
|---|---:|---:|---:|---:|---:|
| Notes | 225 | 4,290 ms | 7,281 ms | 9,920 ms | 12,434 ms |
| Graph | 232 | 1,957 ms | 5,739 ms | 8,432 ms | 13,870 ms |

During capture no patch was younger than 4,000 ms (0 of 224 Notes lines, 0 of 231 Graph lines), so the holdback was never off. The one Graph value below 4,000 ms is the patch written after Stop, which does not wait by design. The covered count never fell on either lane.

**Waking up without new speech.** The lanes must cover held-back finals when results pause, without waiting for the next one. Two pauses were examined. The first is a quiet stretch of the fixture around minute 8: 11.1 s between two final results, not the full minute the schedule suggests. The second, 11.8 s around minute 12, is the outage of the forced reconnect itself. In both, each lane accepted a patch that covers the last final before the pause, 6.5 s and 9.8 s (Notes) and 5.2 s and 8.4 s (Graph) after that final arrived, and before the next one came.

None of these lines appeared in either launch: `projection_stop.waiting_for_transcript_tail`, `projection_stop.transcript_tail_unconfirmed`, `capture_stop.transcript_tail_unconfirmed`, `projection_capture.coverage_unverified`, `projection_observation.clock_spawn_failed`, `projection_dispatch.stopped`. The kit's own scan counts only the third; the others come from one more count-only scan of the two app logs by the operator. The Stop race recorded as item 1 of [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684) was not observed: both lanes got their job after Stop and ended idle with 278 finals covered.

The live log had 6 WARN and 0 ERROR lines: 3 Notes generation failures (two before the drop, one after), which the lane retried, so no failed attempt remained at the end; 1 credential-store warning; 1 for the reconnect; and 1 command warning the kit does not classify. The relaunch had 2 WARN and 0 ERROR. Apart from that, 5 accepted Notes patches and 9 accepted Graph patches needed a repair pass inside their own job because the model's first answer did not fit the schema. That is not stale work and it was there before this goal.

## The reconnect interface (#666, check i)

| Step | Result |
|---|---|
| Rename before the reconnect | done |
| Notice and transcript marker | both seen 10,501 ms after the forced reconnect (the first final on the new connection came after 9,697 ms); one marker |
| Link a new speaker to the confirmed name | done; the tracked row from after the drop present and named; Undo offered and focused; a named row from before the marker kept its name |
| Undo | the control gone, the speaker card back (2 to 3 cards), focus on the card; the tracked row present and no longer named |
| Link again | done; the tracked row present and named |
| Fresh launch | one marker in the review view, 77 named rows after it, the same text as before the relaunch, no notice |

**Speech from after the drop showed the confirmed name after the re-link**: the tracked row went from named to not named with Undo and back to named with the second link, and the reopened session shows 77 named rows after the marker. In the dry run the notice came after 3,266 ms and 40 rows after the marker were named.

The link, the Undo and the second link were all made within about 1.2 s of the notice, when one row from after the drop existed for that speaker. So no Notes job had yet covered that speaker under its anonymous label, and no note showed that label at Stop + 120 s or after reload (0 and 0). The number is reported, not graded, and here it says nothing about whether notes follow a later link: that is [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257), and this run did not exercise it.

## Reopening

| View | After Stop | After relaunch |
|---|---|---|
| Transcript | loaded, no notice, 540 ms | loaded, no notice, 536 ms |
| Notes | loaded, no notice, 1,577 ms | loaded, no notice, 1,594 ms |
| Graph | loaded, no notice, 2,136 ms | loaded, no notice, 1,590 ms |
| Timeline | loaded, no notice, 536 ms | loaded, no notice, 535 ms |

Saved segments, notes, graph nodes and graph links are equal at both reads (278 segments; 501 nodes and 704 links in the graph view). No `behind_transcript` notice.

## What this run does not show

- **One run.** Zero stale discards in one 25-minute rehearsal is a measurement, not a bound. A final that arrives more than four seconds late can still make a patch stale when it lands inside the basis of a job that is running: that patch is discarded and a repair job follows. If the job has already finished, the next ordinary job takes the late final in and nothing is discarded. No final did the first here, and the largest gap in the measurement run was 3,026 ms.
- **Synthesized speech.** Two synthesized voices read a fixed dialogue. The run says nothing about natural conversation or diarization in general. The podcast was not run on this build.
- **No long silence.** The wake-up without new speech is shown across gaps of about 11 s, not across a minute.
- **One tracked row, one linked speaker.** Check `i` followed one row from after the drop through link, Undo and re-link, all within about 1.2 s, and counted the named rows after the marker in the reopened session. It did not check every row, it linked one of the two voices, and it did not test a link made late in a session.
- **No questions.** The dialogue contains no question, so no question notification of any kind was produced. The rule that such a notification never uses an old label passed without being exercised, as in the Goal 3 rehearsal.
- **In-page clicks.** The kit clicks the speaker interface from inside the page. The run shows those steps work in the real app on this platform; other platforms were not run.
- **The player clock.** The player advanced 0.9684 fixture seconds per second of playing. The cause is still not known ([#663](https://github.com/Codeseys-Labs/audio-graph/issues/663)); the coverage step fits the clock instead of assuming it.
- **Seen and not investigated.** The session row counts four speakers where the transcript view shows three labels, which fits four clusters of which two share a name after the link. A query for the active speaker clusters in the fresh launch returned a result the kit could not classify, as in earlier runs; the persisted names were still shown. Each launch creates a session of its own: the relaunch left a second session with no segments and an empty transcript file, marked complete (compare [#234](https://github.com/Codeseys-Labs/audio-graph/issues/234)).

## Regrade

A reviewer from a different lab than the operator regraded the run from its saved evidence with its own scripts, computing first and reading the operator's numbers afterwards. **Every verdict and every number it could recompute was reproduced**: the nine verdicts, the counts of segments, notes and graph, the fixture's clock fit and commitment counts, the 45 out-of-order arrivals, both closes, the job counts with 0 repairs and 0 stale discards, and the steps of check `i`.

One limit applies to the regrade. The app writes its logs outside the run's data root, beside its settings, where a regrade may not read. So the numbers that exist only in the logs (the WARN and ERROR counts, the exit step codes, the six lines listed above) rest on the kit's scan and on the operator's count-only scan, not on a second reading. The regrade checked the important ones another way, from the saved projection and transcript data: no job before Stop was dispatched less than 4,000 ms after its newest final (the smallest age was 4,001 ms on both lanes), the covered count never fell, and the job ledgers hold 460 started jobs, 457 completed and 3 failed.

The regrade is also the source of four statements above: check `i` rests on one tracked row and three steps made within about 1.2 s; the second pause is the reconnect outage; 14 accepted patches needed a schema repair pass inside their job; and the kit's scan files the 3 generation failures under an unknown kind, because its pattern does not match the line the app writes. The kit items are recorded on [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663).

## Isolation and what is kept

The run used its own data root. The real data root was unchanged. No settings or credential file was opened by the kit or the operator. The summary redacted no string. No app, player or driver process was left running, and the checkout was clean afterwards.

The run folder and the kit folder stay on the test machine until this report has merged, then they are removed. The audio, its timing data and all run data are never committed.
