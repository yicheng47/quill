import os from "node:os";
import path from "node:path";
import fs from "node:fs";
import { app, nativeImage, powerMonitor, protocol } from "electron";
import {
  APP_BUILD_IDENTITY,
  COMPILED_MAIN_BUNDLE_MARKER,
  readMacBundleIdentifierFromExecPath,
  resolveChromiumUserDataDirName,
  validateNightlyIcloudHostEnvironment,
  validateSyncTestHostEnvironment,
} from "./buildIdentity";
import {
  bindHostResumeLifecycle,
  bootQuillCore,
  findRepoRoot,
  getLogDir,
  getNativeBuildIdentity,
  probeIcloudContainerSync,
  verifySignedHostBundle,
  type QuillCoreInstance,
} from "./core";
import { executeCliIcloudProbe, isIcloudProbeMode } from "./icloudProbe";
import { registerIpcHandlers, readInitialAppearance } from "./ipc";
import { installAppMenu } from "./menu";
import { refreshMacBundleIconIfVersionChanged } from "./macIconRefresh";
import { registerProtocols } from "./protocols";
import { createElectronUpdaterService } from "./updater";
import {
  broadcastEvent,
  createMainWindow,
  focusManagedWindow,
  markQuitting,
  sendEventToWindow,
  setDefaultWindowIcon,
} from "./windows";

const isDev = !app.isPackaged;
const icloudProbeMode = isIcloudProbeMode(process.argv);

function assertRuntimeStartupIsolation(): void {
  if (!COMPILED_MAIN_BUNDLE_MARKER.includes(`variant=${APP_BUILD_IDENTITY.variant};`)) {
    throw new Error("Compiled main bundle identity marker mismatch");
  }
  // Always verifies compiled-in Electron identity matches quill-node native identity.
  getNativeBuildIdentity();
  if (APP_BUILD_IDENTITY.isNightlyIcloud) {
    validateNightlyIcloudHostEnvironment({
      identity: APP_BUILD_IDENTITY,
      isPackaged: app.isPackaged,
      platform: process.platform,
      appName: app.getName(),
      bundleIdentifier: readMacBundleIdentifierFromExecPath(process.execPath),
    });
    return;
  }
  if (!APP_BUILD_IDENTITY.isSyncTestApp) {
    return;
  }
  validateSyncTestHostEnvironment({
    identity: APP_BUILD_IDENTITY,
    isPackaged: app.isPackaged,
    platform: process.platform,
    appName: app.getName(),
    bundleIdentifier: readMacBundleIdentifierFromExecPath(process.execPath),
    appDataBaseDir: app.getPath("appData"),
    logDir: getLogDir(isDev),
    homeEnv: process.env.HOME,
    cfFixedUserHomeEnv: process.env.CFFIXED_USER_HOME,
    realAccountHomeDir: os.userInfo().homedir,
    signedHostVerification: verifySignedHostBundle(isDev),
  });
}

