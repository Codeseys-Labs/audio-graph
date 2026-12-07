# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Closed causes and per-job token counts for Notes and Graph projection jobs in the app log (#614, #613). `Projection job generation failed` now carries `error_code=<cause> phase= provider_code= status_class=`; `Projection job apply failed` adds `apply_cause=` and `operation=` after the unchanged `error_code=`; a new INFO line `projection.job_tokens lane= outcome= calls= repair_calls= usage_reports= input_tokens= output_tokens= total_tokens= cached_input_tokens=` ends every job that reached generation, exactly once (`outcome=unfinished` when the job's worker unwound first; no line if the process exits before a worker that Stop stopped waiting for has returned), with `unknown` for a count the provider did not report or reported in a form that cannot be read. `calls` counts calls whose request was sent, as the transport or local engine records the send; a request the HTTP builder rejects is not a send. A refusal at the transport's admission check is `client_refused`. The clients decode a reply exactly as before; the input, output and cached-input counts come from a second, separate read of the same body that can only leave a count `unknown`, and never decide whether a reply is accepted or sent again. `total_tokens` is each client's existing total. Log only: no saved format, scheduling, prompt, retry or error-text changes. The closed sets are in the real-session runbook ("Projection job log fields").
- Open a completed session's transcript, speaker labels, and speaker timeline from the Sessions browser while capture is running (#140). Review reads a query-backed snapshot (`load_session`) in a separate store, refreshes on open and window focus, and never writes the live session's state; Notes, Timeline, and Graph stay gated until they migrate.
- rsac 0.5.0 `hotplug-recovery` auto-recovery for `SystemDefault` capture on
  Windows and Linux (withheld on macOS per rsac ADR-0021): a default-device
  change or stream invalidation now reopens the stream — tracked via rsac
  stream generations — instead of ending the session; recovery transitions are
  logged and reported as anonymous capture telemetry.
