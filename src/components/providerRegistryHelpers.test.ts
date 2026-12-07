import { describe, expect, it } from "vitest";
import {
  generatedModelCatalogForProvider,
  modelCatalogForProvider,
  PROVIDER_DESCRIPTORS,
  providerCapabilityCredentialLabel,
  providerCredentialKeysLabel,
  providerDescriptorForSettingsVariant,
  providerIdForSettingsVariant,
  providerIsDeferred,
  providerNotSelectableLabel,
  providerRoadmapAuthLabel,
  providerStatusLabel,
  selectableProviderOptionsForStage,
} from "./providerRegistryHelpers";

describe("providerRegistryHelpers", () => {
  it("derives selectable ASR settings options from the ui_selectable axis", () => {
    // MVP scoping (audio-graph-ad56): among these variants only Deepgram is
    // ui_selectable. `local_whisper`, `api`, and `openai_realtime` stay
    // status "implemented" but are deferred, so the picker must drop them —
    // gating on `status` alone would wrongly keep them.
    const options = selectableProviderOptionsForStage("asr", [
      "local_whisper",
      "api",
      "openai_realtime",
      "deepgram",
      "soniox",
      "moonshine",
    ] as const);

    expect(options.map((option) => option.value)).toEqual(["deepgram"]);
    expect(options.map((option) => option.label)).toContain(
      "Deepgram streaming",
    );
    // Deferred-but-implemented ASR providers are excluded from the picker...
    expect(options.map((option) => option.value)).not.toContain(
      "local_whisper",
    );
    expect(options.map((option) => option.value)).not.toContain(
      "openai_realtime",
    );
    // ...as are planned providers.
    expect(options.map((option) => option.value)).not.toContain("soniox");
    expect(options.map((option) => option.value)).not.toContain("moonshine");
  });

  it("classifies implemented-but-not-selectable providers as deferred", () => {
    // A deferred provider keeps its truthful "implemented" status while
    // ui_selectable is false; selectable and planned providers are not deferred.
    const whisper = PROVIDER_DESCRIPTORS.get("asr.local_whisper");
    const deepgram = PROVIDER_DESCRIPTORS.get("asr.deepgram");
    const soniox = PROVIDER_DESCRIPTORS.get("asr.soniox");
    if (!whisper || !deepgram || !soniox) {
      throw new Error("expected registry descriptors missing");
    }

    expect(whisper.status).toBe("implemented");
    expect(whisper.ui_selectable).toBe(false);
    expect(providerIsDeferred(whisper)).toBe(true);

    expect(deepgram.ui_selectable).toBe(true);
    expect(providerIsDeferred(deepgram)).toBe(false);

    expect(soniox.status).toBe("planned");
    expect(providerIsDeferred(soniox)).toBe(false);

    expect(providerNotSelectableLabel(whisper)).toMatch(/deferred/i);
  });

  it("looks up descriptors by stage and settings variant", () => {
    expect(providerDescriptorForSettingsVariant("llm", "openrouter")?.id).toBe(
      "llm.openrouter",
    );
    expect(
      providerDescriptorForSettingsVariant("asr", "openrouter"),
    ).toBeNull();
    expect(providerIdForSettingsVariant("asr", "openai_realtime")).toBe(
      "asr.openai_realtime",
    );
  });

  it("preserves provider audio attribution metadata for readiness UI", () => {
    expect(
      PROVIDER_DESCRIPTORS.get("asr.deepgram")?.audio_input?.attribution,
    ).toMatchObject({
      // #703: Deepgram's opt-in source-mapped multichannel. Mono stays the
      // default, so source-native channels are accepted, not required.
      mode: "speaker_and_channel",
      max_channels: 20,
      accepted_layouts: ["mono", "source_native"],
      channel_label_semantics: "provider_channel_index",
      requires_source_native_channels: false,
    });
    expect(
      PROVIDER_DESCRIPTORS.get("asr.assemblyai")?.audio_input?.attribution,
    ).toMatchObject({
      max_channels: 1,
      accepted_layouts: ["mono"],
      channel_label_semantics: "none",
    });
  });

  it("uses the fixed OpenAI Realtime transcription catalog when present", () => {
    // asr.openai_realtime now ships a curated fixed_model_catalog (uniform
    // Load-models rollout §6) so the dropdown lists more than the bare default.
    expect(generatedModelCatalogForProvider("asr.openai_realtime")).toEqual([
      {
        id: "gpt-realtime-whisper",
        display_name: "GPT Realtime Whisper (default)",
        is_default: true,
      },
      {
        id: "gpt-4o-transcribe",
        display_name: "GPT-4o Transcribe",
        is_default: false,
      },
      {
        id: "gpt-4o-mini-transcribe",
        display_name: "GPT-4o mini Transcribe",
        is_default: false,
      },
    ]);
  });

  it("uses fixed provider catalogs from generated registry metadata", () => {
    const catalog = generatedModelCatalogForProvider("tts.deepgram_aura");

    // The Aura catalog now spans Aura-2 + non-English voices; assert on
    // presence of key entries rather than a magic count so growth doesn't
    // rot this test.
    expect(catalog.length).toBeGreaterThan(0);
    expect(catalog[0]).toEqual({
      id: "aura-asteria-en",
      display_name: "Asteria (en, female)",
      is_default: true,
    });
    expect(catalog.map((item) => item.id)).toContain("aura-zeus-en");
    expect(catalog.map((item) => item.id)).toContain("aura-2-thalia-en");

    const cerebrasCatalog = generatedModelCatalogForProvider("llm.cerebras");
    expect(cerebrasCatalog).toEqual([
      {
        id: "gpt-oss-120b",
        display_name: "OpenAI GPT OSS 120B",
        is_default: true,
      },
      {
        id: "zai-glm-4.7",
        display_name: "Z.ai GLM 4.7 (preview)",
        is_default: false,
      },
    ]);
  });

  it("prefers backend readiness catalogs over generated fallback catalogs", () => {
    const catalog = modelCatalogForProvider(
      {
        "asr.openai_realtime": {
          provider_id: "asr.openai_realtime",
          status: "ready",
          note: { kind: "verified" },
          stale: false,
          credential_epoch: 1,
          credentials: [],
          model_catalog: [
            {
              id: "custom-realtime",
              display_name: "Custom realtime",
              is_default: false,
            },
          ],
        },
      },
      "asr.openai_realtime",
    );

    expect(catalog).toEqual([
      {
        id: "custom-realtime",
        display_name: "Custom realtime",
        is_default: false,
      },
    ]);
  });

  it("prefers typed backend voice catalogs for TTS voice pickers", () => {
    const catalog = modelCatalogForProvider(
      {
        "tts.deepgram_aura": {
          provider_id: "tts.deepgram_aura",
          status: "ready",
          note: { kind: "verified" },
          stale: false,
          credential_epoch: 1,
          credentials: [],
          model_catalog: [
            {
              id: "legacy-model-shaped-voice",
              display_name: "Legacy shaped voice",
              is_default: false,
            },
          ],
          voice_catalog: [
            {
              id: "aura-asteria-en",
              display_name: "Asteria",
              is_default: true,
            },
          ],
        },
      },
      "tts.deepgram_aura",
    );

    expect(catalog).toEqual([
      {
        id: "aura-asteria-en",
        display_name: "Asteria",
        is_default: true,
      },
    ]);
  });

  it("does not present required-not-wired watch auth as credentialless", () => {
    const xai = PROVIDER_DESCRIPTORS.get("asr.xai_grok_stt");
    if (!xai) throw new Error("xAI watch descriptor missing");
    expect(xai.credential_keys).toEqual([]);
    expect(xai.roadmap?.auth_schema).toBe("required_not_wired");

    expect(providerStatusLabel(xai.status)).toBe("Watch candidate");
    expect(providerCredentialKeysLabel(xai)).toBe(
      "Credential schema not wired",
    );
    expect(providerCapabilityCredentialLabel(xai, {})).toBe(
      "Auth required; credential schema not wired",
    );
    expect(providerRoadmapAuthLabel(xai)).toBe(
      "Auth required; credential schema not wired",
    );
    expect(providerNotSelectableLabel(xai)).toMatch(
      /watch candidates are not selectable/i,
    );
    expect(providerCapabilityCredentialLabel(xai, {})).not.toBe(
      "No credential required",
    );
  });

  it("keeps enterprise watch providers non-selectable without saved-key slots", () => {
    const nvidia = PROVIDER_DESCRIPTORS.get("asr.nvidia_nemotron_asr");
    if (!nvidia) throw new Error("NVIDIA enterprise watch descriptor missing");
    expect(nvidia.credential_keys).toEqual([]);
    expect(nvidia.roadmap?.auth_schema).toBe("required_not_wired");

    expect(providerStatusLabel(nvidia.status)).toBe("Enterprise watch");
    expect(providerCapabilityCredentialLabel(nvidia, {})).toBe(
      "Auth required; credential schema not wired",
    );
    expect(providerNotSelectableLabel(nvidia)).toMatch(
      /enterprise watch candidates are not selectable/i,
    );
  });
});
