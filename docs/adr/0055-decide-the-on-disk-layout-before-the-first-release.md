---
status: accepted
date: 2026-11-29
deciders: [AudioGraph maintainers, delegated to a model panel]
---

# ADR-0055: Decide the On-Disk Layout Before the First Release

Accepted on 2026-11-29 under the owner's instruction that the panel's answer
is used for these decisions
([#632](https://github.com/Codeseys-Labs/audio-graph/issues/632)). The
[decision record](../reviews/2026-11-29-panel-storage-and-credential-decisions.md)
(D2) gives the votes, the challenge and what was not verified. The
[storage map](../research/2026-11-29-storage-map.md) describes the current
layout.

## Context and Problem Statement

One install is spread over four folders under three names, plus the OS
keychain. On Windows these are `<home>/.audiograph` (session data),
`<roaming app data>/audio-graph` (credential files and logs),
`<roaming app data>/com.rsac.audiograph` (settings and models) and
`<local app data>/com.rsac.audiograph` (the webview's cache). No root carries a
layout version marker.

The session index stores transcript and graph paths as absolute strings. Strict
readers require a non-blank stored path to equal the path derived from the
current data root, so a session recorded under one root is refused under
another. Deleting it unlinks the current root's derived copies, then rejects
the stale stored path, returns an error and keeps the row, so a retry meets the
same state (shown on a replica of the loop, not on the built app;
[#638](https://github.com/Codeseys-Labs/audio-graph/issues/638)).

There is no published release (one draft, `v0.1.0-rc.1`). The known install
with real data is the maintainer's. A restructure is permitted, not required;
if there is one, existing data is carried over and transformed, and nothing is
dropped.

Should the layout be changed, and if not now, when is that settled?

## Decision Drivers

- Existing data is never dropped.
- The cost of a migration rises when a release puts installs out of reach.
- A later migration needs a way to stop an older build from writing into a
  newer layout.
- A change that moves the only real data should buy something visible.
- Tests must not be able to reach real folders, whichever layout holds.
- An open question needs a date on which it closes.

## Considered Options

- **Leave the layout and fix named defects (A).** Remove the 100-row cap, fix
  path portability and the test guard, and write down the roots as they are.
  Nothing forces the question to be looked at again before a release freezes
  the names.
- **Restructure now (B).** One install exists, so a migration could be rehearsed
  and supervised with a full copy. It sends the only real data through new code
  for no visible gain, and its crash matrix cannot be run on macOS from the
  test machine.
- **Decide at a named trigger (C).** Prepare now so that either answer stays
  cheap, and require the answer before the first non-rc release. Until a
  release exists the number of installs to migrate does not grow.

By lab the panel split two to two to two (A: OpenAI, Anthropic; B: Google,
Moonshot; C: Zhipu, DeepSeek). C is the only position every lab's argument
supports: both A labs said a release would move them, and B and C agree the
work belongs before a release.

## Decision Outcome

Chosen: **C**. The layout is not restructured now. Whether to migrate or freeze
is decided before the first non-rc release, and the preparation below starts
now.

If nothing reopens the question by **2027-03-01**, it closes as **"frozen at
layout 1"**.

Reopening conditions:

- preparing the first non-rc release;
- a second real install;
- credential v2 work resuming (see
  [ADR-0056](0056-pause-credential-v2-with-a-dated-default.md));
- the maintainer wanting to move or sync a profile.

This ADR sets no target layout. A migration decision, if one is taken, needs
its own ADR with the target tree and the migration procedure.

### Consequences

Preparation, in order, each one pull request. Tracked in
[#639](https://github.com/Codeseys-Labs/audio-graph/issues/639).
The 100-row cap comes first (three sites, small) and then the single resolver,
which is also part 1 of the test guard.

| # | Change | Accept when |
|---|---|---|
| 1 | Remove the 100-row trim of the session index, at its three sites ([#637](https://github.com/Codeseys-Labs/audio-graph/issues/637)). | 101 registrations keep 101 rows; a trashed row is never trimmed. |
| 2 | One module resolves all four roots; in test builds all four resolve under the process temporary root; an empty or relative `AUDIOGRAPH_DATA_DIR` is an error. Test guard, part 1 ([#636](https://github.com/Codeseys-Labs/audio-graph/issues/636)). | A full Windows test run leaves `<roaming app data>/audio-graph`, `<roaming app data>/com.rsac.audiograph`, any `<roaming app data>/com.audiograph.*` and `<home>/.audiograph` identical by name, size and time. |
| 3 | Portable index: the reader accepts a stored path that is blank, equals the derived path, or ends in the managed `transcripts/<id>.jsonl` or `graphs/<id>.json` with no `.` or `..` component; it keeps returning the derived path; new rows keep both path fields, as `""`; delete and purge check the row before the first unlink and unlink only derived paths. No existing row is rewritten ([#638](https://github.com/Codeseys-Labs/audio-graph/issues/638)). | A made-up data root copied to a second path lists, reviews, exports, trashes and purges every session; tampered rows are still refused with nothing unlinked; existing rows are byte-identical afterwards. |
| 4 | A layout marker reader: `<data root>/layout.json`; absent means 1; a refused (higher) or unreadable marker starts no writer and reports one closed code. Nothing is written into existing roots. | A made-up root with `{"version":2}` starts no writer and creates no file; a root without the file behaves as today. |
| 5 | The models fallback to the working directory becomes an error; `docs/STORAGE.md` records the roots, the keychain service name and the identifiers as frozen. | No `models` folder appears in the working directory. |
| 6 | Test guard, part 2: one profile override for packaged end-to-end runs that covers every root and the packaged webview profile; CI compares all real roots on Windows and Linux before and after. | The comparison fails when a planted write is added. |
| 7 | Release gate: a non-rc version tag needs an accepted ADR "layout before first release: migrate or freeze". | The release workflow fails without it. |

Further consequences:

- The three folder names stay for now. If the question closes as frozen, they
  are permanent for layout 1.
- The marker protects only builds shipped after step 4. `v0.1.0-rc.1` ignores
  it.
- The marker and the single resolver exist before the first release. Without
  them a later migration has no downgrade guard.
- Until step 3 lands, moving or restoring a data folder breaks review and
  export for existing sessions. Delete on them removes the current root's
  derived copies and then fails (shown on a replica of the loop, not on the
  built app).

## Limits

- Nothing here was exercised on macOS.
- Which build is run day to day on the one real install is not known.
- A future migration must settle or refuse pending `.attempt` files before it
  moves a data root.
