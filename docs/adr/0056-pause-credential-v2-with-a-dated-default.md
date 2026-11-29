---
status: accepted
date: 2026-11-29
deciders: [AudioGraph maintainers, delegated to a model panel]
---

# ADR-0056: Pause Credential v2 With a Dated Default

Accepted on 2026-11-29 under the owner's instruction that the panel's answer
is used for these decisions
([#632](https://github.com/Codeseys-Labs/audio-graph/issues/632)). The
[decision record](../reviews/2026-11-29-panel-storage-and-credential-decisions.md)
(D3) gives the votes, the challenge and what was not verified. The
[credential digest](../research/2026-11-29-credential-digest.md) gives the
facts and the item IDs used below.

This record defers the rollout of
[ADR-0052](0052-credential-runtime-worker-and-v2-cutover.md),
[ADR-0053](0053-use-a-purpose-built-linux-secret-service-client.md) and
[ADR-0054](0054-isolate-the-credential-native-boundary.md). It does not
supersede them and changes none of their decisions.

## Context and Problem Statement

Every install runs the legacy credential backend: one file, about 2,045 lines
without its tests. Credential v2 is 44,198 lines (about 16,600 without tests),
and none of it is reachable from production: no production backend implements
its runtime, and its store would refuse every folder if opened, because its
evidence tables are empty. 42 items are owed before it could be enabled: 11
with the design open, 27 described but not built, 4 built but unproven. Five of
them (B2, B3, G8, I1, I2) need real hardware, a person at a desktop or a
packaged and signed build, which no agent can supply. About 20 further open
issues sit in the cutover chain behind them. There is no estimate.

Meanwhile the legacy backend has open defects (#598, #546, #416, #601, #541).
Only #416 has a field report.

What happens to credential v2, and what is worked on next?

## Decision Drivers

- The backend that runs should get the next work.
- Code that cannot be enabled still costs review, tests, pinned dependencies
  and compile time.
- A resume condition that only the maintainer can meet must not leave the code
  waiting without an end.
- A pause must be enforced by something that fails, not by an intention to
  review.
- Linux implicit unlock and blocking native calls get their planned fix only
  from v2.

## Considered Options

- **Finish it and cut over (A).** The only path that fixes blocking native
  calls and enforces no prompting. B2 blocks every operation until hardware
  evidence exists, eleven designs are open and there is no estimate. No panel
  seat chose it.
- **Pause it and fix the legacy backend first (B).** Keeps the work and puts
  effort where users are. Without an end it is abandonment that keeps costing.
  Five labs chose it.
- **Cut it down to a smaller scope and ship that (C).** No seat chose it.
- **Stop it and remove the dormant code (D).** Removes 44,198 unreachable
  lines; git keeps them. It reopens three ADRs accepted days earlier, restoring
  later means re-review against a moved `master`, and the Linux risks lose
  their planned answer. One lab (Google, both seats) chose it.

## Decision Outcome

Chosen: **B, with an end**. Credential v2 is paused.

The minority's strongest argument is adopted as the default outcome: every
resume trigger needs something only the maintainer can supply, so a pause
without a date is abandonment with a running cost.

### The freeze check

`scripts/check-credential-v2-freeze.py` runs in pull request CI. It is to be
written under [#521](https://github.com/Codeseys-Labs/audio-graph/issues/521).
It enforces two things only, and it queries nothing: no call to GitHub or any
other service.

1. **The code does not grow while the pause holds.**
   - It fails if the line count of these paths under
     `src-tauri/src/credentials/` exceeds **44,198**: `adapters/`,
     `filesystem_policy/`, `domain.rs`, `service.rs`, `runtime.rs`,
     `filesystem_policy.rs`, `fake.rs`, `test_support.rs`.
   - Shrinking passes. An exception means editing the number in the same pull
     request, where review sees it.
   - It also fails if a `credential-native` crate (the rollout step ADR-0054
     plans), or any other new crate or module for credential v2, is added.
     Code added outside the counted paths would otherwise escape the freeze.
2. **The pause ends on a date.** From **2027-02-01** it fails unless the script
   carries a recorded `decision` of `resume` or `remove`, with a one-line
   reason.

Accept when a branch that adds one line to `credentials/service.rs` fails CI.

### What resume requires

At least one of:

- a signing identity configured (`signingIdentity` in
  `src-tauri/tauri.conf.json` is null today);
- the journal store's supported-profile table (`JOURNAL_SUPPORTED_PROFILES`)
  is non-empty;
- an assignee on the packaged-evidence issue
  ([#210](https://github.com/Codeseys-Labs/audio-graph/issues/210)).

`FILE_V2_SUPPORTED_PROFILES` does not count: the optional file-v2
qualification was never part of enablement.

The check does not test these conditions. Whoever records `resume` cites which
of the three holds, and the reviewer of that pull request verifies it. Do not
build a GitHub query into CI for this.

Meeting a condition permits a decision to resume. It does not enable anything:
the owed items remain.

### The default: removal

If 2027-02-01 arrives without a recorded decision to resume:

1. Tag the code (`archive/credential-v2`).
2. Delete the dormant modules and the dependencies only they use.
3. Write an ADR that marks ADR-0052, 0053 and 0054 as deferred.

The status legend in the [ADR index](README.md) has no `deferred` status today,
so that ADR has to say how the three records are marked.

### Next pull requests, in order

| # | Issue | Accept when |
|---|---|---|
| 1 | [#541](https://github.com/Codeseys-Labs/audio-graph/issues/541) | Windows failure codes as decided in D4 of the decision record. |
| 2 | [#521](https://github.com/Codeseys-Labs/audio-graph/issues/521) | The freeze check and the dated rule. No Rust changes. |
| 3 | [#416](https://github.com/Codeseys-Labs/audio-graph/issues/416) | Credential Health lists each key whose file value differs from the keychain's, with "use keychain value" (removes that one file entry after reading the keychain value back) and "use file value". Precedence unchanged; nothing is removed without the choice. |
| 4 | [#546](https://github.com/Codeseys-Labs/audio-graph/issues/546) item 2 | A committed save or delete followed by a client-sync failure returns success with a closed warning. |
| 5 | [#598](https://github.com/Codeseys-Labs/audio-graph/issues/598) | Design and model only, with the D5 rule and its eleven cases. No Rust. |

Then stop and judge again. Candidates next in line are the #598 test seams and
row groups, #601, and the other items of #546.

The keychain-with-file-fallback mode is neither retired nor prioritised until
then.

### Relation to ADR-0052, 0053 and 0054

- Their decisions stand as the design of credential v2 if it resumes.
- Their rollouts are on hold: dark Tauri composition and the consumer cutover
  (ADR-0052; #157, #209), Linux qualification (ADR-0053; #152), and the crate
  move and factory activation (ADR-0054).
- ADR-0052 narrows ADR-0019 for v2 only. The legacy backend's behaviour is
  unchanged by this record.
- If the default fires, the code they describe is removed and a further ADR
  marks them deferred. Until then they remain `accepted`.

### Consequences

- The Linux implicit-unlock and blocking-call problems of the legacy backend
  stay while the pause lasts.
- At a v2 cutover the backend code of the legacy fixes is discarded, except
  item 2 of #546. Whether their interface text is reused is not established.
- Open v2 designs under #521 stay open and are taken up only if the decision is
  to resume.
- The 42 owed items are neither closed nor scheduled.

## Limits

- The date and the line count can be edited, though only in a reviewed diff.
- How the check recognises a new crate or module as credential v2 code is left
  to #521.
- Compile time and CI minutes attributable to v2 were not measured.
- Whether release signing secrets exist was not checked.
