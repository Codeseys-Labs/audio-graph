import { fireEvent, render, screen, within } from "@testing-library/react";
import i18n from "i18next";
import { describe, expect, it, vi } from "vitest";
import "../../i18n";
import {
  FAILURE_CASES,
  failedReadiness,
  READINESS_NOTE_CASES,
  runtimeFailure,
  STALE_PASS,
} from "../../test/readinessFixtures";
import type {
  CredentialPresence,
  ModelInfo,
  ProviderReadiness,
} from "../../types";
import type { SettingsControllerValue } from "./useSettingsController";

// CredentialsPanel is a thin presentational view over `useSettings()`. We mock
// the context with a minimal controllable value (mirrors settingsRail.test.tsx)
// so this test isolates the readiness card's Download/Delete wiring from the
// heavyweight controller (which pulls in Tauri invoke). The provider→model
// join uses the REAL generated registry (PROVIDER_DESCRIPTORS) so the local
// vs cloud gating is exercised end-to-end.
const mockUseSettings = vi.fn();
vi.mock("./SettingsContext", () => ({
  useSettings: () => mockUseSettings(),
}));

import CredentialsPanel from "./CredentialsPanel";

const t = i18n.getFixedT("en");

// `asr.local_whisper` requires the single file `ggml-small.en.bin`
// (src/generated/providerRegistry.ts). The catalog `ModelInfo.filename` uses
// the same constant, which is the join key.
const WHISPER_SMALL = "ggml-small.en.bin";

function whisperModel(overrides: Partial<ModelInfo> = {}): ModelInfo {
  return {
    name: "Whisper Small (English)",
    filename: WHISPER_SMALL,
    url: "",
    size_bytes: 487_654_400,
    is_downloaded: false,
    is_valid: false,
    description: "desc-small",
    local_path: null,
    ...overrides,
  };
}

function readiness(
  overrides: Partial<ProviderReadiness> = {},
): ProviderReadiness {
  return {
    provider_id: "asr.local_whisper",
    status: "unchecked",
    note: { kind: "local_models_managed" },
    stale: false,
    credential_epoch: 0,
    credentials: [],
    ...overrides,
  };
}

function makeValue(
  overrides: Partial<SettingsControllerValue> = {},
): SettingsControllerValue {
  return {
    t,
    savedCredentialEntries: [],
    relatedReadinessForCredential: () => [],
    providerLabelsForCredential: () => [],
    latestValidationForCredential: () => null,
    credentialRouteForKey: () => null,
    refreshProviderReadiness: vi.fn(),
    providerReadinessLoading: false,
    handleClearCredential: vi.fn(),
    providerReadinessError: null,
    providerReadinessStatusSummary: "",
    visibleProviderReadiness: [] as ProviderReadiness[],
    activeReadinessProviderIdSet: new Set<string>(),
    selectedModelForProvider: () => null,
    credentialRouteForReadiness: () => null,
    credentialPresence: {},
    handleOpenCredentialRoute: vi.fn(),
    credentialDrafts: {} as Record<string, string>,
    credentialSaveNotice: {} as Record<string, string>,
    setCredentialDraft: vi.fn(),
    handleSaveCredentialValue: vi.fn(),
    // T4a (audio-graph-4850): `<CredentialsManager>` (the Models section)
    // moved here from GeneralPanel — `state`/`modelStatus` are the two
    // additional context fields it reads that this panel didn't need before.
    state: { confirmDelete: null },
    modelStatus: null,
    models: [] as ModelInfo[],
    downloadModel: vi.fn(),
    handleDeleteClick: vi.fn(),
    confirmDelete: null,
    downloadProgress: null,
    isDownloading: false,
    isDeletingModel: null,
    ...overrides,
  } as unknown as SettingsControllerValue;
}

