# HTTP runtime and GPU verification after #814

The work started on `master` at `cd157c0916e54f48362a822a969953e5e1057e25` after #813 and #814 merged. The coordination branch `t3/epic-followups-807-808` began with a clean worktree. The previous review branch retains its history. The merge commit passed [AudioGraph CI](https://github.com/Codeseys-Labs/audio-graph/actions/runs/47964001236) and [Tauri shell E2E](https://github.com/Codeseys-Labs/audio-graph/actions/runs/47964001122).

| Issue | Work on this baseline | Acceptance evidence |
| --- | --- | --- |
| [#807](https://github.com/Codeseys-Labs/audio-graph/issues/807) | Reuse compatible clients for model downloads and ASR uploads. | Local TCP connection counts, origin and proxy boundaries, deadlines. |
| [#808](https://github.com/Codeseys-Labs/audio-graph/issues/808) | Remove the Sentry dependency on `reqwest/blocking`. | Locked feature trees, local event delivery, shutdown flush, disabled telemetry. |
| [#809](https://github.com/Codeseys-Labs/audio-graph/issues/809) | Preserve each observed HTTP attempt when an LLM completion caller disappears. | Local requests held across cancellation, response delivery and retry. |
| [#715](https://github.com/Codeseys-Labs/audio-graph/issues/715) | Compile the decision and GPU feature combinations on their supported platforms. | Hosted compiler results. The nightly Metal benchmark and Windows ML hardware spike remain open. |

Each change has a separate worktree and review. [#717](https://github.com/Codeseys-Labs/audio-graph/issues/717) tracks the remaining HTTP criterion through #807 and #808.
