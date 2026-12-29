import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { APP_BUILD_IDENTITY } from "./buildIdentity";
import type { IcloudProbeOutcome } from "./core";

export const ICLOUD_PROBE_FLAG = "--probe-icloud-container";
export const ICLOUD_CONTAINER_ID = APP_BUILD_IDENTITY.icloudContainerId;

const ALLOWED_STATUSES = new Set([
  "resolved",
  "unavailable",
  "refused_in_dev",
  "refused_unbundled",
  "unsupported_platform",
  "timed_out",
  "probe_failed",
]);

export function makeProbeFailureOutcome(
  expectedContainerId: string = ICLOUD_CONTAINER_ID,
): IcloudProbeOutcome {
  return {
    status: "probe_failed",
    containerId: expectedContainerId,
    offMainThread: false,
  };
}

export const PROBE_FAILURE_OUTCOME: IcloudProbeOutcome = makeProbeFailureOutcome();

export function isIcloudProbeMode(argv: readonly string[]): boolean {
  return argv.slice(1).includes(ICLOUD_PROBE_FLAG);
}

export function sanitizeProbeOutcome(
  outcome: IcloudProbeOutcome,
  expectedContainerId: string = ICLOUD_CONTAINER_ID,
): IcloudProbeOutcome {
  if (outcome.containerId !== expectedContainerId) {
    return makeProbeFailureOutcome(expectedContainerId);
  }
  return {
    status: ALLOWED_STATUSES.has(outcome.status) ? outcome.status : "unavailable",
    containerId: expectedContainerId,
    offMainThread: Boolean(outcome.offMainThread),
  };
}

export function formatProbeOutcomeLine(
  outcome: IcloudProbeOutcome,
  expectedContainerId: string = ICLOUD_CONTAINER_ID,
): string {
  return `${JSON.stringify(sanitizeProbeOutcome(outcome, expectedContainerId))}\n`;
}

export function formatProbeFailureLine(
  expectedContainerId: string = ICLOUD_CONTAINER_ID,
): string {
  return formatProbeOutcomeLine(
    makeProbeFailureOutcome(expectedContainerId),
    expectedContainerId,
  );
}

export function probeOutcomeExitCode(
  outcome: IcloudProbeOutcome,
  expectedContainerId: string = ICLOUD_CONTAINER_ID,
): number {
  const status = sanitizeProbeOutcome(outcome, expectedContainerId).status;
  if (status === "resolved") return 0;
  if (status === "probe_failed") return 1;
  return 2;
}

export function writeProbeStdoutLine(line: string): void {
  fs.writeSync(process.stdout.fd, line);
}

export interface RunIcloudProbeDeps {
  isDev: boolean;
  probe: (isDev: boolean) => IcloudProbeOutcome;
  writeStdout: (line: string) => void;
  cleanup?: () => void;
  expectedContainerId?: string;
  preflight?: () => void;
}

export function runIcloudContainerProbe(deps: RunIcloudProbeDeps): number {
  const expectedContainerId = deps.expectedContainerId ?? ICLOUD_CONTAINER_ID;
  try {
    let bounded: IcloudProbeOutcome;
    try {
      deps.preflight?.();
      const rawOutcome = deps.probe(deps.isDev);
      bounded = sanitizeProbeOutcome(rawOutcome, expectedContainerId);
    } catch {
      bounded = makeProbeFailureOutcome(expectedContainerId);
    }
    deps.writeStdout(formatProbeOutcomeLine(bounded, expectedContainerId));
    return probeOutcomeExitCode(bounded, expectedContainerId);
  } finally {
    try {
      deps.cleanup?.();
    } catch {
      // Best-effort cleanup must never emit raw filesystem errors.
    }
  }
}

export interface ExecuteCliIcloudProbeDeps {
  isDev: boolean;
  disableHardwareAcceleration: () => void;
  setUserDataPath: (dir: string) => void;
  probe: (isDev: boolean) => IcloudProbeOutcome;
  exit: (code: number) => void;
  tmpRoot?: string;
  createTempDir?: (prefix: string) => string;
  removeTempDir?: (dir: string) => void;
  writeStdout?: (line: string) => void;
  expectedContainerId?: string;
  preflight?: () => void;
}

export function executeCliIcloudProbe(deps: ExecuteCliIcloudProbeDeps): number {
  const expectedContainerId = deps.expectedContainerId ?? ICLOUD_CONTAINER_ID;
  const writeStdout = deps.writeStdout ?? writeProbeStdoutLine;
  const createTempDir = deps.createTempDir ?? ((prefix: string) => fs.mkdtempSync(prefix));
  const removeTempDir =
    deps.removeTempDir ?? ((dir: string) => fs.rmSync(dir, { recursive: true, force: true }));

  let probeUserDataDir: string | null = null;
  const cleanupProbeDir = (): void => {
    if (!probeUserDataDir) return;
    const dir = probeUserDataDir;
    probeUserDataDir = null;
    try {
      removeTempDir(dir);
    } catch {
      // Best-effort cleanup must never emit raw filesystem errors.
    }
  };

  let exitCode = 1;
  try {
    deps.disableHardwareAcceleration();
    const tmpBase = deps.tmpRoot ?? os.tmpdir();
    probeUserDataDir = createTempDir(path.join(tmpBase, "quill-icloud-probe-"));
    deps.setUserDataPath(probeUserDataDir);
    exitCode = runIcloudContainerProbe({
      isDev: deps.isDev,
      probe: deps.probe,
      writeStdout,
      cleanup: cleanupProbeDir,
      expectedContainerId,
      preflight: deps.preflight,
    });
  } catch {
    cleanupProbeDir();
    try {
      writeStdout(formatProbeFailureLine(expectedContainerId));
    } catch {
      // Never leak raw I/O errors or skip process exit on broken stdout.
    }
    exitCode = 1;
  }

  deps.exit(exitCode);
  return exitCode;
}
