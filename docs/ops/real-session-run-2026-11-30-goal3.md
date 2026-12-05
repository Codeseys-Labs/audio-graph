# Goal 3 reconnect run, 2026-11-30 UTC

The original grade was **6 of 8**. A fresh-process read of the same saved session corrected check c's Transcript sample, bringing the grade to **7 of 8**. Transcript ordering remains open on [#657](https://github.com/Codeseys-Labs/audio-graph/issues/657). This run did not meet the eight-check goal. [Goal 3](https://github.com/Codeseys-Labs/audio-graph/issues/646)

## Run setup

| Item | Evidence |
|---|---|
| Code and build | `fa116ffa80a33af54417b721d65e6079cf21fb7d`, Windows release test build with Rust 1.95.0 and `cloud,wdio-e2e`. Executable SHA-256 `06acc8b62a57f99bd7b7839a1ebaf051cf88c8a4e3a965e0af82ce6f1fbef0e4`. |
| Provider route | Deepgram streaming → OpenRouter, from the saved route shown in the app. One SystemDefault source was selected. |
| Audio | Verified 2,040-second synthetic two-voice fixture. Its SHA-256 is `82dc74b4257b825bff75bd2e104123e8287097fcaaf250034c0c86cbded29710`. The fixture supplies known commitment times on both sides of each rename. |
| Timing | One 1,518.758-second capture followed by the saved reads at Stop + 120 s and in a new process. The forced drop was requested at capture +724.411 s. |
| Isolation | The metadata fingerprint of the real session root matched before and after. Of five sampled profile groups, only credentials and logs changed. The app added two archives during the graded run. The default audio endpoint was restored and no player process remained. |

The first shell invocation stopped before opening the app because it resolved Windows `find` ahead of Git Bash's version. All five sampled profile groups matched, and no log rotated. Launching in a Git Bash login shell restored the expected commands. The subsequent attempt was the only capture.

## Results

| Check | Verdict | Evidence |
|---|---|---|
| a. Transcript and save | **Fail** | First row at 1.514 s. All 372 segments saved. Last saved coverage was 25.3 min. The live buffer and saved file each contained 26 adjacent backward starts. |
| b. Diarization | **Pass** | The two original speakers accounted for 26.3% and 21.3% of speech. The two replacement-socket labels accounted for 29.1% and 23.3%. |
| c. Speaker identification | **Pass after readback** | Both renames were confirmed. Both graph views and the live chips showed both names. The saved Transcript recheck showed 88 and 84 name chips after revealing earlier rows. No question notification used a renamed cluster's old label. |
| d. Notes | **Pass** | Notes grew to 521 at sequence 297. |
| e. Knowledge graph | **Pass** | Live and saved node counts both grew during capture, with no missing samples. At Stop + 120 s the live graph had 245 nodes and 378 links. The saved graph had 235 nodes and 961 edges. |
| f. Stop | **Pass** | Ready in 633 ms. The last live segment was in the saved transcript. |
| g. Reload | **Pass** | The session was complete with a duration in both processes. All four lenses loaded without notices. One press revealed the first saved segment in both processes. Saved transcript, Notes and graph counts matched. |
| h. Errors and reconnect | **Pass** | One accepted and observed forced drop and one reconnect attempt. Zero refused finals, ERROR lines, error notifications and alert regions. Notes extraction and Graph were Idle at Stop + 120 s. |

The first backward pair went from 26.25 s to 23.23 s and was observed at capture +41.681 s. All 26 saved decreases were 3.02 s. Twelve preceded the forced drop. The count stayed at twelve across the first replacement-socket sample, while the last segment end advanced from 722.47 s to 740.124 s. The within-socket ordering failure is tracked separately from the reconnect offset. [#657](https://github.com/Codeseys-Labs/audio-graph/issues/657)

## Notes display

The Notes portion of c passed in the original run. The two voices made 7 and 8 commitments before their renames and 15 and 17 after. The counts use complete fixture slots, excluding the reconnect interval and the boundaries of capture and rename. The recorded pre-rename speaker spans matched the two distinct voice schedules.

At both Stop + 120 s and reload, 521 active v2 notes had zero prohibited displayed labels. There were 89 and 121 displayed reference occurrences to the two confirmed names. The display digest matched after reload. There were 23 notes without a reference. The resolver reported 144 resolved and 185 unconfirmed anchors, with zero moved, divided, no-winner and bad-label counts. Across 297 Notes movement records, the writer reported 1,101 stored references, two repairs, one clamped atom and zero accepted bare numbered labels, kept faulty first drafts or offer collisions. Speaker repair stayed enabled.

## Transcript readback and verification boundary

Both initial Transcript lens probes sampled the newest 200 rows before revealing the earlier 172. Those 200 rows belonged to the replacement socket. The runkit now samples after revealing earlier rows. A separate fresh-process open of the same saved session collected all 372 chips with the corrected ordering and performed no capture. Regrading with that one replacement sample changed only c. The original summary remains available in the private run evidence. Both graded phases emitted their completion record, closed the app gracefully and returned WebdriverIO exit 1. The run wrapper returned 0.

The live run used `fa116ffa`. Subsequent PR review changes harden speaker repairs and preserve stored titles and block identities. Those changes passed the full Windows cloud Rust suite with 3,124 passed and 33 ignored, and Clippy with warnings denied. The revised runkit passed 27 offline tests. The later writer hardening has offline evidence. [PR #656](https://github.com/Codeseys-Labs/audio-graph/pull/656)
