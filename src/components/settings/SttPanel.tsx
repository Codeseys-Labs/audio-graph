/**
 * Speech-to-Text rail section (blueprint §5). Diarization controls +
 * `<AsrProviderSettings>` + the readiness/advanced disclosure. Consumes the
 * settings controller via `useSettings()` (Phase 2) instead of prop-drilling.
 */

import type { DiarizationMode, DiarizationSpeakerCount } from "../../types";
import AdvancedSettingsDisclosure from "../AdvancedSettingsDisclosure";
import AsrProviderSettings from "../AsrProviderSettings";
import { setField } from "../settingsTypes";
import ProviderCapabilityStageSection from "./ProviderCapabilityStageSection";
import { useSettings } from "./SettingsContext";
import {
  ASR_PROVIDER_OPTIONS,
  DEFERRED_ASR_PROVIDER_OPTIONS,
} from "./useSettingsController";

export default function SttPanel() {
  const {
    t,
    state,
    dispatch,
    modelStatus,
    diarizationMode,
    diarizationSpeakerCount,
    diarizationMaxSpeakers,
    providerDiarizationSupported,
    localDiarizationReady,
    diarizationUnavailableReason,
    asrApiKey,
    asrApiModelCatalog,
    asrApiCredentialAvailable,
    asrApiModelsLoading,
    asrApiModelsError,
    asrEndpointSavedKeyPresent,
    openaiRealtimeApiKey,
    openaiRealtimeModelCatalog,
    openaiSavedKeyPresent,
    deepgramApiKey,
    deepgramModelCatalog,
    deepgramModelsLoading,
    deepgramModelsError,
    deepgramCredentialAvailable,
    deepgramSavedKeyPresent,
    assemblyaiApiKey,
    assemblyaiCredentialAvailable,
    assemblyaiSavedKeyPresent,
    sherpaModelCatalog,
    awsAsrAccessKey,
    awsAsrSecretKey,
    awsAsrSessionToken,
    awsAsrAccessKeysAvailable,
    awsSavedKeysPresent,
    awsSessionTokenSavedPresent,
    activeAsrProviderDescriptor,
    activeAsrProviderReadiness,
    credentialPresence,
    providerReadinessLoading,
    refreshAwsProfiles,
    handleTestAsrApi,
    handleTestDeepgram,
    handleTestAssemblyAI,
    handleTestAwsAsr,
    handleRefreshModels,
    handleClearCredential,
    renderTestResult,
  } = useSettings();
  return (
    <>
      <section className="settings-section">
        <h3 className="settings-section-title">
          {t("settings.diarization.title")}
        </h3>
        <p className="settings-section-help">
          {t("settings.diarization.help")}
        </p>
        <div className="settings-field">
          <label className="settings-field__label" htmlFor="diarization-mode">
            {t("settings.diarization.mode")}
          </label>
          <select
            id="diarization-mode"
            className="ag-field__control"
            value={diarizationMode}
            onChange={(e) =>
              dispatch(
                setField("diarizationMode", e.target.value as DiarizationMode),
              )
            }
          >
            <option value="off">{t("settings.diarization.modes.off")}</option>
            <option value="provider" disabled={!providerDiarizationSupported}>
              {t("settings.diarization.modes.provider")}
            </option>
            <option value="local" disabled={!localDiarizationReady}>
              {t("settings.diarization.modes.local")}
            </option>
            <option
              value="hybrid"
              disabled={!providerDiarizationSupported || !localDiarizationReady}
            >
              {t("settings.diarization.modes.hybrid")}
            </option>
            {/* #703: needs no provider support and no model, so it is never
                disabled. */}
            <option value="source_only">
              {t("settings.diarization.modes.source_only")}
            </option>
          </select>
          {diarizationMode === "source_only" && (
            <p className="settings-hint">
              {t("settings.diarization.sourceOnlyHint")}
            </p>
          )}
          {/* Cause-specific requirement lines (settings T3, audio-graph-9d2b):
              the disabled options above already show WHICH modes are
              unavailable (disable-with-reason, matching the maxSpeakers
              pattern below); this line names WHY the currently-selected one
              is, instead of one generic "not available" sentence that named
              no blocking setting. Exactly one reason applies at a time —
              `diarizationUnavailableReason` is derived from the same
              `providerDiarizationSupported`/`localDiarizationReady` gates the
              disabled options use, so the two can never disagree. */}
          {diarizationUnavailableReason === "providerUnsupported" && (
            <p className="settings-hint">
              {t("settings.diarization.unavailableProviderUnsupported")}
            </p>
          )}
          {diarizationUnavailableReason === "localModelMissing" && (
            <p className="settings-hint">
              {t("settings.diarization.unavailableLocalModelMissing")}
            </p>
          )}
          {diarizationUnavailableReason === "hybridUnmet" && (
            <p className="settings-hint">
              {t("settings.diarization.unavailableHybridUnmet")}
            </p>
          )}
        </div>
        <div className="settings-field">
          <label
            className="settings-field__label"
            htmlFor="diarization-speaker-count"
          >
            {t("settings.diarization.speakerCount")}
          </label>
          <select
            id="diarization-speaker-count"
            className="ag-field__control"
            value={diarizationSpeakerCount}
            onChange={(e) =>
              dispatch(
                setField(
                  "diarizationSpeakerCount",
                  e.target.value as DiarizationSpeakerCount,
                ),
              )
            }
          >
            <option value="auto">
              {t("settings.diarization.speakerCounts.auto")}
            </option>
            <option value="unbounded">
              {t("settings.diarization.speakerCounts.unbounded")}
            </option>
            <option value="fixed">
              {t("settings.diarization.speakerCounts.fixed")}
            </option>
          </select>
        </div>
        <AdvancedSettingsDisclosure
          summary={t("settings.sections.advancedProviderControls")}
        >
          <div className="settings-field">
            <label
              className="settings-field__label"
              htmlFor="diarization-max-speakers"
            >
              {t("settings.diarization.maxSpeakers")}
            </label>
            <input
              id="diarization-max-speakers"
              className="ag-field__control"
              type="number"
              min={1}
              step={1}
              value={Math.max(1, diarizationMaxSpeakers || 1)}
              disabled={diarizationSpeakerCount !== "fixed"}
              onChange={(e) =>
                dispatch(
                  setField("diarizationMaxSpeakers", Number(e.target.value)),
                )
              }
            />
            <p className="settings-hint">
              {t("settings.diarization.maxSpeakersHint")}
            </p>
          </div>
          {/* #703: an opt-in. Only Deepgram's adapter is verified to keep
              channels apart, so what is stored here has no effect on any
              other provider: each keeps the routing it already has. */}
          <div className="settings-field">
            <label htmlFor="diarization-source-channels">
              <input
                id="diarization-source-channels"
                type="checkbox"
                checked={
                  state.diarizationAudioRouting === "source_mapped_multichannel"
                }
                disabled={state.asrType !== "deepgram"}
                onChange={(e) =>
                  dispatch(
                    setField(
                      "diarizationAudioRouting",
                      e.target.checked
                        ? "source_mapped_multichannel"
                        : "mixed_mono",
                    ),
                  )
                }
              />
              &nbsp;{t("settings.diarization.sourceChannels")}
            </label>
            <p className="settings-hint">
              {state.asrType === "deepgram"
                ? t("settings.diarization.sourceChannelsHint")
                : t("settings.diarization.sourceChannelsUnavailable")}
            </p>
          </div>
        </AdvancedSettingsDisclosure>
      </section>
      <AsrProviderSettings
        state={state}
        dispatch={dispatch}
        t={t}
        modelStatus={modelStatus}
        refreshAwsProfiles={refreshAwsProfiles}
        handleTestAsrApi={handleTestAsrApi}
        handleTestDeepgram={handleTestDeepgram}
        handleTestAssemblyAI={handleTestAssemblyAI}
        handleTestAwsAsr={handleTestAwsAsr}
        handleRefreshModels={handleRefreshModels}
        asrEndpointSavedKeyPresent={
          asrEndpointSavedKeyPresent && !asrApiKey.trim()
        }
        openaiSavedKeyPresent={
          openaiSavedKeyPresent && !openaiRealtimeApiKey.trim()
        }
        awsSavedKeysPresent={
          awsSavedKeysPresent &&
          !awsAsrAccessKey.trim() &&
          !awsAsrSecretKey.trim() &&
          !awsAsrSessionToken.trim()
        }
        awsSessionTokenSavedPresent={awsSessionTokenSavedPresent}
        awsAccessKeysAvailable={awsAsrAccessKeysAvailable}
        deepgramCredentialAvailable={deepgramCredentialAvailable}
        deepgramSavedKeyPresent={
          deepgramSavedKeyPresent && !deepgramApiKey.trim()
        }
        deepgramModelsLoading={deepgramModelsLoading}
        deepgramModelsError={deepgramModelsError}
        asrApiCredentialAvailable={asrApiCredentialAvailable}
        asrApiModelsLoading={asrApiModelsLoading}
        asrApiModelsError={asrApiModelsError}
        assemblyaiCredentialAvailable={assemblyaiCredentialAvailable}
        assemblyaiSavedKeyPresent={
          assemblyaiSavedKeyPresent && !assemblyaiApiKey.trim()
        }
        providerOptions={ASR_PROVIDER_OPTIONS}
        deferredProviderOptions={DEFERRED_ASR_PROVIDER_OPTIONS}
        asrApiModelCatalog={asrApiModelCatalog}
        deepgramModelCatalog={deepgramModelCatalog}
        openaiRealtimeModelCatalog={openaiRealtimeModelCatalog}
        sherpaModelCatalog={sherpaModelCatalog}
        activeProviderDescriptor={activeAsrProviderDescriptor}
        activeProviderReadiness={activeAsrProviderReadiness}
        credentialPresence={credentialPresence}
        providerReadinessLoading={providerReadinessLoading}
        handleClearCredential={handleClearCredential}
        renderTestResult={renderTestResult}
      />
      <ProviderCapabilityStageSection stage="asr" />
    </>
  );
}
