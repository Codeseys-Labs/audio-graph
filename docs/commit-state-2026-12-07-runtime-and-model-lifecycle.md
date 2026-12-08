# Runtime and model lifecycle starting state, 2026-12-07

Both implementation tracks started in clean isolated worktrees at master
`cc5a45b7b26889a01c108656db7c1aa288644a87` ([#812](https://github.com/Codeseys-Labs/audio-graph/pull/812)).
The historical coordinator branch was clean at `5c3bad5a`. Both branches use
the newer master as their implementation base.

| Branch | Issue | Ownership |
| --- | --- | --- |
| `t3/tokio-worker-lifecycle` | [#717](https://github.com/Codeseys-Labs/audio-graph/issues/717) | Extraction and agent scheduling, worker ownership, start/stop, rotation and exit. #807 and #808 remain open for HTTP work. |
| `t3/llm-model-lifecycle` | [#714](https://github.com/Codeseys-Labs/audio-graph/issues/714) | Model unloading, storage, downloads and model commands. |

Pre-wave CI succeeded on the shared base in Actions runs
[47910557901](https://github.com/Codeseys-Labs/audio-graph/actions/runs/47910557901)
and [47910557833](https://github.com/Codeseys-Labs/audio-graph/actions/runs/47910557833).
Each track still owes failing-first regression coverage, focused lifecycle tests,
default and cloud-only Rust verification and applicable CI on its implementation.
Changes will be published in separate pull requests.
