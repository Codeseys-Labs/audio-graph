# Panel decision: a rename in the saved graph, and a retry at Stop (2026-12-06)

| | |
|---|---|
| Date | 2026-12-06 |
| Tracking issue | [#748](https://github.com/Codeseys-Labs/audio-graph/issues/748) |
| Issues decided | [#735](https://github.com/Codeseys-Labs/audio-graph/issues/735), [#679](https://github.com/Codeseys-Labs/audio-graph/issues/679) |
| Code read | `master` at `857887af` |

"Seat" means one panelist; "lab" means the organisation whose model held the
seat. Four seats from four labs each read the repository and the two issues and
answered alone, without seeing another answer: GPT-6.2 Astra (OpenAI), Claude
Opus 5.5 (Anthropic), Gemini 4 Neon (Google) and Kimi K3.1 Pro (Moonshot AI).
The owner's standing instruction is that an open design question is not sent to
the owner: a panel decides and the record says why.

Statements about the code below are the seats' readings unless the section
"What the orchestrator checked" lists them.

## Question A: how does a speaker rename reach the saved graph? (#735)

A rename during a session reaches the live graph and the notes. In the saved
graph the speaker's node keeps the anonymous label it was created with, and the
new name appears only if a later model patch writes it, as a second node. Two
real runs on the same source gave both results.

### What all four seats chose

- **Trusted code ties the node to its speaker when the patch is accepted.** The
  model never writes that tie: the field is left out of the model's schema and
  removed from model output. It is stored on the operation and on the node as
  an optional field, so a replay needs nothing that was decided later.
- **The identity is the speaker's origin:** the `ClusterRef` of provider,
  timeline and speaker id. A rename, a link, an Undo and a split do not change
  it. A reconnect gives the returning speaker a new origin.
- **An upsert that carries an origin goes to the node of that origin first.**
  It keeps that node's id and records the redirect as a merge across ids does
  today, so the edges of the same patch reach it. The front end's copy of the
  apply logic does the same, and one fixture holds both to the same result.
- **Sessions saved before the change get no identity.** They replay to the same
  graph and show the names they stored. Guessing an identity from a name could
  not tell a speaker from a person who was only mentioned.
- **Free text is left alone:** a description or an edge label that mentions an
  old label is not rewritten.
- **Two pull requests.**

### Where the seats differed

| Question | Seats | Decision |
|---|---|---|
| Where does the correction live? | Three seats: nowhere in the patch history; the name is resolved from the speaker revisions when the graph is read or shown. One seat (Moonshot AI): a trusted correction operation is written at the rename, and rebuilt on replay if a crash lost it. | **Resolved when read.** The speaker log stays the only record of who a speaker is. A correction patch is a second durable write that has to be ordered against jobs in flight, a new operation is unknown to older readers, and a merge written into the history has to be undone by another write. |
| How is a node tied to its speaker when the patch is accepted? | Two seats (OpenAI, Google): the Graph prompt gets the turn codes Notes use, and a participant's node must be named by its code. Two seats (Anthropic, Moonshot AI): no prompt change; a `person` node whose name equals a label that this job's prompt showed is tied to the speaker who carried it. Moonshot AI adds the turn the node cites as evidence. | **By the label the prompt showed, with the cited turn to break a tie. No prompt change in this goal.** The reasons are below the table. |
| Two origins of one person, after a reconnect and a link | One seat: two nodes that show the same name. Two seats: one node in the view, two in storage. One seat: merged in the history. | **One node in the view, two in storage.** Two nodes with one name is the defect a user would report, and an Undo costs nothing when storage never merged them. |
| What the tie holds | Two seats: the origin. Two seats: the origin and one turn, as a note reference does. | **The origin.** A node stands for a speaker across the whole session; pinned to one turn it would lose its name when a provider revision moves that turn. |
| Where the name is resolved | Two seats: in the backend, which hands out a resolved graph. One seat: the backend hands out labels beside the graph and the front end resolves. | **At each place the graph is shown or exported, never in what is stored or applied.** The front end applies patches to its own copy of the graph (`projection-patch`, then a full `materialized-graph-update`), so a resolved graph must not become the input of an apply. The implementer chooses the wiring under that rule. |

Why the label and not a code, with two seats on each side:

- **The stored form is the same under both.** Only the step that finds the
  origin differs, so codes can replace it later with no change to saved data.
- **The label is what the model already writes.** In the first Goal 5 run the
  saved graph received 28 and 13 node upserts under the two anonymous labels
  before the rename, and 24 under the first new name after it, each as one
  node. A code is a new demand on the model in a JSON name field, and the seat
  that proposed it named that as what it is least sure about.
- **People in a conversation name each other.** When the model writes a
  speaker's current label for such a mention, the label rule lands it on the
  speaker's node. Under codes a mention written as a plain name becomes a
  second node beside it.
- **A miss is safe.** A node that is not tied behaves as it does today.

### The design

1. **The tie.** `UpsertGraphNode` and `MaterializedGraphNode` get an optional
   speaker origin. Model output never supplies it.
2. **Finding the origin, when a Graph job is accepted,** from the speaker
   snapshot that was pinned for that job and produced its prompt:
   - only for a node whose type is `person` after normalization;
   - the candidates are the origins whose label in that prompt equals the
     node's name, compared trimmed and without regard to case;
   - candidates that are one speaker (one origin, or several origins of one
     linked group) tie the node; the origin is the one that spoke the turn the
     node cites when that turn is among them, and the group's canonical origin
     otherwise;
   - candidates that are different speakers under one label tie the node only
     when the cited turn was spoken by one of them;
   - with no candidate the node stays as it is today.
3. **Apply.** An upsert with an origin goes to the active node of that origin.
   When there is none it makes a new node and never takes over a node by its
   name. An upsert without an origin follows today's matching, and never
   removes or changes the origin a node has. The stored name stays what the
   patch wrote.
   - **The redirect follows the id rules that exist.** Inside the patch, the
     id the model wrote leads to the speaker's node, so that draft's edges
     reach it. In a later patch that id leads there only while no node carries
     it as its own: an id that has its own row keeps meaning that row. This is
     the order `resolve_graph_node_id` has today (the patch's own redirects,
     then a row under the id, then `id_aliases`), and the design does not
     change it.
   - **A node made untied stays untied.** When different speakers shared a
     label and the cited turn could not tell them apart, the node is made by
     today's matching. A later upsert for one of those speakers that is tied
     does not adopt it, because that would be a takeover by name: the two
     stand side by side. Each Graph job logs how many `person` upserts it
     left untied for this reason, and the kit counts such nodes at every
     sample.
4. **What a tied node shows.** The current name of its origin when all spans of
   that origin belong to one group and the user confirmed that group; the
   origin's anonymous label in every other case. This is the rule Notes use.
5. **Linked origins.** Tied nodes whose origins belong to one confirmed group
   are shown as one node: the node of the group's canonical origin, or the
   earliest in graph order when that origin has no node. Edges move with them.
   An edge whose two ends the fold brings onto one node is dropped; an edge
   that already ran from a node to itself is kept. Parallel edges of one
   relation become one, in a fixed order.
6. **Readers.** The pane after Stop, the review after a relaunch, the export
   and the saved-graph view of a running session show the resolved form. The
   last follows a speaker revision without waiting for a patch.
7. **Codes only.** New events, errors and log lines carry closed codes and
   counts, never a name.

Cut into two pull requests: the write side (1 to 3, in Rust and in the front
end's reducer, with the replay and old-session fixtures), then the read side
(4 to 6). If the fold of item 5 does not fit, it is filed and the rest ships.

### What would show this decision wrong

- **The model writes a variant of the label** ("Speaker 1 (host)", a first name
  for a full name). That node is not tied and can stand beside the speaker's.
  The real run reports, per renamed speaker and per sample, the nodes still
  under the old label and their edges. If that number is not zero, the turn
  codes are the next step.
- **A mentioned person has a speaker's exact name.** The cited turn only helps
  when it was spoken by someone else. Not expected in the proof audio.
- **A person was written under a name before a speaker got that name,** for
  example a guest who is introduced before the user names the speakers. That
  earlier node is untied and keeps its id. After the rename the speaker's
  node shows the same name beside it, and a later edge that uses the earlier
  node's id lands on the earlier node. The real run counts, at every sample,
  the untied `person` nodes whose name equals a confirmed speaker's name. If
  that number is not zero, the view's fold of item 5 can take them in, or the
  turn codes settle it.
- **The fold changes edge ids** that the graph view keys on. The seat that
  proposed it named this as its open point.

## Question B: should Stop retry a failed final Notes or Graph job once? (#679)

At Stop a lane gets a job for the last transcript when the scheduler starts
one or already runs one. If that attempt fails, nothing ever produces the
missing patch: the session stays one span short in that lane, with a true
notice. A lane can also get no job at all. When the last transcript already
failed shortly before Stop, the ordinary retry (60 s after the failure,
ADR-0045) is still waiting, Stop drops the wait, and the lane is `job_failed`
at once. The same holds when that transcript has used its three attempts. In
three real runs between 0.3 % and 1.9 % of the jobs of a lane failed, and in
one run the failed job was the last.

### Decision: one retry, inside the deadline Stop already has

Three seats chose a retry. One seat (OpenAI) chose to keep one attempt: the
runs do not show that a second attempt succeeds, and an explicit catch-up in
the review of a stopped session would be the better place. The retry is
adopted because it is bounded by a deadline that exists, costs nothing when
the first attempt succeeds, and a session that ends one span short is
permanent. From the dissent it takes a measurement: every retry is logged with
its cause and its outcome, so the next runs show how often it helps. If it
mostly fails, the next step is the catch-up action and
[#750](https://github.com/Codeseys-Labs/audio-graph/issues/750), not a second
retry.

| | |
|---|---|
| Count | One retry per lane per Stop: once Stop is requested, a lane starts at most one job for a basis that has already failed. That job counts against the three attempts a basis has (ADR-0045), and none is started when they are used up. |
| What is retried | A job that fails during the pass, and a basis that failed before the pass whose ordinary retry was still waiting (see "Added after the review" below). Always a new job with a new draft. The failed patch is never applied again. |
| Basis | The same frozen basis of the pass, and only while it is still the ledger's current basis. |
| Deadline | The 60 s of the pass, never extended. A retry starts only when at least 15 s are left: the slowest accepted patch of the two Goal 5 runs arrived 13.1 s after its final, holdback included. |
| Pause | After a provider or transport failure, at most 1 s before the new call, and the lane's ownership is checked again. |
| Retried causes | A patch that failed at apply because of what the model wrote (`missing_edge_endpoint` and the other missing targets and invalid shapes). `provider_call_failed` when the failure is transient: a timeout, a lost connection, a rate limit, a server error. `completion_transport_lost`, `completion_failed`, `repair_exhausted`, `draft_unusable`. |
| Never retried | `completion_truncated`; `completion_refused`; a route, client or policy refusal; a request or prompt that could not be built; `repair_prompt_failed`; `stale_basis`; a local engine or executor failure; a storage, commit or session failure; a superseded pass. |
| What the user sees | Nothing new. The lane stays running, the notices stay held back until the pass has settled, and then the lane is covered or shows the notice it shows today. Stop itself has already returned. |

Where the three seats for a retry differed:

- **`completion_truncated`.** Two seats would retry it; one pointed to
  ADR-0038, whose fourth sub-decision forbids a larger-budget attempt after a
  truncation. A retry here keeps the budget and the basis, so a draft that hit
  the limit will most likely hit it again. Not retried.
- **A local engine or executor failure.** One seat would retry it, one would
  not. Not retried: nothing suggests the second call differs.
- **`provider_call_failed`.** One seat would retry all of them, two only the
  transient ones. Only the transient ones: an authentication or policy answer
  does not change in a second.
- **How much time must be left.** One seat said 15 s, one any time at all, one
  did not say. 15 s, from the measured latencies.

Tests the seats named, all adopted: first failure then success (covered, two
calls, one patch); two failures (`job_failed`, exactly two calls); a cause that
is never retried (one call); the deadline before the retry and during it
(nothing published, `deadline_exceeded`); a Start or a rotation during the
retry (superseded, nothing published); one lane fails and only that lane
retries; a storage outcome that is uncertain never writes a patch twice.

### Added after the review of this record

The panel was asked about a job that fails during the pass. The review of this
record pointed out that a lane can reach the pass with no job to fail: its last
transcript failed before Stop and the ordinary retry was still waiting. The
user gets the same result, a session one span short for good, so the
orchestrator put that case under the same decision. The seats did not vote on
it.

- **Stop brings the waiting retry forward** when the earlier failure had a
  retried cause, the basis is still the ledger's current one, attempts are
  left, and at least 15 s of the pass remain. That job is the lane's one
  retry.
- **A lane has to know the cause of its last failure.** Where it does not, it
  does not retry.
- **One path retries today, whatever the cause.** A job that fails after Stop
  was requested and before the pass begins has its wait discarded, and the
  first observation of the pass starts it again. It comes under the same rules
  and counts as the lane's one retry.

Tests added for it: a basis that failed before Stop with a retried cause and
its retry waiting (one job, covered); the same with a cause that is never
retried, and with the attempts used up (no job, `job_failed`); a failure
between the Stop request and the pass with a cause that is never retried (no
job).

## Question C: the scope of Goal 6

| Seat | Answer | What was done |
|---|---|---|
| OpenAI | Keep the scope. Tighten the run's criterion: record each renamed speaker's node before the rename, then check its name, its edges and the stale nodes at every sample; `not_testable` when no tied node existed. A final sample with the new name cannot tell a rename from a duplicate made two minutes later. | Adopted into the kit item and the run's criterion on #748. |
| Anthropic | Name the kit's per-sample count for #735 in the goal; drop nothing. | It is item K1 of #748; the brief's summary had left it out. |
| Moonshot AI | No change. | |
| Google | Add: check edge endpoints when a Graph draft is validated, so that a missing endpoint goes to the repair call. Every failed Graph job of the two Goal 5 runs was this. | Not added: one seat of four, and the goal starts no new item. Filed as [#750](https://github.com/Codeseys-Labs/audio-graph/issues/750). |

## Corrections the seats made to the brief

- The brief said a job "already includes repair calls inside one attempt".
  That holds for errors found when the draft is validated. A patch that fails
  at apply, and a provider error, get no repair call (Google seat).
- Stop does not keep the user waiting for the final pass: it returns, and the
  pass runs afterwards under its own 60 s (Anthropic seat). The retry therefore
  delays no click.

## What the orchestrator checked after the panel

- `ClusterRef` is provider, timeline id and speaker id, and derives the
  anonymous label (`src-tauri/src/identity/mod.rs`): read.
- `upsert_node` matches by id with a name check, then by type and name among
  active nodes, and stores the name the patch wrote
  (`src-tauri/src/projections.rs`): read.
- A node's evidence cites one span id (`EvidenceAnchor` in
  `src-tauri/src/claim_evidence.rs`): read.
- The front end receives both `projection-patch` and
  `materialized-graph-update` and applies the first to its own copy
  (`src/hooks/useTauriEvents.ts`, `src/store/index.ts`): read.
- The loader of the saved graph discards the speaker history it replays
  (`load_session_graph_artifact_for_admitted_session` in
  `src-tauri/src/commands.rs`): read.
- The Stop pass has 60 s and the ordinary retry waits 60 s
  (`src-tauri/src/speech/stop_projection.rs`,
  `src-tauri/src/projection_scheduler.rs`): read.
- After the review of this record: an id is resolved through the patch's own
  redirects, then a row under that id, then `id_aliases`
  (`resolve_graph_node_id` in `src-tauri/src/projections.rs`): read.
- After the review of this record: when the pass begins, a lane whose basis
  already failed gets no job while its retry is not due or its attempts are
  used up, and a wait that Stop discarded counts as due (`begin_stop_pass` in
  `src-tauri/src/projection_scheduler/stop_coverage.rs`; `observe_idle_basis`
  and `abandon_deferred_retry` in `src-tauri/src/projection_scheduler.rs`;
  the retry clock in `src-tauri/src/speech/mod.rs`): read.
- The comment on truncation and ADR-0038 (`ensure_usable_completion` in
  `src-tauri/src/llm/executor.rs`): read. It forbids a larger budget after a
  truncation and says nothing about a retry at the same budget.
- The upsert counts of the first Goal 5 run are those of #735. The 13.1 s is
  the largest maximum in the latency table of
  [the run report](../ops/real-session-run-2026-12-06-goal5-podcast.md).

## Not decided here

Whether Notes follow a correction in every case (#257, #618), an explicit
catch-up in the review of a stopped session, turn codes in the Graph prompt,
and identities for sessions saved before this change.
