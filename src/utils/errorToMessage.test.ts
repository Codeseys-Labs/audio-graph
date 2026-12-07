import { beforeEach, describe, expect, it } from "vitest";
import i18n from "../i18n";
import { artifactTooLargeDetails, errorToMessage } from "./errorToMessage";

describe("errorToMessage", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("en");
  });

  it("localizes typed diagnostics without displaying untrusted fields", async () => {
    const error = {
      code: "runtime_diagnostic",
      message: "private provider response",
      diagnostic: {
        kind: "runtime",
        detail: {
          code: "rate_limited",
          retryable: true,
          recovery_action: "retry",
          context: { operation: "transcription", path: "/private/store" },
        },
      },
    };
    expect(errorToMessage(error)).toBe(
      "The provider is rate limiting requests. Try again later.",
    );

    await i18n.changeLanguage("pt");
    expect(errorToMessage(error)).toBe(
      "O provedor está limitando as solicitações. Tente novamente mais tarde.",
    );
  });

  it("localizes a typed credential failure without displaying its set ID", () => {
    expect(
      errorToMessage({
        code: "runtime_diagnostic",
        diagnostic: {
          kind: "credential",
          detail: {
            code: "access_denied",
            retryable: false,
            recovery_action: "reenter_credential",
            set_id: "openai",
          },
        },
      }),
    ).toBe("Access to the credential was denied.");
  });

  it("discards prose from unrecognized structured errors in both locales", async () => {
    const legacy = {
      code: "retired_code",
      message: { reason: "canary-tulip-path" },
    };
    for (const language of ["en", "pt"]) {
      await i18n.changeLanguage(language);
      expect(errorToMessage(legacy)).toBe(
        i18n.t("runtimeDiagnostics.runtime.internal"),
      );
      expect(errorToMessage(legacy)).not.toContain("canary-tulip-path");
    }
  });

  it("does not fall back to the message field of a malformed diagnostic", () => {
    expect(
      errorToMessage({
        code: "runtime_diagnostic",
        message: "untrusted adapter error",
      }),
    ).toBe("The operation failed unexpectedly.");
  });

  it("formats a credential_missing AppError with the key in the message", () => {
    // Matches the JSON shape from the Rust backend:
    //   { "code": "credential_missing", "message": { "key": "aws_secret_key" } }
    const err = {
      code: "credential_missing",
      message: { key: "aws_secret_key" },
    };
    const msg = errorToMessage(err);
    expect(msg).toContain("aws_secret_key");
    expect(msg.toLowerCase()).toContain("credential");
  });

  it("formats an aws_region_invalid AppError with the offending region", () => {
    const err = {
      code: "aws_region_invalid",
      message: { region: "xx-fake-1" },
    };
    const msg = errorToMessage(err);
    expect(msg).toContain("xx-fake-1");
    expect(msg.toLowerCase()).toContain("region");
  });

  it("formats a provider_unavailable AppError with feature recovery copy", () => {
    const err = {
      code: "provider_unavailable",
      message: {
        provider: "LocalWhisper",
        required_feature: "local-ml or asr-whisper",
      },
    };
    const msg = errorToMessage(err);
    expect(msg).toContain("LocalWhisper");
    expect(msg).toContain("local-ml or asr-whisper");
    expect(msg.toLowerCase()).toContain("cloud provider");
  });

  it("formats a content-free provider_deferred AppError with migration-safe copy", () => {
    const msg = errorToMessage({
      code: "provider_deferred",
      message: {
        provider_id: "asr.local_whisper",
        display_name: "Local Whisper",
      },
    });

    expect(msg).toContain("Local Whisper");
    expect(msg).toContain("current MVP");
    expect(msg).toContain("saved settings are unchanged");
    expect(msg).not.toContain("endpoint");
  });

  it("localizes provider_deferred without adding route or credential content", async () => {
    await i18n.changeLanguage("pt");

    const msg = errorToMessage({
      code: "provider_deferred",
      message: {
        provider_id: "asr.local_whisper",
        display_name: "Local Whisper",
      },
    });

    expect(msg).toContain("Local Whisper");
    expect(msg).toContain("não está disponível");
    expect(msg).toContain("configurações salvas");
    expect(msg).not.toContain("asr.local_whisper");
    expect(msg).not.toContain("endpoint");
  });

  it("formats a unit variant (aws_credential_expired) even without a message field", () => {
    // Unit variants serialize as just `{ "code": "aws_credential_expired" }`
    // because serde omits the content key entirely.
    const err = { code: "aws_credential_expired" };
    const msg = errorToMessage(err);
    expect(msg.toLowerCase()).toContain("aws");
    expect(msg.toLowerCase()).toContain("expired");
  });

  it("formats unknown AppError payloads without exposing the wrapper", () => {
    expect(
      errorToMessage({
        code: "unknown",
        message: "Storage still unavailable",
      }),
    ).toBe("Storage still unavailable");
  });

  it("formats an artifact_too_large AppError with the size and ceiling in MB", () => {
    // Matches the JSON shape from the Rust backend (seed audio-graph-4fa5):
    //   { "code": "artifact_too_large", "message": { "artifact_class": ...,
    //     "size_bytes": ..., "ceiling_bytes": ... } }
    const msg = errorToMessage({
      code: "artifact_too_large",
      message: {
        artifact_class: "materialized_graph",
        size_bytes: 156_579_416,
        ceiling_bytes: 24 * 1024 * 1024,
      },
    });
    expect(msg).toContain("149.3");
    expect(msg).toContain("24.0");
  });

  it.each([
    [
      {
        code: "session_artifact_busy",
        message: { artifact_class: "diarization_events" },
      },
      "This session is still being written. Try again.",
    ],
    [
      {
        code: "session_artifact_unreadable",
        message: { artifact_class: "materialized_graph", reason: "io" },
      },
      "Part of this session couldn't be read.",
    ],
  ])("localizes the closed session read failure %o", (error, copy) => {
    expect(errorToMessage(error)).toBe(copy);
  });

  it.each([
    [
      { code: "speaker_session_changed" },
      "This is no longer the current session. Speaker links can be changed only in the current session.",
    ],
    [
      { code: "speaker_cluster_unknown" },
      "That speaker is no longer in this session.",
    ],
    [{ code: "speaker_not_linked" }, "That speaker is not linked to a name."],
    [
      { code: "speaker_edit_not_saved" },
      "The change could not be saved, so nothing was changed. Try again.",
    ],
    [
      { code: "speaker_invalid_name" },
      "That name cannot be used. Choose another.",
    ],
    [{ code: "speaker_self_name_missing" }, "Set your display name first."],
    [
      { code: "speaker_state_unavailable" },
      "Could not change this speaker. Try again.",
    ],
    // The write may have landed: not the text that says nothing was changed.
    [
      { code: "speaker_edit_outcome_unknown" },
      "Could not change this speaker. Try again.",
    ],
  ])("localizes the closed speaker refusal %o", (error, copy) => {
    expect(errorToMessage(error)).toBe(copy);
  });

  it("localizes a capture start failure by its closed reason and fails closed on an unknown one", () => {
    const failure = (reason: unknown) =>
      errorToMessage({
        code: "capture_start_failed",
        message: { reason, source_index: 0, sources: [] },
      });
    expect(failure("permission_denied")).toBe(
      "Audio capture permission was denied. Allow audio capture for AudioGraph in your system settings, then try again.",
    );
    expect(failure("canary-driver-text")).toBe(
      "The audio system couldn't start capture. Try again, or choose another source.",
    );
  });

  it("artifactTooLargeDetails narrows an artifact_too_large payload to its fields", () => {
    const details = artifactTooLargeDetails({
      code: "artifact_too_large",
      message: {
        artifact_class: "materialized_notes",
        size_bytes: 19_063_321,
        ceiling_bytes: 8 * 1024 * 1024,
      },
    });
    expect(details).toEqual({
      artifactClass: "materialized_notes",
      sizeBytes: 19_063_321,
      ceilingBytes: 8 * 1024 * 1024,
    });
  });

  it("artifactTooLargeDetails returns null for any other error shape", () => {
    expect(
      artifactTooLargeDetails({
        code: "session_invalid",
        message: { reason: "not found" },
      }),
    ).toBeNull();
    expect(artifactTooLargeDetails(new Error("boom"))).toBeNull();
    expect(artifactTooLargeDetails("boom")).toBeNull();
  });

  it.each([
    ["no message", undefined],
    ["a null message", null],
    ["a string message", "too large"],
    ["a missing class", { size_bytes: 1, ceiling_bytes: 1 }],
    [
      "an unexpected class",
      { artifact_class: "../secret", size_bytes: 1, ceiling_bytes: 1 },
    ],
    [
      "a negative size",
      {
        artifact_class: "materialized_notes",
        size_bytes: -1,
        ceiling_bytes: 1,
      },
    ],
    [
      "an infinite size",
      {
        artifact_class: "materialized_notes",
        size_bytes: Number.POSITIVE_INFINITY,
        ceiling_bytes: 1,
      },
    ],
    [
      "a NaN ceiling",
      {
        artifact_class: "materialized_notes",
        size_bytes: 1,
        ceiling_bytes: Number.NaN,
      },
    ],
    [
      "a size sent as a string",
      {
        artifact_class: "materialized_notes",
        size_bytes: "1",
        ceiling_bytes: 1,
      },
    ],
  ])("artifactTooLargeDetails returns null, and never throws, for an artifact_too_large with %s", (_name, message) => {
    expect(() =>
      artifactTooLargeDetails({ code: "artifact_too_large", message }),
    ).not.toThrow();
    expect(
      artifactTooLargeDetails({ code: "artifact_too_large", message }),
    ).toBeNull();
  });

  it.each([
    "materialized_graph",
    "materialized_notes",
    "projection_events",
    "transcript_events",
    "diarization_events",
    "live_graph",
  ])("artifactTooLargeDetails accepts the %s class", (artifact_class) => {
    expect(
      artifactTooLargeDetails({
        code: "artifact_too_large",
        message: { artifact_class, size_bytes: 0, ceiling_bytes: 0 },
      }),
    ).toEqual({ artifactClass: artifact_class, sizeBytes: 0, ceilingBytes: 0 });
  });

  it("errorToMessage never throws on a refusal-shaped error with no message, and stays localized", () => {
    // The retained global artifact loaders pass whatever `invoke` rejected with.
    const text = errorToMessage({ code: "artifact_too_large" });
    expect(typeof text).toBe("string");
    expect(text.length).toBeGreaterThan(0);
    expect(() =>
      errorToMessage({ code: "artifact_too_large", message: null }),
    ).not.toThrow();
    expect(() =>
      errorToMessage({
        get code(): string {
          throw new Error("hostile getter");
        },
      }),
    ).not.toThrow();
    expect(() =>
      errorToMessage({
        toString() {
          throw new Error("hostile toString");
        },
      }),
    ).not.toThrow();
  });

  it.each([
    ["an absurd finite size", 1e300],
    ["a fractional size", 1.5],
    ["an unsafe integer", 2 ** 60],
  ])("artifactTooLargeDetails returns null for %s", (_name, size) => {
    expect(
      artifactTooLargeDetails({
        code: "artifact_too_large",
        message: {
          artifact_class: "materialized_notes",
          size_bytes: size,
          ceiling_bytes: 1,
        },
      }),
    ).toBeNull();
  });

  it("falls back to String(e) for legacy bare-string rejections", () => {
    // Older invoke surfaces or JS code may still reject with a plain
    // string. Must still produce a readable message.
    expect(errorToMessage("boom")).toBe("boom");
    expect(errorToMessage(new Error("kaboom"))).toBe("kaboom");
  });
});
