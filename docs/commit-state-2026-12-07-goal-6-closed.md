# Goal 6 closed, 2026-12-07 UTC

[Goal 6](https://github.com/Codeseys-Labs/audio-graph/issues/748) was: what the Goal 5 runs found is fixed or decided, and a real run shows a renamed speaker in the saved graph for a reason, not by chance. It is met, with the limits stated below. The snapshot before it is [Goal 5 closed](commit-state-2026-12-06-goal-5-closed.md). Two panels of four models from four labs each made the decisions: the two designs ([`docs/reviews/2026-12-06-panel-goal-6-designs.md`](reviews/2026-12-06-panel-goal-6-designs.md)) and the route by which a real run gets its keys ([`docs/reviews/2026-12-07-panel-real-provider-runs-under-profile-isolation.md`](reviews/2026-12-07-panel-real-provider-runs-under-profile-isolation.md)).

## What was done

| Item | Result | Where |
|---|---|---|
| D0. A panel decides the two open designs | Done. A rename reaches the saved graph when the graph is read, not by a correction patch: a `person` node is tied to its speaker when the Graph patch is accepted, and the name is resolved by the rule Notes use. Stop retries a failed last job once per lane inside its 60 s. One scope proposal was not adopted and is filed. | [#751](https://github.com/Codeseys-Labs/audio-graph/pull/751) `74d5c58d`, [#750](https://github.com/Codeseys-Labs/audio-graph/issues/750) |
| G1. The saved graph follows a rename, a late link, an Undo and a split without a model call | Done in two pull requests. Write side: an upsert with a speaker goes to that speaker's node and never takes a node over by name, and a model merge of two nodes tied to different speakers is not applied. Read side: one rule in Rust resolves the name and shows linked speakers as one node; the stored-session review, the export, the live view and the pane after Stop read through it. Nothing stored changes, and a session saved before the change opens as it did. | [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735), [#765](https://github.com/Codeseys-Labs/audio-graph/pull/765) `b1cbf421`, [#767](https://github.com/Codeseys-Labs/audio-graph/pull/767) `dbdbb4e4` |
| G2. Stop retries a failed last job once | Done as decided: one job per lane for a basis that has already failed, only for causes a second attempt can change, only with 15 s of the pass left, counted against the three attempts, every retry logged. | [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679), [#763](https://github.com/Codeseys-Labs/audio-graph/pull/763) `f19d2552` |
| B1. The blocking chat command does not hold the lifecycle lock while the model runs | Done. It releases the lock for the model call and takes it again to record usage and history; a reply that arrives after the session changed is rejected. | [#723](https://github.com/Codeseys-Labs/audio-graph/issues/723), [#757](https://github.com/Codeseys-Labs/audio-graph/pull/757) `73de24db` |
| S1. Two closed-code gaps | Done. The six speaker commands return closed codes, and the export's log line carries no session id. A speaker write whose outcome is not known has its own code. | [#736](https://github.com/Codeseys-Labs/audio-graph/issues/736), [#761](https://github.com/Codeseys-Labs/audio-graph/pull/761) `06f726b3` |
| S2. The logging module's own lines | Done. Its errors are closed codes, its lines carry no path, and two archives made in one second are both kept. | [#728](https://github.com/Codeseys-Labs/audio-graph/issues/728), [#754](https://github.com/Codeseys-Labs/audio-graph/pull/754) `87c51e37` |
| S3. Selecting the just-stopped session's row | Done. It no longer loads the session over its ready view. A "Saved version" control on that row shows the session as saved. | [#737](https://github.com/Codeseys-Labs/audio-graph/issues/737), [#753](https://github.com/Codeseys-Labs/audio-graph/pull/753) `5dd15c77` |
| K1. The kit | Done. Check c's saved-graph condition is graded per renamed speaker over every sample after the rename and the relaunch, with a closed reason when it fails and `not_testable` when the graph never had a node tied to that speaker. The scan knows this goal's log lines. The five regrade items of Goal 5 are in. | [#768](https://github.com/Codeseys-Labs/audio-graph/pull/768) `7f001f9e` |
| V1. One real run | Done on the first of the two graded runs the goal allowed, after its one repair pull request. See the next section. | [report](ops/real-session-run-2026-12-07-goal6-podcast.md), [#772](https://github.com/Codeseys-Labs/audio-graph/issues/772), [#775](https://github.com/Codeseys-Labs/audio-graph/pull/775) `0db1942c` |
| V2. The report, after a regrade of check c by a different lab | Done. | [report](ops/real-session-run-2026-12-07-goal6-podcast.md#regrade) |

## The proof run

Twenty-five minutes of the runbook's two-speaker podcast, with both speakers renamed at minute 8, a forced provider reconnect at minute 12 and the returning speaker linked to the confirmed name two minutes later, on `master` at `0db1942c`, through the real provider route, in the kit's isolated profile. [Its report](ops/real-session-run-2026-12-07-goal6-podcast.md) has the numbers; in short:

| Question | Answer |
|---|---|
| The nine checks | a, b, d, e, f, g, h and i pass. c is `not_testable` through its Notes part only: this podcast has no commitments to check. Nothing fails. |
| The saved graph after a rename | For each of the two renamed speakers, one tied node showed the confirmed name in all 40 samples after the rename and after the relaunch. No node or edge stayed under the old label. |
| For a reason | The name was read 1.5 s after each rename, with no write to that node in between; for one speaker the graph took no patch at all. The model wrote the names into the stored nodes later, 1 and 40 patches after the read had shown them. |
| Isolation | Four launches in an isolated profile with the read-only install mode. The real folders were unchanged and the profile's credential folder stayed empty. |
| Close request to last log line | 292 ms after the capture, 133 ms after the relaunch; the app ended itself; every exit step `done` |
| Tokens | 10.18 million for both lanes in 25 minutes, against 10.34 million in Goal 5. This goal changed no prompt. |
| Failed jobs | 4 of 751, each with a closed cause. None from the provider. |
| After Stop | Both lanes covered the whole transcript, so the Stop retry did not run. |
| The late link | 20 notes showed the anonymous label at the link; 0 thirty seconds later, at Stop + 120 s and after a relaunch. |

**One graded run.** The first smoke run, on `7f001f9e`, ended after 73 s: an end-to-end build no longer starts outside an isolated profile, and an isolated profile had no route to the provider settings and keys. The next section says how that was repaired. The dry run and the graded run then passed on `0db1942c`, and the second graded run was not used.

**The regrade.** A reviewer from a different lab than the operator regraded check c from the run's own folder with its own scripts, and reproduced every verdict and every number it recomputed. It added the direct evidence for "for a reason": from the run's accepted patches, the model first wrote a confirmed name into the three tied nodes that carry one at patches 121, 160 and 229, each after a read had already shown that name (at patches 120, 120 and 227). It also established which voice the late link joined, and that this one link is the whole difference between the 5 tied nodes the file holds and the 4 the read shows. It found no defect of the app or the kit. The checks other than c were not regraded; the build, the preflight and the dry run rest on the operator's report.

**What it does not show.** It is one conversation on one machine and one provider route, graded once. The case it had is a rename of a speaker whose node was already tied. It had no split, no person written under a name before a speaker carried it, no refused merge of tied nodes and no read without the speaker history; the Undo of the link fell between two samples. The saved node count never fell, so the allowance for the fold of linked speakers was not exercised. No lane was behind at Stop, so the Stop retry has only its offline tests behind it. Every launch started, so the read-only mode's refusals have only theirs. Check c's Notes part still rests on the rehearsal fixture, on an earlier build.

## How a real run gets its keys now

Since [#755](https://github.com/Codeseys-Labs/audio-graph/pull/755) an end-to-end build runs only in an isolated profile, which has neither the provider settings nor the saved keys. The first smoke run of this goal ended after 73 s for that reason ([#772](https://github.com/Codeseys-Labs/audio-graph/issues/772)). The repair was this goal's one repair pull request, [#775](https://github.com/Codeseys-Labs/audio-graph/pull/775) `0db1942c`.

- **The app has a read-only install mode.** With `AUDIOGRAPH_E2E_READ_INSTALL=read-only`, in an end-to-end build with a profile and never under CI, the app reads the install's canonical settings file and the saved keys from the OS keychain. It writes neither: every credential and settings write is refused. Nothing is copied into the profile.
- **Only the kit turns it on.** `run.sh` gives each run its own profile, sets the switch, and requires the real folders unchanged after the run. Nobody sets the switch by hand.
- **What the mode refuses.** AWS with the default credential chain or a named profile, Gemini through Vertex AI, a profile that already holds a settings file, and a saved key for an endpoint the caller chose. An independent review and CodeRabbit found the first three before any process ran with the switch.
- **What the owner may have to do.** A key that lives only in the legacy file reads as missing, and the smoke step says so before a graded run. The remedy is to save it once in the desktop app's Settings, which works when the desktop app saves to the keychain. If the install selects AWS with credentials that belong to the machine, startup stops with a closed code and the remedy is access keys or another provider in Settings.

[`docs/STORAGE.md`](STORAGE.md) has the rules and the closed codes; the [runbook](ops/real-session-runbook.md) has the troubleshooting list.

## Found on the way, and open

| Issue | What |
|---|---|
| [#774](https://github.com/Codeseys-Labs/audio-graph/issues/774) | New. A saved provider key follows an endpoint its caller or a settings file chose: the exact-origin check has no call site. The read-only mode closes its own routes; the general fix is open. Two notes on the issue: settings hydration picks a saved key by a match that does not authorize, and with AWS access keys the SDK may still read the machine's AWS configuration for settings other than credentials. |
| [#750](https://github.com/Codeseys-Labs/audio-graph/issues/750) | New, from the panel. Check a Graph draft's edge endpoints before it is applied, so a missing endpoint goes to the repair call. |
| [#758](https://github.com/Codeseys-Labs/audio-graph/issues/758) | New, from the review of B1. A late usage write can bring back the usage file of a permanently deleted session. |
| [#762](https://github.com/Codeseys-Labs/audio-graph/issues/762) | New, from the review of S1. Session ids in the historical-read log lines, bare-string errors inside the identity layer, one interpolated logging warning. |
| [#764](https://github.com/Codeseys-Labs/audio-graph/issues/764) | New, from the review of S1. After a speaker edit whose write outcome is unknown, the live view and the saved file can differ. |
| [#766](https://github.com/Codeseys-Labs/audio-graph/issues/766) | New, from the review of G1. A split replacement that lands under another id is not recorded for the rest of its patch. |
| [#663](https://github.com/Codeseys-Labs/audio-graph/issues/663) | The five regrade items are done. Open: the early player exit and the player that runs about 3 % slow. |
| [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613), [#516](https://github.com/Codeseys-Labs/audio-graph/issues/516), [#534](https://github.com/Codeseys-Labs/audio-graph/issues/534), [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257), [#618](https://github.com/Codeseys-Labs/audio-graph/issues/618), [#674](https://github.com/Codeseys-Labs/audio-graph/issues/674), [#678](https://github.com/Codeseys-Labs/audio-graph/issues/678), [#673](https://github.com/Codeseys-Labs/audio-graph/issues/673), [#672](https://github.com/Codeseys-Labs/audio-graph/issues/672), [#660](https://github.com/Codeseys-Labs/audio-graph/issues/660), [#684](https://github.com/Codeseys-Labs/audio-graph/issues/684), [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639) | Out of scope and unchanged. |
| [#640](https://github.com/Codeseys-Labs/audio-graph/issues/640) | The two quarantine folders may be deleted from 2026-12-13, not before. |

Known and not filed, because no run has shown them to matter:

- **The live graph view asks for the whole graph.** It reads a new patch at once and speaker revisions at most twice a second per mounted view. Publishing the resolved graph from Rust only when it changes was not built.
- **The live read waits for the session lifecycle lock,** so the view does not refresh during Stop's final pass.
- **A person written under a name before a speaker carried it stays its own node** beside the speaker's. The fold joins nodes tied to linked speakers, not nodes that share a name. The kit counts these.
- **The legacy graph export is unchanged.**
- **The Undo control covers links only.** A rename is undone by renaming again.
- **A write admitted before the Stop deadline that lands after it** leaves the lane `deadline_exceeded` or `covered` depending on which is seen first, for the first job as for the retry.
- **Another process can fail a run's isolation check.** The kit compares the real folders before and after a run. The desktop app or another agent's run changing them in that time reads as a failure of the run.

Dated decisions still ahead: ADR-0056's freeze check fails from 2027-02-01 unless a decision is recorded; ADR-0055's layout is frozen on 2027-03-01 if nothing reopens it.

## The test kit after this goal

- **Every run has its own profile and reads the install read-only.** `run.json` records whether the real folders are unchanged, which group changed if not, whether the profile's credential folder is empty, and the app's closed startup code when a launch fails. `summary.json` carries the verdict as `isolation`.
- **Two new stop reasons before playback.** `providers_not_ready`: the route still reads as not configured after the app's startup probe settled. `provider_probe_timeout`: the probe did not settle within 30 s, which says nothing about keys.
- **Check c by renamed speaker.** For each verified rename the kit reports the speaker's node, its name and its edges at every sample, and the nodes still under the old label. It reads the saved graph right before and right after each rename, so a run can say whether the name came from the read or from a model write.
- **Check e allows a fall of the saved node count** that the fold of linked speakers accounts for.
- **Offline tests.** 378 kit tests in 12 files and 26 fixture tests, none needing an audio device. CI no longer runs them on every pull request, as it did at the end of Goal 5. It runs them on a Windows runner every night, and when a change touches the runbook, the kit's scripts and fixtures, the Rust source, the front-end files the driver reads, or the package files. A draft pull request skips them.
- **Nothing is kept for long.** Run and kit folders live under the temporary directory until the run's report has merged, then they are removed.

## Review record

Every change went through a pull request, a rebase onto `master`, and a squash merge, with at most two review rounds. CodeRabbit reviewed first where its rate limit allowed; Greptile was out of review credits for this goal; later rounds went to a delegated reviewer from a different lab than the author. What a review found that was already true on `master` was filed and did not hold the pull request (#758, #762, #764, #766). The repair for the real run was built by two labs in parallel from one contract, and read by a third before any process ran with the switch, because no test can turn the mode on. The run was operated by one lab and check c was regraded by a lab that was not the operator's. After every merge that touched Rust, `master`'s own CI was read.

## How to resume

There is no open goal. The decision this goal left for someone to make is [#774](https://github.com/Codeseys-Labs/audio-graph/issues/774): bind every saved key to its provider's destination, in every build and not only in the read-only mode. [#764](https://github.com/Codeseys-Labs/audio-graph/issues/764) and [#750](https://github.com/Codeseys-Labs/audio-graph/issues/750) are the next two by what a user would notice. The Stop retry and the read-only mode's refusals wait for a real run that needs them. A new run of work should open its own tracking issue with exit criteria, as #605, #632, #646, #667, #686 and #748 did.