describe("CredentialsPanel readiness model actions", () => {
  it("renders a Download button that downloads the correct filename when the local model is not on disk", () => {
    const downloadModel = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [readiness()],
        models: [whisperModel({ is_downloaded: false })],
        downloadModel,
      }),
    );
    render(<CredentialsPanel />);

    const row = screen.getByTestId(`readiness-model-${WHISPER_SMALL}`);
    const download = within(row).getByRole("button", { name: /download/i });
    expect(download).toBeInTheDocument();
    // No delete affordance while the model is missing.
    expect(
      within(row).queryByRole("button", { name: /delete/i }),
    ).not.toBeInTheDocument();

    fireEvent.click(download);
    expect(downloadModel).toHaveBeenCalledTimes(1);
    expect(downloadModel).toHaveBeenCalledWith(WHISPER_SMALL);
  });

  it("allows an interrupted first download to be retried or deleted", () => {
    const handleDeleteClick = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [readiness()],
        models: [{ ...whisperModel(), has_partial_download: true }],
        handleDeleteClick,
      }),
    );
    render(<CredentialsPanel />);
    const row = within(screen.getByTestId(`readiness-model-${WHISPER_SMALL}`));
    expect(row.getByRole("button", { name: /download/i })).toBeEnabled();
    fireEvent.click(row.getByRole("button", { name: /delete/i }));
    expect(handleDeleteClick).toHaveBeenCalledWith(WHISPER_SMALL);
  });

  it("retries a staged replacement while retaining the option to delete", () => {
    const downloadModel = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [readiness()],
        models: [
          whisperModel({ is_downloaded: true, has_partial_download: true }),
        ],
        downloadModel,
      }),
    );
    render(<CredentialsPanel />);
    const row = within(screen.getByTestId(`readiness-model-${WHISPER_SMALL}`));
    fireEvent.click(row.getByRole("button", { name: "Retry" }));
    expect(downloadModel).toHaveBeenCalledWith(WHISPER_SMALL);
    expect(row.getByRole("button", { name: /delete/i })).toBeEnabled();
  });

  it("renders a Delete button that arms the correct filename when the local model is downloaded", () => {
    const handleDeleteClick = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [readiness({ status: "ready" })],
        models: [whisperModel({ is_downloaded: true, is_valid: true })],
        handleDeleteClick,
      }),
    );
    render(<CredentialsPanel />);

    const row = screen.getByTestId(`readiness-model-${WHISPER_SMALL}`);
    const del = within(row).getByRole("button", { name: /delete/i });
    expect(del).toBeInTheDocument();
    // No download affordance once the model is present.
    expect(
      within(row).queryByRole("button", { name: /^download$/i }),
    ).not.toBeInTheDocument();

    fireEvent.click(del);
    expect(handleDeleteClick).toHaveBeenCalledTimes(1);
    expect(handleDeleteClick).toHaveBeenCalledWith(WHISPER_SMALL);
  });

  it("renders NEITHER Download nor Delete for a cloud provider readiness card", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        // Deepgram is a cloud provider — empty `local_models`, so no join rows.
        visibleProviderReadiness: [
          readiness({ provider_id: "asr.deepgram", status: "ready" }),
        ],
        // Even if the whisper file is on disk, the cloud card must not surface it.
        models: [whisperModel({ is_downloaded: true, is_valid: true })],
      }),
    );
    render(<CredentialsPanel />);

    // Scoped to the by-provider readiness rollup, NOT the whole document:
    // since T4a (audio-graph-4850) co-located `<CredentialsManager>` (the
    // Models catalog section) on this same panel, that section legitimately
    // renders its OWN Delete button for this same downloaded whisper file —
    // this test's claim is only about the readiness ROLLUP's per-provider
    // card, which must ignore a local file for a cloud provider regardless.
    const rollup = screen.getByRole("region", { name: /provider readiness/i });
    expect(
      within(rollup).queryByTestId(`readiness-model-${WHISPER_SMALL}`),
    ).not.toBeInTheDocument();
    expect(
      within(rollup).queryByRole("button", { name: /download/i }),
    ).not.toBeInTheDocument();
    expect(
      within(rollup).queryByRole("button", { name: /delete/i }),
    ).not.toBeInTheDocument();
  });
});

