import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ICLOUD_CONTAINER_ID,
  ICLOUD_PROBE_FLAG,
  executeCliIcloudProbe,
  formatProbeFailureLine,
  formatProbeOutcomeLine,
  isIcloudProbeMode,
  probeOutcomeExitCode,
  runIcloudContainerProbe,
  sanitizeProbeOutcome,
} from "./icloudProbe";

const tempDirs: string[] = [];

function makeTempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "quill-probe-test-"));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    fs.rmSync(tempDirs.pop()!, { recursive: true, force: true });
  }
});

describe("icloudProbe", () => {
  it("detects --probe-icloud-container only in argv arguments (not argv[0] or normal launch)", () => {
    expect(isIcloudProbeMode(["/Applications/Quill.app/Contents/MacOS/Quill"])).toBe(false);
    expect(isIcloudProbeMode(["electron", "out/main/index.js"])).toBe(false);
    expect(
      isIcloudProbeMode([`/tmp/${ICLOUD_PROBE_FLAG}/Quill`, "book.epub", "--noSandbox"]),
    ).toBe(false);
    expect(
      isIcloudProbeMode(["/path/to/Quill", ICLOUD_PROBE_FLAG]),
    ).toBe(true);
    expect(
      isIcloudProbeMode(["electron", "out/main/index.js", ICLOUD_PROBE_FLAG]),
    ).toBe(true);
  });

  it("bounds and sanitizes outcomes so no extra fields, paths, or account details can leak", () => {
    const raw = {
      status: "resolved",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: true,
      extraPath: "/Users/secret",
      account: "user@example.com",
    } as unknown as Parameters<typeof formatProbeOutcomeLine>[0];

    const line = formatProbeOutcomeLine(raw);
    expect(line.endsWith("\n")).toBe(true);
    expect(line).not.toContain("/Users/");
    expect(line).not.toContain("Mobile Documents");
    expect(line).not.toContain("user@example.com");

    const parsed = JSON.parse(line) as Record<string, unknown>;
    expect(Object.keys(parsed).sort()).toEqual(["containerId", "offMainThread", "status"]);
    expect(parsed).toEqual({
      status: "resolved",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: true,
    });
  });

  it("fails closed with probe_failed and zero leaks when reported containerId mismatches expected", () => {
    const leaked = {
      status: "resolved",
      containerId: "/Users/secret/Library/Mobile Documents/iCloud~com~wycstudios~quill",
      offMainThread: true,
      account: "user@example.com",
    } as unknown as Parameters<typeof formatProbeOutcomeLine>[0];

    const line = formatProbeOutcomeLine(leaked);
    expect(line).not.toContain("/Users/");
    expect(line).not.toContain("Mobile Documents");
    expect(line).not.toContain("user@example.com");
    expect(JSON.parse(line)).toEqual({
      status: "probe_failed",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: false,
    });
    expect(probeOutcomeExitCode(leaked)).toBe(1);

    // Sync-test build must refuse production container reported by a mismatched native addon.
    const testContainer = "iCloud.com.wycstudios.quill.test";
    const prodInTest = {
      status: "resolved",
      containerId: "iCloud.com.wycstudios.quill",
      offMainThread: true,
    };
    expect(sanitizeProbeOutcome(prodInTest, testContainer)).toEqual({
      status: "probe_failed",
      containerId: testContainer,
      offMainThread: false,
    });
    expect(probeOutcomeExitCode(prodInTest, testContainer)).toBe(1);

    // Matching sync-test container passes cleanly.
    const validTest = {
      status: "resolved",
      containerId: testContainer,
      offMainThread: true,
    };
    expect(sanitizeProbeOutcome(validTest, testContainer)).toEqual(validTest);
    expect(probeOutcomeExitCode(validTest, testContainer)).toBe(0);
  });

  it("coerces unknown statuses to unavailable when containerId matches", () => {
    expect(
      sanitizeProbeOutcome({
        status: "unexpected_error_with_/Users/path",
        containerId: ICLOUD_CONTAINER_ID,
        offMainThread: false,
      }),
    ).toEqual({
      status: "unavailable",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: false,
    });
  });

  it("returns exit code 0 when resolved, 1 on probe_failed, and 2 for refused/unavailable states", () => {
    expect(
      probeOutcomeExitCode({
        status: "resolved",
        containerId: ICLOUD_CONTAINER_ID,
        offMainThread: true,
      }),
    ).toBe(0);
    expect(
      probeOutcomeExitCode({
        status: "probe_failed",
        containerId: ICLOUD_CONTAINER_ID,
        offMainThread: false,
      }),
    ).toBe(1);
    for (const status of [
      "unavailable",
      "refused_in_dev",
      "refused_unbundled",
      "unsupported_platform",
      "timed_out",
    ]) {
      expect(
        probeOutcomeExitCode({
          status,
          containerId: ICLOUD_CONTAINER_ID,
          offMainThread: true,
        }),
      ).toBe(2);
    }
  });

  it("runs probe, writes bounded JSON line, and invokes cleanup", () => {
    const stdout: string[] = [];
    const cleanup = vi.fn();
    const probe = vi.fn().mockReturnValue({
      status: "refused_in_dev",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: true,
    });

    const code = runIcloudContainerProbe({
      isDev: true,
      probe,
      writeStdout: (line) => stdout.push(line),
      cleanup,
    });

    expect(probe).toHaveBeenCalledWith(true);
    expect(code).toBe(2);
    expect(stdout).toHaveLength(1);
    expect(JSON.parse(stdout[0])).toEqual({
      status: "refused_in_dev",
      containerId: ICLOUD_CONTAINER_ID,
      offMainThread: true,
    });
    expect(cleanup).toHaveBeenCalledTimes(1);
  });

  it("converts throwing probes with path-bearing errors into bounded probe_failed output without leaking to stdout or stderr", () => {
    const stdout: string[] = [];
    const stderrSpy = vi.spyOn(process.stderr, "write").mockReturnValue(true);
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const secretPath = "/Users/secret-account/Library/Application Support/Quill/index.node";

    try {
      const cleanup = vi.fn(() => {
        throw new Error(`EACCES removing ${secretPath}`);
      });
      const code = runIcloudContainerProbe({
        isDev: false,
        probe: () => {
          throw new Error(`Unable to locate addon at ${secretPath} for user@example.com`);
        },
        writeStdout: (line) => stdout.push(line),
        cleanup,
      });

      expect(code).toBe(1);
      expect(cleanup).toHaveBeenCalledTimes(1);
      expect(stdout).toEqual([formatProbeFailureLine()]);
      expect(stdout[0]).not.toContain("/Users/");
      expect(stdout[0]).not.toContain("secret-account");
      expect(stdout[0]).not.toContain("user@example.com");
      expect(JSON.parse(stdout[0])).toEqual({
        status: "probe_failed",
        containerId: ICLOUD_CONTAINER_ID,
        offMainThread: false,
      });
      expect(stderrSpy).not.toHaveBeenCalled();
      expect(consoleErrorSpy).not.toHaveBeenCalled();
    } finally {
      stderrSpy.mockRestore();
      consoleErrorSpy.mockRestore();
    }
  });

  it("exercises all simulated outcomes end-to-end without leaving scratch dirs or library files", () => {
    const cases: Array<{ status: string; isDev: boolean; expectedExit: number }> = [
      { status: "resolved", isDev: false, expectedExit: 0 },
      { status: "unavailable", isDev: false, expectedExit: 2 },
      { status: "timed_out", isDev: false, expectedExit: 2 },
      { status: "refused_unbundled", isDev: false, expectedExit: 2 },
      { status: "unsupported_platform", isDev: false, expectedExit: 2 },
      { status: "refused_in_dev", isDev: true, expectedExit: 2 },
    ];

    for (const c of cases) {
      const tmpRoot = makeTempDir();
      const stdout: string[] = [];
      const disableGpu = vi.fn();
      const setUserDataPath = vi.fn();
      const exit = vi.fn();

      const code = executeCliIcloudProbe({
        isDev: c.isDev,
        tmpRoot,
        disableHardwareAcceleration: disableGpu,
        setUserDataPath,
        probe: (isDev) => {
          expect(isDev).toBe(c.isDev);
          return {
            status: c.status,
            containerId: ICLOUD_CONTAINER_ID,
            offMainThread: true,
          };
        },
        writeStdout: (line) => stdout.push(line),
        exit,
      });

      expect(code).toBe(c.expectedExit);
      expect(disableGpu).toHaveBeenCalledTimes(1);
      expect(setUserDataPath).toHaveBeenCalledTimes(1);
      const assignedDir = setUserDataPath.mock.calls[0][0] as string;
      expect(path.dirname(assignedDir)).toBe(tmpRoot);
      expect(path.basename(assignedDir)).toMatch(/^quill-icloud-probe-/);
      expect(exit).toHaveBeenCalledWith(c.expectedExit);
      expect(stdout).toHaveLength(1);
      expect(JSON.parse(stdout[0])).toEqual({
        status: c.status,
        containerId: ICLOUD_CONTAINER_ID,
        offMainThread: true,
      });
      // Temp scratch dir is deleted and no library files were created.
      expect(fs.readdirSync(tmpRoot)).toEqual([]);
    }
  });

  it("handles setup failures cleanly with bounded output, temp cleanup, and zero private leakage", () => {
    const tmpRoot = makeTempDir();
    const stdout: string[] = [];
    const stderrSpy = vi.spyOn(process.stderr, "write").mockReturnValue(true);
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const exit = vi.fn();
    const probe = vi.fn();

    try {
      const code = executeCliIcloudProbe({
        isDev: false,
        tmpRoot,
        disableHardwareAcceleration: () => {},
        setUserDataPath: () => {
          throw new Error("EACCES /Users/secret-account/Library/Application Support/Quill user@example.com");
        },
        probe,
        writeStdout: (line) => stdout.push(line),
        exit,
      });

      expect(code).toBe(1);
      expect(exit).toHaveBeenCalledWith(1);
      expect(probe).not.toHaveBeenCalled();
      expect(stdout).toEqual([formatProbeFailureLine()]);
      expect(stdout[0]).not.toContain("/Users/");
      expect(stdout[0]).not.toContain("secret-account");
      expect(stdout[0]).not.toContain("user@example.com");
      expect(stderrSpy).not.toHaveBeenCalled();
      expect(consoleErrorSpy).not.toHaveBeenCalled();
      expect(fs.readdirSync(tmpRoot)).toEqual([]);
    } finally {
      stderrSpy.mockRestore();
      consoleErrorSpy.mockRestore();
    }
  });

  it("writes through the default fs.writeSync writer and cleans up and exits 1 when stdout writes fail", () => {
    const tmpRoot = makeTempDir();
    const stderrSpy = vi.spyOn(process.stderr, "write").mockReturnValue(true);
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const written: string[] = [];
    const writeSyncSpy = vi.spyOn(fs, "writeSync").mockImplementation((fd, data) => {
      expect(fd).toBe(process.stdout.fd);
      written.push(String(data));
      return Buffer.byteLength(String(data));
    });
    const okExit = vi.fn();

    try {
      const okCode = executeCliIcloudProbe({
        isDev: false,
        tmpRoot,
        disableHardwareAcceleration: () => {},
        setUserDataPath: () => {},
        probe: () => ({
          status: "resolved",
          containerId: ICLOUD_CONTAINER_ID,
          offMainThread: true,
        }),
        exit: okExit,
      });

      expect(okCode).toBe(0);
      expect(okExit).toHaveBeenCalledWith(0);
      expect(written).toEqual([
        formatProbeOutcomeLine({
          status: "resolved",
          containerId: ICLOUD_CONTAINER_ID,
          offMainThread: true,
        }),
      ]);
      expect(fs.readdirSync(tmpRoot)).toEqual([]);

      writeSyncSpy.mockImplementation(() => {
        throw new Error("EPIPE /Users/secret-account/stdout");
      });
      const failExit = vi.fn();
      const failCode = executeCliIcloudProbe({
        isDev: false,
        tmpRoot,
        disableHardwareAcceleration: () => {},
        setUserDataPath: () => {},
        probe: () => ({
          status: "resolved",
          containerId: ICLOUD_CONTAINER_ID,
          offMainThread: true,
        }),
        exit: failExit,
      });

      expect(failCode).toBe(1);
      expect(failExit).toHaveBeenCalledWith(1);
      expect(stderrSpy).not.toHaveBeenCalled();
      expect(consoleErrorSpy).not.toHaveBeenCalled();
      expect(fs.readdirSync(tmpRoot)).toEqual([]);
    } finally {
      writeSyncSpy.mockRestore();
      stderrSpy.mockRestore();
      consoleErrorSpy.mockRestore();
    }
  });

  it("invokes the probe in electron/main/index.ts only inside the opt-in CLI branch", () => {
    const mainIndex = fs.readFileSync(path.resolve(__dirname, "index.ts"), "utf8");
    const probeStartMarker = "if (icloudProbeMode) {";
    const splitMarker = "} else {";
    const probeStartIdx = mainIndex.indexOf(probeStartMarker);
    const splitIdx = mainIndex.indexOf(splitMarker, probeStartIdx);
    expect(probeStartIdx).toBeGreaterThan(0);
    expect(splitIdx).toBeGreaterThan(probeStartIdx);

    const probeBranch = mainIndex.slice(probeStartIdx, splitIdx);
    const normalStartupBranch = mainIndex.slice(splitIdx + splitMarker.length);

    expect(probeBranch).toContain("executeCliIcloudProbe");
    expect(probeBranch).not.toContain("bootQuillCore");
    expect(probeBranch).not.toContain("createMainWindow");

    expect(normalStartupBranch).not.toContain("executeCliIcloudProbe");
    expect(normalStartupBranch).not.toContain("probeIcloudContainer");
    expect(normalStartupBranch).not.toContain("ICLOUD_PROBE_FLAG");
  });

  it("fails closed with probe_failed and cleans up scratch dir when preflight rejects a mismatch", () => {
    const tmpRoot = makeTempDir();
    const stdout: string[] = [];
    const probe = vi.fn();
    const exit = vi.fn();
    const testContainer = "iCloud.com.wycstudios.quill.test";

    const code = executeCliIcloudProbe({
      isDev: false,
      tmpRoot,
      expectedContainerId: testContainer,
      preflight: () => {
        throw new Error("Native addon build variant mismatch /Users/secret");
      },
      disableHardwareAcceleration: () => {},
      setUserDataPath: () => {},
      probe,
      writeStdout: (line) => stdout.push(line),
      exit,
    });

    expect(code).toBe(1);
    expect(exit).toHaveBeenCalledWith(1);
    expect(probe).not.toHaveBeenCalled();
    expect(stdout).toEqual([formatProbeFailureLine(testContainer)]);
    expect(stdout[0]).not.toContain("/Users/");
    expect(fs.readdirSync(tmpRoot)).toEqual([]);
  });
});