if (icloudProbeMode) {
  // Run the opt-in probe before Electron enters the main message loop / ready
  // phase so Chromium never boots PrefService (Local State) or GPUCache and
  // app.exit exits immediately after cleanup without recreating scratch dirs.
  executeCliIcloudProbe({
    isDev,
    expectedContainerId: APP_BUILD_IDENTITY.icloudContainerId,
    preflight: () => {
      getNativeBuildIdentity();
      if ((APP_BUILD_IDENTITY.isSyncTestApp || APP_BUILD_IDENTITY.isNightlyIcloud) && !isDev) {
        assertRuntimeStartupIsolation();
      }
    },
    disableHardwareAcceleration: () => app.disableHardwareAcceleration(),
    setUserDataPath: (dir) => app.setPath("userData", dir),
    probe: probeIcloudContainerSync,
    exit: (code) => app.exit(code),
  });
} else {
  // Fail closed on mismatched build components, paths, bundle identity,
  // provisioning profile, or entitlements BEFORE setting userData, taking a
  // single-instance lock, creating logs, or touching any library.
  let startupAllowed = false;
  try {
    assertRuntimeStartupIsolation();
    startupAllowed = true;
  } catch (err) {
    const msg = err instanceof Error ? err.message : "startup isolation check failed";
    console.error("Quill startup isolation check failed:", msg);
    app.exit(1);
  }

  if (startupAllowed) {
  // Keep Chromium's cache/localStorage outside `com.wycstudios.quill(-dev|.test)` so
  // the core data directory remains exclusively Quill's DB, secrets, and blobs.
  app.setPath(
    "userData",
    path.join(
      app.getPath("appData"),
      resolveChromiumUserDataDirName(APP_BUILD_IDENTITY, isDev),
    ),
  );

  protocol.registerSchemesAsPrivileged([
    {
      scheme: "quill-app",
      privileges: {
        standard: true,
        secure: true,
        supportFetchAPI: true,
        corsEnabled: true,
        stream: true,
      },
    },
    {
      scheme: "quill-file",
      privileges: {
        standard: true,
        secure: true,
        supportFetchAPI: true,
        corsEnabled: true,
        stream: true,
      },
    },
  ]);

  const extractBookPaths = (argv: string[]): string[] => {
    if (APP_BUILD_IDENTITY.isSyncTestApp) {
      return [];
    }
    return argv.filter((arg) => {
      if (arg.startsWith("-")) return false;
      const lower = arg.toLowerCase();
      return (
        (lower.endsWith(".epub") || lower.endsWith(".pdf")) && fs.existsSync(arg)
      );
    });
  };

  const pendingOpenFiles: string[] = extractBookPaths(process.argv.slice(1));
  let mainWindowReady = false;
  let core: QuillCoreInstance | null = null;
  let unbindHostResume: (() => void) | null = null;

  const dispatchFileOpen = (paths: string[]): void => {
    if (APP_BUILD_IDENTITY.isSyncTestApp || paths.length === 0) return;
    if (mainWindowReady) {
      focusManagedWindow("main");
      broadcastEvent("file-open", paths);
    } else {
      pendingOpenFiles.push(...paths);
    }
  };

  const gotSingleInstanceLock = app.requestSingleInstanceLock();
  if (!gotSingleInstanceLock) {
    app.quit();
  } else {
    app.on("open-file", (event, filePath) => {
      event.preventDefault();
      if (APP_BUILD_IDENTITY.isSyncTestApp) return;
      const paths = extractBookPaths([filePath]);
      dispatchFileOpen(paths);
    });

    app.on("second-instance", async (_event, argv) => {
      if (core && !focusManagedWindow("main")) {
        createMainWindow(await readInitialAppearance(core));
      }
      if (!APP_BUILD_IDENTITY.isSyncTestApp) {
        dispatchFileOpen(extractBookPaths(argv.slice(1)));
      }
    });

    app.on("before-quit", () => {
      markQuitting();
    });

    app.on("will-quit", () => {
      unbindHostResume?.();
      unbindHostResume = null;
      core?.shutdown();
    });

    app.on("activate", async () => {
      if (!core) return;
      if (!focusManagedWindow("main")) {
        createMainWindow(await readInitialAppearance(core));
      }
    });

    app.on("window-all-closed", () => {
      if (process.platform !== "darwin") {
        app.quit();
      }
    });

    void app
      .whenReady()
      .then(async () => {
        app.setAppLogsPath(getLogDir(isDev));

        if (isDev) {
          const repoRoot = findRepoRoot([__dirname, process.cwd(), app.getAppPath()]);
          const devIconPath = path.join(repoRoot, "build/icons/icon.png");
          if (fs.existsSync(devIconPath)) {
            if (process.platform === "darwin") {
              app.dock?.setIcon(nativeImage.createFromPath(devIconPath));
            } else {
              setDefaultWindowIcon(devIconPath);
            }
          }
        }

        core = await bootQuillCore({
          emitAll: (event, payload) => broadcastEvent(event, payload),
          emitTo: (windowLabel, event, payload) =>
            sendEventToWindow(windowLabel, event, payload),
        });
        unbindHostResume = bindHostResumeLifecycle(powerMonitor, () => core);

        if (!APP_BUILD_IDENTITY.isSyncTestApp) {
          const liveCore = core;
          void refreshMacBundleIconIfVersionChanged({
            isPackaged: app.isPackaged,
            platform: process.platform,
            currentVersion: app.getVersion(),
            execPath: process.execPath,
            dispatch: (cmd, argsJson) => liveCore.dispatch(cmd, argsJson),
            setDockIconFromPath: (icnsPath) => {
              const icon = nativeImage.createFromPath(icnsPath);
              if (!icon.isEmpty()) {
                app.dock?.setIcon(icon);
              }
            },
          });
        }

        const updater = createElectronUpdaterService({
          isPackaged: () => app.isPackaged,
          getVersion: () => app.getVersion(),
          markQuitting,
          disabled: APP_BUILD_IDENTITY.isSyncTestApp,
        });

        registerProtocols(core, path.join(__dirname, "../renderer"));
        registerIpcHandlers(
          core,
          () => {
            mainWindowReady = true;
            if (!APP_BUILD_IDENTITY.isSyncTestApp && pendingOpenFiles.length > 0) {
              const batch = pendingOpenFiles.splice(0, pendingOpenFiles.length);
              broadcastEvent("file-open", batch);
            }
          },
          updater,
        );
        installAppMenu(core, () => readInitialAppearance(core!), {
          disableUpdates: APP_BUILD_IDENTITY.isSyncTestApp,
        });

        const initialAppearance = await readInitialAppearance(core);
        createMainWindow(initialAppearance);
      })
      .catch((err) => {
        console.error("Failed to boot Quill:", err);
        app.exit(1);
      });
  }
  }
}
