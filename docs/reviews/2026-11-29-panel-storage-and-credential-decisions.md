# Panel decisions on storage and credentials (2026-11-29)

| | |
|---|---|
| Date | 2026-11-29 |
| Tracking issue | [#632](https://github.com/Codeseys-Labs/audio-graph/issues/632) |
| Code reviewed | `fd2bb8dc` |
| Fact files | [storage map](../research/2026-11-29-storage-map.md), [credential digest](../research/2026-11-29-credential-digest.md) |
| ADRs that follow | [ADR-0055](../adr/0055-decide-the-on-disk-layout-before-the-first-release.md) (D2), [ADR-0056](../adr/0056-pause-credential-v2-with-a-dated-default.md) (D3) |
| Follow-up issues | [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636), [#637](https://github.com/Codeseys-Labs/audio-graph/issues/637), [#638](https://github.com/Codeseys-Labs/audio-graph/issues/638), [#639](https://github.com/Codeseys-Labs/audio-graph/issues/639), [#640](https://github.com/Codeseys-Labs/audio-graph/issues/640) |

Folders are written as `<home>/.audiograph`, `<roaming app data>/audio-graph`
and so on. "Seat" means one panelist; "lab" means the organisation whose model
held the seat.

## What was decided and why a panel decided it

Five decisions had been left with the owner. The panel brief states the
owner's instruction:

> Five decisions have been waiting for the owner. The owner has said not to
> ask: a panel of models from different labs decides, and the answer is used.

The owner's words, as the brief quotes them:

- On the quarantine folders: "see if you could work through this yourself. use
  multiple models to deliberate and answer your questions to reduce
  vagueness."
- On the data folders: "what I meant by migrations is that if we'd like to
  restructure the .audiograph folder then we should (credentials, data,
  settings, and whatever else), but make sure that we properly retain the data
  and just migrate/transform it into the new format."
- On the Windows keychain library: "try to do the work yourself to workaround
  the issue and try to not submit issues or prs to external repos other than
  the RSAC repo that we also own."
- On scope: "make sure that you have a goal and get to that goal instead of
  just working indefinetely."

| | Question | Decision |
|---|---|---|
| D1 | The quarantine folders and stray folders made by test runs | Check them without opening a file; delete both quarantines on or after 2026-12-13; the test guard is its own issue |
| D2 | The on-disk layout | Do not restructure now; decide migrate or freeze before the first non-rc release; if nothing reopens it by 2027-03-01, it is frozen at layout 1 |
| D3 | Credential v2 | Pause; a CI check freezes the code and fails from 2027-02-01 without a recorded decision; the default is removal |
| D4 | Windows keychain failure codes (#541) | A copy of `windows-native-keyring-store` 1.1.0 in this repository, changed by one line |
| D5 | The `superseded` mark after a refused keychain write (#598) | Remove it, on a definite refusal only |

## How it was done

1. **Facts first.** Two fact files were written from the repository:
   the [storage map](../research/2026-11-29-storage-map.md) by GPT-6.2 Sol and
   the [credential digest](../research/2026-11-29-credential-digest.md) by
   Claude Sonnet 5.5. Both models also held a panel seat. The brief added
   counts and sizes measured on the owner's machines. No file was opened for
   those except the session index, for counts.
2. **Ten seats from six labs answered alone.** A panelist could read the
   brief, the fact files, the repository and the issues, but not another
   memo. Panelists were told to change no file in the repository and not to
   open the real folders or keychain.
3. **Two tallies**, one for D1 and D2 and one for D3 to D5, both by
   GPT-6.1 Terra, which held no seat.
4. **Two challenges** by Claude Fable 5.2, which wrote neither tally. Each
   checked the tally against the memos, argued the minority positions at full
   strength, checked facts in the code and ran probes on made-up data.
5. **Final calls** by the orchestrator, after reading both challenges in
   full, the credential digest, sections 1 and 3 to 7 of the storage map, and
   the tallies' resolutions. The memos were read by the tally and challenge
   models, not by the orchestrator.

**The challenger and the orchestrator are the same model (Claude Fable 5.2).**
The challenge was written without the orchestrator's view, but the two are not
independent checks on each other.

Some facts were measured after the memos were written (the 100-row cap's
location and the contents of the Windows quarantine from its manifest). The
panelists did not have them.

### Models

| Seat | Model | Lab | Note |
|---|---|---|---|
| p01 | GPT-6.2 Astra | OpenAI | |
| p02 | GPT-6.2 Sol | OpenAI | |
| p03 | Claude Opus 5.5 | Anthropic | |
| p04 | Claude Sonnet 5.5 | Anthropic | |
| p05 | Gemini 4 Neon | Google | First route did not run (quota message); ran on the same model through a second route |
| p06 | Gemini 4 Carbon | Google | Same as p05 |
| p07 | Kimi K3.1 Pro | Moonshot | |
| p08 | GLM 5.3 | Zhipu | |
| p09 | DeepSeek V4 Pro | DeepSeek | |
| p10 | DeepSeek V4.1 Flash | DeepSeek | Reported creating and deleting one stray file in the repository root; the checkout was verified clean afterwards |

Seats ran at high effort. The tallies were GPT-6.1 Terra; the challenges and
final calls were Claude Fable 5.2; the storage map was GPT-6.2 Sol; the
credential digest was Claude Sonnet 5.5.

Asked for and not available: GPT-6.1 Luna (the catalog has GPT-6 Luna). Not
used: Claude Haiku 5.5 and GLM 5.3 Flash.

The ten memos are not committed. What this record says about them comes from
the tallies' and challenges' account.

### How the calls were weighed

- Votes are counted by lab, not by seat. The six labs are OpenAI (p01, p02),
  Anthropic (p03, p04), Google (p05, p06), Moonshot (p07), Zhipu (p08) and
  DeepSeek (p09, p10).
- A fact one panelist verified in the code outweighs a majority that assumed
  otherwise. Two did: the 100-row cap (p04) and the keychain library's private
  error type (several seats).
- Where a final call differs from a challenge's or a tally's proposal, the
  final call stands.

## D1. The quarantine and the stray folders

### The question

Before 2026-11-29, test runs had written into the real data folders. The stray
files were moved, not deleted, into a quarantine folder on Windows and one on
the Linux install under WSL, each with a manifest, restore steps and the script
used. D1 asked what to do with: (a) the Windows quarantine; (b) the WSL
quarantine; (c) the WSL data root, whose 57 indexed sessions all had zero
segments and were taken to be test sessions; (d) six
`com.audiograph.ipc-test-<uuid>` folders and an empty
`com.audiograph.app/models` folder; (e) two `credentials.yaml.bak-<date>`
files; (f) 20 zero-segment rows in the Windows session index; and (g) what
must stop tests writing into real folders.

### Where the labs stood

| Part | Positions |
|---|---|
| (a) | A dated deletion: seven seats in five labs (Anthropic, Google, Moonshot, Zhipu, DeepSeek), conditions and dates differing. Keep with no date: p01 (OpenAI) and p04 (Anthropic), each contradicted by its lab partner. p02 (OpenAI) set a minimum hold and kept anything unattributed. No whole lab supported keeping indefinitely. |
| (b) | A date or condition for deletion: nine seats. Indefinite archive: p04 (Anthropic) only. |
| (c) | Archive, then retire the root: OpenAI, Anthropic, Moonshot, Zhipu. Delete after checks: Google, DeepSeek. Nine of ten seats gave an end date or end condition. |
| (d) | All ten removed the empty `models` folder after checks. On the six folders, delete after a shape check now: OpenAI, Google, Moonshot, one Anthropic seat, one DeepSeek seat. Delete only after a test-isolation fix: Zhipu, one Anthropic seat, one DeepSeek seat. |
| (e) | Encrypt, archive and remove, no expiry: OpenAI one seat, Anthropic one seat. Keep protected, no date: OpenAI one seat, Google one seat. Dated deletion, most with a verification step: five seats (Anthropic, Google, Moonshot, Zhipu, DeepSeek, one seat each). Owner confirms, then delete: DeepSeek one seat. |
| (f) | Leave the rows: OpenAI, Anthropic, Moonshot, DeepSeek, and one Google seat. Move them to the trash: Zhipu and one Google seat. |
| (g) | Its own issue: five labs whole and one DeepSeek seat. Part of D1: one DeepSeek seat. |

### What the tally proposed

Keep both quarantines indefinitely, archived and hash-verified; archive the WSL
root and keep the archive; delete the six folders once a test guard passed;
encrypt the two backup files into an owner-only archive and remove the loose
copies; leave the 20 rows; make the guard a separate issue.

### What the challenge changed, and its evidence

- "Keep indefinitely" was two seats (p01, p04), each contradicted by its own
  lab partner. Seven seats in five labs set a date.
- The measurements support reading the files as test debris, and so an
  estimate that deleting them would lose little. That is an inference, not a
  proof. It rests on sizes, write times and ids: no file under an unlisted
  session id was larger than 1,138 bytes; the 164 non-empty unlisted
  transcripts were two per id for 82 ids, all written on 2026-11-28 or
  2026-11-29, the two days of agent test runs; and 15,833 of 16,528 files were
  empty and can be recreated by name from the manifest.
- "Encrypt and archive" was two seats miscounted as seven. Encrypting also
  needs an agent process to read the key bytes, which this project forbids.
- Keeping has its own risk. After a bulk restore, or a recovery scan on a root
  that holds the strays, the next registration can push real sessions out of
  the index through the 100-row cap (see [F4](#storage-and-test-isolation)).
- It proposed checks C1 to C6 that use only the manifests and the session
  index, so that provenance can be inferred without opening a quarantined file.
- It proposed moving the six folders into the quarantine unopened, which can
  be undone, instead of waiting for a guard that had no date.

### The final call

| Part | Call | When |
|---|---|---|
| (a) Windows quarantine | Delete what passes checks C1 to C6 (manifest and index only; no quarantined file is opened). Keep whatever fails as `unattributed/`, with the manifest, the README and the script. | Checks run now and recorded. Deletion on or after 2026-12-13, tracked in its own issue ([#640](https://github.com/Codeseys-Labs/audio-graph/issues/640)). |
| (b) WSL quarantine | Same checks, same date. Its manifest is summarised first. | As (a). |
| (c) WSL data root | Archive it into the WSL quarantine with a list of names, sizes and hashes, then remove the root. The archive is deleted with (b). | Now. |
| (d) Six `com.audiograph.ipc-test-<uuid>` folders and the empty `com.audiograph.app/models` | Move the six, unopened, into the Windows quarantine under `strays/`. Remove the empty folder and its empty parent without recursion. | Now. Deleted with (a). |
| (e) Two `credentials.yaml.bak-<date>` files | Not opened, not moved, not encrypted, not deleted. Access narrowed to the owner. The previous access lists were saved so the change can be undone. | Now, then closed. |
| (f) 20 zero-segment index rows | Left as they are. | Closed. |
| (g) Guard against tests writing into real folders | Its own issue, priority 1, and the first work of the next goal. It must cover the credential folder. | Issue now ([#636](https://github.com/Codeseys-Labs/audio-graph/issues/636)). |

**Why a date and not "now".** The loss, if any, is estimated at one or two
utterances from a session that was never listed. That estimate is an inference
from file sizes and write times, not a proven limit, and deleting non-empty
files cannot be undone. The owner had not seen the checks' result. Waiting two
weeks costs nothing.

For each of (c), (d) and (e) the challenge had proposed acting by 2026-12-06;
the final call was to act at once, and all three were done on 2026-11-29.

### What was carried out on 2026-11-29

Done by the orchestrator with the app closed, from manifests, the session index
and file metadata only. No quarantined file, no file in a stray folder and no
credential file was opened. The results and scripts are also written beside
each quarantine in `CHECKS-2026-11-29.txt`.

| Check | Windows | WSL |
|---|---|---|
| C1. Totals reconcile | 16,528 manifest rows; 16,531 files (rows, manifest, README, script). Pass | 38,178 rows; 38,181 files. Pass |
| C2. Every non-empty file under an unlisted session id is at most 4 KB | 681 files, largest 1,138 bytes. Pass | 2,228 files, largest 1,679 bytes. Pass |
| C3. Sizes fall into few groups, as test fixtures would | 82 ids with a non-empty transcript; their 164 files come in exactly 2 byte sizes. Pass | 36 ids; 69 files in 7 byte sizes. Pass |
| C4. Ids with non-empty projection or notes files but no non-empty transcript (a count only, not pass or fail) | 517 of 517 | 2,156 of 2,157 |
| C5. The name of every test-named file is found in tracked test source | 58 files, 15 names, all attributed. Pass | 56 files, 13 names, all attributed. Pass |
| C6. Nothing indicates that the index was replaced during the leak | 42 rows, all with UUID ids; oldest row 2026-05-29, before the oldest non-empty quarantined file (2026-07-10). Pass | Not applicable: all 57 rows have zero segments, are taken to be test sessions, and the root is retired |
| No quarantined id is listed in the index | 0. Pass | 0. Pass |

C5's names are string literals in tests, harness names with the harness's
`-session` suffix, or come from one loop that formats `rotation-<n>`.

C4 was a count and nothing else: it shows nothing about what those files hold.
C3, C5 and C6 support an attribution and do not prove it. In particular C6
rests on the ids and the date of the oldest row, which cannot show that the
index was never replaced.

**Nothing was left unattributed on either system.** That attribution is an
inference from sizes, write times, names and the index; no quarantined file was
opened. Both quarantines may be deleted on or after 2026-12-13.

| Part | Done |
|---|---|
| Before any change | A copy of the Windows session index and an inventory (names, sizes, times) of the four roots were saved into the Windows quarantine. |
| (c) | Checked first: 57 index rows, none with segments (weak evidence that a session is empty, see [F5](#storage-and-test-isolation)); 175 files, of which 3 were not empty (the index and two live-assist files). Archived into the WSL quarantine with a list of names, sizes and SHA-256 hashes; the archive was read back and matched the list (175 files). The root was then removed. |
| (d) | Each of the six folders held exactly one file named `config.yaml` or `config.yaml.tmp`, at most 2 KB, created 2026-11-28. All six were moved, unopened, into the Windows quarantine under `strays/`. The empty `com.audiograph.app/models` folder and its then-empty parent were removed without recursion. |
| (e) | The two backup files were not opened, moved, encrypted or deleted. Their access was narrowed to the owner. The previous access lists were saved so that the change can be undone. |

Left for a date: delete both quarantines on or after 2026-12-13
([#640](https://github.com/Codeseys-Labs/audio-graph/issues/640)). Before
deleting, compare the saved inventory with the roots and confirm that nothing
changed which the owner's own sessions do not explain.

**A note on counts.** The brief and #632 give 698 non-empty files in the
Windows quarantine; the later measurement from the manifest gives 695 of
16,528. The totals differ by the same three (16,531 against 16,528), which C1
identifies as the manifest, README and script. That the 698 includes those
three is an inference.

### What remains at risk

- A session the owner recorded that was never listed in the index, whose every
  file is under about 1 KB, and which also matches test fixtures in size and
  timing. The loss is estimated at one or two utterances, an inference from
  file sizes.
- That the quarantined files are test fixtures, and that the index was not
  replaced, are inferences from sizes, write times, names and index dates.
- C4 is a count only. Reading it as "no captured speech" would rest on the
  storage map's account that projection patches bind to committed transcript
  evidence; the challenge did not verify that in code.

## D2. The on-disk layout

### The question

One install is spread over four folders under three names, plus the OS
keychain. All 42 rows of the Windows session index store absolute paths. Should
the layout be (A) left as it is with named defects fixed, (B) restructured now,
or (C) restructured at a named later trigger?

### Where the labs stood

| Position | Labs |
|---|---|
| A, leave | OpenAI, Anthropic |
| B, restructure now | Google, Moonshot |
| C, at a trigger | Zhipu, DeepSeek |

Two labs each. By seat it was A 4, B 3, C 3.

### What the tally proposed

A now: remove the 100-row cap, land the test guard, store blank paths in new
index rows, and later rewrite a verified copy of the index offline. No
automatic index rewrite, folder move, marker or identifier change. Reassess
before a non-draft release or when moving a profile becomes a supported need.

### What the challenge changed, and its evidence

It changed A to C with an enforced trigger and preparation now.

- Both A labs said a release or an installer would move them. B and C already
  agreed the work belongs before a release. C is the only position every
  lab's argument supports.
- One C seat wrote that its C falls back to A if credential v2 is paused, and
  recommended pausing it.
- B's arguments (one install to rehearse on; a downgrade guard needs a marker
  shipped builds already read; the test guard needs one resolver anyway; the
  first release freezes three names) argue for preparing now and gating the
  release, not for moving bytes now.
- It replaced the offline rewrite with a change to the reader that writes
  nothing to existing rows. The strict path check was added on 2026-11-27
  (`f201ddb6`, #497); blank values have been accepted since `86f18c76`, which
  is in `v0.1.0-rc.1`; the strict readers never open the stored string; and
  traversal is stopped by id validation, derivation and the link check, not by
  the equality ([F6](#storage-and-test-isolation)).
- It refuted one proposed downgrade guard, a `sessions.json/` directory
  ([F9](#storage-and-test-isolation)).

### The final call

**C.** The layout is not restructured now. Whether to migrate or freeze is
decided before the first non-rc release, and the preparation that keeps either
answer cheap starts now. If nothing reopens the question by **2027-03-01** it
closes as **"frozen at layout 1"**. The preparation list is under
[Deferred](#deferred-to-the-next-goal) and in
[ADR-0055](../adr/0055-decide-the-on-disk-layout-before-the-first-release.md).

Reopens the question: preparing the first non-rc release; a second real
install; credential v2 work resuming; the owner wanting to move or sync a
profile.

Not adopted from the minority (B): moving the owner's only real data through
new code for no visible gain, with a crash matrix that cannot be run on macOS
from the test machine. Adopted from it: the marker and the single resolver have
to exist before the first release, or a later migration has no downgrade guard.

The challenge also suggested an alarm at 90 index rows until the cap fix is in
the build the owner runs. The final calls did not adopt or reject it.

### What remains at risk

- The marker protects only builds shipped after the marker reader lands.
  `v0.1.0-rc.1` ignores it.
- Which build the owner runs day to day is not known. It may lack the cap fix,
  the 2026-11-27 strict check, or both.
- Nothing was exercised on macOS.
- The delete-under-a-moved-root failure was shown on a replica of the loop,
  not on the built app.

## D3. Credential v2

### The question

`src-tauri/src/credentials/` is 49,302 lines in 32 files, about 16% of the
backend. The legacy backend every install runs is one file, about 2,045 lines
without its tests. Credential v2 is 44,198 lines (about 16,600 without tests)
and none of it is reachable from production. 42 items are owed before it could
be enabled: 11 with the design open, 27 described but not built, 4 built but
unproven. Should it be (A) finished and cut over, (B) paused while the legacy
backend is fixed, (C) cut down and shipped, or (D) removed?

### Where the labs stood

| Position | Labs |
|---|---|
| B, pause and fix legacy first | OpenAI, Anthropic, Moonshot, Zhipu, DeepSeek |
| D, stop and delete | Google (both seats) |
| A, finish; C, cut down | None |

### What the tally proposed

B. Keep the code compiled, tested and disabled. Resume planning after #541,
#416, #546, #598 and #601 land and owners, an estimate and scheduled hardware
evidence exist; review by 2027-02-01. Order: #541, #416, #546, #598, #601.

### What the challenge changed, and its evidence

It kept B and made the pause end by itself.

- "Review by 2027-02-01" passes silently: nothing turns red if nobody reviews.
  "Frozen" was unenforced, for code that grew by about 44,000 lines in two
  days (its first files date from 2026-11-27, #508).
- The tally had dropped two seats' dated removal defaults (p03: open the
  removal PR if untriggered on 2027-04-30; p04: put removal up for decision on
  2027-05-31).
- The strongest argument of the D minority: every resume trigger the B seats
  named needs something only the owner can supply, and the owner is not to be
  asked, so a pause without a date is abandonment with a running cost.
- Measured cost of keeping the code: 303 tests against 73 for the backend that
  runs; dependency pins that exist only for dormant code; five modules under
  `#[allow(dead_code)]`. Both evidence tables are empty and #210 had no
  assignee, so agents can enable nothing. Compile time and CI minutes were not
  verified.
- The tally's #598 item was not one pull request. The challenge reduced it to
  a design and model change.
- The tally's "do not retire a mode without usage evidence" asks for evidence
  that is not collected: the fallback mode is chosen by an environment variable
  and is not logged, so there is no usage evidence either way.
- Two seats from two labs (p08, Zhipu; p10, DeepSeek) wanted #416 solved by
  "keychain wins", a precedence change; the tally took the explicit-choice
  option without saying so.
- Narrowing #598 by storage mode would run new keychain-available rows with old
  keychain-unavailable rows. The design model runs one policy for every row, so
  that mix was never checked.

### The final call

**B, with an end.** Credential v2 is paused.

- A CI check, `scripts/check-credential-v2-freeze.py` (not yet written),
  enforces the freeze. It queries nothing.
- The code does not grow: the check fails if the line count of
  `credentials/{adapters,filesystem_policy}/`, `domain.rs`, `service.rs`,
  `runtime.rs`, `filesystem_policy.rs`, `fake.rs` and `test_support.rs` exceeds
  **44,198**. Shrinking passes. An exception means editing the number in the
  same pull request.
- No new crate or module for credential v2 is added while the pause holds,
  including the `credential-native` crate that ADR-0054 plans.
- From **2027-02-01** the check fails unless the script carries a recorded
  decision, `resume` or `remove`, with a one-line reason.
- Resume needs at least one of: a signing identity configured; the journal
  store's supported-profile table (`JOURNAL_SUPPORTED_PROFILES`) non-empty; an
  assignee on the packaged-evidence issue
  ([#210](https://github.com/Codeseys-Labs/audio-graph/issues/210)).
  `FILE_V2_SUPPORTED_PROFILES` does not count: the optional file-v2
  qualification was never part of enablement. Whoever records `resume` cites
  which condition holds, and the reviewer of that pull request verifies it.
- Otherwise the default is removal: tag the code, delete the dormant modules
  and their dependencies, and mark ADR-0052 to 0054 as deferred.
- The next pull requests are #541 (D4), #521 (the freeze check and the dated
  rule, no Rust), #416, #546 item 2, and #598 (design and model only). Then
  stop and judge again.
- The keychain-with-file-fallback mode is neither retired nor prioritised
  until then.

The minority's argument is why the default is removal. Details are in
[ADR-0056](../adr/0056-pause-credential-v2-with-a-dated-default.md).

**Needs hardware, a person or a signed build, which no agent can supply:** B2
(evidence manifests), B3 (power loss), G8 (a real Linux desktop prompt), I1
(packaged no-prompt evidence) and I2 (the full packaged vertical on three
systems). IDs are those of the credential digest.

### What remains at risk

- The Linux implicit-unlock and blocking native call problems stay for as long
  as the legacy backend runs.
- The date can be edited away, though only in a reviewed diff.
- The #598 work may still be discarded at a cutover.
- At a cutover the backend code of the legacy fixes is discarded, except item 2
  of #546. Whether their interface text is reused is not established.

## D4. Windows keychain failure codes (#541)

### The question

`windows-native-keyring-store` 1.1.0 keeps the Win32 error code in a private
type. Only "not found" and "no logon session" can be told apart without parsing
message text, which the project forbids, so every other Credential Manager
failure reaches the user as `internal`. Should the app (A) leave it, (B) call
the Win32 credential API itself, (C) probe the entry after a failure, (D) keep
a changed copy of the library in this repository, or (E) something else?

### Where the labs stood

| Position | Seats by lab |
|---|---|
| D, patched copy | OpenAI, Anthropic and Zhipu whole; one Google seat |
| B, direct Win32 calls | Moonshot; one Google seat; one DeepSeek seat |
| C, read-only probe | One DeepSeek seat |
| A, leave Windows as it is | None |

### What the tally proposed

D: re-export `PlatformError` and downcast the original failure. Map 1168, 5,
1223 and 1312; other read failures `internal`; **other write and delete
failures `commit_unknown`**.

### What the challenge changed, and its evidence

- It dropped the `commit_unknown` mapping. Of the six D seats only p01 had
  proposed it, and it would ship without a read back. That moves part of #598
  into #541 without its safeguards.
- A compile-only probe: naming the library's error type fails with E0603
  (private module), so the code cannot be recovered without a patch by
  supported means.
- A second probe: a copy of the library with `pub use utils::PlatformError;`,
  wired with `[patch.crates-io]`, gives the code back through `downcast_ref`.
- A third probe: `cargo audit` 0.22.2, the CI version, does not report a
  path-sourced crate. With a crates.io `source` line it does.
- It rejected reading `GetLastError()` after the library returns: it worked in
  10,000 of 10,000 trials but rests on undocumented allocator behaviour.
- The v2 Windows binding cannot be shared (it writes a different persistence
  type, raw bytes and a null user name), but its four-code table can be
  mirrored and pinned by a test.

### The final call

**D, in the challenge's reduced form.** A copy of
`windows-native-keyring-store` 1.1.0 in the repository, changed by one line
that re-exports its error type, wired with `[patch.crates-io]`. Its own tests
and examples are deleted from the copy, because they call the real Credential
Manager.

| Win32 | Closed code | Policy for #598: treated as a refused write |
|---|---|---|
| 1168 | read: absent. delete: success. write: unchanged (cannot occur with flags 0). | no |
| 1312 | `store_unavailable`, unchanged | yes |
| 5 | `access_denied`, new | yes |
| 1223 | `cancelled`, new | yes |
| any other | `internal`, unchanged | no |

The last column is the policy chosen for #598, not observed behaviour. That
codes 5 and 1312 are refused before any write rests on documented Win32
behaviour and was not probed.

No `commit_unknown` in this change; that belongs to #598 with its read back. No
Win32 number in any log or error.

Guards:

1. The dependency check (`scripts/check-credential-error-types.py`) asserts
   that `keyring` and the app resolve the same vendored package.
2. The SHA-256 of each of the four vendored `.rs` files is recorded in the
   check script.
3. `cargo audit` runs a second time on a copy of the lock with the registry
   source restored for this package, because version 0.22.2 does not scan a
   path-sourced crate.
4. These checks run on pull requests.

The challenge's wiring detail, which the final call adopts by reference: the
copy lives in `src-tauri/vendor/windows-native-keyring-store/` with the
upstream manifest, `src/{lib,cred,store,utils}.rs`, both licence files and a
`VENDORED.md` giving the version, the registry checksum and the diff; the app
pins `=1.1.0` on the Windows target; and the guard also checks that the
package's `source` is null and its manifest is under `src-tauri/vendor/`.
Tests use constructed errors and touch no keychain.

**Stated plainly:** the visible gain is one clearer sentence for a rare
failure, at the cost of about 870 vendored lines and three guards. It is done
because the owner asked for a workaround inside the repository and because the
code table also gives #598 its list of writes to be treated as refused.

D4 was decided on 2026-11-29. The implementation is pull request
[#641](https://github.com/Codeseys-Labs/audio-graph/pull/641), open when this
record was written.

### What remains at risk

- The recovery actions for these codes (`retry`, `repair_permissions`) are not
  rendered in the UI, so no step is shown to the user. For 1312, `retry` would
  never succeed in the same sign-in session. #541's acceptance must not claim a
  recovery step for every failure.
- "5 and 1312 are refused before any write" rests on documented Win32
  behaviour and was not probed.
- If `keyring` ever resolved a different copy from the app's own edge, the
  downcast would fail silently. Guard 1 is for that.
- The copy goes when a release of the upstream crate that exports the type is
  adopted by the lock, or when the legacy backend is retired. Removing
  credential v2 does not remove the need for it, because the legacy backend
  uses it.

## D5. The `superseded` mark after a refused keychain write (#598)

### The question

The keychain is reachable, `credentials.yaml` cannot be read, and the key is
`migrated`. A save marks the key `superseded` in the state file, then writes
the keychain. The write is refused. Should the save remove the mark again, or
leave it? If it stays and the user had hand-edited the file to a different
value ("state E"), that edit is lost although the save failed: after the file
is repaired the key reads the older keychain value and the next healthy load
deletes the edit.

### Where the labs stood

| Position | Seats by lab |
|---|---|
| Remove the mark | OpenAI, Anthropic, Moonshot, Zhipu, DeepSeek; one Google seat (p06) |
| Leave the mark | One Google seat (p05) |

Eight of the nine remove seats explicitly kept the mark when the outcome is
unknown; p09 did not address that case.

### What the tally proposed

Remove, once, only the mark this attempt introduced, only after a definitively
uncommitted write. In addition: a read back alone does not prove that a write
did not commit if a timed-out write can still complete later, so require
quiescence or a proven synchronous refusal, and if that cannot be proved, keep
the mark.

### What the challenge changed, and its evidence

- No panelist proposed the quiescence condition. The backend cannot observe it:
  legacy keychain calls are synchronous with no timeout of their own. Read
  literally, "cannot be proved" is always true, which reduces the proposal to
  "leave the mark".
- A refusal is observable without any Win32 code: the design defines it as a
  write known to be blocked, or one followed by a read back that succeeds and
  does not return the new value.
- A late write favours removing. After a "refused" save of 3 whose keychain
  write lands later, once the file is repaired:

  | Start | Leave | Remove |
  |---|---|---|
  | E, E empty | 3, the failed save's value; the next load deletes the hand edit | 2, the hand edit |
  | D equal | 3 | 1, the value before the save |
  | D | 3 | 3 |

  While the file is still unreadable both read 3.
- The challenge ran the design's model with the undo added. With paired faults
  the counts were 187 / 852 / 20,737 events and 9 / 19 / 66 rules, against
  170 / 776 / 18,166 and 9 / 18 / 63. No safety rule is broken outside state E
  under either choice; there are 39 new refusals under both; single-run events
  rose from 473 to 513.
- Because a code wrongly listed as "blocked" would trigger the undo after a
  write that may have landed, the blocked list must be an allow-list.

### The final call

**Remove the mark, on a definite refusal only.** In the row "keychain
available, file unreadable, key migrated": if the keychain write is on the
platform allow-list of blocked writes, or a read back succeeds and returns
another value, make one attempt to remove this key's `superseded` mark and
return the keychain's code whatever that attempt does. If the read back fails,
return `commit_unknown` and write nothing more.

The rule as steps, from the challenge, for a save in the row "keychain
available, file unreadable, key `migrated`, not `superseded`, not deleted"
(`S` is the state file, `K` the keychain, `v` the value being saved):

1. `S +superseded`. If refused: return the state file's code; write nothing
   else.
2. `K := v`. On success: committed.
3. On an error from step 2:
   - if the error is on the platform's allow-list of blocked writes, go to
     step 4;
   - otherwise read the key back. It returns `v`: committed. It returns
     anything else, or absent: step 4. The read back fails: return
     `commit_unknown` and write nothing more.
4. In fallback mode, if the file is readable now, continue as the fallback row.
   Otherwise make one attempt at `S −superseded` for this key only, under the
   same lock, on a freshly read state file. Whatever that attempt does, return
   the keychain's code.
5. Bump the readiness epoch on every attempt.

Allow-list of blocked writes: Linux, locked, no session bus, no provider, no
default collection; macOS, the design's locked and no-default-keychain classes;
Windows, `NoStorageAccess`, and after D4 codes 5 and 1223.

**Acceptance list for the design change.** These eleven cases must pass, for E
`(K=1, F=2, migrated)` and E empty `(K absent, F=2, migrated)`, both modes,
file unreadable, saving 3 (`F` is the value in the file):

1. Clean save: acknowledged, mark kept; reads 3 after repair; the next healthy
   load removes the file entry.
2. Blocked write, undo lands: refused; end state equals the start; reads 2
   after repair and after a healthy load; the file entry survives.
3. Refused write whose read back shows another value, undo lands: the same.
4. Write error, read back confirms: acknowledged; reads 3.
5. Write error, read back fails, landed or not: `commit_unknown`; mark kept;
   reads 3, or 1 (absent for E empty).
6. Undo refused: refused with the keychain's code; mark kept; reads 1 or absent
   after repair. Today's loss, now at two faults.
7. Crash after `S +superseded`: mark kept; reads 1 or absent. One fault,
   unchanged, pinned.
8. Crash after the undo: end state equals the start.
9. D, D equal, D empty: every refused endpoint whose undo landed equals its
   start.
10. Full audit with pairs: zero safety rules outside E; 39 new refusals; no
    acceptance test on event totals, which rise.
11. Oracle: a third value after `commit_unknown` is allowed in E and E empty
    only.

Assert on end states, not traces: the model keeps one trace per end state and
outcome, so the clean undo merges into the endpoint of "`S +superseded`
refused", and a case selected by trace finds nothing. The same change updates
the design's "no rollback step" paragraph, its open question, its accepted
residual and its named test case.

### What remains at risk

- The undo removes the loss only for a write that is known to be refused: that
  loss then takes two faults, the refusal and a failed undo (case 6). A crash
  between the two writes, and `commit_unknown`, can still lose a hand-edited
  value at one fault (cases 7 and 5).
- The undo is a read-modify-write of the state file. A second process exists
  and the lock is in-process only, so the undo can overwrite another process's
  state write, as every state write can today.
- A write that lands late still shows the failed save's value while the file is
  unreadable, under either choice.
- If #416 later becomes "keychain wins", state E and this rule go away.

## Found along the way

Facts the challenges established that are not decisions of their own. Line
numbers are at `fd2bb8dc`.

Marks, as the challenges use them: **[R path:line]** confirmed by reading;
**[P]** (or [P1] to [P5]) confirmed by probe on made-up data; **[NV]** not
verified. The probes are not committed. The storage probe replicates
`sessions/mod.rs:467-492` and `:701-730`; it does not run the app.

### Storage and test isolation

Paths are under `src-tauri/src/` unless shown.

- **F1. The 100-row cap.** `insert(0)` then `truncate(100)` drops the oldest
  rows, with content or trashed alike. [R `sessions/mod.rs:270-274`;
  `persistence/mod.rs:1626-1628`; read side `persistence/surreal.rs:248-250`]
  [P]. Tracked in
  [#637](https://github.com/Codeseys-Labs/audio-graph/issues/637).
- **F2. Other ways a real session can be unlisted.** (a) Registration is
  best-effort; writers are already running and the session records anyway.
  [R `lib.rs:402-410`; `commands.rs:13246-13248`] (b) The index lock is
  in-process only; every mutator, including a 30-second stats tick, rewrites
  the whole array, so a second process can overwrite a row just added.
  [R `sessions/mod.rs:35, 198-207, 279-295`; `persistence/mod.rs:3652-3659`]
  (c) A missing index reads as empty and the next registration writes a one-row
  index. [R `sessions/mod.rs:139`] (d) Permanent delete and trash purge, files
  first. [R `sessions/mod.rs:419-425, 816-820`] So "42 rows, under 100" does
  not show that no real session is unlisted.
- **F3. What trusts "not in the index".** The quarantine rule; the session list
  [R `commands.rs:11691-11697`]; trash purge, so a trimmed trashed row is never
  purged [R `sessions/mod.rs:384-390`]. Review, export and delete work by id
  without a row [R `commands.rs:11882-11888`; `sessions/mod.rs:784-800`];
  startup recovery scans folders
  [R `persistence/transcript_startup.rs:71-110`].
- **F4. Recovery scan plus cap.** The scan adds unlisted ids that have a
  recognised file, and can skip some; it sorts the index newest first. It does
  not trim: the next registration does, dropping the oldest rows past 100.
  [R `sessions/mod.rs:899-984, 1124-1141, 1248-1280, 270-274`] It runs only
  when the user asks. [R `src/store/index.ts:4723-4727`] On a root holding
  strays dated 2026-11-28 or 29, a scan followed by a registration can push the
  oldest real rows out. Never bulk-restore the quarantine; never re-run the
  quarantine rule once an index has reached 100.
- **F5.** `segment_count` is the in-memory buffer length at the last periodic
  tick, and can also come from recovery.
  [R `persistence/mod.rs:3634-3659`; `sessions/mod.rs:1142-1154`] It is weak
  evidence that a session is empty.
- **F6. The strict path check.** A non-blank stored path must equal the path
  derived from the current root. [R `sessions/mod.rs:477-491`] Added
  2026-11-27 (`f201ddb6`, #497); blank accepted since `86f18c76`, which is in
  `v0.1.0-rc.1`. [R `git log -S`, `git merge-base`] Strict readers never open
  the stored string; they return the derived path.
  [R `sessions/mod.rs:473-476, 499`] Traversal is stopped by id validation,
  derivation and the link check [R `sessions/mod.rs:472, 493-498`], not by the
  equality.
- **F7. What the check refuses today [P]:** another root; the same folder
  spelled in another case; the same folder in its canonical spelling (the probe
  machine's temp folder has two spellings); a relative value. Accepted: blank,
  forward slashes.
- **F8. Delete under a moved data root destroys, then fails.** The loop
  unlinks the current root's derived copies before it rejects the stale stored
  path, then the call returns an error and keeps the row, so a retry meets the
  same state. Purge has the same shape.
  [R `sessions/mod.rs:701-730, 805-814, 400-409`; P on a replica] This was
  shown on a replica of the loop, not on the built app. Tracked in
  [#638](https://github.com/Codeseys-Labs/audio-graph/issues/638).
- **F9.** Unknown fields in a row are dropped on rewrite; a row that omits a
  path field makes the whole index unparseable, so blank must be `""`.
  [R `sessions/mod.rs:55-79`; P] Putting a directory at `sessions.json/` makes
  the read fail with an error other than "not found" [P], registration fails,
  and the old build records unlisted. [R `lib.rs:402-410`]
- **F10.** Path-hashed keys belong to the dormant manifest kernel; no session
  has control files today. [R `sessions/mod.rs:744-746`;
  `persistence/session_artifact_manifest.rs:3010-3026`] The live hazard in a
  move is pending `.attempt` files.
  [R `persistence/transcript_startup.rs:91-108`]
- **F11. Test builds use the file credential backend at the real config
  folder.** [R `credentials/mod.rs:1700-1704, 810-815, 1756-1762`] On Windows
  that is the real `<roaming app data>/audio-graph`. Command tests redirect
  home and the data root [R `commands.rs:17880-17890`]. The IPC test sets the
  data root and `XDG_CONFIG_HOME` for its child
  [R `commands.rs:22364-22366`], which is why it is isolated on Linux and not
  on Windows. Which tests write a non-empty key there: **[NV]**. This is a
  candidate source of plaintext entries in a live `credentials.yaml`, the
  subject of #416's only field report; it is not an established cause. By file
  timestamps alone, the live credential file's modified time predates the
  late-November test runs, and the state file was replaced during a real app
  run. No file was opened, and timestamps cannot prove that no test wrote.
  Tracked in
  [#636](https://github.com/Codeseys-Labs/audio-graph/issues/636).
- **F12.** Roots are resolved at five call sites in four files.
  [R `credentials/mod.rs:811`; `models/mod.rs:554`;
  `settings/mod.rs:1906, 1914`; `user_data.rs:16`] An empty
  `AUDIOGRAPH_DATA_DIR` falls back to home [R `user_data.rs:26-30, 41-45`];
  the models folder falls back to the working directory
  [R `models/mod.rs:551-556`].
- **F13.** The six test folders come from an identifier whose cleanup runs only
  at the test's successful end. [R `commands.rs:22395-22397, 22656-22659`]
  End-to-end runs override the data root only [R `e2e/wdio.conf.ts:51, 67`];
  CI checks only the Linux home store [R `.github/workflows/ci.yml:409-419`].

### Dependency auditing and credentials

- **`cargo audit` 0.22.2 does not scan a path-sourced crate** [P4]: a
  path-sourced crate named `time` 0.1.43 was not reported; with a crates.io
  `source` line it was. The CI version is pinned at
  `.github/workflows/ci.yml:189`. This applies to any future vendoring.
- `keyring` resolves to 4.1.4 in the lock; the manifest's 4.1.1 is a
  requirement. [R `src-tauri/Cargo.lock:5836-5837`]
- The design document states that `master` reports the keychain's error whether
  or not the write landed.
  [R `docs/designs/legacy-credential-save-protocol.md:136`]
- The credential storage mode is chosen by an environment variable, and no
  script, end-to-end config or workflow was found that sets it.
  [R `src-tauri/src/credentials/mod.rs:1679-1716`] `README.md` and several
  other tracked documents mention the variable.
- Only the `reenter_credential` and `refresh_credential` recovery actions
  render text. [R `src/utils/runtimeDiagnostic.ts:234-278`;
  `src/i18n/locales/en.json:1706-1709`]

## Deferred to the next goal

Only D1's steps and D4 are acted on under #632. The rest is the next goal's
work.

D2 preparation, in order, each one pull request
([#639](https://github.com/Codeseys-Labs/audio-graph/issues/639)):

1. Remove the 100-row trim of the session index (three sites).
   [#637](https://github.com/Codeseys-Labs/audio-graph/issues/637).
2. One module resolves all four roots; in test builds all four resolve under
   the process temporary root; an empty or relative `AUDIOGRAPH_DATA_DIR` is an
   error. This is also the test guard, part 1
   ([#636](https://github.com/Codeseys-Labs/audio-graph/issues/636)).
3. Portable index: the reader accepts a stored path that is blank, equals the
   derived path, or ends in the managed `transcripts/<id>.jsonl` or
   `graphs/<id>.json` with no `.` or `..` component; new rows keep both path
   fields, as `""`; delete and purge check the row before the first unlink and
   unlink only derived paths. No existing row is rewritten.
   [#638](https://github.com/Codeseys-Labs/audio-graph/issues/638).
4. A layout marker reader: `<data root>/layout.json`; absent means 1; a refused
   (higher) or unreadable marker starts no writer and reports one closed code.
   Nothing is written into existing roots.
5. The models fallback to the working directory becomes an error;
   `docs/STORAGE.md` records the roots, the keychain service name and the
   identifiers as frozen.
6. Guard, part 2: one profile override for packaged end-to-end runs that
   covers every root and the packaged webview profile; CI compares all real
   roots on Windows and Linux before and after.
7. Release gate: a non-rc version tag needs an accepted ADR "layout before
   first release: migrate or freeze".

The next goal follows this order, the 100-row cap first (three sites, small)
and then the single resolver, which is also part 1 of the test guard; where
D1 (g) calls the guard the first work of the next goal, it means that the
guard's first pull request is one of the first two, not that it precedes the
cap.

D3 pull requests 2 to 5, in order (pull request 1 is D4):

2. [#521](https://github.com/Codeseys-Labs/audio-graph/issues/521): the freeze
   check and the dated rule. No Rust changes.
3. [#416](https://github.com/Codeseys-Labs/audio-graph/issues/416): Credential
   Health lists each key whose file value differs from the keychain's, with
   "use keychain value" and "use file value". Precedence unchanged.
4. [#546](https://github.com/Codeseys-Labs/audio-graph/issues/546) item 2: a
   committed save or delete followed by a client-sync failure returns success
   with a closed warning.
5. [#598](https://github.com/Codeseys-Labs/audio-graph/issues/598): design and
   model only, with the D5 rule and its cases. No Rust.

## What was not verified

- Nothing in any decision was exercised on macOS.
- Whether any test writes a key into the real `credentials.yaml`, or reads it.
- Which build the owner runs day to day.
- That Win32 refuses a write before it happens for codes 5 and 1312.
- The challenge's account of which Win32 codes a desktop user can realistically
  meet; it cites documentation as recalled, with no field data.
- That the quarantined files are all test fixtures, and that the session index
  was never replaced.
- That an unlisted session with no non-empty transcript holds no captured
  speech. C4 only counts such ids.
- Delete under a moved root on the built application.
- Compile time and CI minutes attributable to credential v2.
- Whether release signing secrets exist.
- Whether anyone runs the keychain-with-file-fallback mode.
- The credential digest's owed items A3, A4, C3 to C8, D3 and D4 were not
  re-checked against current code.
- The provenance of the empty `com.audiograph.app/models` folder.
