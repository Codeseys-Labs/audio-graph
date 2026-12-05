# Contract: speaker references in notes (#257), revision 1

Base: `master` at `6357c530`. Two pull requests. An implementer and a test author can each work from this file alone. "MUST" is binding. Clauses marked **[DC]** were not settled by the panel and are decided by the challenge, with the reason given. Rust paths are under `src-tauri/src/`.

## 1. Terms and the two invariants

1.1 **Turn**: one `TranscriptEvent` in a notes job's basis, identified by `(source_id, span_id)`.
1.2 **Winner** of a turn: `timeline::resolve_speaker(source_id, transcript_segment_id, span_id, &timeline::speaker_attribution_index(speakers))`. This is the join the transcript reader uses; this contract adds no other join.
1.3 **Origin** of a diarization span: `ClusterRef::origin(span)`, the tuple `(provider, timeline_id, speaker_id)`. **Canonical cluster** of a span: `span.identity.cluster_ref` when the span has an identity stamp, otherwise its origin.
1.4 **Stored words**: the text of a title or block exactly as persisted. For a reference, the stored words are its `fallback`.
1.5 **Reference**: one `NoteSpeakerRef` (4.2). Only trusted code creates one.
1.6 **Invariant I (names).** For every reference, every reader shows either its stored words or the `speaker_label` of the current winner of its anchored turn. It shows the second only under rule 7.4.
1.7 **Invariant II (prose).** Text outside a valid reference range is shown byte-for-byte as stored by every reader, under every label map. No code path derives a name from text.

## 2. What the model writes

2.1 Grammar (ASCII, case-sensitive):

```
mark     = "{{s:" speaker "-" turn "}}"
speaker  = 4HEX
turn     = 8HEX
HEX      = %x30-39 / %x61-66            ; 0-9 a-f, lowercase only
literal  = "{{l:" ltext "}}"
ltext    = 1*64LCHAR                    ; must not contain "{{" or "}}"
LCHAR    = any Unicode scalar except U+000A and U+000D
```

A mark is exactly 19 characters, for example `{{s:71f5-eb1771af}}`.

2.2 A mark may appear in `title` and `body` of `upsert_note`. It is not allowed in `tags` (5.5).
2.3 A literal declares that its text is not a speaker reference. It is stored as `ltext`, with no reference, and is never resolved.
2.4 No JSON schema changes. `projection_patch_strict_json_schema` and `projection_patch_draft_json_schema` MUST be byte-identical to their pre-change output.

## 3. What the model is shown (Notes jobs only)

3.1 **Offers.** `note_speaker_offers(events, speakers) -> NoteSpeakerOffers`, where `events` are the job's basis events as `ProjectionBasis::resolve_covered_events` returns them (before `resolve_prompt_speakers`) and `speakers` is the job's snapshot, filtered to the job's session exactly as `basis_events` filters it. A turn is **offered** when its winner exists and has an origin. For an offered turn:

- `T` = first 8 lowercase hex characters of SHA-256 over the UTF-8 bytes of the compact JSON array `[source_id, span_id]` (`serde_json::to_string(&(source_id, span_id))`).
- `C` = first 4 lowercase hex characters of SHA-256 over the compact JSON array `[provider, timeline_id, speaker_id]` of the winner's canonical cluster.
- `code` = `{{s:` C `-` T `}}`.
- `anchor` = `{ source_id, span_id, transcript_segment_id, origin }` with `origin` the winner's origin.
- `fallback` = `speakers.anonymous_label(&origin)` (3.2), or the literal `Unknown speaker` when that is absent, empty, longer than 64 scalars, or contains a control character.

Test vectors (confirmed by probe):

| Input bytes | Digest prefix |
|---|---|
| `["mic","deepgram:mic:12400"]` | `eb1771af` |
| `["mic","deepgram:mic:15800"]` | `e1a2b5f1` |
| `["system","deepgram:system:900"]` | `bed59caa` |
| `["deepgram","mic","0"]` | `71f5` |
| `["deepgram","mic","1"]` | `a483` |
| `["deepgram","system","0"]` | `c548` |

3.2 **Anonymous label of an origin.** `SpeakerTimeline` gains a side map `anonymous_labels: BTreeMap<ClusterRef, String>`, `#[serde(skip)]`, excluded from `PartialEq`, with `pub fn anonymous_label(&self, origin: &ClusterRef) -> Option<&str>`. `apply_validated_event` inserts `(origin, trimmed label)` when the applied revision has no identity stamp, has an origin, has a non-empty trimmed `speaker_label`, and the map has no entry for that origin. First seen wins. Relabel batches never insert. `replay` fills it through the same path. A stored fallback is therefore never a user-assigned name. **[DC]** Reason: three memos stored the label shown at write time, which freezes a person's name after an unbind or a correction; inline turn labels are not reliably anonymous (`speech/mod.rs:2099-2105`).

3.3 **Collisions.** If two offered turns with different `(source_id, span_id)` share `T`, neither is offered. If two different canonical clusters share `C`, no turn of either is offered.

