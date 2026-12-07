/**
 * A single registry-backed provider-capability card (blueprint §1.2, Phase 4).
 *
 * Extracted from the inline Overview block (behavior-preserving in STEP 1). The
 * markup — `.settings-provider-capability-card`, the badges, the `<dl>` of
 * capability rows, the readiness line, and the Select/Open-settings action — is
 * relocated verbatim so the capability-card tests keep passing against the same
 * DOM. Reads readiness/route/credential data from the settings controller via
 * `useSettings()`; the parent passes only the `descriptor` and its `stage`.
 */

import type { ProviderDescriptor } from "../../types";
import {
  ProviderSttFidelityDetails,
  providerCatalogSummary,
  providerReadinessMessage,
  providerRuntimeMessage,
} from "../ProviderReadinessPanel";
import {
  modelCatalogForProvider,
  providerCapabilityCredentialLabel,
  providerCredentialKeysLabel,
  providerIsDeferred,
  providerNotSelectableLabel,
  providerRoadmapAuthLabel,
  providerStatusLabel,
} from "../providerRegistryHelpers";
import { selectabilityTone, readinessTone as statusTone } from "./badgeTone";
import { readinessChipTone } from "./readinessTone";
import { useSettings } from "./SettingsContext";
import {
  providerAudioFormatLabel,
  providerAudioTransportEncodingLabel,
  providerAuthLifecycleLabel,
  providerCapabilityBooleanLabel,
  providerCapabilityCatalogCountLabel,
  providerCloseLifecycleLabel,
  providerDataBoundaryMetadataLabel,
  providerDefaultModelLabel,
  providerEndpointModesLabel,
  providerEventSemanticsLabel,
  providerGeneratedCatalogKind,
  providerHealthProbesLabel,
  providerKeepaliveLabel,
  providerModelCatalogPolicyLabel,
  providerPlatformBlockersLabel,
  providerRuntimePackagingLabel,
  providerRuntimeReadinessLabel,
  providerSessionLifecycleLabel,
  providerSourcePolicyLabel,
  providerSpeakerSemanticsLabel,
  providerTransportLabel,
} from "./useSettingsController";

