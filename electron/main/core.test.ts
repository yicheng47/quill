import { describe, expect, it, vi } from "vitest";
import { bindHostResumeLifecycle, type HostResumeMonitor } from "./core";

describe("bindHostResumeLifecycle", () => {
  it("forwards resume events to QuillCore, handles null or errors safely, and unbinds cleanly", () => {
    const listeners: Array<() => void> = [];
    const monitor: HostResumeMonitor = {
      on: vi.fn((event, listener) => {
        if (event === "resume") {
          listeners.push(listener);
        }
      }),
      removeListener: vi.fn((event, listener) => {
        if (event === "resume") {
          const idx = listeners.indexOf(listener);
          if (idx >= 0) listeners.splice(idx, 1);
        }
      }),
    };

    const notifyHostResume = vi.fn();
    let activeCore: { notifyHostResume(): void } | null = null;

    const unbind = bindHostResumeLifecycle(monitor, () => activeCore);
    expect(monitor.on).toHaveBeenCalledTimes(1);
    expect(listeners).toHaveLength(1);

    // Before core is booted (null), resume is a safe no-op.
    listeners[0]();
    expect(notifyHostResume).not.toHaveBeenCalled();

    // Once core is active, resume forwards to notifyHostResume.
    activeCore = { notifyHostResume };
    listeners[0]();
    listeners[0]();
    expect(notifyHostResume).toHaveBeenCalledTimes(2);

    // Best-effort lifecycle notification must never throw if core throws.
    activeCore = {
      notifyHostResume: () => {
        throw new Error("simulated bridge error");
      },
    };
    expect(() => listeners[0]()).not.toThrow();

    // Unbinding removes the listener on will-quit.
    unbind();
    expect(monitor.removeListener).toHaveBeenCalledTimes(1);
    expect(listeners).toHaveLength(0);
  });
});