3.4 **When the offer table is empty** (no speaker snapshot, or no turn has a winner, as in a local-clustering session), the user messages of the Notes prompt MUST be byte-identical to the pre-change prompt.

3.5 **When the offer table is not empty**, the prompt is built from a clone of the basis events in which every event has `speaker_id` removed and `speaker_label` set to its `code` if offered and removed otherwise. From that clone:

- hot turns: `format_transcript_events_json` as today;
- summary lines: `digest_line` as today, giving `[{{s:71f5-eb1771af}}] text`, or `[Unknown] text` for a turn without an offer;
- pinned facts: one line `speaker: CCCC` per distinct `C`, in first-appearance order (not one line per code).

Evidence judging keeps using the unmodified events. A named speaker and an anonymous one are indistinguishable in the prompt: no user-assigned name and no `Speaker N` label reaches a Notes prompt from metadata. Words spoken in a turn's `text` are untouched.

Example hot turn, the same whether or not the speaker has been named (other fields unchanged):

```json
{
  "span_id": "deepgram:mic:12400",
  "provider": "deepgram",
  "source_id": "mic",
  "speaker_label": "{{s:71f5-eb1771af}}",
  "text": "I'll send the draft by Friday."
}
```

Correct body for it: `- {{s:71f5-eb1771af}} agreed to send the draft by Friday`.

3.6 **Instruction.** The Notes operation guidance gains, after its last sentence and one space, the text in the block below, exactly: one line, 924 characters, ASCII, no trailing newline (confirmed by probe; the first 16 hex characters of the SHA-256 of its UTF-8 bytes are `435573416312ad0d`). It is part of the static system message and does not vary with runtime state. The Graph prompt is unchanged.

```text
Speaker references: a turn's speaker_label may be a code such as {{s:71f5-eb1771af}}. The four characters before the dash identify the speaker; the rest identify the turn. In `title` and `body`, to say who said, asked, decided or will do something, write the code of a turn in which that speaker says it, copied exactly with its braces, where a name would go: "- {{s:71f5-eb1771af}} agreed to send the draft". Never write "Speaker 1" or any other speaker label in its place, never alter, shorten or invent a code, and never put a code inside a quotation or in `tags`. A name spoken aloud in the transcript is ordinary text. To mention a numbered label literally, such as a device or a quoted phrase, write {{l:Speaker 1}}. If no turn has a code for the speaker, state the fact without saying who. The Document outline shows earlier speaker references as "the speaker"; when you send a section again, keep its title as shown.
```

3.7 **Prompt cost.** Static: +925 characters. Per offered hot turn: -13 against a `Speaker 1` turn with `speaker_id` `0`. Per offered summary line: +10 against `[Speaker 1]`. On a 380-turn fixture whose labels are all `Speaker 1` or `Speaker 2`, the Notes prompt MUST grow by at most 925 + 3,800 characters.

3.8 **Prompt ids.** Notes jobs record `projection_patch_v2` and `projection_patch_repair_v2`. Graph jobs keep `projection_patch_v1` and `projection_patch_repair_v1`.

3.9 **Outline shown to the next notes job.** `render_document_outline` renders each title and each preview from the **neutral text**: the stored text with every valid reference range (7.6) replaced by `the speaker`. The preview is the last line of the neutral body; truncation runs after the replacement. Bullet and character counts use the stored body. The outline never contains a name or a code.

## 4. Types

4.1
```rust
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteSpeakerAnchor {
    pub source_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_segment_id: Option<String>,
    pub origin: ClusterRef,
}
```
4.2
```rust
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteSpeakerRef {
    pub start: u32,       // Unicode scalar offset into the field, inclusive
    pub end: u32,         // exclusive
    pub fallback: String, // exactly the field's scalars [start, end)
    pub k: String,        // anchor key, 4.3
    pub anchor: NoteSpeakerAnchor,
}
```
Offsets count Unicode scalar values (`str::chars`; in TypeScript, `Array.from(text)`), never bytes or UTF-16 units. `Debug` for both types is manual and prints `start`, `end`, `k` only.

4.3 **Anchor key** `k` = first 16 lowercase hex characters of SHA-256 over the compact JSON array `[source_id, span_id, transcript_segment_id-or-null, provider, timeline_id, speaker_id]`. Vectors: `["mic","deepgram:mic:12400",null,"deepgram","mic","0"]` gives `7b6a9e0d4b4d8d76`; `["mic","deepgram:mic:12400","turn-3@final","deepgram","mic","0"]` gives `251e62c43da86fa0`.

4.4 New fields, all additive:

| Where | Field | Type | Serde |
|---|---|---|---|
| `ProjectionOperation::UpsertNote` | `speaker_refs` | `NoteSpeakerRefs { title: Vec<NoteSpeakerRef>, body: Vec<NoteSpeakerRef> }` | `#[serde(default, skip_serializing_if = "NoteSpeakerRefs::is_empty")]`, `#[schemars(skip)]`; each inner vector `#[serde(default, skip_serializing_if = "Vec::is_empty")]` |
| `MaterializedNote` | `title_speaker_refs` | `Vec<NoteSpeakerRef>` | `#[serde(default, skip_serializing_if = "Vec::is_empty")]` |
| `NoteBlock` | `speaker_refs` | `Vec<NoteSpeakerRef>` | same |

