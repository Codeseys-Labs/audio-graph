/**
 * Portable desktop shell E2E (seed audio-graph-f9e0, Wave 3).
 *
 * Drives the REAL compiled Tauri binary via `@wdio/tauri-service`'s embedded
 * WebDriver provider — no jsdom, no external `tauri-driver`/`webkit2gtk-driver`
 * process. The provider needs `tauri-plugin-wdio` + `tauri-plugin-wdio-webdriver`
 * registered inside the binary, which only happens when the app was built with
 * the `wdio-e2e` Cargo feature (see `src-tauri/Cargo.toml` and `src-tauri/src/lib.rs`)
 * and the `src-tauri/tauri.e2e.conf.json` capability overlay.
 *
 * `tauri-shell-e2e.yml` builds that exact artifact once per OS and passes its
 * path via `APP_BINARY_PATH`. Locally, running `bun run tauri build --no-bundle
 * --no-default-features --features cloud,wdio-e2e --config
 * src-tauri/tauri.e2e.conf.json` (with `VITE_WDIO_E2E=1` at frontend-build
 * time) produces the same binary at the fallback path below, so `bun run
 * test:e2e` works without any env wiring.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { TauriCapabilities } from "@wdio/tauri-service";
import { realDataFingerprint } from "./dataRoot.js";

const appBinaryPath =
  process.env.APP_BINARY_PATH ?? "../src-tauri/target/release/audio-graph";

// Allocate while loading the config. WDIO can log a failed onPrepare hook
// and continue launching the binary. The service must always pass a safe root.
const profile = mkdtempSync(join(tmpdir(), "audiograph-wdio-"));
process.once("exit", () => {
  // The service stops the app before this hook, but WebView2 children can
  // briefly hold files open. Exit hooks must finish synchronously.
  const deadline = Date.now() + 30_000;
  const sleeper = new Int32Array(new SharedArrayBuffer(4));
  for (;;) {
    try {
      rmSync(profile, { recursive: true, force: true });
      return;
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (
        process.platform !== "win32" ||
        !["EPERM", "EBUSY", "ENOTEMPTY"].includes(code ?? "") ||
        Date.now() >= deadline
      )
        throw error;
      Atomics.wait(sleeper, 0, 0, 100);
    }
  }
});

// `WebdriverIO.Capabilities` (the globally-merged interface) only picks up
// `'wdio:tauriServiceOptions'`, not `'tauri:options'` — that field lives on
// the separately-exported `TauriCapabilities` type, so this needs its own
// explicit annotation rather than an inline literal in `config.capabilities`.
const tauriCapabilities: TauriCapabilities = {
  browserName: "tauri",
  "tauri:options": { application: appBinaryPath },
  // The app's stderr is the only diagnostic when the binary dies before the
  // embedded WebDriver is ready (run 32393747559 exited 101 with nothing to
  // read); the service surfaces it in its own error output and log capture.
  "wdio:tauriServiceOptions": { captureBackendLogs: true },
};

export const config: WebdriverIO.Config = {
  runner: "local",
  // WDIO calls this launcher hook before the Tauri service starts the binary.
  onPrepare() {
    process.env.AUDIOGRAPH_PROFILE_DIR = profile;
    // WebView2 gives an inherited folder precedence over Tauri's builder.
    delete process.env.WEBVIEW2_USER_DATA_FOLDER;
    // This suite never reads the install's settings or saved keys.
    delete process.env.AUDIOGRAPH_E2E_READ_INSTALL;
    process.env.AUDIOGRAPH_E2E_HOME_DIGEST = realDataFingerprint();
  },
  // Resolved relative to THIS config file's own directory (`e2e/`), not the
  // process cwd -- @wdio/config's ConfigParser sets `rootDir =
  // path.dirname(configFilePath)` and globs specs with that as `cwd`. A
  // leading `./e2e/...` here would glob `e2e/e2e/specs/**`, match nothing,
  // and make the whole suite exit 1 with zero tests run.
  specs: ["./specs/**/*.e2e.ts"],
  maxInstances: 1,

  services: [
    [
      "@wdio/tauri-service",
      {
        appBinaryPath,
        env: { AUDIOGRAPH_PROFILE_DIR: profile },
        // Explicit rather than relying on auto-detection (which only
        // defaults to 'embedded' on macOS / when TAURI_WEBDRIVER_PORT is
        // set) — a future @wdio/tauri-service major bump must not silently
        // change which provider Linux/Windows resolve to.
        driverProvider: "embedded",
        // The embedded provider's own default is already 60s; stated
        // explicitly for the same reason.
        startTimeout: 60000,
        captureBackendLogs: true,
        captureFrontendLogs: true,
        backendLogLevel: "warn",
        frontendLogLevel: "warn",
        clearMocks: true,
        // Only honoured by the service's STANDALONE `init()` entry point,
        // never by the WDIO testrunner path (this config). Kept for anyone
        // who runs the service standalone; `outputDir` below is what
        // actually controls the log directory under `wdio run`/`bun run
        // test:e2e` -- @wdio/tauri-service's launcher does
        // `_config.outputDir || join(process.cwd(), 'logs')`, ignoring this
        // field entirely.
        logDir: "./e2e/logs",
      },
    ],
  ],

  capabilities: [tauriCapabilities],

  framework: "mocha",
  reporters: ["spec"],
  mochaOpts: {
    ui: "bdd",
    timeout: 60000,
  },

  // Backend + frontend log capture (captureBackendLogs/captureFrontendLogs
  // above) writes here via @wdio/tauri-service's launcher, which reads
  // `outputDir` from the WDIO config, NOT `serviceOptions.logDir`. Without
  // this, logs silently land in `<cwd>/logs` and both the secret-shape scan
  // in shell.e2e.ts and the workflow's `e2e/logs/**` artifact upload see an
  // empty directory.
  outputDir: "./e2e/logs",

  logLevel: "warn",
  bail: 0,
  waitforTimeout: 10000,
  connectionRetryTimeout: 90000,
  connectionRetryCount: 3,
};
