# Panel decision: speaker names after a reconnect (2026-12-05)

| | |
|---|---|
| Date | 2026-12-05 |
| Tracking issue | [#667](https://github.com/Codeseys-Labs/audio-graph/issues/667), item C2 |
| Issue decided | [#666](https://github.com/Codeseys-Labs/audio-graph/issues/666) |
| Code reviewed | `8eaf8388` |
| Decision that stands | [#643](https://github.com/Codeseys-Labs/audio-graph/issues/643) and [#649](https://github.com/Codeseys-Labs/audio-graph/pull/649): speaker identities are never carried across a reconnect without the user |

"Seat" means one panelist; "lab" means the organisation whose model held the
seat. Three seats from three labs (OpenAI, Anthropic, Google) each read the
code and answered alone, without seeing another answer. The owner's standing
instruction is that open design questions are not sent to the owner: a panel
decides and the record says why.

## The question

When the speech provider's connection is replaced during a session, the new
connection starts with fresh speaker identities. Names the user confirmed stay
on the earlier speech; the same people then appear as new anonymous speakers,
and nothing says why. What should the app tell the user, and how should it
offer to link the new speakers to the names?

## What all three seats found in the code

- The backend knows exactly when a replacement connection is accepted. Speech
  from a replacement connection carries a connection number in its saved
  timeline and speaker ids, and the anonymous numbering continues instead of
  starting again. Only the one provider path that #649 changed does this.
- The interface is told only that the pipeline is reconnecting and then
  running again. Nothing tells it that identities were reset.
- The existing "Same as" control merges two speakers. The merge is saved,
  later speech from the merged speaker takes the name, transcript rows follow
  it live and after reload, note references that are anchored to a speaker
  resolve to the name, and the live temporal graph is re-attributed.
- **A wrong merge cannot be undone today.** "Not this person" acts on the
  whole merged group, so it would also strip the name from the speech before
  the reconnect. A one-click link must not ship without an undo that detaches
  only the speaker that was linked. The relabel batch kind this needs already
  exists and has no producer.
- No signal in the app today can rank the candidates. Provider numbering
  follows the order of first speech, talk share is weak evidence, and no voice
  comparison runs for provider-labelled speech.
- None of the remaining work on #257 is needed for a re-link to show.

Two seats also found that the live store keeps the last 500 speaker revision
events, not the last revision of each span. A merge re-sends every span of
both speakers, so in a long session older rows can lose their names. This was
read from the code and not reproduced.

## Decision

1. **Tell the user in two places.**
   - A marker in the transcript at the point where a replacement connection's
     speech begins, live and in review. It stays. It is ordinary text in the
     transcript log, so it is announced once and never takes focus.
   - A notice on the speaker panel, live only, while at least one anonymous
     speaker from after a reconnect exists and at least one name was confirmed
     before it. It can be hidden; it comes back on another reconnect and goes
     away when nothing is left to match.
   - Wording is plain and does not blame the user or call any match likely.
     The marker also says where to act, because the panel is closed on narrow
     layouts.
2. **Offer the re-link with one click.** On each anonymous speaker from after
   a reconnect: one button per name confirmed on an earlier connection of the
   same audio source. Nothing is preselected. Names not yet linked on this
   connection come first, then most speech first, then by name. At most four
   buttons; the existing "Same as" list keeps the rest. A name stays offered
   after use, because a provider can split one person in two. One click calls
   the existing merge; there is no confirmation dialog because there is an
   undo.
3. **Undo detaches one speaker.** A new command separates one linked speaker
   from the group it was merged into: its speech returns to its own anonymous
   label, later speech from it stays anonymous, and the name and every other
   link stay as they were. It is saved as an appended batch like every other
   speaker edit.
4. **Boundaries are derived, not stored.** The marker and the notice come from
   the connection number that is already saved with each speaker revision.
   One Rust rule reads it; the interface gets it as data and does not parse
   ids. Nothing new is written to a saved session. A session saved before #649
   carries no connection number and shows no marker; a session saved since #649
   shows one wherever a replacement connection's speech begins. The same rule
   serves live and review.
5. **No automatic suggestion in this round.**
6. **Fix the 500-event limit with this work.** The live store keeps the latest
   revision of each span.
7. **Check one thing before building on the connection number.** One seat read
   that the connection number starts at zero again when capture is stopped and
   started within one session, which would reuse speaker ids and carry names
   over silently, against #643. The first pull request verifies this with a
   test. If it is true and the fix is small, it is fixed there; if not, it is
   filed and the marker rule says what it does in that case.

## Split

- **Pull request 1, backend and store.** The connection number and the list of
  linked speakers on each speaker the panel is given; the separate command
  with closed error codes; the store keeping the latest revision per span; the
  stop-and-start check.
- **Pull request 2, interface.** The marker, the notice, the buttons, the
  separate control, English and Portuguese strings, keyboard and screen-reader
  behaviour, and one refresh of the panel per batch of revisions instead of
  one per revision.

## Where the seats differed, and what was chosen

| Point | Seats | Chosen |
|---|---|---|
| Source of the boundary | OpenAI: a new saved boundary record and a marker even before new speech. Anthropic: derive from saved ids, nothing new. Google: a new live event, and derive on reload. | Derive only. One rule for live and review, nothing new saved, and it fits two pull requests. The marker therefore appears with the first speech after the drop, not during silence. |
| Order of the names | OpenAI: by name. Anthropic: most speech, then name. Google: not yet linked first, most speech, name. | Google's order. It is fixed and explainable, and nothing is labelled as likely. |
| Opening the panel from the marker | OpenAI and Google: a control on the marker. Anthropic: defer, it needs shell state lifted. | The marker names the panel in its text. A control that opens it is added only if it fits the second pull request. |

## What the proof run must show

Confirm two names; force a reconnect; after more speech the marker and the
notice are there; one click links one new speaker; a row from after the drop
that was already on screen changes to the name, and so does that speaker's
next turn; a row named before the drop still shows its name; after reload the
marker and the names are still there.

## Deferred

- Ranked suggestions and voice matching.
- A saved boundary record, which would show the marker during silence and
  would not depend on the id format.
- Note prose that has no speaker reference, and "Speaker N" nodes already
  written into the projected graph.
- Re-linking in a session that is no longer the current one: the speaker
  commands work on the live session only.
- Reconnect boundaries for other providers: they do not mark a replacement
  connection in their ids, and the notice must not claim a reset for them.