An absent or empty field means "no references": every reader shows the stored text. An operation, note or block without references MUST serialize byte-identically to the pre-change form. TypeScript mirrors: `upsert_note.speaker_refs?: { title?: NoteSpeakerRef[]; body?: NoteSpeakerRef[] }`, `MaterializedNote.title_speaker_refs?: NoteSpeakerRef[]`, `NoteBlock.speaker_refs?: NoteSpeakerRef[]`. `MaterializedNotes::SCHEMA_VERSION` stays 1.

4.5 **Materialization**, identical in Rust (`MaterializedNotes::apply_patch`) and in the frontend reducer (`applyProjectionNotesPatch`):

| Operation | Effect on references |
|---|---|
| `upsert_note` | `title_speaker_refs` = `speaker_refs.title`; the seeded `body` block's `speaker_refs` = `speaker_refs.body` |
| `upsert_note_block` | the new block has no references |
| `replace_note_text` | after the text edit, the edited block's `speaker_refs` is emptied; title references are untouched |
| `invalidate_note_block`, `invalidate_note`, `reorder_note` | unchanged |

**[DC]** Reason for emptying on `replace_note_text` instead of shifting ranges: neither it nor the block operations has a production emitter, and shifting would be offset arithmetic kept in step in two languages for a path nothing uses.

4.6 **Scrub.** Trusted code MUST set `speaker_refs` to its default on every `upsert_note` of a model draft before anything else reads it (in `parse_projection_patch_draft`, right after the JSON parse). Not an error, not counted. **[DC]** Reason: the draft parser accepts unknown and optional nested keys, so a model could otherwise write its own references (confirmed by probe).

4.7 The manual `Debug` of `ProjectionOperation`, `MaterializedNote` and `NoteBlock` prints only the number of references.

## 5. Compile: from the model's reply to stored text

5.1 **Order**, for Notes jobs, on fresh ingest only, never on replay: JSON parse; scrub (4.6); structural validation; ontology normalization; body normalization (`normalize_doc_body`); the non-empty-body re-check; **speaker compile** (5.2 to 5.6) for each `upsert_note`; **title carry-over** (5.7); the no-op filter (5.8). The compile runs in `trusted_projection_patch_from_model_json`, which has the job, the ledger and the snapshot, and rebuilds the offer table with 3.1 from the same inputs as the prompt.

5.2 The compile reads the title as the model wrote it and the body **after** normalization. **[DC]** Reason: normalization leaves a mark intact in plain text, bullets, possessives, backticks, emphasis, link text and after a heading marker, and deletes it only inside a link target, where the note simply has no reference (confirmed by probe). Protecting atoms before normalization buys nothing.

5.3 **Scanner**, left to right over a field; output text and references are built as it goes:

- At `{{s:`: if the next 15 characters are 4 HEX, `-`, 8 HEX, `}}`, this is a **mark**. Otherwise it is a **malformed atom** whose extent is `{{s:`, plus the longest following run of ASCII letters, digits, `-`, `_` and `:`, plus a following `}}` or `}` if present.
- At `{{l:`: let `j` be the first `}}` after it on the same line. If `j` exists and the text between satisfies `ltext`, this is a **literal**. Otherwise it is a malformed atom whose extent is the four characters `{{l:`.
- Anything else is copied.

5.4 **Emission:**

- mark whose code is in the offer table: emit its `fallback`; record a reference `{start, end, fallback, k, anchor}` at the emitted position;
- mark whose code is not in the table: fault `speaker_ref_unknown`;
- literal: emit `ltext`; remember its output range as a **literal range** (used by 5.6, not stored);
- malformed atom: fault `speaker_ref_malformed`.

5.5 **Limits.** More than 32 marks in one operation (title first, then body) is one fault `speaker_ref_too_many`. A `tags` entry containing `{{s:` or `{{l:` is one fault `speaker_ref_malformed` per entry.

