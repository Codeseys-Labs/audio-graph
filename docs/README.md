# AudioGraph — Documentation Index

Entry point for all AudioGraph documentation. See the main [`README`](../README.md) for setup and quick start.

## Architecture and design

- [`ARCHITECTURE.md`](ARCHITECTURE.md) — current fan-out realtime pipeline, product-mode split, provider abstraction, event flow, data roots, and module map.
- [`DATA_FLOW.md`](DATA_FLOW.md) — code-grounded thread/channel inventory and the exact sequential-vs-parallel boundaries across the capture spine and the three processing tracks (speech-to-graph, Gemini Live, TTS/playback).
- [`adr/0001-parallel-realtime-pipeline.md`](adr/0001-parallel-realtime-pipeline.md) — accepted ADR for the split realtime topology and provider routing rules.
- [`adr/0002-openai-realtime-provider.md`](adr/0002-openai-realtime-provider.md) — proposed ADR for `gpt-realtime-whisper` STT and `gpt-realtime-2` speech-to-speech support.
- [`adr/0003-speech-to-speech-agent-provider-matrix.md`](adr/0003-speech-to-speech-agent-provider-matrix.md) — proposed ADR for Gemini, OpenAI Realtime, and local/hybrid vLLM speech-to-speech agents.
- [`adr/0055-decide-the-on-disk-layout-before-the-first-release.md`](adr/0055-decide-the-on-disk-layout-before-the-first-release.md) — accepted ADR: the on-disk layout is unchanged for now and is decided before the first non-rc release.
- [`adr/0056-pause-credential-v2-with-a-dated-default.md`](adr/0056-pause-credential-v2-with-a-dated-default.md) — accepted ADR: credential v2 is paused, with a dated default of removal.
- [`designs/provider-architecture.md`](designs/provider-architecture.md) — implemented provider-abstraction design across product modes and pipeline stages.
- [`designs/provider-refactor.md`](designs/provider-refactor.md) — refactor plan toward that target.
- [`designs/unified-provider-contract-2026-12-05.md`](designs/unified-provider-contract-2026-12-05.md) — technical specification for unified Rust-native provider contracts across STT, LLM, TTS, System-One, and semantic Embeddings (local and cloud).
- [`designs/diarization-speaker-separation-pipeline-2026-12-05.md`](designs/diarization-speaker-separation-pipeline-2026-12-05.md) — technical specification for diarization-assisted pipeline configuration and topology-first speaker separation.
- [`designs/local-hardware-accelerated-inference-2026-12-05.md`](designs/local-hardware-accelerated-inference-2026-12-05.md) — technical specification for local hardware-accelerated inference (`HardwareProbe`, `VramBudget`, dynamic `ggml`/shared `ort`, cross-platform GPU/CPU).
- [`designs/architecture-critique-and-rust-native-roadmap-2026-12-05.md`](designs/architecture-critique-and-rust-native-roadmap-2026-12-05.md) — whole-application architecture critique, workspace modularization plan, and Rust-native dependency reduction roadmap.
- [`designs/session-management.md`](designs/session-management.md) — session lifecycle, persistence, recovery.
- [`MODEL_MANAGEMENT_DESIGN.md`](MODEL_MANAGEMENT_DESIGN.md) — model download, caching, and in-app management.
- [`SETTINGS_DESIGN.md`](SETTINGS_DESIGN.md) — Settings page architecture and credential storage.
- [`SYSTEM_TRAY_WIDGET_PROPOSAL.md`](SYSTEM_TRAY_WIDGET_PROPOSAL.md) — proposed system tray widget.
- [`GEMINI_LANGUAGES.md`](GEMINI_LANGUAGES.md) — Gemini Live language coverage.

## Operations

- [Storage layout](STORAGE.md) — where AudioGraph keeps sessions, logs, settings, credentials and models, and how it handles a newer layout.
- [`ops/gemini-reconnect-runbook.md`](ops/gemini-reconnect-runbook.md) — Gemini Live reconnect / recovery runbook.
- [`ops/vllm-backend.md`](ops/vllm-backend.md) — vLLM OpenAI-compatible backend setup for agent and extraction work.

## Reviews and retrospectives

- [`reviews/`](reviews/) — loop-by-loop code review notes
  (`audio-graph-review-loop10.md` through `audio-graph-review-loop23.md`)
  plus the wave-based follow-ups (`audio-graph-wave-a-review.md`,
  `audio-graph-wave-b-review.md`).
- [`reviews/gap-analysis.md`](reviews/gap-analysis.md) — outstanding gaps across the product.
- [`reviews/ux-first-run-review.md`](reviews/ux-first-run-review.md) — first-run UX audit.
- [`reviews/2026-05-29-deep-critique/synthesis.md`](reviews/2026-05-29-deep-critique/synthesis.md) — 6-facet parallel adversarial critique (concurrency, architecture, security, frontend, performance, executive) with a prioritized improvement plan.

- [`reviews/2026-11-29-panel-storage-and-credential-decisions.md`](reviews/2026-11-29-panel-storage-and-credential-decisions.md) — record of five panel decisions on storage and credentials.

## Research

- [`research/2026-11-29-storage-map.md`](research/2026-11-29-storage-map.md) — what the app writes, where and in which format, as of `fd2bb8dc`.
- [`research/2026-11-29-credential-digest.md`](research/2026-11-29-credential-digest.md) — where the credential work stood at `fd2bb8dc`.

## Documentation audits

- [`audit/docs-queue.md`](audit/docs-queue.md) — recursive doc-gap queue
  driving the latest sweep. Records what was queued, in progress, and
  done.

## Release and contributing

- [`RELEASE.md`](RELEASE.md) — release and versioning process.
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — branch workflow, commit conventions, pre-submit checklist.