// ── The tone law (audio-graph-2554, settings T2) ────────────────────────────
describe("CredentialsPanel — the tone law", () => {
  it("demotes a stale ready in the by-provider rollup to the existing 'Unchecked' copy, not an unchanged Ready chip", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [
          readiness({
            provider_id: "asr.deepgram",
            status: "ready",
            stale: true,
          }),
        ],
        activeReadinessProviderIdSet: new Set(["asr.deepgram"]),
      }),
    );
    render(<CredentialsPanel />);

    const row = screen
      .getByText("Deepgram streaming")
      .closest(".settings-readiness__item") as HTMLElement;
    const chip = within(row).getByText(
      t("settings.providerReadiness.status.unchecked"),
    );
    expect(chip).toHaveAttribute("data-tone", "neutral");
    expect(within(row).queryByText("Ready")).not.toBeInTheDocument();
  });

  it("renders no axis-3 chip in the rollup for a non-active provider's real ready — the setup affordance (missing key/error) is unaffected", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        visibleProviderReadiness: [
          readiness({ provider_id: "asr.deepgram", status: "ready" }),
          readiness({
            provider_id: "asr.soniox",
            status: "missing_credentials",
            // Realistic backend shape, not just a plausible one: the
            // backend sets `automatic_probe_available: false`
            // unconditionally whenever required credentials are missing
            // (`automatic_probe_available_from_decision`, commands.rs), so
            // EVERY `missing_credentials` entry carries this in production.
            // Proves the tone law's automatic_probe_available rule does not
            // (mis)fire on a real structural blocker — only a reported
            // "ready" this app can't re-verify gets demoted by it.
            automatic_probe_available: false,
          }),
        ],
        // Neither provider is active here — only asr.soniox keeps its chip
        // (a real, structural "missing key" fact); asr.deepgram's stale-out
        // "ready" gets no chip at all.
        activeReadinessProviderIdSet: new Set<string>(),
      }),
    );
    render(<CredentialsPanel />);

    const deepgramRow = screen
      .getByText("Deepgram streaming")
      .closest(".settings-readiness__item") as HTMLElement;
    expect(
      deepgramRow.querySelector(".settings-readiness__item-main .ag-chip"),
    ).toBeNull();

    const sonioxRow = screen
      .getByText("Soniox realtime")
      .closest(".settings-readiness__item") as HTMLElement;
    expect(
      within(sonioxRow).getByText(
        t("settings.providerReadiness.status.missing_credentials"),
      ),
    ).toHaveAttribute("data-tone", "warning");
  });

  it("routes the credential-health chip through the helper: a non-active related provider demotes the aggregate off Ready", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [deepgramCredential],
        relatedReadinessForCredential: () => [
          // A different provider that also unlocks this key: genuinely
          // "ready" per the backend, but not the one actually in use.
          readiness({ provider_id: "asr.deepgram", status: "ready" }),
        ],
        activeReadinessProviderIdSet: new Set<string>(), // not active
      }),
    );
    render(<CredentialsPanel />);

    const row = screen
      .getByText("deepgram_api_key")
      .closest(".settings-credential-health__item") as HTMLElement;
    expect(
      within(row).getByText(
        t("settings.credentialHealth.statusChip.needsValidation"),
      ),
    ).toBeInTheDocument();
    expect(
      within(row).queryByText(t("settings.credentialHealth.statusChip.ready")),
    ).not.toBeInTheDocument();
  });

  it("a saved-key-but-error fixture never renders the ready chip in credential health", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [deepgramCredential],
        relatedReadinessForCredential: () => [
          readiness({
            provider_id: "asr.deepgram",
            ...failedReadiness(runtimeFailure("provider_unavailable", "retry")),
          }),
        ],
        activeReadinessProviderIdSet: new Set(["asr.deepgram"]),
      }),
    );
    render(<CredentialsPanel />);

    const row = screen
      .getByText("deepgram_api_key")
      .closest(".settings-credential-health__item") as HTMLElement;
    expect(
      within(row).getByText(t("settings.credentialHealth.statusChip.failing")),
    ).toBeInTheDocument();
    expect(
      within(row).queryByText(t("settings.credentialHealth.statusChip.ready")),
    ).not.toBeInTheDocument();
  });
});

// ── In-place credential entry on the credential-health rows ─────────────────
// The rows used to be status-only: "Replace" navigated to the STT/LLM tab and
// the global footer Save silently sent "" when the field wasn't edited. Each
// routable row now carries the shared SecretCredentialControl + a Save button
// that drives `handleSaveCredentialValue`, and an empty save surfaces a visible
// notice instead of a silent no-op.
const deepgramCredential: CredentialPresence = {
  key: "deepgram_api_key",
  present: true,
  source: "credentials_yaml",
};

// A route object shaped like the real `credentialRouteForKey` result. Only its
// presence (non-null) is load-bearing — it gates the in-place editor.
const routeStub = {
  tab: "stt" as const,
  fieldId: "deepgram-api-key",
  activate: true,
};

