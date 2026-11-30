# Commit state, 2026-11-29: goal 2 closed

The run tracked on [#632](https://github.com/Codeseys-Labs/audio-graph/issues/632) has stopped. This is its closing snapshot: what was asked, what landed, what did not, and what the next session needs to know. The run before it is in [`commit-state-2026-11-29-bounded-goal-closed.md`](commit-state-2026-11-29-bounded-goal-closed.md). The next goal is tracked on [#646](https://github.com/Codeseys-Labs/audio-graph/issues/646).

## Outcome

The goal had two halves. The second was met. The first was not.

| Half | Asked | Result |
|---|---|---|
| The real session | A long two-speaker session on `master` passes all eight checks of the real-session runbook | **Not met: 5 of 8.** Check g passes for the first time. Check c fails for the parked #257. Checks e and h fail for reasons the run itself uncovered (#644, and the provider reconnect of #643) |
| The decisions | The five decisions left with the owner when #605 closed are settled by a panel of models, recorded, and acted on | **Met.** Recorded in [`reviews/2026-11-29-panel-storage-and-credential-decisions.md`](reviews/2026-11-29-panel-storage-and-credential-decisions.md), ADR-0055 and ADR-0056 |

### Item by item

| Item | Result |
|---|---|
| R1. #629, the Transcript lens of a just-stopped long session | Fixed in #633 and confirmed once in the long run |
| R2. #630, the kit and sessions over 200 segments | Fixed in the pull request that carries this document; one press mounted all 397 rows |
| R3. #257, a rename reaching notes written before it | **Parked.** #635 was closed without merging after two reviews. See "What was learned" |
| R4. One long real session passes 8 of 8 | **Not met: 5 of 8.** Report: [`ops/real-session-run-2026-11-29-goal2.md`](ops/real-session-run-2026-11-29-goal2.md) |
| S1. Storage map | [`research/2026-11-29-storage-map.md`](research/2026-11-29-storage-map.md) |
| S2. Decision record | Merged in #642 |
| S3. The quarantine decision acted on | Checks run and recorded; stray folders moved; the Linux install's data root retired. The deletion itself is dated 2026-12-13 on #640 |
| S4. Windows keychain failure codes | Merged in #641; #541 closed |
| S5. The other decisions end as issues | #639 with #636, #637, #638; decisions recorded on #521, #416, #546 and #598 |
| M1. `master`'s own CI | Green on `6357c530`, every job, optional-feature jobs included |
| T1. Tracking | This document, #632, #646 |

## The real session: three runs

| Check | Baseline, 2026-11-28 | Final of #605, 2026-11-29 | This goal's run (`6357c530`) |
|---|---|---|---|
| a. Live transcript, saved | Pass | Pass | Pass |
| b. Diarization | Pass | Pass | Pass |
| c. Speaker identification | Fail | Fail (#257) | Fail (#257 only; every other part of c passes) |
| d. Notes | Pass | Pass | Pass |
| e. Knowledge graph | Pass | Pass | **Fail** (#644): one of 67 graph reads returned an untyped error; no count fell |
| f. Stop | Pass | Pass | Pass |
| g. Reload | Fail | Fail (#629, #630) | **Pass** |
| h. No crash, error toast or stuck state | Fail | Pass | **Fail**: one `ERROR` log line, the send failure at a provider reconnect |
| Passing | 5 | 6 | 5 |

The count went down, and the app is not worse. This run had a provider connection drop 11.6 minutes in, the first in any of the three runs, and that is what uncovered #643: after the reconnect the transcript's time stamps restart at zero, one final segment is refused and missing from the saved transcript, and 78 projection jobs fail to apply. None of the eight checks measures that damage; the run found it by reading its own counts. It is the most important result of this goal's real-session half.

## What was decided

Ten seats from six model labs answered alone. Two tallies summarised them, two challenges attacked the tallies, and the orchestrator made the final calls. Both challenges overturned parts of their tally.

| | Decision | Lives on |
|---|---|---|
| The test-file quarantines | Delete both on or after 2026-12-13, after checks that open no quarantined file. All checks pass today with nothing unattributed | #640 |
| The on-disk layout | Not restructured now. "Migrate or freeze" is decided before the first non-rc release; seven preparation pull requests come first; the question closes as frozen on 2027-03-01 if nothing reopens it | ADR-0055, #639 |
| Credential v2 | Paused. A CI check freezes it and fails from 2027-02-01 unless a recorded decision says resume or remove; the default is remove | ADR-0056, #521 |
| Windows keychain failure codes | A copy of the keychain store crate in the repository, one line changed, four codes mapped | #641 (merged) |
| The open decision on #598 | Undo the `superseded` mark after a keychain write that is known to be refused; never when the outcome is unknown | #598 |

## What landed

| Pull request | What | Review |
|---|---|---|
| #633 `fdf9890a` | Keep the lens tabs mounted while a session loads (#629) | CodeRabbit: nothing to change |
| #634 `77d87113` | Accept RUSTSEC-2026-0620 for the gated SurrealDB adapter. The advisory was published on 2026-11-29 and failed `cargo audit` on every pull request; no checked-in build compiles the affected crate | Delegated Codex review: three wording findings, all fixed |
| #641 `6357c530` | Name Windows Credential Manager failures (#541), with a vendored copy of the store crate and two guards | CodeRabbit, one thread resolved; orchestrator's byte comparison with the published crate |
| #642 `5e121938` | The decision record, ADR-0055, ADR-0056, the storage map and the credential digest | Delegated Codex review: seven findings, all fixed |
| The pull request carrying this document | The #630 kit fix, the run report, this snapshot | See the pull request |

Closed without merging: #635 (#257).

## Found and left open

| Issue | What | Priority |
|---|---|---|
| #643 | A provider reconnect restarts the transcript timeline at zero; a final is refused; projections fail on a stale basis | 1 |
| #636 | Tests and end-to-end runs can touch the real settings and credential folders | 1 |
| #637 | The session index drops the oldest row past 100 sessions | 1 |
| #638 | Sessions are tied to the data root they were recorded under; delete under a moved root unlinks the content and then fails | 1 |
| #639 | Storage preparation before the first release (ADR-0055) | 1 |
| #644 | A materialized graph read failed once with an untyped code during a live session | 3 |
| #640 | Delete the two test-file quarantines on or after 2026-12-13 | 3 |
| #257 | A rename reaching earlier notes: second design recorded, not scheduled until #646 | |
| #523 | One more test that depends on OS socket timing, seen once on macOS | |

## What was learned

1. **Matching note prose is the wrong way to carry a rename into notes.** #635 tried a read-time overlay over note text. Two independent reviews found ten distinct ways for it to show a wrong or altered text, including one person's statement under another person's name, and each fix added machinery that the next review got around. The design document had forbidden search and replace in note text; it was right. The next attempt marks a speaker reference when the note is written and resolves from the mark (#257).
2. **A panel's tally is not its answer.** Both tallies were overturned in places by the challenge that followed. One had counted two seats as seven; the other proposed keeping the quarantines for ever, a view held by two seats that their own labs contradicted. Counting by lab, not by seat, changed two of the five outcomes.
3. **One panelist reading the code beat nine who assumed.** The 100-row trim of the session index was found by a single seat and changed what the quarantine evidence could be trusted to show.
4. **Reviews caught the orchestrator overstating.** The record first said the quarantined files were proved to be test fixtures; they are attributed by size, date and name, which is evidence and not proof. It also said the decided undo removes a loss "to zero" when it removes it for one of three paths. Both were corrected before merging.
5. **A new advisory can turn every pull request red on any day.** `cargo audit` fails on the advisory database as it is at run time, not as it was when a branch was cut. The fix was a reviewed exception, not a re-run.
6. **The eight checks do not see everything.** They compare saved counts with live counts, and after the reconnect both sides agreed while the timeline was wrong. A check that saved time stamps rise and cover the capture belongs in the kit (part of #646).
7. **A detail about a personal machine reached a public pull request and two issues before a reviewer flagged it.** It was cut and the branch was squashed. Reports now say no more about the test machine than a result needs.

## The test machine

Done on 2026-11-29 from manifests, the session index and file metadata only; nothing was deleted.
- The Windows quarantine's checks pass, and so do the Linux install's. Each quarantine holds its manifest, the scripts used and a file of check results.
- The Linux install's data root, whose 57 sessions were all zero-segment test sessions, was archived into its quarantine and removed.
- Six stray test settings folders were moved, unopened, into the Windows quarantine.
- Two old credential backup files beside the live credential file were not opened, moved or deleted. Their access was narrowed to the owner, and the previous access lists were saved so that can be undone.

## For the owner

Nothing needs a decision. Three things to know:
1. Both quarantines are due for deletion on or after 2026-12-13 (#640). To keep them, say so on that issue.
2. Two credential backup files exist beside the live credential file on the Windows install. No agent has opened them. If keys in them may still be live, rotating those keys is the real fix; deleting a file does not erase it from a solid-state drive.
3. One review bot is rate limited to about one review an hour, and one model provider's quota was exhausted during the panel; both were worked around and are recorded in the decision record.

## How to resume

Read [#646](https://github.com/Codeseys-Labs/audio-graph/issues/646): its State table is the live copy. Its goal is a long real session that includes a provider reconnect and passes all eight checks, plus the three data-safety defects (#636 part 1, #637, #638). Do not reopen #605 or #632.
