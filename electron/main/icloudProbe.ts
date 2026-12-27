import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import type { IcloudProbeOutcome } from "./core";

export const ICLOUD_PROBE_FLAG = "--probe-icloud-container";
export const ICLOUD_CONTAINER_ID = "iCloud.com.wycstudios.quill";

const ALLOWED_STATUSES = new Set([
  "resolved",
  "unavailable",
  "refused_in_dev",
  "refused_unbundled",
  "unsupported_platform",
  "timed_out",
  "probe_failed",
]);

export const PROBE_FAILURE_OUTCOME: IcloudProbeOutcome = {
  status: "probe_failed",
  containerId: ICLOUD_CONTAINER_ID,
  offMainThread: false,
};

export function isIcloudProbeMode(argv: readonly string[]): boolean {
  return argv.slice(1).includes(ICLOUD_PROBE_FLAG);
}

export function sanitizeProbeOutcome(outcome: IcloudProbeOutcome): IcloudProbeOutcome {
  return {
    status: ALLOWED_STATUSES.has(outcome.status) ? outcome.status : "unavailable",
    containerId: ICLOUD_CONTAINER_ID,
    offMainThread: Boolean(outcome.offMainThread),
  };
}

export function formatProbeOutcomeLine(outcome: IcloudProbeOutcome): string {
  return `${JSON.stringify(sanitizeProbeOutcome(outcome))}\n`;
}

export function formatProbeFailureLine(): string {
  return formatProbeOutcomeLine(PROBE_FAILURE_OUTCOME);
}

export function probeOutcomeExitCode(outcome: IcloudProbeOutcome): number {
  const status = sanitizeProbeOutcome(outcome).status;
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
}

export function runIcloudContainerProbe(deps: RunIcloudProbeDeps): number {
  try {
    let bounded: IcloudProbeOutcome;
    try {
      const rawOutcome = deps.probe(deps.isDev);
      bounded = sanitizeProbeOutcome(rawOutcome);
    } catch {
      bounded = PROBE_FAILURE_OUTCOME;
    }
    deps.writeStdout(formatProbeOutcomeLine(bounded));
    return probeOutcomeExitCode(bounded);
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
}

export function executeCliIcloudProbe(deps: ExecuteCliIcloudProbeDeps): number {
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
    });
  } catch {
    cleanupProbeDir();
    try {
      writeStdout(formatProbeFailureLine());
    } catch {
      // Never leak raw I/O errors or skip process exit on broken stdout.
    }
    exitCode = 1;
  }

  deps.exit(exitCode);
  return exitCode;
}