- Name, merge, or unbind session speaker clusters with durable atomic relabels; local clustering now distinguishes capture sources.
- Speaker identity panel (#340): name, claim ("This is me"), merge, or unbind session speaker clusters from the live/review workspace, plus a `self_display_name` setting backing the self-claim.
- Backend-only decision-engine registry and opt-in Laya ONNX inference using the
  existing app-data model cache. Includes calibrated probabilities, state
  windowing, Unicode-script routing, Python-reference fixtures, and a native
  parity/latency runner. CUDA disables TF32 for probability parity. The
  multilingual development exporter pins source/toolchain versions and verifies
  input and output SHA-256 hashes; model binaries remain outside Git.
- Hosted multilingual Laya FP32 downloads from a pinned Hugging Face revision
  through the existing model manager, with SHA-256 checks for every component.
  The native loader accepts the hosted file layout and checks ONNX input metadata.
- Opt-in (`decision-d3`) native Decision 3.0 backend (`d3-edge`, `d3-lite`,
  `d3-nano`, `d3-mini`) on candle: Qwen3.5 encoder with bidirectional full
  attention, fused Gated DeltaNet kernels (CPU, CUDA via NVRTC), 255-code
  readout, model-manager entries pinned to the parity-fixture revisions. FP32
  answers match the Hugging Face reference to within 5e-6 per probability.
- Opt-in (`decision-clef`) native Clef-flash engine (`Cloudflare/clef-flash`, 9B)
  on the same candle Qwen3.5 encoder: the checkpoint's joint schema prompt and
  head, one forward pass per request, BF16 on GPU (14 GB) with an FP32-compute
  option, model-manager entry pinned to the parity-fixture revision (listed only
  in `decision-clef` builds). FP32 compute matched the reference to within 1e-6
  per probability before the per-norm cosine clamp fix; parity has not been
  re-measured since (audio-graph-a1c7).
- Opt-in, shadow-only named decision routes for live-assist proposal kind and
  answerable-question observations. Heuristics retain all mint and spend authority.
  Records carry raw/calibrated probabilities, model-pin metadata, canonical state
  digests, and movement-ledger correlation ids. Hosted routes remain deferred;
  native cache selection never falls back to cloud.

### Changed

- Retired the un-wired mistral.rs (Candle) local LLM backend (#695). `local-ml` is now `asr-whisper` + `llm-llama`. The `mistralrs` dependency and the `llm-mistralrs` feature are removed, which drops 184 crates from `Cargo.lock` and takes `zip` out of the default build. The `fxhash` and `number_prefix` audit ignores are gone too. The `zip 7.2` ignores stay for the opt-in `decision-d3`/`decision-clef` candle builds. `llm.mistralrs` is now `Planned` and not selectable, with a roadmap reason that points to Local llama.cpp. A saved `mistralrs` selection still deserializes, and starting it returns `provider_deferred`.

- Finals enter Notes and Graph projection jobs only after about four seconds of holdback and can then wait behind a running job, reducing wasted work after late final results. Stop and resume repair do not wait for this holdback. A final with an unknown receipt time (zero or later than now) counts as old enough, but still waits behind an earlier final that is not (#665).

- Live diarization now chooses the highest-scoring one-to-one speaker assignment
  across each window, avoiding extra speaker IDs caused by greedy matches.
- Native decision backends now re-export the shared decision contract directly;
  the obsolete vendored module and unused direct dependencies are removed.
- Upgraded audio capture to `rsac` 0.5.0 (`wasapi` 0.27.0), with Windows
  STA/COM and `SILENT` buffer fixes, PipeWire `DONT_RECONNECT` on Linux,
  and system-capture capability reporting for macOS 14.4 and later.
- Dormant credential v2 authority journal (#521, not yet reachable from the
  app): its roots are held for the store's lifetime and must pass the
  filesystem evidence gate before the lock file or any native call exists,
  which refuses every root until evidence profiles ship (#210). A lock is
  refused once a held root is no longer at its path, and every lock also
  locks the held journal root itself, so two writers of one journal contend
  even after the lock directory moves. Windows replaces the journal with
  POSIX rename semantics and flushes the file and directory afterwards. A
  program holding the journal open without sharing delete or read no longer
  stalls the whole process: a refusal before any native record changed is a
  retryable `operation_in_progress` and leaves the runtime ready, and one at
  the final journal commit leaves that operation for recovery. On every open
  the roots' directory entries are synced into the directory that holds
  them, reached through the held directory itself, never skipped for a
  link; a parent that cannot be opened fails the open. A missing root is
  created and hardened relative to the parent the open holds. Hardening
  refuses a file with a second name and changes no existing child, and
  neither the stray sweep nor a publication deletes or replaces anything
  but a regular file with one name. One explicit repair takes ownership of
  a refused journal root (Windows) only after every object it would change
  passes those checks through its handle, holding each one so it cannot be
  moved until it is changed, and removes staging records and guards the
  journal does not track, except the staging of every activation the
  service saw pending and has not seen settled. A reopen never adopts
  another authority or an older journal.
- Dormant credential v2 runtime (#521): a recovery-required outcome that
  concerns only one set no longer closes the runtime; other sets stay usable
  and the next request for that set rereads the authority, so it sees another
  process's recovery without a restart. Store-wide outcomes, a rolled-back
  journal met by a request for one set included, still need explicit
  diagnosis, and an activation's cleanup or compensation never narrows a
  store-wide failure, from the store or the settings, or an unknown outcome
  to its set; failures met together keep the same result in either order.
  Every write refuses a record whose kind disagrees with the journal, as
  reads do. An open refused by contention (another program holding the
  journal, another process holding the lock) is a retryable
  `operation_in_progress` and leaves the runtime as it was. A commit
  observed from another process, including one found by a reopen through
  diagnosis or an ownership repair, now emits a content-free signal telling
  consumers to drop resolved uses and take a fresh snapshot; a commit of
  this process whose outcome was unknown is reported with its receipt and
  that signal both once the journal shows it. An activation commit refuses
  a set whose record changed, or a staging record that is not its own,
  before any setting changes, and a retry of an activation that already
  took a step is left for recovery instead of aborting it. With two
  services over one store, a recovery or abort that settles an activation
  without completing it first advances a settings fencing generation the
  commit's settings write depends on, so a commit still running cannot
  write its settings afterwards, and a stale
  recovery mark never overwrites a stage another service reached.

### Fixed

- Local neural diarization (rolling-window clustering, Sortformer) is fed by its own per-source consumer of the processed-audio bus (`diarization` stage) instead of the ASR accumulator's 2.0 s windows, which repeat 0.5 s each and ran the diarization clock a third fast (#702). A lane's clock is now its source's capture clock, so speaker spans line up with transcript times; it skips over audio that never arrives and restarts with a source clock reset. After a restart, spans of the old clock no longer label speech of the new one: spans are kept, matched and identified per clock interval, a transcript is matched only within its own capture clock generation, and a span that crosses a gap or restart is cut there instead of losing its later part. Which stretch of its clock a chunk is on is decided once by the audio pipeline and carried on the chunk, so a lane and an ASR worker agree on it when one of their queues dropped a chunk the other got. A transcript that follows a capture gap inside its ASR window is matched at its capture time, not at its offset into the window's audio. A transcript whose words lie on both sides of such a gap is matched against the audio on each side and not the gap, so a speaker heard only in audio the ASR never received does not label it, and a cloud transcript that comes back without segment timing is matched against its whole window without the gap being counted twice. Clustering windows are stamped from the audio they contain, and the diarization queue opens together with the ASR queue so the first transcript has lane audio under it. A Sortformer lane whose inference keeps failing stops instead of buffering the rest of the session. With diarization mode `Local` or `Hybrid` the lanes run next to every ASR provider; under `Provider` they run only where the provider has no speakers (Local Whisper, cloud batch, the diarization-only fallback), as before. Sortformer now runs one stream per capture source rather than one engine fed every source's overlapping windows, and its speakers use the same `local-cluster:` ids as clustering. These engines are compiled only with the `diarization` / `diarization-clustering` features and need their model files; default builds run no neural lane in any mode and are unaffected.
- Mixed audio for single-socket ASR providers keeps its capture timestamp and carries each source's discontinuities, clock generation, timestamp origin and capture-drop counters instead of dropping them (#702). AssemblyAI, AWS Transcribe and Sherpa-ONNX streaming no longer receive two capture sources interleaved raw on one session: a single source still passes through untouched, and a second source switches the session to the mix. A mixed chunk now ends at any source's discontinuity (it can be shorter than 512 frames and the clock advances by its real length), a non-reference source's boundary is marked `contributor_only` and does not restart the mixed clock, a clock change whose own chunk was dropped is still reported, and the mix keeps to audio rate when one source lags. A queue that drops a chunk carries its capture-drop counters onto the next chunk of that source. AssemblyAI turns whose audio starts after the switch to the mix are attributed to `mixed`; turns that start before it keep their source even when reported later, and turns without word offsets take the source current when they arrive. After an AssemblyAI reconnect the new provider session's turns get ids of their own (`session-<n>:turn-<k>`) instead of revising the earlier session's turns of the same number. A speaker correction for such a turn stays on the turn's source timeline. A mixed chunk shorter than 20 ms is no longer sent to AssemblyAI as a binary frame of its own: audio is sent in frames of 20 ms to 1000 ms, and what is left at the end is padded with silence to 20 ms. When the mix's clock reference resets on audio with no timestamp, that frame is left unstamped even if another source in it has a timestamp. A session now stops and joins its single-session guard before it ends, so the guard cannot take the first audio of the next session.
- Playback no longer allocates on the realtime audio callback: it reuses one fixed 8192-frame scratch and drops cancelled audio by moving the ring's read index. `f32` output devices now receive `i16::MIN` as exactly `-1.0` instead of `-1.0000305`. The capture pipeline replaces `NaN` and infinite samples with silence before downmix and resampling and again before emitting, so the processed bus always carries finite samples; the first replacement on a source logs one `AudioPipeline: replaced … non-finite … sample(s) with silence` warning (#719).
- With `AUDIOGRAPH_DATA_DIR` set to an absolute directory, log files (`audio-graph.log` and archived `audio-graph-<YYYYMMDD-HHMMSS>.log`) are written, archived, and purged under `<AUDIOGRAPH_DATA_DIR>/logs/` instead of `<config>/audio-graph/logs/`, leaving credentials, settings, and models in their default roots (#636, #686).
- A projection holdback wake-up crossing Stop no longer leaves Notes and Graph without a job for the final transcript basis (#684).
- After Stop, the resident Notes and Graph tabs show the same saved coverage and recovery notices as session review once the final projection pass settles (#679).
- New Notes follow speaker renames, merges, and unbinds when a generated
  attribution cites a transcript turn. Unmarked words remain literal (#257).
- Keep older and trashed sessions in the index beyond 100 registrations and make the full index searchable in Sessions (#637).
- A saved graph or notes read while a session is live no longer fails with `unknown` when it overlaps a speaker-log append on Windows (#644). The read waits for the append, up to 3 seconds. Past that it returns `session_artifact_busy`, which a caller reads again; a file that cannot be read returns `session_artifact_unreadable` with its class. Both are logged once.
- Preserve Deepgram transcript times and span identities across reconnects, give replacement speakers fresh anonymous labels, and surface refused final captions in pipeline status (#643).
- Live and saved transcripts show late speech at its original time, including finals that replace a promoted interim (#657).
- Open sessions after copying or moving the data folder, and validate indexed paths before permanent delete or trash purge (#638).

- Tests can no longer reach the real session, credential, settings or model
  folders (#636, part 1): one module resolves all four, and a test build puts
  them under a temporary folder. An empty or relative `AUDIOGRAPH_DATA_DIR` is
  now an error instead of the home folder or a folder under the working
  directory.
- Keep the selected Sessions lens open when the just-stopped session finishes loading during a tab click (#629).
- Capture starts as one all-or-nothing aggregate (#141). Every selected source
  must acknowledge before capture reports Running. One failing source stops
  and joins the others, and leaves no movement-ledger row and no capture or
  transcription state behind. Each start has a capture id; a reload adopts a
  capture that is still running, and a repeated delivery of a command changes
  nothing. Transcription attaches only to the capture it follows, and stopping
  it names the transcription it stops. The tray's Stop ends capture in the
  backend, so it works while the window is hidden or loading. A failure names
  the source and a closed reason, without device or driver text, and capture
  errors name only the kind of source. Start waits until the window is
  connected to capture, and sessions can't be loaded into the store while a
  start is pending.
- The window now shows the backend's own state (#141). The backend publishes
  one revisioned snapshot of everything the window displays (capture pending,
  running, stopping or idle; transcription; realtime modes; the session;
  backpressured sources; stage health) on every change, and every
  capture-control reply carries the snapshot after its effect. The window
  applies only a newer revision, shows "Recording status unknown" with Stop
  available when a reply is lost, and reconciles by reading the status after
  every command, on focus, and every few seconds while a capture is in flight.
  Until it has applied a snapshot it treats the state as unknown, offers Stop
  and keeps reading. Stop shows "stopping" as soon as it is accepted, while
  the recording indicator, the tray icon and the "Recording stopped"
  announcement wait until capture is idle; the snapshot says whether a
  stopping capture was recording, so a page reloaded during the teardown shows
  it too. Audio captured before the Stop, or before the last source was lost,
  is still transcribed. Every capture command carries the
  window's next command number: a late or repeated delivery of any of them,
  including a reloaded page's, never starts or ends anything a newer command
  of that window did not, and a Stop delivered late still ends what it was
  sent to end. A Stop whose reply is lost is settled once the status shows
  idle past it, so Start comes back. A tray Stop ends what was running, or
  asked to start, when it was clicked, and nothing started after the click.
  A tray Stop or a lost device lands the window on the
  ended session once, as its own Stop does, and a start cancelled before it
  ran lands nothing. A transcription start that cannot run its
  speech thread, or whose capture began stopping, is undone and reported with
  a closed reason. A Start is reserved the moment it is pressed, so a second
  press or shortcut in the same moment starts nothing, and a Start's failure
  is not shown once a later Start was pressed. A Stop whose reply is lost
  stays unknown until a status read that began after it, and an earlier
  Stop's reply never clears a later one's. The status is read every few
  seconds while a Stop is in flight. When the window shows another session,
  the snapshot also starts a new one, or the page was loaded after that
  capture started (a reload during Stop), an ended capture lands without a
  "Finalizing…" row claiming its data is loaded. A partial transcript
  buffered before a new session is dropped, and the sample session opened
  before the first status read stays when nothing is recording. Stop ends
  every source of a multi-source capture together, within one bound.
- Clearing the chat now cancels chat requests still in flight. A cleared
  question's reply is never shown, and its request is not sent when the
  cancellation reaches it before dispatch; a request already being sent can
  still reach the provider. Card answers run on. A
  Clear that resumes after a newer one never cancels a chat started after
  that newer Clear, and a Clear that cancels a chat speaking aloud stops its
  playback before it returns. A chat whose stream goes quiet for 10 minutes
  ends with a timeout, and a card answer whose save stalls frees its slot and
  fails after 15 seconds; once abandoned it writes nothing, even after
  waiting for another card's save; Approve, Dismiss and Clear on proposal
  cards no longer run on the window's main thread, so a stuck save cannot
  stop the window responding. Notes synthesis no longer holds up capture
  stop, New Session or chat while the model runs, and drops notes made for a
  session that rotated meanwhile, or still in flight when New Session is
  pressed. At most two blocking model calls may be outstanding at once
  (#550).
- The Transcript view no longer hides everything before the last 200 segments, live or when a saved session is reloaded in Sessions. A notice says how many earlier segments are not shown, and a "Show earlier" button reveals them 200 at a time while keeping your place; a live session no longer scrolls under you while you read earlier text (#611).
- After you rename a speaker, these use the new name instead of `Speaker N`
  (#610): question notifications and their cards, the Notes panel's
  Participants, the transcript the app returns live and for a stored session,
  the transcript export, and the transcript sent with chat, notes synthesis,
  card answers and live graph extraction. Notes, cards and chat answers written
  before the rename keep the label they were written with (#257).
- Keychain failures from the legacy credential backend now name the fix. On
  Linux a locked Secret Service collection, or an unlock prompt dismissed
  while reading, reports a locked store with an unlock step. A prompt dismissed
  while saving or deleting reports a cancelled operation. A denied D-Bus call
  reports denied access, an unsupported one an unsupported store, and a
  missing session bus or keyring service an unavailable store instead of an
  unexpected failure. On macOS an invalid or missing keychain no longer shows
  the damaged-credential text, and a read-only keychain reports denied access.
  A directory in place of `credentials.yaml` or its state file reports a
  damaged file on every platform, also when it appears just before a save, and
  a write whose temporary file vanished reports an unavailable store instead of
  a missing credential (#541).
- On Windows, a Credential Manager failure with access denied (5) or cancelled
  (1223) now reports denied access or a cancelled operation instead of an
  unexpected failure. Saved keys are read and written as before (#541).
- Deleting a credential records its deletion before touching the keychain or
  the legacy `credentials.yaml`, so a delete reported as done never comes back
  on the next load. A delete the keychain refuses now reports a warning while
  the key stays hidden, and an unwritable state file fails the delete with
  nothing changed. In `keychain_with_file_fallback` mode an unavailable
  keychain shows a notice instead of first-run setup, and every Settings
  presence refresh shows or clears it. Rewrites of `credentials.yaml` and
  `credentials-state.yaml` keep top-level fields this version does not know
  (#546).
- Notes and Graph now publish changes after their projection log confirms the
  write. Historical Review shows when an existing projection trails its
  transcript or needs repair after an interrupted write. Export includes
  recorded storage tiers and projection recovery evidence (#139).
- Transcript recovery retains each complete, verified revision after an interrupted save, including a revision followed by newer speech. A pending save confirmation is shown while the outcome is uncertain. Recovery restores prior sessions before their first historical load (#139, #559).
- A panic inside one LLM executor job no longer leaves other jobs waiting
  forever. That job and the jobs queued behind it end at once (notes synthesis
  and projection with an error, entity extraction with its rule-based
  fallback), and the next job starts a new worker (#539).
- Soniox duration rollovers emit the standard reconnect events without a
  separate adapter error event. The ASR stage still uses its standard reconnect
  display. Deepgram, AssemblyAI, Soniox, and OpenAI report a stalled audio
  backlog as a timeout. Aura uses request and protocol diagnostics for text and
  WebSocket size limits.
- ASR sessions that fail soon after readiness now consume the reconnect budget.
  Deepgram preserves an intentional stop during final transcript drain. Soniox
  stops replaced connections and opens a fresh session after a duration limit.
  WebSocket size and buffer errors no longer report account capacity exhaustion.
- Speaker revisions now correct only the affected turn in the graph, preserving
  other turns and their timeline links. Whole-speaker renames keep the original
  graph node when the new name is unused.
- Notes, graph items, Live Assist decisions and the data-movement view no
  longer record the file path of a local model. A model that runs on this
  machine or at a local endpoint is recorded by its name alone (for example
  `private.gguf` for `/home/name/private.gguf`); a model at a remote endpoint
  keeps its provider's identifier. Sessions saved before this fix are read and
  exported the same way, and a local model whose stored path cannot be reduced
  to a name shows as `local-model`; their files are not rewritten (#540). A
  record that says where its model ran in a form this version does not know
  is read as one that does not say, instead of failing to load.
- vLLM's documented `yes`/`no` noul probability keys are now normalized to the
  canonical `true`/`false` pair at the parse boundary, so documented responses
  validate; mixed, partial, or overlong key pairs are rejected, and the raw
  `WireResponse` bytes plus vendor confidence stay untouched.
- Updated `cookie` to 0.18.3 to prevent private-cookie nonce reuse after a fork
  ([RUSTSEC-2026-0594](https://rustsec.org/advisories/RUSTSEC-2026-0594)).
- An OpenRouter chat or question-card answer keeps the routing restrictions it
  was started under (zero data retention, deny data collection, provider
  pinning) when settings are saved while it starts. A provider switch at that
  moment could send the prompt to OpenRouter without them (#519).
- Notes synthesis, notes and graph projections, and entity extraction are no
  longer sent under provider settings saved after the work was queued. Saving
  looser OpenRouter routing while the work waited, or between a projection's
  draft and its repair, could send it without the restrictions it was queued
  under. A later save that changes the provider's endpoint, model, key,
  routing or privacy setting now stops work that is still queued, and stops a
  retry, a repair or a redirect that has not been sent yet. A request already
  on its way is not stopped. The HTTP client no longer resends a request on
  its own when an HTTP/2 server refuses it; the app's own retry does, after
  the same check. Notes synthesis is also refused when those settings change
  between its approval and its start (#551).
- A projection whose worker ended after its request was sent is now recorded
  under the destination it was sent to, not the one the session started with
  (#551).

## [0.1.0-rc.1] - 2026-05-20

First release candidate. The full STT → LLM → TTS pipeline is wired
end-to-end and CI-validated on Linux, Windows, and macOS. With API keys
pasted, ExpressSetup gets a fresh user from "downloaded" to "speech →
graph + chatbot replies + optional spoken-aloud audio" without code edits.

### Added

- **TtsProvider trait + Deepgram Aura streaming TTS**
  - New `src-tauri/src/tts/` module with an async-trait `TtsProvider` +
    `TtsSession` surface. Each provider lives in its own file (mirrors the
    ASR module shape).
  - `DeepgramAuraProvider` implementation: WebSocket client to
    `wss://api.deepgram.com/v1/speak`, exponential reconnect-with-jitter,
    `Speak`/`Flush`/`Clear`/`Close`/`KeepAlive` lifecycle, normalized
    `TtsEvent` stream.
  - Session-layer barge-in suppression: AudioChunk frames received between
    client-side `Clear` and server's `Cleared` ack are dropped at the
    session layer (audio-graph-7107) — consumers don't have to filter.
  - See [ADR-0004](docs/adr/0004-tts-provider-trait-and-deepgram-aura.md).

- **OpenRouter as a first-class LLM provider**
  - New `LlmProvider::OpenRouter` settings variant alongside the generic
    `Api` variant. Dedicated `test_openrouter_connection_cmd` (hits
    `/api/v1/models` — fast, free) and `list_openrouter_models_cmd` (live
    catalog for the model picker). Default attribution headers
    (`HTTP-Referer`, `X-OpenRouter-Title`).
  - SettingsPage gets a labeled OpenRouter dropdown + model picker.
  - ExpressSetup routes the "openrouter" choice through the first-class
    variant (was generic Api before this release) and saves the key under
    `openrouter_api_key`.
  - See [ADR-0005](docs/adr/0005-openrouter-as-recommended-llm-endpoint.md).

- **Streaming chat with token-delta IPC events**
  - `chat-token-delta` and `chat-token-done` Tauri events emitted as the
    LLM produces output. Replaces the prior block-and-batch `send_chat_message`
    semantics; the legacy command becomes a backward-compatible shim.
  - Frontend coalesces deltas through a 33ms throttle keyed by `request_id`
    so React doesn't re-render on every token.
  - `cancel_streaming_chat` aborts the in-flight HTTP body stream + emits
    a terminal `chat-token-done` with `finish_reason = "cancelled"`.
  - Provider's actual `finish_reason` (e.g. `"length"`, `"content_filter"`)
    is propagated through `TokenDelta::Done` instead of hardcoded `"stop"`.
  - Initial impl: `LlmProvider::Api` + `LlmProvider::OpenRouter`. Local
    engines and Bedrock continue to use the legacy blocking path; tracked
    as audio-graph-b373.
  - See [ADR-0006](docs/adr/0006-streaming-chat-and-native-s2s-separation.md).

- **Cross-platform audio playback subsystem**
  - New `src-tauri/src/playback/` module with `AudioPlayer` actor.
    Dedicated `std::thread` owns the cpal `Stream` (which is `!Send` on
    Windows). SPSC `ringbuf::HeapRb<i16>` buffers samples between the
    producer task and the realtime callback. `Arc<AtomicBool>` cancel
    drains the ringbuf and emits silence within ~10–20ms (one callback
    period) — the barge-in budget.
  - Tauri commands: `list_audio_output_devices_cmd`,
    `start_audio_playback_cmd`, `stop_audio_playback_cmd`.

- **Speak-aloud loop**
  - New `src-tauri/src/speak_aloud.rs` module with `SpeakAloudPipe`. When
    `AppSettings.speak_aloud == true` and `tts_provider` is `DeepgramAura`,
    each streaming chat reply is also piped to TTS (clause-boundary
    flushing for low first-audio latency) and out the playback subsystem.
  - Cancellation propagates: `cancel_streaming_chat` → `TtsSession::clear`
    → `AudioPlayer::cancel`.
  - SettingsPage gets a TTS section: provider dropdown, voice picker,
    speed slider, speak-aloud toggle, test-connection button.
  - ExpressSetup gets a "Also enable speak-aloud" checkbox when ASR is
    Deepgram (the same key authorises Aura).

- **CI hardening**
  - Pin third-party actions to commit SHAs.
  - Pin rsac sibling clone to a master SHA.
  - Add `lints` job with `cargo fmt --check` + `cargo clippy --all-targets`.
  - Add `cargo audit` job that runs in parallel with platform builds.
  - Workflow-level `permissions: contents: read` minimal token scope.
  - All six jobs (Linux + Windows + macOS Rust, Lints, cargo audit,
    Frontend) green on the release-candidate commit.

- **Architecture decision records**
  - ADR-0004 (TTS provider trait + Deepgram Aura)
  - ADR-0005 (OpenRouter as recommended cloud LLM)
  - ADR-0006 (streaming chat + native-S2S boundary; supersedes part of
    ADR-0003)

### Changed

- ADR-0003's matrix reframed: native S2S agents (Gemini Live,
  gpt-realtime-2) are sibling agents, not pipeline stages. The composed
  pipeline (STT → LLM → TTS, governed by ADRs 0001/0004/0005/0006) is the
  primary user-facing path. Native S2S provider implementations are
  separately tracked.

### Fixed

- Aura `clear_drops_in_flight_audio_frames` test: switched from
  current_thread to multi-thread runtime + `recv()` instead of
  `try_recv()` polling so the session task gets scheduled to fire its
  keepalive timer (the previous setup was racy on Windows + macOS).
- Aura `AudioChunk.sample_rate` was hardcoded to 24_000 regardless of
  `TtsConfig::sample_rate`. Now correctly threaded through.
- OpenRouter chat path attribution headers (`HTTP-Referer`,
  `X-OpenRouter-Title`) now set explicitly per-request — `default_headers`
  on `reqwest::blocking::Client` proved unreliable on Windows.
- ExpressSetup OpenRouter routing: was using the generic `LlmProvider::Api`
  variant + saving the key under `openai_api_key`. Now routes through the
  first-class `LlmProvider::OpenRouter` with the correct credential slot.

### Known limitations (tracked in `.seeds/`)

- Streaming chat on `LocalLlama` / `MistralRs` / `AwsBedrock` providers
  still uses the legacy blocking path (audio-graph-b373).
- No automatic resampling on the playback path; Aura at 24 kHz drives the
  device at 24 kHz. Some devices may reject and force the build to error.
- OpenAI Realtime gpt-realtime-2 native-S2S provider is ADR-recorded but
  not yet implemented (audio-graph-396f).
- Local TTS engines (Kokoro, Piper, Coqui) are not implemented
  (audio-graph-1a8c).
- Blacksmith Windows CI runners ship without an audio service; the
  `playback::tests::open_default_handles_missing_device_gracefully` test
  is `#[cfg(not(target_os = "windows"))]` to avoid a STATUS_ACCESS_VIOLATION
  crash inside cpal's WASAPI probe. Real Windows users see no impact.

[Unreleased]: https://github.com/Codeseys-Labs/audio-graph/compare/v0.1.0-rc.1...HEAD
[0.1.0-rc.1]: https://github.com/Codeseys-Labs/audio-graph/releases/tag/v0.1.0-rc.1
