/** @vitest-environment jsdom */

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import QuillLogo from "./QuillLogo";

const EXPECTED_T_PATH = "M 76.5 76 H 91.5 V 80 H 86.3 V 92 H 81.7 V 80 H 76.5 Z";

describe("QuillLogo", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    vi.unstubAllGlobals();
  });

  it("renders untouched original artwork in standard/dev/undefined variants", async () => {
    for (const variant of [undefined, "standard"] as const) {
      if (variant === undefined) {
        vi.unstubAllGlobals();
      } else {
        vi.stubGlobal("__QUILL_APP_VARIANT__", variant);
      }

      for (const size of [16, 18, 22, 28, 56, 68]) {
        await act(async () => {
          root.render(<QuillLogo size={size} />);
        });
        expect(container.querySelector("[data-sync-test-badge]")).toBeNull();
        expect(container.innerHTML).not.toContain("#FFC44D");
        expect(container.innerHTML).not.toContain(EXPECTED_T_PATH);
      }
    }
  });

  it("renders amber T badge at regular sizes and amber dot at tiny sizes in macos_sync_test variant", async () => {
    vi.stubGlobal("__QUILL_APP_VARIANT__", "macos_sync_test");

    for (const size of [24, 28, 56, 68]) {
      await act(async () => {
        root.render(<QuillLogo size={size} />);
      });
      const badge = container.querySelector('[data-sync-test-badge="t"]');
      expect(badge).not.toBeNull();
      const circles = Array.from(badge!.querySelectorAll("circle"));
      expect(circles).toHaveLength(2);
      expect(circles[0].getAttribute("cx")).toBe("84");
      expect(circles[0].getAttribute("cy")).toBe("84");
      expect(circles[0].getAttribute("r")).toBe("16");
      expect(circles[0].getAttribute("fill")).toBe("#2B1F62");
      expect(circles[1].getAttribute("r")).toBe("14");
      expect(circles[1].getAttribute("fill")).toBe("#FFC44D");
      const glyph = badge!.querySelector("path");
      expect(glyph?.getAttribute("d")).toBe(EXPECTED_T_PATH);
      expect(glyph?.getAttribute("fill")).toBe("#2B1F62");
    }

    for (const size of [16, 18, 22]) {
      await act(async () => {
        root.render(<QuillLogo size={size} />);
      });
      const badge = container.querySelector('[data-sync-test-badge="dot"]');
      expect(badge).not.toBeNull();
      expect(container.querySelector('[data-sync-test-badge="t"]')).toBeNull();
      const circles = Array.from(badge!.querySelectorAll("circle"));
      expect(circles).toHaveLength(2);
      expect(circles[0].getAttribute("cx")).toBe("84");
      expect(circles[0].getAttribute("cy")).toBe("84");
      expect(circles[0].getAttribute("r")).toBe("16");
      expect(circles[0].getAttribute("fill")).toBe("#2B1F62");
      expect(circles[1].getAttribute("r")).toBe("10");
      expect(circles[1].getAttribute("fill")).toBe("#FFC44D");
      expect(badge!.querySelector("path")).toBeNull();
    }
  });
});
