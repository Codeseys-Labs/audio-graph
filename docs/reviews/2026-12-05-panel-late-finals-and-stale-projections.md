# Panel decision: late transcript results and discarded projection work (2026-12-05)

| | |
|---|---|
| Date | 2026-12-05 |
| Tracking issue | [#667](https://github.com/Codeseys-Labs/audio-graph/issues/667), item C3 |
| Issue decided | [#665](https://github.com/Codeseys-Labs/audio-graph/issues/665) |
| Code reviewed | `8eaf8388` |
| ADRs that stand unchanged | [ADR-0031](../adr/0031-classify-projection-bases-as-current-append-only-or-revised.md), [ADR-0042](../adr/0042-version-projection-basis-hashes-by-speech-semantics.md) |

"Seat" means one panelist; "lab" means the organisation whose model held the
seat. Three seats from three labs (OpenAI, Anthropic, Google) each read the
code and answered alone, without seeing another answer. The owner's standing
instruction is that open design questions are not sent to the owner: a panel
decides and the record says why.

## The question

A speech provider sometimes delivers a final result that starts earlier than a
final it has already delivered. Pull request #659 made every transcript view
order by speech time. The projection side (the jobs that write Notes and the
Graph) still sees such a result as an insertion inside a transcript prefix
that a job had already covered. The job's patch is then refused as
`stale_basis`, thrown away and generated again. Nothing is lost. In one
25-minute session about 15 % of Notes jobs and 6 % of Graph jobs paid for a
generation twice, and 53 of the session's 65 warnings were this handled case.

## What all three seats found

- **Only unfinished work is lost.** A patch that was already applied is never
  withdrawn, and waiting work is only a basis that is recomputed. The loss is
  the job in flight on a lane whose basis already held the later final.
- **The gate is doing its job.** The classifier returns `Revised` for an
  insertion inside the covered set; the apply path maps that to `stale_basis`;
  the scheduler counts a discard and starts a repair.
- **The cause is not proven.** A second path gives the same code: an interim
  result that the app promoted and that the provider's real final later
  replaced. The log does not say which kind of staleness each discard was, so
  the measured share is a strong correlation, not a per-job proof.
- **Two options are out.** Letting a patch survive an insertion "outside the
  spans it cites" is unsound: many patch operations cite nothing, and a
  generation depends on its whole window. Ordering the basis by arrival is the
  right long-term design and is already ratified in ADR-0042, but it needs a
  new hash version and its activation gates, far more than this round.
- **First step.** Record the kind of staleness with a closed code and stop
  logging a handled discard as a warning.

## Where the seats differed

| Seat | Choice | Cost it accepted |
|---|---|---|
| OpenAI | Keep the gate. When a lane is idle with work to do, wait one fixed 4-second deadline, then start one job on the whole current transcript. | Up to 4 s on each start; late results that arrive after a start still discard. |
| Google | Keep the gate. A final enters a projection basis only once it is 4 s old; the basis stops at the first final that is younger, in speech order. Stop skips the wait. | About 4 s on every projection; a small change to the check made before a prompt is built. |
| Anthropic | Change the gate: an insertion near the tail (at most two results, each no more than 5 s before the newest covered one) is treated like an append. | No delay, but a new rule in the acceptance gate, an ADR amendment, and an older build would refuse a session that holds such a patch. |

## Decision

1. **Measure first (pull request 1, no change in behaviour).**
   - Every staleness kind gets a closed code. The insertion inside the covered
     set is told apart from a missing span at the tail.
   - A handled stale discard is logged at INFO with its code. Unhandled
     failures and an exhausted repair budget stay warnings.
   - Discards are counted per lane and per code.
   - For an insertion discard the log also carries two numbers: how much
     earlier the inserted result starts in speech time, and how long after the
     covered result it arrived. No text, ids or hashes.
2. **Then hold results back before projecting them (pull request 2).** The
   acceptance gate, the basis, its hash and saved sessions do not change.
   - A final becomes part of a projection basis only when it has been in the
     transcript for the holdback time. The basis is the longest prefix, in
     speech order, of finals that are old enough: it never skips a young final
     to take an older one behind it.
   - The holdback starts at 4,000 ms and is set from the arrival gaps that
     pull request 1 measures.
   - The transcript itself is committed and shown at once, as today. Stop and
     the repair of a resumed session skip the holdback.
   - The check made before a prompt is built accepts a basis that newer finals
     have been appended to, and the prompt is built from the basis's own spans
     only.
3. **The gate between the two.** One real session with late results is read
   after pull request 1. If insertions are the main kind, pull request 2 goes
   ahead with the measured holdback. If promoted-interim replacement is the
   main kind, a holdback will not help: pull request 2 is not written, the
   finding goes on #665, and item C3 closes on the measurement.

## Why

- Two of three seats keep the acceptance gate as it is and pay with a delay of
  about four seconds. Notes and Graph jobs already take longer than that to
  generate; the transcript is not delayed at all.
- Of the two delay designs, the per-result holdback is chosen because it
  guarantees what it promises: a late result that arrives within the holdback
  of the result it precedes can never invalidate a job, since neither is in a
  basis yet. A single deadline per start does not give that guarantee for
  results that arrive just before the deadline. It is also easy to test with a
  fake clock.
- The OpenAI seat's warning is adopted as the gate in point 3: a three-second
  reversal in speech time says nothing about the gap in arrival time, and
  nobody has measured that gap.
- The Anthropic seat's design costs no delay and is kept as the next option if
  the holdback fails its measure. It was not chosen now because it changes
  what the gate accepts, and because sessions written with it could not be
  opened by an older build.

## Tests the second pull request must have

- A late result inside the holdback is absorbed: one job, no discard.
- The dangerous case: a late result that arrives after a job has started is
  still refused on both lanes, and nothing is saved from it. The same for a
  promoted interim replaced by its real final.
- The basis never skips a young final.
- A prompt is built correctly while younger finals wait.
- Stop covers everything without waiting, and a session with held-back
  results reopens with no invalid patch and replays to the same state twice.

## What the proof run reports

Late arrivals; discards per lane by code; repairs; the share of jobs that
generated twice against 15 % and 6 %; warnings; the time from a final to the
note that covers it; the result of reopening the session.

It worked if insertion discards fall by at least 80 %, no handled discard is
a warning, reopening finds no invalid patch, and both lanes are idle after
Stop. It did not work if insertion discards stay above a quarter of the
baseline, if a lane waits for a wake-up that never comes, or if reopening
fails.

## Deferred

- The arrival-order basis (ADR-0042's version 2) stays on its own gated track.
- Cancelling a generation that is already known to be stale: the generators
  take no cancellation signal today.
- Tuning when an interim is promoted, until the codes show whether it matters.
- The near-tail tolerance described above.

## Addendum: a third outcome at the gate (2026-12-05)

Added after the reviews of pull request 1 (#671). The decision above is
unchanged; this fills a gap in point 3.

The measurement has a known limit. A basis longer than six finals keeps its
last six spans and stores the rest as a digest. A late result, or a replaced
interim, that lands in that compacted part is refused with the code
`covered_span_count_mismatch`, which does not say which of the two it was. A
test in #671 pins this.

So the session is read in three kinds, not two:

- `non_tail_span_inserted`: a late result. Counts toward the holdback.
- `stale_span_revision`: a replaced interim. Counts against it.
- `covered_span_count_mismatch`: its own kind. It is never added to either
  of the other two.

Point 3 then reads:

- Pull request 2 goes ahead if insertions are the largest kind and outnumber
  replaced interims.
- Pull request 2 is not written if replaced interims are the largest kind.
- If the ambiguous kind is the largest, neither choice is made from this
  session. The measurement is first made exact for that kind (for
  measurement only, the classifier retries the digest without the results
  that arrived after the newest covered one, and the outcome stays a
  refusal), and one more session is read.

The offline replay tool does not carry the typed refusal made before a
prompt is built: its generator returns a plain error, so that one case is
logged there as a generation failure, as before. The live path, which the
gate reads, does carry it.

## Addendum: the gate's outcome (2026-12-05)

The 25-minute, two-voice measurement with pull request #671 recorded 65
discards; all 65 were non-tail insertions, none were revision replacements
or ambiguous count mismatches. Notes repaired 43 of 249 jobs (17.3%);
Graph repaired 22 of 266 (8.3%). All handled discards were INFO. The
arrival gaps ranged from 614 to 3,026 ms (median 1,447, p90 2,470).
64 of 65 fell within 3,000 ms and 65 of 65 within 4,000 ms.

Insertions are the only kind, so pull request 2 goes ahead. Keep the
holdback at 4,000 ms: it covers every observed gap, whereas 3,000 ms
would leave one uncovered. One session cannot bound other providers or
networks. The 80% reduction test in the proof-run criteria remains the
judge, not this measurement.
