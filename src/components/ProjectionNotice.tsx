import { useTranslation } from "react-i18next";
import type { ReviewProjectionStatus } from "../session/reviewStore";

const messages = {
  basis_unavailable: "sessions.review.projectionBasisUnavailable",
  behind_transcript: "sessions.review.projectionBehindTranscript",
  recompute_required: "sessions.review.projectionGap",
} as const;

export function ProjectionNotice({
  statuses,
}: {
  statuses?: ReviewProjectionStatus[];
}) {
  const { t } = useTranslation();
  if (!statuses?.length) return null;
  return (
    <p
      className="mx-(--space-5) mt-(--space-4) text-sm text-text-secondary"
      role="status"
    >
      {statuses.map((status) => t(messages[status])).join(" ")}
    </p>
  );
}