describe("CredentialsPanel in-place credential entry", () => {
  it("saves the row's key in place via handleSaveCredentialValue", () => {
    const handleSaveCredentialValue = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [deepgramCredential],
        credentialRouteForKey: () => routeStub,
        credentialDrafts: { deepgram_api_key: "dg-typed" },
        handleSaveCredentialValue,
      }),
    );
    render(<CredentialsPanel />);

    const save = screen.getByRole("button", {
      name: t("settings.credentialHealth.save"),
    });
    fireEvent.click(save);

    expect(handleSaveCredentialValue).toHaveBeenCalledTimes(1);
    expect(handleSaveCredentialValue).toHaveBeenCalledWith("deepgram_api_key");
  });

  it("routes onChange edits through setCredentialDraft keyed by the row", () => {
    const setCredentialDraft = vi.fn();
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [deepgramCredential],
        credentialRouteForKey: () => routeStub,
        // A non-empty draft forces SecretCredentialControl to show its input.
        credentialDrafts: { deepgram_api_key: "d" },
        setCredentialDraft,
      }),
    );
    render(<CredentialsPanel />);

    const input = screen.getByLabelText("deepgram_api_key");
    fireEvent.change(input, { target: { value: "dg-new" } });

    expect(setCredentialDraft).toHaveBeenCalledWith(
      "deepgram_api_key",
      "dg-new",
    );
  });

  it("surfaces the visible empty-save notice instead of a silent no-op", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [deepgramCredential],
        credentialRouteForKey: () => routeStub,
        credentialSaveNotice: { deepgram_api_key: "empty" },
      }),
    );
    render(<CredentialsPanel />);

    expect(
      screen.getByText(t("settings.credentialHealth.saveNotice.empty")),
    ).toBeInTheDocument();
  });

  it("does NOT render the in-place editor for a non-routable key", () => {
    mockUseSettings.mockReturnValue(
      makeValue({
        savedCredentialEntries: [
          { key: "mystery_key", present: true, source: "credentials_yaml" },
        ],
        credentialRouteForKey: () => null,
      }),
    );
    render(<CredentialsPanel />);

    // The Save-key affordance only appears for routable rows.
    expect(
      screen.queryByRole("button", {
        name: t("settings.credentialHealth.save"),
      }),
    ).not.toBeInTheDocument();
  });
});

// ── Readiness copy comes from closed fields, in both locales ────────────────
// The rollup renders each entry from its `note` / typed `diagnostic` only; no
// backend text, `runtime/<code>` token or note kind may reach the DOM.
describe("CredentialsPanel — readiness copy from closed fields", () => {
  const LOCALES = ["en", "pt"] as const;
  const renderEntry = (
    locale: (typeof LOCALES)[number],
    entry: ProviderReadiness,
  ) => {
    mockUseSettings.mockReturnValue(
      makeValue({
        t: i18n.getFixedT(locale),
        visibleProviderReadiness: [entry],
      }),
    );
    const view = render(<CredentialsPanel />);
    const item = view.container.querySelector(
      ".settings-readiness__item",
    ) as HTMLElement;
    return { view, item };
  };

  it.each(
    READINESS_NOTE_CASES.map((c) => [JSON.stringify(c.note), c] as const),
  )("renders the note %s as localized copy, not a raw token", (_label, c) => {
    for (const locale of LOCALES) {
      const { view, item } = renderEntry(
        locale,
        readiness({ provider_id: "asr.deepgram", note: c.note }),
      );
      expect(
        item.querySelector(".settings-readiness__message")?.textContent,
      ).toBe(c[locale]);
      expect(item.textContent).not.toMatch(/runtime\/|credential\//);
      if (c.note.kind.includes("_")) {
        expect(item.textContent).not.toContain(c.note.kind);
      }
      view.unmount();
    }
  });

  it.each(
    FAILURE_CASES.map((c) => [c.name, c] as const),
  )("presents %s with its own copy and recovery action", (_name, c) => {
    for (const locale of LOCALES) {
      const { view, item } = renderEntry(
        locale,
        readiness({
          provider_id: "asr.deepgram",
          credentials: [{ key: "deepgram_api_key", present: true }],
          ...failedReadiness(c.diagnostic),
        }),
      );
      expect(
        item.querySelector(".settings-readiness__message")?.textContent,
      ).toBe(c.message[locale]);
      const recovery = item.querySelector(".settings-readiness__recovery");
      if (c.recovery) {
        expect(recovery).toHaveTextContent(c.recovery[locale]);
      } else {
        // The sentence above is already the next step.
        expect(recovery).toBeNull();
      }
      expect(item.textContent).not.toContain("(401)");
      expect(item.textContent).not.toMatch(/runtime\/|credential\//);
      view.unmount();
    }
  });

  it("never words a stale passed check as a plain pass", () => {
    for (const locale of LOCALES) {
      const { view, item } = renderEntry(
        locale,
        readiness({ provider_id: "asr.deepgram", ...STALE_PASS.readiness }),
      );
      expect(
        item.querySelector(".settings-readiness__message")?.textContent,
      ).toBe(STALE_PASS.message[locale]);
      view.unmount();
    }
  });
});
