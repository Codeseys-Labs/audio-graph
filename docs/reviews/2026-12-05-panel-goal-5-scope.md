# Panel decision: what Goal 5 is (2026-12-05)

| | |
|---|---|
| Date | 2026-12-05 |
| Tracking issue | [#686](https://github.com/Codeseys-Labs/audio-graph/issues/686) |
| Code and documents read | `master` at `ee086fb3` |
| Decision that stands | The owner's answer on [#613](https://github.com/Codeseys-Labs/audio-graph/issues/613) (2026-11-29): token use is fine for now, and optimizing it comes later |

"Seat" means one panelist; "lab" means the organisation whose model held the
seat. Four seats from four labs (OpenAI, Anthropic, Google, Moonshot AI) each
read the repository and the issues and answered alone, without seeing another
answer. The owner's standing instruction is that the choice of the next goal
is not sent to the owner: a panel decides and the record says why.

## The question

Goal 4 ([#667](https://github.com/Codeseys-Labs/audio-graph/issues/667))
closed on 2026-12-05. About 300 issues are open, 5 labelled `priority:p0` and
32 `priority:p1`. Two items were already started because they protect what
Goal 4 built: item 1 of
[#684](https://github.com/Codeseys-Labs/audio-graph/issues/684) and
[#682](https://github.com/Codeseys-Labs/audio-graph/issues/682). What should
the rest of the next bounded goal be: about one day of work, four to seven
pull requests, one or two real runs?

Five candidates were put to the seats, who could also propose another:

- **A.** Run the real two-speaker podcast, with a forced reconnect, on today's
  build. The holdback, the re-link interface and the new exit path were proven
  only on synthesized speech.
- **B.** Cut the LLM token use of Notes and Graph (#613).
- **C.** Make notes and graph follow a speaker correction or a late re-link
  (#257, #618).
- **D.** Finish Goal 4's residuals (#674, #678, #673, #679, #672, #663).
- **E.** Take the oldest urgent items (#218, #234, #235, #231, #516, #528).

## What all four seats chose

Every seat put **A** at the centre: a 25-minute run of the pinned podcast
with one forced reconnect, on `master`, graded by the runbook's checks, with
the Notes part of check c allowed to stay `not_testable` on this audio (two
readers found no commitments in it on 2026-12-05). Their reason is the same
sentence in Goal 4's own closing document: the podcast was not run on that
build.

No seat chose C, D or E as the goal. Three of four said token use should be
**recorded** by this run and not acted on.

## Where the seats differed

| Question | Seats | Decision |
|---|---|---|
| Fix anything before the run? | Two seats: yes, the stopped-session coverage notice (#679 part 1), because a failed final job otherwise fails check g while the app shows nothing. Two seats: run first, repair after. | **Yes.** #679 part 1 is small, has a written test, and makes the run's verdict honest. |
| Closed causes for failed jobs (#614 items 1 and 2)? | Two seats: yes. | **Yes.** Without them a failure in the run cannot be classified, which is what happened on 2026-12-05. |
| Make the run checkable from its own evidence (logs under the run's data root, the kit's scan and a read-only inspection)? | One seat, from the gap Goal 4's regrade reported. | **Yes.** Goal 4's regrade could not re-read the app's logs. A proof that a second party cannot check is weaker than it looks. |
| One bounded retry of the final job at Stop (#679, "a separate decision")? | One seat for, one against, two silent. | **No.** It changes the one-attempt policy of Stop and needs its own design. It stays on #679. |
| A test that notes follow a late re-link (#257)? | One seat for; one seat said the anchored note references of ADR-0057 already do it. | **Measure, do not build.** The run makes its re-link late, after notes carry the anonymous label, and reports how many notes still show it. A number above zero is a finding. |
| Cut token use by half inside this goal? | One seat. | **No.** The owner's answer on #613 stands. The run records tokens per lane, which a later goal needs as its baseline. |

## The goal

**A long real conversation with a dropped connection in the middle comes out
right on today's build, and a second party can check the run from its own
evidence.**

The exit criteria are on #686. In short: the two started items; the stopped
session shows its coverage gap; failed jobs carry a closed cause, token use is
logged per lane and an isolated run keeps its own logs; the kit reads all of
that and can make the re-link late; one podcast run with a forced reconnect;
a regrade by another lab and the report.

## What the orchestrator checked after the panel

- The owner's answer on #613, quoted by two seats: read, as quoted.
- #679: its body specifies the fix, the test and the control, and names the
  retry as a separate decision: read.
- #614: its first two items and its comment of 2026-12-05 ask for the closed
  causes: read.
- #636: its last comment records that an isolated run's logs are written in
  the real logs folder: read.

## What the seats reported about labels (not re-checked)

These are the seats' readings of issue bodies. They were not verified again
and no label was changed.

- #218 (`p0`) is blocked by the open #196.
- #209, #210 and #521 (`p0`) are credential v2 work paused until 2027-02-01 by
  ADR-0056; #210 also needs machines that are not available.
- What is left of #517 (`p0`) needs live AWS credentials.
- #516 (`p1`) concerns two realtime providers that are deferred and not
  reachable through the normal command gate.
- #231 (`p1`): a later measurement of replay on open is about 2.6 s, against a
  budget of 2 s and the 5.3 s in the title.
- #234 (`p1`) is real and repairs user data; its counts come from an old
  developer data folder. It deserves its own goal.
- #235 (`p1`) still holds: the default features exclude diarization and the
  release workflow passes none.

## What would make this decision wrong

- The podcast may not exercise a late re-link well: it is an interview, and
  its notes may rarely name a speaker by label. Then the number the run
  reports for notes after the late link says little, and a rehearsal run is
  needed for that question.
- If the run shows token use near a provider limit, or a product failure
  larger than one repair pull request, the goal closes at the measurement and
  the finding becomes the next goal.

## Not decided here

Token reduction (#613), the Stop retry (#679), notes and graph following a
correction (#257), the replay rewrite (#231), index repair (#234), release
diarization (#235) and credential v2 are not part of this goal and were not
ranked against each other.
