/** @vitest-environment jsdom */

import { describe, expect, it } from "vitest";
import { findTextLayerMatchRange } from "./pdfTextMatch";

function makeTextLayer(html: string): HTMLDivElement {
  const div = document.createElement("div");
  div.className = "textLayer";
  div.innerHTML = html;
  return div;
}

describe("findTextLayerMatchRange", () => {
  it("matches text spanning multiple textLayer spans and normalizes whitespace", () => {
    const layer = makeTextLayer(
      `<span>We the People</span><span>of the United</span><span>States, in Order</span><div class="endOfContent"></div>`,
    );

    const range = findTextLayerMatchRange(layer, "People of the   United States");
    expect(range).not.toBeNull();
    expect(range!.toString()).toBe("Peopleof the UnitedStates");
    expect(range!.startContainer.textContent).toBe("We the People");
    expect(range!.endContainer.textContent).toBe("States, in Order");
  });

  it("handles case differences, soft hyphens, ligatures, and hyphenated line breaks", () => {
    const layer = makeTextLayer(
      `<span>The \uFB01rst con\u00ADsti-</span><span>tution was drafted</span>`,
    );

    const range = findTextLayerMatchRange(layer, "FIRST CONSTITUTION");
    expect(range).not.toBeNull();
    expect(range!.startContainer.textContent).toContain("\uFB01rst");
    expect(range!.endContainer.textContent).toContain("tution");
  });

  it("ignores endOfContent and role=img nodes and returns null when text is absent", () => {
    const layer = makeTextLayer(
      `<span role="img">Hidden alt text</span><span>Visible paragraph</span><div class="endOfContent">Trailing</div>`,
    );

    expect(findTextLayerMatchRange(layer, "Hidden alt text")).toBeNull();
    expect(findTextLayerMatchRange(layer, "Trailing")).toBeNull();
    expect(findTextLayerMatchRange(layer, "not on this page")).toBeNull();
    expect(findTextLayerMatchRange(layer, "   ")).toBeNull();

    const matched = findTextLayerMatchRange(layer, "Visible paragraph");
    expect(matched?.toString()).toBe("Visible paragraph");
  });

  it("preserves exact UTF-16 Range offsets across astral surrogate-pair characters and length-changing case folds", () => {
    const layer = makeTextLayer(`<span>😀 Alpha beta gamma</span>`);

    const alpha = findTextLayerMatchRange(layer, "Alpha");
    expect(alpha?.toString()).toBe("Alpha");

    const gamma = findTextLayerMatchRange(layer, "gamma");
    expect(gamma?.toString()).toBe("gamma");

    const astralCaseInsensitive = findTextLayerMatchRange(layer, "😀 alpha");
    expect(astralCaseInsensitive?.toString()).toBe("😀 Alpha");

    const astralCompact = findTextLayerMatchRange(layer, "😀alpha-beta");
    expect(astralCompact?.toString()).toBe("😀 Alpha beta");

    // Turkish dotted capital I (\u0130) expands to 2 UTF-16 units on toLowerCase()
    const turkishLayer = makeTextLayer(`<span>\u0130stanbul Alpha</span>`);
    const afterTurkish = findTextLayerMatchRange(turkishLayer, "alpha");
    expect(afterTurkish?.toString()).toBe("Alpha");
  });
});