5.6 **Numbered-label check.** Evaluated only when the offer table is not empty, on the compiled title and body, outside reference ranges and literal ranges. A match is: the letters `speaker` in any ASCII case; then one or more of U+0020 and U+0009; then one or more ASCII digits; where the character before the `s`, if any, and the character after the last digit, if any, are not an ASCII letter, digit or underscore. Each match is one fault `speaker_ref_bare_label`. Exemption: a title that is byte-equal to the existing note's stored title after 5.7. The check chooses no name and changes no text. Examples that match: `Speaker 1 said`, `speaker  12's`, `(SPEAKER 3)`, `E1 Speaker 2`. Examples that do not: `Speaker E1`, `loudspeaker 1`, `Speaker 1a`, `Speaker one`, `speaker_1`.

5.7 **Title carry-over.** If the note id already exists in the job's notes snapshot, the compiled title has no reference, and the compiled title equals the neutral text (3.9) of the existing title, then the operation's title becomes the existing stored title and `speaker_refs.title` becomes the existing `title_speaker_refs`. **[DC]** Reason: the outline is the only place the model sees its titles and it must re-send a title to update a section; without this every referenced title would decay to "the speaker…". The rule recognises an unchanged field by equality with what was shown; it resolves nothing.

5.8 **No-op filter.** An `upsert_note` is unchanged only if title, body, tags and heading level are equal as today, `speaker_refs.title` equals the existing `title_speaker_refs`, and either the existing note has exactly one block with id `body` whose `speaker_refs` equals `speaker_refs.body`, or it has no blocks and `speaker_refs.body` is empty.

5.9 Compiled text for the example in 3.5, with `Speaker 1` as the origin's anonymous label: body `- Speaker 1 agreed to send the draft by Friday`, one reference `{start: 2, end: 11, fallback: "Speaker 1", k: "7b6a9e0d4b4d8d76", anchor: {source_id: "mic", span_id: "deepgram:mic:12400", origin: {provider: "deepgram", timeline_id: "mic", speaker_id: "0"}}}`.

## 6. Validation, repair and failure

6.1 Closed codes, in priority order: `speaker_ref_malformed`, `speaker_ref_unknown`, `speaker_ref_too_many`, `speaker_ref_bare_label`. A draft's **fault count** is the total number of faults of all four kinds.

6.2 `trusted_projection_patch_from_model_json` takes a `SpeakerFaultPolicy`:

- `Repair`: a fault count above zero returns `ProjectionPatchDraftError::SpeakerReference { code, faults }` with the highest-priority code present. Nothing is stored.
- `Clamp`: never fails for a speaker fault. An unknown mark and a malformed `{{s:` atom are replaced by the text `Unknown speaker` with no reference. A malformed `{{l:` atom (the four characters) is removed. Marks beyond the 32nd are emitted as their `fallback` with no reference. A numbered label stays as written, with no reference. A `tags` entry is run through the same scanner with these replacements and no references.

6.3 `Display` of `SpeakerReference` is a fixed sentence per code and contains nothing from the draft:

- `speaker_ref_malformed: a speaker code or literal in title, body or tags is not written exactly. Copy the whole code, braces included, from a turn's speaker_label, or write a literal label as {{l:Speaker 1}}. Return every operation of your previous draft, changing only that.`
- `speaker_ref_unknown: a speaker code in title or body is not the speaker_label of any turn in this prompt. Copy the code from a turn in which that speaker says it, or state the fact without saying who. Return every operation of your previous draft, changing only that.`
- `speaker_ref_too_many: one section carries more than 32 speaker codes. Split it into subsections or attribute fewer statements. Return every operation of your previous draft, changing only that.`
- `speaker_ref_bare_label: title or body names a speaker by a numbered label instead of a code. Replace it with the code copied from a turn in which that speaker says it, or, if the numbered label is a literal mention, write it as {{l:Speaker 1}}. Return every operation of your previous draft, changing only that.`

For this error the repair message omits its usual last sentence ("Prefer the smallest operation set needed to repair the draft.").

6.4 **Flow** in `run_projection_patch_on_route`, the same for every backend. At most two model calls per job, as today.

| First draft | Then |
|---|---|
| Builds under `Repair` | Stored. One call |
| Fails with any other error | Today's behaviour, except that the repair draft is built under `Clamp` |
| Fails with `SpeakerReference` | One repair call on the same route. The **repair draft is used**, built under `Clamp`, only if all hold: the completion is usable; it builds without a structural error; its set of `(operation name, id)` pairs contains every pair of the first draft; its fault count is lower than the first draft's. **Otherwise the first draft is stored, built under `Clamp`.** A speaker fault never discards a reply |

A kept first draft records the draft prompt id and request id; a used repair draft records the repair ones; `tokens_used` is the sum of both calls in either case.

**[DC]** Reason: the panel's majority on numbered labels (3 of 5) was to accept after the repair; the normalizer's own rule is "clamp, never refuse"; discarding would cost a habitually non-compliant model every notes job.

6.5 **Spend cap.** A session counts consecutive speaker repairs after which the stored draft still had a fault. At 3, the first draft is built under `Clamp` directly for the rest of the session; the code `speaker_ref_repair_suspended` is logged once. A notes job whose first draft has no fault resets the count.

6.6 **Diagnostics.** Integers only, added to the existing per-job movement line: references stored, speaker repairs (0 or 1), clamped atoms, numbered labels accepted, first draft kept (0 or 1), offer collisions. No new log line, error or diagnostic event carries a speaker name, a label, a code, an id, note text, transcript text or a session id.

## 7. The resolver

7.1 One implementation, in Rust, in `note_speakers.rs`:

```rust
pub fn resolve_note_speaker_labels<'a>(
    anchors: impl IntoIterator<Item = &'a NoteSpeakerAnchor>,
    speakers: &SpeakerTimeline,
) -> (NoteSpeakerLabels, NoteSpeakerResolveStats);

pub struct NoteSpeakerLabels { pub speaker_revision: u64, pub labels: BTreeMap<String, String> }
pub struct NoteSpeakerResolveStats {
    pub spans_visited: u32, pub anchors_resolved: u32,
    pub resolved: u32, pub no_winner: u32, pub moved: u32,
    pub divided: u32, pub unconfirmed: u32, pub bad_label: u32,
}
```

7.2 It takes no transcript ledger and no note text. `speaker_revision` = `speakers.accepted_event_count`. `labels` maps an anchor key (recomputed from the anchor by 4.3) to a name, and holds only anchors that resolve.

7.3 Per call it builds, from `speakers.latest_spans` only: the winners index (1.2), and the **cohesion map** from each origin to the canonical cluster shared by all latest spans with that origin, or "divided" if they differ.

7.4 An anchor resolves to a name only if every step holds, in this order; the first failing step is counted and the anchor is omitted:

| Step | Condition | Stat when it fails |
|---|---|---|
| R1 | the anchored turn has a winner `w` | `no_winner` |
| R2 | `ClusterRef::origin(w)` equals `anchor.origin` | `moved` |
| R3 | the cohesion map gives one canonical cluster for `anchor.origin`, and it is `w`'s | `divided` |
| R4 | `w.identity` is present with `state == UserConfirmed` and a `person_ref` | `unconfirmed` |
| R5 | `w.speaker_label`, trimmed, is non-empty and has no control character | `bad_label` |

The name is that trimmed label. **[DC]** on R3: no connection epoch exists in stored data, so the tally's epoch rule is dropped; R3 is the rule that makes any partial division of a cluster (a future split command) fall back. **[DC]** on R4: `Bound` has no producer; it does not resolve until someone decides it should.

7.5 **What a reference shows:** `labels[ref.k]` when present, otherwise `ref.fallback`.

7.6 **Rendering**, in Rust (`render_note_text(text, refs, labels) -> String`) and TypeScript (`renderNoteText`, `src/utils/noteSpeakers.ts`), with identical results. A reference list is **valid** for a text only if: it is sorted by `start`; each `start < end <= scalar length`; no two overlap; each `fallback` equals the text's scalars `[start, end)`; no `fallback` contains U+000A. If the list is not valid, the function returns the text unchanged (the whole field, not just the bad entry). Otherwise each range is replaced by 7.5. The neutral text (3.9) uses the same validity rule with the replacement `the speaker`.

7.7 **Display of a note:** title = render(title, `title_speaker_refs`); body = the active blocks, each rendered with its own references, joined by two newlines; a note without blocks shows its stored body.

## 8. Readers

| Reader | Shows | From |
|---|---|---|
| Live document | display text (7.7) | the store's label map (9.4), when its session equals the notes' session; otherwise stored text |
| Notes panel | display text | same helper |
| Reload and review | display text | `SessionNotesArtifacts.speaker_labels` (8.2) |
| Copied Markdown | what the live document shows | the folded view |
| Export bundle | `notes` unchanged (stored words and references) plus `notes_display` (8.3) | 8.3 |
| Outline for the next notes job | neutral text, never a name or a code | 3.9 |
| Card-answer outline (titles only) | display titles | one resolver call over the title anchors with the live timeline; an empty map if the sessions differ |
| Accessibility | the DOM carries display text; the live region announces counts only | 8.1 |
| A build from before this change | stored words; never braces | serde ignores the fields |
| Any other reader of note text found during implementation | stored text, unchanged, and listed in the pull request description | |

8.1 **Fold.** `notesToOutline(previous, notes, labels)` puts display text in headings, leads and node text, and computes `contentHash`, `changedNodeIds`, `revisions`, `changedAtSeq` and `appendedAtTail` from stored text. Stored and display bodies are split with the same function; if their line counts differ for a note, that note is folded from stored text. A change of the label map alone therefore changes text on screen and yields no changed node and no announcement. `LiveDocument.tsx` refolds when either the notes or the map changes.

8.2 **Reload.** `SessionNotesArtifacts` gains `speaker_labels: BTreeMap<String, String>` (`#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]`; TypeScript `speaker_labels?: Record<string, string>`). It is the resolver's map for the anchors of the returned notes against the session's full verified speaker stream, read **whether or not a projection log exists**, behind the existing size ceiling. If there are no anchors the stream is not read. If the stream is missing or unreadable the map is empty and the code `note_speaker_labels_unavailable` is logged.

8.3 **Export.** `SessionExportBundle` gains `notes_display: Vec<NoteDisplay { id, title, body }>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`), one entry per active note with at least one reference, rendered with the map of 8.2. No schema version change.

## 9. Events, publication and bounds

9.1 New data event `note-speaker-labels` (`events::NOTE_SPEAKER_LABELS`), payload `{ "session_id": string, "speaker_revision": number, "labels": { [k: string]: string } }`. Full replacement. It carries names and nothing else from a note; it is the same class as `diarization-span-revision` and is never logged; its `Debug` redacts the values.

9.2 **Anchor index.** Per live session: the distinct anchors of the current materialized notes, and the set of their turn keys (`span_id` and, when present, `transcript_segment_id`). Rebuilt on every notes publish. It sits behind its own mutex, which is only ever taken last: no other lock is acquired while it is held.

9.3 **Emission**, all serialized by one lock per session, with non-decreasing `speaker_revision`:

- (a) after each notes publish, following `materialized-notes-update`;
- (b) after each relabel batch (rename, mark as self, merge, unbind): the map is computed while the speaker timeline lock that captured the graph snapshot is still held, and emitted directly after `graph-update`;
- (c) after an accepted diarization revision whose `basis_asr_span_ids` or `basis_transcript_segment_ids` intersects the turn keys: immediately if no resolver pass ran in the last 250 ms, otherwise one trailing pass 250 ms after the last one. A revision that intersects nothing runs no pass.

An emission is skipped when its `labels` equal the last emitted for the session, and a session with no anchors never emits.

9.4 **Frontend.** Store slice `noteSpeakerLabels: { sessionId, speakerRevision, labels } | null`. An event is applied only if the session is admitted (the existing `sessionAdmits` test) and either the held session differs or `speaker_revision >= held.speakerRevision`. The slice is cleared wherever the live notes are cleared for a new session.

9.5 **Bounds.** On the fixture of 280 notes, 380 turns (380 diarization spans, each citing one ASR id and one segment id) and 1,000 references over at most 380 distinct anchors:

| Quantity | Bound | Measured by |
|---|---|---|
| Per resolver pass | `spans_visited <= 760`, `anchors_resolved <= 380`, no ledger read, no note text read | `NoteSpeakerResolveStats`; the signature (7.1) |
| Per rename, merge or unbind | exactly 1 pass | pass counter in the test sink |
| Per correction that cites no referenced turn | 0 passes | pass counter |
| Any burst of accepted revisions within 1,000 ms | at most 5 passes; the last emitted map equals a fresh resolve within 300 ms of the last revision | pass counter and clock |
| Time per pass | p95 at most 10 ms in a release build, at most 100 ms in a debug build | 200 passes timed around the resolver alone |
| Staleness | a name stays on screen at most 300 ms after the revision that invalidates it is accepted | 9.3(c) |
| Repair calls wasted per session | at most 3 | 6.5 |

## 10. Compatibility

10.1 Notes written before this change have no references and are shown as stored, forever.
10.2 A rename writes nothing to notes, the notes cache or the projection log.
10.3 Transcript events, transcript hashes and `ProjectionBasis` are untouched. A patch's payload hash covers its references as part of the payload it is stored with.
10.4 Replay never compiles, normalizes or filters. References are replayed as stored.
10.5 **An older build opening a newer session** parses every record (the fields are ignored), verifies every hash (the log hashes the stored JSON), shows stored words, and may rewrite the notes cache without references. A newer build then rebuilds the view from the projection log when one exists, so references return. In a session with no projection log, references lost from the cache are gone and stored words are shown.
10.6 Graph jobs, graph prompts and every non-notes reader are unchanged.

## 11. The two pull requests

**PR 1: types, materialization, resolver, readers. Nothing writes a reference.**

| File | Content |
|---|---|
| `note_speakers.rs` (new), `lib.rs` | 4.1 to 4.3, 7.1 to 7.7, the anchor index |
| `projections.rs` | 4.4, 4.5, 4.7 |
| `projection_llm.rs` | 4.6 only, and the test that both schemas are unchanged |
| `events.rs`, `state.rs`, `speech/mod.rs` | 9.1 to 9.3 |
| `commands.rs` | 8.2, 8.3, card-answer outline |
| `src/types/index.ts`, `src/store/index.ts`, `src/hooks/useTauriEvents.ts` | types, reducer (4.5), slice and fence (9.4) |
| `src/utils/noteSpeakers.ts` (new), `src/session/SessionViewProvider.tsx`, `src/session/reviewStore.ts` | 7.6, 7.7, the label map in the session view |
| `src/components/workspace/liveDocumentModel.ts`, `LiveDocument.tsx`, `src/components/NotesPanel.tsx` | 8.1, display text |

After PR 1 alone a user sees **no change**: no note has a reference, no `note-speaker-labels` event is emitted, prompts are identical.

**PR 2: the writer.**

| File | Content |
|---|---|
| `projections.rs` | 3.2 |
| `projection_llm.rs` | 3.1, 3.3 to 3.9, 5, 6.1 to 6.3 |
| `llm/executor.rs`, `speech/mod.rs` | 6.4 to 6.6, 3.8 |
| `docs/adr/0057-…`, `docs/designs/lazy-speaker-identification.md` 5.4 and 5.5, `CHANGELOG.md`, the real-session report under `docs/ops/` | the amendment: a marked reference is resolved when read; rename, merge and unbind need no re-projection; a correction that moves a cited turn still does |

After PR 2: notes written from then on show a speaker's current name wherever the model attributed with a code, and follow later renames.

## 12. Acceptance tests

Fixtures use made-up names. "Canary" means a unique string planted as a speaker name, in note text and in transcript text.

**PR 1**

1. An operation, a note and a block without references serialize byte-identically to golden strings captured before the change.
2. An operation, a note and a block with references round-trip; field names and nesting equal 5.9.
3. A copy of the pre-change structs parses JSON written with references and yields the stored text.
4. A draft whose `upsert_note` carries `speaker_refs` produces a patch with none. Both model-facing schemas contain no `speaker_refs` and equal their pre-change output.
5. Materialization follows 4.5 for each operation; replaying the log reproduces the same references.
6. One shared JSON fixture of patches gives equal notes from the Rust materializer and the frontend reducer, including after `replace_note_text` and `upsert_note_block`.
7. Rendering: each invalid case of 7.6 alone returns the whole field unchanged; a valid list is spliced; Rust and TypeScript agree on a table that includes an emoji and a combining mark before the reference.
8. Anchor key vectors of 4.3.
9. Resolver: one test per step R1 to R5 failing, each with the stat of 7.4, and one where all hold.
10. Rename and second rename show the current name.
11. Two names exchanged: each reference shows its own cluster's label.
12. Merge into a named cluster shows that name; merge into an anonymous cluster shows stored words; a second merge (A into B, B into C) shows C's name.
13. Unbind shows stored words; unbind after a merge shows the reference's own stored words, not the restored label.
14. A correction that moves one cited turn shows stored words for references on that turn only; moving it back restores the name.
15. A correction that moves every cited turn shows stored words for every reference.
16. Reconnect: a span id and origin tuple reused by a later connection resolve as the transcript reader resolves that turn (this pins the limit in 13.4).
17. **F1 / N1.** Two sources both display `Speaker 1`; both are renamed; one source's earliest turn is corrected and its label revised. A note with references to each source never shows the other source's name, live and after reload.
18. **F2, F3, F4, N2, N3.** Notes without references whose text contains `Speaker 1` in a quotation, in code, in `Speaker 1 AND 2`, in a Spanish and an Arabic list, in `Speaker 1's and, on the opposite wall, 2's`, the name `Speaker E1`, and `E1 Speaker 2`: display equals stored text byte-for-byte under any label map, including a map that holds every key in the session.
19. **F5.** With a second thread changing the timeline during a relabel's emission, the emitted map's `speaker_revision` is the revision at which the graph snapshot was captured.
20. **F6.** File-backed, in a fresh process: a notes cache with references, a speaker log with a rename, no projection log. `speaker_labels` carries the name. With an unreadable speaker log: an empty map and stored words.
21. Live equals reload: for one state, the emitted map equals `speaker_labels`.
22. **N4.** A newly received span that wins a referenced turn's key produces a new event within 300 ms; after quiet, the emitted map equals a fresh resolve. A revision that touches no referenced turn runs no pass.
23. 100 intersecting revisions within one second cause at most 5 passes and a correct final map.
24. Bounds of 9.5 on the stated fixture (the timing rows run in a release build).
25. Frontend fence: a lower revision and another session are dropped; an equal revision is applied.
26. Live document and Notes panel show the name; a label-map change alone gives no changed node, no revision bump and no announcement; copied Markdown equals what is displayed; names such as `- Bo`, `# Al` and `$& x` do not change the number of lines or nodes.
27. Export: `notes` equals the stored notes; `notes_display` holds the rendered text. Card-answer outline shows the display title.
28. **N5.** Captured logs across tests 10 to 27 contain no canary. `Debug` of every new type contains no canary.
29. A session whose notes have no references emits no `note-speaker-labels`.
30. Property test of Invariant I over random sequences of renames, merges, unbinds and corrections.
31. Mutation check, reported in the pull request: with step R2 removed, tests 14, 15 and 17 fail; with the `fallback` equality of 7.6 removed, test 7 fails.

**PR 2**

32. Offer codes equal the vectors of 3.1; a turn without a winner has no offer; a `T` collision and a `C` collision remove the stated offers.
33. The same fixture with and without a rename gives byte-identical Notes prompt messages. No canary name and no `Speaker <digits>` appears in a Notes prompt outside a turn's `text`. The Graph prompt equals its pre-change bytes.
34. With an empty offer table the Notes user messages equal their pre-change bytes.
35. The instruction equals 3.6 (924 characters) in the Notes system message and is absent from the Graph one. Prompt growth obeys 3.7.
36. Compile table: a mark alone, in a bullet, before `'s`, in backticks, in bold, as link text, after a heading marker, two on a line, across lines, after an emoji: stored text and references as specified. A mark inside a link target leaves text without a reference and no fault.
37. `{{l:Speaker 1}}` stores `Speaker 1` with no reference and no fault.
38. Each fault code under `Repair` returns its code; `Display` equals 6.3 and contains no canary from the draft.
39. `Clamp` outcomes of 6.2 for each kind; the 33rd mark is plain text.
40. Numbered-label pattern: the matching and non-matching examples of 5.6; not evaluated with an empty offer table; the unchanged-title exemption.
41. Flow of 6.4 with a stub route, for each row: repair used when better; first draft kept when the repair is not better, drops an operation, fails to build, or the call fails; never more than two calls; identical on a strict-schema route, a JSON-object route and a downgraded route.
42. Spend cap of 6.5.
43. Title carry-over of 5.7, and its negative (a changed title replaces title and references).
44. No-op filter of 5.8.
45. Outline: references become `the speaker` before truncation; no canary name and no code appears in the outline.
46. A speaker named before their first mention gets the anonymous label as `fallback`, never the name; an origin with no anonymous label gets `Unknown speaker`.
47. Replaying a stored patch does not compile it.
48. End to end with a recorded model reply: stored, then rename, exchange, merge, unbind; live document, Notes panel, reload in a fresh process, export, copied Markdown and card-answer outline all agree at each step.
49. Captured logs across tests 32 to 48 contain codes and integers only.
50. **Real session (check c).** Production route, about 25 minutes, two speakers, both renamed about 8 minutes in; each speaker makes at least two commitments before and two after the rename. At Stop + 120 s, and again after reload in a new process, over the display text of every active note written under `projection_patch_v2` or `projection_patch_repair_v2`:
    - (a) zero matches of the 5.6 pattern whose label is the anonymous label of a cluster that is user-confirmed at that moment;
    - (b) at least one reference resolving to each renamed speaker's name;
    - (c) display text at Stop + 120 s equals display text after reload;
    - (d) reported, never exempted: notes with no reference; the resolver's `moved`, `divided`, `unconfirmed` and `no_winner` counts; numbered labels accepted; clamped atoms; first drafts kept; repairs; whether repairs were suspended. If (a) fails, the report names which of these classes caused it.

## 13. Left out, and what stays open on #257

13.1 **Re-attributing a note when a correction moves a cited turn.** The reference shows stored words; no re-projection. This is the original acceptance of #257 and stays open there.
13.2 **Sessions diarized by local clustering.** Its spans cite no transcript ids, so no turn has a winner, no code is offered and such sessions behave as today.
13.3 **Split.** No command exists. R3 makes every reference to a divided origin fall back; a split command must refine that.
13.4 **Reconnect.** A provider that restarts its numbering reuses the origin tuple; notes then show what the transcript shows. Decided with #643.
13.5 The source qualifier (`[hex]`) is not added to a stored fallback; two sources can both read `Speaker 1` while anonymous. **[DC]** Reason: it is prompt-only today and unreadable in a note.
13.6 References in tags; references written by block operations; range shifting on edits; the `Bound` state.
13.7 A notes cache rewritten by an older build in a session without a projection log (10.5).
13.8 Whether synthesis or session search read note text was not established; the last row of section 8 covers any that do.

## Erratum for PR 1, 2026-11-30

For 9.2, 9.3(c), 9.5 and tests 22 and 23, a revision touches a referenced turn if its old or new basis cites an indexed key, or its change to the population of canonical clusters for an indexed origin changes that origin's cohesion. Both can invalidate a name under 7.4. Apply the same 250 ms coalescing window and trailing refresh. An unrelated revision still schedules zero passes.

Regression fixtures: remove the sole winning span's cited key in its next revision. Separately, change an uncited sibling of the same origin to a different canonical cluster, then restore it. Each invalidation must yield stored words and the restoration must yield the confirmed name. A sibling revision that keeps the same origin and canonical cluster and cites no indexed key must schedule zero passes.

Test 16 and 13.4 cover legacy provider identities. Issue #643 scopes replacement Deepgram connections for future data.

Section 8.2 applies after the notes view passes its existing canonical admission checks. When the speaker stream is needed only for display, a missing or unreadable stream yields stored words and the closed diagnostic. If a corrupt stream prevents verification of the projection evidence itself, the existing canonical reader still refuses that historical view. Export retains its existing canonical evidence checks.

## Erratum for PR 2, 2026-11-30

The [writer review](https://github.com/Codeseys-Labs/audio-graph/pull/656) found cases where a speaker-only edit could erase stored content. The owner delegated the resolution under [Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646).

- In 5.7, a raw title with no speaker syntax that exactly matches the text shown for the existing anchored title also carries it forward. Use that section's actual heading or ids-only entry after whitespace collapse and truncation. A title counted but omitted supplies no rendered text for this rule.
- In 5.8, an otherwise identical upsert with no body references is also a no-op when every existing block is reference-free. This preserves block identities on notes whose joined body has stayed the same.
- In 5.1 and 6.2, a title or body made blank by compiling speaker syntax is unusable. A valid whitespace-only literal that leaves a field blank adds one `speaker_ref_malformed` fault. A malformed atom already counted in that field incurs no second fault for the blank. When the first draft is kept under `Clamp`, omit the unusable upsert and retain the sibling operations and stored section.
- In 6.3, the fixed malformed instruction says to use speaker codes and literals in titles or bodies, and to use plain text or remove the tag when speaker syntax appears in a tag.
- In 6.4, a speaker repair must retain the first draft's operation identities and may add a section to split an attribution-heavy note. It cannot introduce a new `delete_note` identity. A repair that still produces any blank upsert is unusable.

An upsert's body may deliberately replace earlier prose. The last-line preview alone cannot distinguish that intent from an echo, so preview-based body carry-over stays open on [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257).
