import { safeInvoke as invoke } from "../analytics/safeInvoke";
import type {
  SessionSpeakerCommandArgs,
  SessionSpeakerCommandResults,
} from "../types";

export function separateSpeakerCluster(
  args: SessionSpeakerCommandArgs["separate_speaker_cluster"],
) {
  return invoke<SessionSpeakerCommandResults["separate_speaker_cluster"]>(
    "separate_speaker_cluster",
    args,
  );
}
