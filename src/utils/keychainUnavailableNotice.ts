import type { RuntimeDiagnostic } from "../generated/runtimeDiagnostic";
import i18n from "../i18n";
import { useAudioGraphStore } from "../store";
import { runtimeDiagnosticPresentation } from "./runtimeDiagnostic";

const NOTICE_ID = "keychain-unavailable";

/** Whether the keychain-unavailable notice is on screen. */
export function keychainUnavailableNoticeShown(): boolean {
  return useAudioGraphStore
    .getState()
    .notifications.some((notification) => notification.id === NOTICE_ID);
}

/**
 * Show the sticky notice while file-fallback mode reads the file because the
 * keychain is unavailable (the keys may still be in the keychain, so an empty
 * file is not a first run), and clear it once a presence read stops
 * reporting that. An unchanged notice stays as it is, so a refresh does not
 * announce it again.
 */
export function syncKeychainUnavailableNotice(
  keychainUnavailable: RuntimeDiagnostic | null,
): void {
  const store = useAudioGraphStore.getState();
  if (!keychainUnavailable) {
    store.dismissNotification(NOTICE_ID);
    return;
  }
  const message = i18n.t("onboarding.keychainUnavailable", {
    reason: i18n.t(
      runtimeDiagnosticPresentation(keychainUnavailable).translationKey,
    ),
  });
  const shown = store.notifications.find(({ id }) => id === NOTICE_ID);
  if (shown?.message === message) return;
  store.dismissNotification(NOTICE_ID);
  store.notify({ id: NOTICE_ID, sticky: true, severity: "warning", message });
}