export default function ProviderCapabilityCard({
  descriptor,
  stageLabel,
}: {
  descriptor: ProviderDescriptor;
  /** Human-facing stage label (e.g. "ASR") shown in the card's Stage row. */
  stageLabel: string;
}) {
  const {
    t,
    providerReadiness,
    providerRouteForProviderId,
    activeReadinessProviderIdSet,
    credentialPresence,
    openSettingsControlRoute,
  } = useSettings();

  const readiness = providerReadiness[descriptor.id] ?? null;
  const providerRoute = providerRouteForProviderId(descriptor.id);
  // Gate the Select action on the dedicated `ui_selectable` axis: a
  // deferred-but-implemented provider (MVP scoping, audio-graph-ad56) keeps its
  // capability card and readiness view but must not offer selection.
  const deferred = providerIsDeferred(descriptor);
  const selectable =
    descriptor.ui_selectable &&
    descriptor.status === "implemented" &&
    providerRoute != null;
  const nonImplemented = descriptor.status !== "implemented";
  const selectabilityStatus = nonImplemented
    ? "planned"
    : selectable
      ? "selectable"
      : "setup";
  const selectabilityLabel = nonImplemented
    ? providerStatusLabel(descriptor.status)
    : selectable
      ? "Selectable"
      : deferred
        ? "Deferred"
        : "Readiness only";
  const selected = activeReadinessProviderIdSet.has(descriptor.id);
  // The tone LAW (audio-graph-2554, settings T2; folded in for T3 /
  // audio-graph-9d2b — seed 73bf) applies to BOTH the readiness badge above
  // the `<dl>` AND this technical dl row: a "ready" backend probe for a
  // provider nobody is actually using (e.g. a "planned" provider like Soniox
  // that happens to have a real, ready probe from before it was gated out of
  // selection) is not an honest "Ready" claim in either place — ADR-0030
  // doesn't carve out an exception for "it's inside Show advanced". Both
  // reads now go through the SAME `readinessChipTone` call so they can never
  // disagree.
  const readinessChip = readinessChipTone(
    {
      status: readiness?.status,
      stale: readiness?.stale,
      automaticProbeAvailable: readiness?.automatic_probe_available,
      active: selected,
    },
    statusTone,
  );
  const readinessLabel = readiness
    ? t(`settings.providerReadiness.status.${readinessChip.effectiveStatus}`)
    : "Not checked";
  const readinessBadgeTone = readinessChip.tone;
  const readinessBadgeLabel = readinessLabel;
  const backendCatalogSummary = readiness
    ? providerCatalogSummary(readiness)
    : null;
  const generatedCatalogCount = modelCatalogForProvider(
    providerReadiness,
    descriptor.id,
  ).length;
  const catalogCount =
    backendCatalogSummary?.count ??
    (generatedCatalogCount > 0 ? generatedCatalogCount : null);
  const catalogKind =
    backendCatalogSummary?.kind ?? providerGeneratedCatalogKind(descriptor);

  return (
    <article
      className={`ag-card settings-provider-capability-card ${
        selected ? "settings-provider-capability-card--selected" : ""
      } ${nonImplemented ? "settings-provider-capability-card--planned" : ""}`}
      data-elevation="flat"
      aria-labelledby={`settings-provider-capability-${descriptor.id}`}
    >
      <div className="settings-provider-capability-card__header">
        <div>
          <h5
            id={`settings-provider-capability-${descriptor.id}`}
            className="settings-provider-capability-card__title"
          >
            {descriptor.display_name}
          </h5>
          <p className="settings-provider-capability-card__id">
            {descriptor.id}
          </p>
        </div>
        <div className="settings-provider-capability-card__badges">
          {selected && (
            // "Selected" is a PLANNED-axis fact (this is the configured
            // provider), not an OBSERVED-readiness claim — `accent`, not
            // `success`, so it never borrows the tone the law reserves for a
            // real, fresh, active probe (matches the mode card's own
            // "Selected" chip in ProductModeSummaryCards.tsx).
            <span className="ag-chip" data-tone="accent">
              Selected
            </span>
          )}
          {/* "Selectable" is likewise a PLANNED-axis registry fact (Axis 1:
              ui_selectable + implemented + a routable provider), never an
              OBSERVED claim — `selectabilityTone` (badgeTone.ts) maps it to
              `accent`, not `success`, for the same reason as "Selected"
              above (audio-graph-2554, settings T2 tone law). */}
          <span
            className="ag-chip"
            data-tone={selectabilityTone(selectabilityStatus)}
          >
            {selectabilityLabel}
          </span>
          {readinessChip.render && (
            <span className="ag-chip" data-tone={readinessBadgeTone}>
              {readinessBadgeLabel}
            </span>
          )}
        </div>
      </div>

      <dl className="settings-provider-capability-card__details">
        <div>
          <dt>Stage</dt>
          <dd>{stageLabel}</dd>
        </div>
        <div>
          <dt>Streaming</dt>
          <dd>
            {providerCapabilityBooleanLabel(descriptor.supports_streaming)}
          </dd>
        </div>
        <div>
          <dt>Partial revisions</dt>
          <dd>
            {providerCapabilityBooleanLabel(
              descriptor.supports_partial_revisions,
            )}
          </dd>
        </div>
        <div>
          <dt>Diarization</dt>
          <dd>
            {providerCapabilityBooleanLabel(descriptor.supports_diarization)}
          </dd>
        </div>
        <div>
          <dt>Pipeline audio</dt>
          <dd>
            {providerAudioFormatLabel(descriptor.audio_input?.pipeline_format)}
          </dd>
        </div>
        <div>
          <dt>Provider audio</dt>
          <dd>
            {providerAudioFormatLabel(descriptor.audio_input?.provider_format)}
          </dd>
        </div>
        <div>
          <dt>Wire encoding</dt>
          <dd>
            {providerAudioTransportEncodingLabel(
              descriptor.audio_input?.transport_encoding,
            )}
          </dd>
        </div>
        <div>
          <dt>Resampling</dt>
          <dd>
            {descriptor.audio_input
              ? descriptor.audio_input.adapter_resamples
                ? "Adapter resamples"
                : "No adapter resampling"
              : "Not declared"}
          </dd>
        </div>
        <div>
          <dt>Multichannel</dt>
          <dd>
            {/* #703: a provider whose default wire format is mono supports
                multichannel only as an opt-in; a bare "Yes" would read as
                the default. */}
            {descriptor.audio_input
              ? descriptor.audio_input.supports_multichannel
                ? `Opt-in, up to ${descriptor.audio_input.attribution.max_channels} channels`
                : providerCapabilityBooleanLabel(false)
              : "Not declared"}
          </dd>
        </div>
        <div>
          <dt>Events</dt>
          <dd>{providerEventSemanticsLabel(descriptor.event_semantics)}</dd>
        </div>
        <div>
          <dt>Source policy</dt>
          <dd>{providerSourcePolicyLabel(descriptor.source_policy)}</dd>
        </div>
        <div>
          <dt>Auth</dt>
          <dd>{providerAuthLifecycleLabel(descriptor.lifecycle.auth)}</dd>
        </div>
        <div>
          <dt>Credential keys</dt>
          <dd>{providerCredentialKeysLabel(descriptor)}</dd>
        </div>
        <div>
          <dt>Credential state</dt>
          <dd>
            {providerCapabilityCredentialLabel(descriptor, credentialPresence)}
          </dd>
        </div>
        {descriptor.roadmap && (
          <div>
            <dt>Roadmap auth</dt>
            <dd>{providerRoadmapAuthLabel(descriptor) ?? "Not declared"}</dd>
          </div>
        )}
        {descriptor.roadmap && (
          <div>
            <dt>Roadmap source</dt>
            <dd>
              {descriptor.roadmap.source_date}
              {descriptor.roadmap.source_url
                ? ` ${descriptor.roadmap.source_url}`
                : ""}
            </dd>
          </div>
        )}
        <div>
          <dt>Transport</dt>
          <dd>{providerTransportLabel(descriptor.transport)}</dd>
        </div>
        <div>
          <dt>Session</dt>
          <dd>{providerSessionLifecycleLabel(descriptor.lifecycle.session)}</dd>
        </div>
        <div>
          <dt>Keepalive</dt>
          <dd>{providerKeepaliveLabel(descriptor.lifecycle.keepalive)}</dd>
        </div>
        <div>
          <dt>Close</dt>
          <dd>{providerCloseLifecycleLabel(descriptor.lifecycle.close)}</dd>
        </div>
        <div>
          <dt>Model catalog</dt>
          <dd>{providerModelCatalogPolicyLabel(descriptor.model_catalog)}</dd>
        </div>
        <div>
          <dt>Default model</dt>
          <dd>{providerDefaultModelLabel(descriptor)}</dd>
        </div>
        <div>
          <dt>Catalog count</dt>
          <dd>
            {providerCapabilityCatalogCountLabel(catalogCount, catalogKind)}
          </dd>
        </div>
        <div>
          <dt>Data boundary</dt>
          <dd>
            {providerDataBoundaryMetadataLabel(
              descriptor.privacy.data_boundary,
            )}
          </dd>
        </div>
        <div>
          <dt>Endpoint modes</dt>
          <dd>{providerEndpointModesLabel(descriptor.enterprise)}</dd>
        </div>
        <div>
          <dt>Runtime packaging</dt>
          <dd>{providerRuntimePackagingLabel(descriptor)}</dd>
        </div>
        <div>
          <dt>Speaker labels</dt>
          <dd>{providerSpeakerSemanticsLabel(descriptor.enterprise)}</dd>
        </div>
        <div>
          <dt>Health probes</dt>
          <dd>{providerHealthProbesLabel(descriptor)}</dd>
        </div>
        <div>
          <dt>Platform blockers</dt>
          <dd>{providerPlatformBlockersLabel(descriptor)}</dd>
        </div>
        <div>
          <dt>Readiness</dt>
          <dd>{readinessLabel}</dd>
        </div>
        <div>
          <dt>Runtime</dt>
          <dd>
            {readiness?.runtime
              ? `${providerRuntimeReadinessLabel(
                  readiness.runtime.status,
                )}: ${providerRuntimeMessage(readiness.runtime, t)}`
              : "Not reported"}
          </dd>
        </div>
      </dl>

      <p className="settings-provider-capability-card__readiness">
        {readiness
          ? providerReadinessMessage(readiness, t)
          : t("settings.providerReadiness.noReadiness")}
      </p>

      {selected && (
        <ProviderSttFidelityDetails
          fidelity={readiness?.effective_stt_fidelity}
          regionLabel={t(
            "settings.providerReadiness.fidelity.regionLabel.selectedCapability",
            { provider: descriptor.display_name },
          )}
          t={t}
        />
      )}

      <div className="settings-provider-capability-card__actions">
        {selectable && providerRoute ? (
          <button
            type="button"
            className="settings-btn settings-btn--secondary"
            aria-label={`Select ${descriptor.display_name}`}
            onClick={() => openSettingsControlRoute(providerRoute)}
          >
            {selected ? "Open settings" : "Select"}
          </button>
        ) : (
          <span className="settings-provider-capability-card__planned-note">
            {providerNotSelectableLabel(descriptor)}
          </span>
        )}
      </div>
    </article>
  );
}
