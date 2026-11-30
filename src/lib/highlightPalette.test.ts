/** @vitest-environment jsdom */

import { describe, expect, it } from "vitest";
// @ts-expect-error -- foliate-js has no TS declarations
import { Overlayer } from "../../public/foliate-js/overlayer.js";
import type { ReaderTheme } from "../components/ReaderSettings";
import {
  createAnnotationDrawCallback,
  DARK_HIGHLIGHT_COLOR_MAP,
  LIGHT_HIGHLIGHT_COLOR_MAP,
  resolveHighlightAppearance,
} from "./highlightPalette";

describe("highlight palette annotation drawing", () => {
  const sampleRange = {
    getClientRects: () => [{ left: 10, top: 20, width: 80, height: 18 }],
  } as unknown as Range;

  it("updates an existing annotation when switching Original -> Dark -> Original via Overlayer.redraw()", () => {
    let activeTheme: ReaderTheme = "original";
    const overlayer = new Overlayer();
    overlayer.add("cfi-1", sampleRange, createAnnotationDrawCallback("purple", () => activeTheme, false));

    const getGroup = () => overlayer.element.querySelector("g")!;
    expect(getGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.purple);
    expect(getGroup().getAttribute("opacity")).toBe("0.9");
    expect(getGroup().style.mixBlendMode).toBe("multiply");

    activeTheme = "dark";
    overlayer.redraw();
    expect(getGroup().getAttribute("fill")).toBe(DARK_HIGHLIGHT_COLOR_MAP.purple);
    expect(getGroup().getAttribute("opacity")).toBe("0.38");
    expect(getGroup().style.mixBlendMode).toBe("normal");

    activeTheme = "original";
    overlayer.redraw();
    expect(getGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.purple);
    expect(getGroup().getAttribute("opacity")).toBe("0.9");
    expect(getGroup().style.mixBlendMode).toBe("multiply");
  });

  it("switches PDF highlights between dark screen palette and light multiply palette based on isDarkPdfPage while leaving EPUB unchanged", () => {
    expect(resolveHighlightAppearance("yellow", "dark", true, true)).toEqual({
      fill: DARK_HIGHLIGHT_COLOR_MAP.yellow,
      opacity: "0.42",
      mixBlendMode: "screen",
    });
    expect(resolveHighlightAppearance("blue", "dark", true, true)).toEqual({
      fill: DARK_HIGHLIGHT_COLOR_MAP.blue,
      opacity: "0.42",
      mixBlendMode: "screen",
    });

    // Dark chrome with Adapt OFF (isDarkPdfPage=false) keeps light multiply palette
    expect(resolveHighlightAppearance("yellow", "dark", true, false)).toEqual({
      fill: LIGHT_HIGHLIGHT_COLOR_MAP.yellow,
      opacity: "0.7",
      mixBlendMode: "multiply",
    });
    expect(resolveHighlightAppearance("yellow", "paper", true, false)).toEqual({
      fill: LIGHT_HIGHLIGHT_COLOR_MAP.yellow,
      opacity: "0.7",
      mixBlendMode: "multiply",
    });

    // EPUB ignores isDarkPdfPage and preserves existing dark/light behavior
    expect(resolveHighlightAppearance("yellow", "dark", false, false)).toEqual({
      fill: DARK_HIGHLIGHT_COLOR_MAP.yellow,
      opacity: "0.38",
      mixBlendMode: "normal",
    });
    expect(resolveHighlightAppearance("yellow", "original", false, true)).toEqual({
      fill: LIGHT_HIGHLIGHT_COLOR_MAP.yellow,
      opacity: "0.9",
      mixBlendMode: "multiply",
    });

    let activeTheme: ReaderTheme = "original";
    let isDarkPdfPage = false;
    const overlayer = new Overlayer();
    overlayer.add(
      "cfi-pdf",
      sampleRange,
      createAnnotationDrawCallback("yellow", () => activeTheme, true, () => isDarkPdfPage),
    );

    activeTheme = "dark";
    isDarkPdfPage = true;
    overlayer.redraw();
    const getGroup = () => overlayer.element.querySelector("g")!;
    expect(getGroup().getAttribute("fill")).toBe(DARK_HIGHLIGHT_COLOR_MAP.yellow);
    expect(getGroup().getAttribute("opacity")).toBe("0.42");
    expect(getGroup().style.mixBlendMode).toBe("screen");

    isDarkPdfPage = false;
    overlayer.redraw();
    expect(getGroup().getAttribute("fill")).toBe(LIGHT_HIGHLIGHT_COLOR_MAP.yellow);
    expect(getGroup().getAttribute("opacity")).toBe("0.7");
    expect(getGroup().style.mixBlendMode).toBe("multiply");
  });
});
