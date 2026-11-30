---
status: accepted
date: 2026-11-30
---

# ADR-0057: Resolve Anchored Note Speaker References

## Context and Problem Statement

Speaker names can change after a note is written. A rename, merge, or unbind
should update the attribution shown with the note. A name in a quote, task, or
human edit can be ordinary prose. Matching that text can assign one person's
words to another speaker.

The [speaker identity design](../designs/lazy-speaker-identification.md) used
re-projection for every relabel. This decision amends its Notes behavior in
sections 5.4 and 5.5. The graph fan-out and canonical basis rules still apply.

## Decision Drivers

- Keep each attribution tied to the turn and speaker origin that supplied it.
- Preserve stored words and replayable patches through identity edits.
- Keep user-confirmed names out of Notes prompt metadata.
- Bound the cost of label updates and model repair.

## Considered Options

- Write a reference for each attributed range and resolve it when the note is read.
- Re-project affected notes for every identity edit.
- Rewrite name-like phrases when displaying stored notes.

## Decision Outcome

The repository owner delegated this design decision to the working agent during
the continuation of [Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646).

Write a reference for each attributed range and resolve it when the note is
read. A Notes draft can copy a code offered for a specific turn. Trusted
compilation converts the code into stored fallback words and an anchor tied to
that turn and its speaker origin. Readers resolve the anchor against the
current speaker timeline. They render the stored fallback if the origin moved,
split, or lacks a usable confirmed name.

Use the [frozen speaker reference contract](../designs/note-speaker-references.md)
for prompt construction, scalar offsets, repair limits, and publication
ordering. With an empty offer table, preserve the legacy transcript and
pinned-fact formatting. An outline containing existing references still
neutralizes those ranges. An unmarked outline keeps its legacy bytes.

### Consequences

- Rename, merge, and unbind can update displayed names without a model call.
- Stored words remain readable by older clients. Unmarked prose remains literal.
- A correction that moves a cited turn can remove its displayed name. The
  work to re-project that note remains on [#257](https://github.com/Codeseys-Labs/audio-graph/issues/257).
- The model must copy an offered code. The executor makes one draft attempt
  and at most one repair attempt per job. Existing same-route wire retries
  can send additional HTTP requests within an attempt. The session can
  suspend speaker repairs after repeated poor results.

## Pros and Cons of the Options

### Resolve a stored reference

- The anchor gives readers enough evidence to distinguish attributed words
  from identical prose.
- The writer needs a compiler, stable range offsets, and reader compatibility.

### Re-project for every identity edit

- A fresh model pass can reconsider the whole note after a disputed attribution.
- Even a rename adds provider work and can change prose that the user already reviewed.

### Rewrite name-like phrases at display time

- Existing notes would gain a display overlay without a schema change.
- Phrases can refer to devices, people mentioned in speech, or quoted text.
  [The first implementation](https://github.com/Codeseys-Labs/audio-graph/pull/635)
  was closed after review found incorrect attributions.

## More Information

- [ADR-0050](0050-lazy-speaker-identity-relabels.md) defines the durable relabel batch.
- [ADR-0038](0038-route-llm-operations-through-a-single-skin-named-route-table.md)
  governs same-route model calls.
- [Goal #646](https://github.com/Codeseys-Labs/audio-graph/issues/646) tracks writer
  rollout and the display-based live session check.
