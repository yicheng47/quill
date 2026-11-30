/** @vitest-environment jsdom */

import { describe, expect, it, vi } from "vitest";
import {
  DARK_INK_RGB,
  DARK_PAGE_RGB,
  PRESERVE_COLOR_BRIGHTNESS,
  applyImageSafeDarkTransform,
  classifyImageRegion,
  extractImageQuads,
  resolvePdfThemeAppearance,
  type PdfImageQuad,
} from "./pdfTheme";

function makeImageData(
  width: number,
  height: number,
  fill: (x: number, y: number) => [number, number, number, number?],
): ImageData {
  const data = new Uint8ClampedArray(width * height * 4);
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const [r, g, b, a = 255] = fill(x, y);
      const idx = (y * width + x) * 4;
      data[idx] = r;
      data[idx + 1] = g;
      data[idx + 2] = b;
      data[idx + 3] = a;
    }
  }
  return { data, width, height, colorSpace: "srgb" } as ImageData;
}

function rgbHueDegrees(r: number, g: number, b: number): number {
  const rn = r / 255;
  const gn = g / 255;
  const bn = b / 255;
  const max = Math.max(rn, gn, bn);
  const min = Math.min(rn, gn, bn);
  const d = max - min;
  if (d === 0) return 0;
  let h: number;
  if (max === rn) h = ((gn - bn) / d) % 6;
  else if (max === gn) h = (bn - rn) / d + 2;
  else h = (rn - gn) / d + 4;
  return (h * 60 + 360) % 360;
}

function hueDiffDegrees(a: number, b: number): number {
  const diff = Math.abs(a - b) % 360;
  return diff > 180 ? 360 - diff : diff;
}

describe("resolvePdfThemeAppearance", () => {
  it("resolves gutter, page surface, dark flag, and canvas tint for all 4 themes with adapt ON and OFF", () => {
    expect(resolvePdfThemeAppearance("original", true)).toEqual({
      effectivePageTheme: "original",
      isDarkPage: false,
      gutterBg: "#EFEBF7",
      pageBg: "#FFFFFF",
      canvasTint: null,
    });
    expect(resolvePdfThemeAppearance("original", false)).toEqual({
      effectivePageTheme: "original",
      isDarkPage: false,
      gutterBg: "#EFEBF7",
      pageBg: "#FFFFFF",
      canvasTint: null,
    });

    expect(resolvePdfThemeAppearance("paper", true)).toEqual({
      effectivePageTheme: "paper",
      isDarkPage: false,
      gutterBg: "#EAE0CC",
      pageBg: "#F4ECD8",
      canvasTint: "#F4ECD8",
    });
    expect(resolvePdfThemeAppearance("paper", false)).toEqual({
      effectivePageTheme: "original",
      isDarkPage: false,
      gutterBg: "#EAE0CC",
      pageBg: "#FFFFFF",
      canvasTint: null,
    });

    expect(resolvePdfThemeAppearance("quiet", true)).toEqual({
      effectivePageTheme: "quiet",
      isDarkPage: false,
      gutterBg: "#D2D2D8",
      pageBg: "#E4E4E8",
      canvasTint: "#E4E4E8",
    });
    expect(resolvePdfThemeAppearance("quiet", false)).toEqual({
      effectivePageTheme: "original",
      isDarkPage: false,
      gutterBg: "#D2D2D8",
      pageBg: "#FFFFFF",
      canvasTint: null,
    });

    expect(resolvePdfThemeAppearance("dark", true)).toEqual({
      effectivePageTheme: "dark",
      isDarkPage: true,
      gutterBg: "#0F0E0D",
      pageBg: "#1A1816",
      canvasTint: null,
    });
    expect(resolvePdfThemeAppearance("dark", false)).toEqual({
      effectivePageTheme: "original",
      isDarkPage: false,
      gutterBg: "#0F0E0D",
      pageBg: "#FFFFFF",
      canvasTint: null,
    });
  });
});

describe("extractImageQuads", () => {
  it("decodes normalized [topLeft, bottomLeft, topRight] tuples from Float32Array and array-likes into perimeter quads", () => {
    // 200x100 image at (50, 100) on a 400x400 canvas
    const coords = new Float32Array([0.125, 0.25, 0.125, 0.5, 0.625, 0.25]);
    const quads = extractImageQuads(coords, 400, 400);

    expect(quads).toHaveLength(1);
    expect(quads[0].points).toEqual([
      { x: 50, y: 100 }, // topLeft
      { x: 250, y: 100 }, // topRight
      { x: 250, y: 200 }, // bottomRight
      { x: 50, y: 200 }, // bottomLeft
    ]);
    expect(quads[0].bbox).toEqual({ x: 50, y: 100, width: 200, height: 100 });
    expect(quads[0].area).toBeCloseTo(20_000, 3);
    expect(quads[0].areaFraction).toBeCloseTo(0.125, 5);

    // Accepts Float16Array when available in the runtime, and plain ArrayLike<number>
    if (typeof Float16Array !== "undefined") {
      const f16 = new Float16Array([0.125, 0.25, 0.125, 0.5, 0.625, 0.25]);
      const f16Quads = extractImageQuads(f16, 400, 400);
      expect(f16Quads).toHaveLength(1);
      expect(f16Quads[0].bbox).toEqual({ x: 50, y: 100, width: 200, height: 100 });
    }
    const arrayLike: ArrayLike<number> = { 0: 0.1, 1: 0.1, 2: 0.1, 3: 0.6, 4: 0.6, 5: 0.1, length: 6 };
    expect(extractImageQuads(arrayLike, 200, 200)).toHaveLength(1);
  });

  it("decodes rotated parallelograms without self-intersecting vertex order and filters tiny or invalid entries", () => {
    const coords = [
      // Valid rotated diamond: TL=(0.5, 0.1), BL=(0.2, 0.4), TR=(0.8, 0.4) -> BR=(0.5, 0.7)
      0.5, 0.1, 0.2, 0.4, 0.8, 0.4,
      // Tiny 10x10 icon (< 24x24) -> filtered
      0.0, 0.0, 0.0, 0.05, 0.05, 0.0,
      // Thin 200x4 hairline -> filtered
      0.0, 0.0, 0.0, 0.02, 1.0, 0.0,
      // Non-finite entry -> filtered
      Number.NaN, 0.1, 0.1, 0.5, 0.5, 0.1,
      // Trailing partial tuple -> ignored
      0.1, 0.2, 0.3,
    ];
    const quads = extractImageQuads(coords, 200, 200);
    expect(quads).toHaveLength(1);
    expect(quads[0].points).toEqual([
      { x: 100, y: 20 },
      { x: 160, y: 80 },
      { x: 100, y: 140 },
      { x: 40, y: 80 },
    ]);
    expect(quads[0].bbox).toEqual({ x: 40, y: 20, width: 120, height: 120 });

    expect(extractImageQuads(null, 200, 200)).toEqual([]);
    expect(extractImageQuads(undefined, 200, 200)).toEqual([]);
    expect(extractImageQuads(new Float32Array([0, 0, 0, 1, 1, 0]), 0, 200)).toEqual([]);
  });
});

describe("classifyImageRegion", () => {
  const fullPageQuad: PdfImageQuad = {
    points: [
      { x: 0, y: 0 },
      { x: 200, y: 0 },
      { x: 200, y: 200 },
      { x: 0, y: 200 },
    ],
    bbox: { x: 0, y: 0, width: 200, height: 200 },
    area: 40_000,
    areaFraction: 1,
  };

  it("classifies pure B&W, lightly aged, and deeply yellowed antique parchment scans as monochrome-scan", () => {
    const bwScan = makeImageData(200, 200, (x, y) =>
      y % 12 < 2 && x > 10 && x < 190 ? [25, 25, 25] : [252, 252, 252],
    );
    expect(classifyImageRegion(bwScan, fullPageQuad)).toBe("monochrome-scan");

    // Lightly yellowed parchment scan with dark sepia ink
    const agedScan = makeImageData(200, 200, (x, y) =>
      y % 10 < 2 && x > 12 && x < 188 ? [45, 38, 32] : [242, 232, 212],
    );
    expect(classifyImageRegion(agedScan, fullPageQuad)).toBe("monochrome-scan");

    // Heavily yellowed 1901 book scan (Alice p3/p17 style: chroma ~0.18..0.23, uniform warm parchment hue)
    const yellowedFlyleaf = makeImageData(200, 200, (x, y) =>
      y % 14 < 2 && x > 16 && x < 184 ? [42, 34, 24] : [214, 198, 156],
    );
    expect(classifyImageRegion(yellowedFlyleaf, fullPageQuad)).toBe("monochrome-scan");

    // Uniform blank yellowed parchment flyleaf (Alice p3 style: clustered light tone, no ink)
    const blankParchmentFlyleaf = makeImageData(200, 200, () => [211, 195, 154]);
    expect(classifyImageRegion(blankParchmentFlyleaf, fullPageQuad)).toBe("monochrome-scan");

    // Dense B&W engraving on yellowed paper (~44% light parchment margins + 56% dark crosshatching)
    const denseEngraving = makeImageData(200, 200, (x, y) => {
      if (x < 30 || x >= 170 || y < 30 || y >= 170) return [242, 236, 194];
      return (x + y) % 4 === 0 ? [236, 230, 188] : [50, 44, 38];
    });
    expect(classifyImageRegion(denseEngraving, fullPageQuad)).toBe("monochrome-scan");
  });

  it("classifies color photos, colored charts, spot illustrations on parchment, warm shaded gradients, pastel non-warm figures, and dark covers as preserve-color", () => {
    // Rich color landscape photo
    const photo = makeImageData(200, 200, (_x, y) =>
      y < 100 ? [70, 135, 215] : [45, 115, 55],
    );
    expect(classifyImageRegion(photo, fullPageQuad)).toBe("preserve-color");

    // Color bar chart on mostly white background (~15% colorful bars)
    const chartOnWhite = makeImageData(200, 200, (x, y) => {
      if (y > 40 && y < 160 && x > 30 && x < 60) return [30, 110, 220];
      if (y > 60 && y < 160 && x > 80 && x < 110) return [220, 60, 50];
      return [255, 255, 255];
    });
    expect(classifyImageRegion(chartOnWhite, fullPageQuad)).toBe("preserve-color");

    // White page with a single soft-tan chart bar (low tintedLightRatio -> must NOT be mistaken for aged paper)
    const singleSoftBarOnWhite = makeImageData(200, 200, (x, y) =>
      y > 40 && y < 160 && x > 30 && x < 80 ? [245, 225, 165] : [255, 255, 255],
    );
    expect(classifyImageRegion(singleSoftBarOnWhite, fullPageQuad)).toBe("preserve-color");

    // Vivid golden-yellow illustration / graphic
    const vividYellow = makeImageData(200, 200, () => [250, 210, 50]);
    expect(classifyImageRegion(vividYellow, fullPageQuad)).toBe("preserve-color");

    // Aged yellowed book page containing a colored spot illustration (breaks hue uniformity & adds vivid color)
    const colorSpotOnParchment = makeImageData(200, 200, (x, y) => {
      if (x >= 60 && x < 120 && y >= 60 && y < 120) return [45, 115, 210];
      return [238, 232, 192];
    });
    expect(classifyImageRegion(colorSpotOnParchment, fullPageQuad)).toBe("preserve-color");

    // Pale blue blueprint / pastel non-warm figure (hue outside warm parchment range)
    const paleBlueFigure = makeImageData(200, 200, (_x, y) =>
      y % 12 < 2 ? [40, 85, 150] : [206, 226, 248],
    );
    expect(classifyImageRegion(paleBlueFigure, fullPageQuad)).toBe("preserve-color");

    // Dark-background monochrome diagram / screenshot (must not invert into glaring white)
    const darkDiagram = makeImageData(200, 200, (x, y) =>
      y % 20 === 0 && x > 20 && x < 180 ? [220, 220, 220] : [22, 24, 28],
    );
    expect(classifyImageRegion(darkDiagram, fullPageQuad)).toBe("preserve-color");

    // Dark antique cloth cover (warm hue, but dark overall -> must stay preserved)
    const darkClothCover = makeImageData(200, 200, () => [72, 58, 42]);
    expect(classifyImageRegion(darkClothCover, fullPageQuad)).toBe("preserve-color");

    // Warm-toned shaded linear gradient figure (uniform warm hue, but continuous tonal ramp -> must stay preserved)
    const warmLinearGradient = makeImageData(200, 200, (x) => {
      const t = x / 199;
      return [
        Math.round(160 + 80 * t),
        Math.round(140 + 80 * t),
        Math.round(110 + 80 * t),
      ];
    });
    expect(classifyImageRegion(warmLinearGradient, fullPageQuad)).toBe("preserve-color");

    // Bright warm linear ramp with no dark ink (high bright ratio alone must not pass the bimodal paper+ink branch)
    const brightWarmGradient = makeImageData(200, 200, (x) => {
      const t = x / 199;
      return [
        Math.round(175 + 80 * t),
        Math.round(174 + 80 * t),
        Math.round(125 + 80 * t),
      ];
    });
    expect(classifyImageRegion(brightWarmGradient, fullPageQuad)).toBe("preserve-color");

    // Warm-toned radial shaded sphere figure -> must stay preserved
    const warmRadialFigure = makeImageData(200, 200, (x, y) => {
      const dx = (x / 199 - 0.5) * 2;
      const dy = (y / 199 - 0.5) * 2;
      const t = Math.min(1, Math.hypot(dx, dy));
      return [
        Math.round(245 - 85 * t),
        Math.round(228 - 88 * t),
        Math.round(198 - 88 * t),
      ];
    });
    expect(classifyImageRegion(warmRadialFigure, fullPageQuad)).toBe("preserve-color");
  });

  it("requires clear chromaticity for tiny (< 0.5% page area) regions", () => {
    const tinyQuad: PdfImageQuad = {
      points: [
        { x: 10, y: 10 },
        { x: 40, y: 10 },
        { x: 40, y: 40 },
        { x: 10, y: 40 },
      ],
      bbox: { x: 10, y: 10, width: 30, height: 30 },
      area: 900,
      areaFraction: 0.002,
    };

    const darkBwGlyph = makeImageData(60, 60, () => [20, 20, 20]);
    expect(classifyImageRegion(darkBwGlyph, tinyQuad)).toBe("monochrome-scan");

    const colorfulBadge = makeImageData(60, 60, () => [225, 65, 55]);
    expect(classifyImageRegion(colorfulBadge, tinyQuad)).toBe("preserve-color");
  });
});

function transformSinglePixel(r: number, g: number, b: number): [number, number, number] {
  const imgData = makeImageData(1, 1, () => [r, g, b]);
  const ctx = {
    getImageData: () => imgData,
    putImageData: vi.fn(),
  } as unknown as CanvasRenderingContext2D;
  const canvas = {
    width: 1,
    height: 1,
    getContext: () => ctx,
  } as unknown as HTMLCanvasElement;
  expect(applyImageSafeDarkTransform(canvas, null)).toBe(true);
  return [imgData.data[0], imgData.data[1], imgData.data[2]];
}

describe("Ember luminance-inverting dark remap", () => {
  it("maps pure white to Ember dark page #1A1816 and pure black to warm ink #DBD2C4", () => {
    expect(transformSinglePixel(255, 255, 255)).toEqual([...DARK_PAGE_RGB]);
    expect(transformSinglePixel(0, 0, 0)).toEqual([...DARK_INK_RGB]);

    const mid = transformSinglePixel(128, 128, 128);
    expect(mid[0]).toBeGreaterThan(DARK_PAGE_RGB[0]);
    expect(mid[0]).toBeLessThan(DARK_INK_RGB[0]);
    expect(mid[0]).toBeGreaterThanOrEqual(mid[1]);
    expect(mid[1]).toBeGreaterThanOrEqual(mid[2]);
  });

  it("preserves hue across chromatic colors while inverting luminance for dark mode", () => {
    const samples: Array<[number, number, number]> = [
      [204, 24, 24], // red heading
      [24, 150, 40], // green accent
      [20, 70, 225], // blue link
      [230, 190, 20], // yellow
      [20, 180, 195], // cyan
    ];

    for (const [r, g, b] of samples) {
      const [nr, ng, nb] = transformSinglePixel(r, g, b);
      // Hue must stay in the same color family (not flipped 180° like RGB difference)
      expect(hueDiffDegrees(rgbHueDegrees(r, g, b), rgbHueDegrees(nr, ng, nb))).toBeLessThan(25);
    }

    // Dark blue PDF hyperlink lifts to a readable mid-bright blue instead of disappearing into dark paper
    const [lr, lg, lb] = transformSinglePixel(0, 0, 238);
    expect(lb).toBeGreaterThan(170);
    expect(lb).toBeGreaterThan(lr + 40);
    expect(lb).toBeGreaterThan(lg + 40);
  });
});

describe("applyImageSafeDarkTransform", () => {
  it("remaps a page with no preserved photos in place without creating temporary canvases", () => {
    const imgData = makeImageData(100, 100, (x, y) =>
      y >= 10 && y < 20 && x >= 10 && x < 90 ? [0, 0, 0] : [255, 255, 255],
    );
    const putImageData = vi.fn();
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData,
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: 100,
      height: 100,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const createSpy = vi.spyOn(document, "createElement");
    try {
      expect(applyImageSafeDarkTransform(canvas, null)).toBe(true);
      expect(createSpy).not.toHaveBeenCalled();
      expect(putImageData).toHaveBeenCalledTimes(1);

      // Paper pixel (0, 0) -> #1A1816
      expect(Array.from(imgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
      // Black ink pixel (15, 15) -> #DBD2C4
      const inkIdx = (15 * 100 + 15) * 4;
      expect(Array.from(imgData.data.slice(inkIdx, inkIdx + 3))).toEqual([...DARK_INK_RGB]);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("snapshots and composites color photos clipped to their quad at 0.88 brightness while zeroing the temporary canvas", () => {
    // 200x200 page: white paper, a color photo at [10..90, 10..90], and a B&W scan at [110..190, 110..190]
    const imgData = makeImageData(200, 200, (x, y) => {
      if (x >= 10 && x < 90 && y >= 10 && y < 90) return [40, 160, 230];
      if (x >= 110 && x < 190 && y >= 110 && y < 190) {
        return y % 8 < 2 ? [20, 20, 20] : [250, 250, 250];
      }
      return [255, 255, 255];
    });

    const ops: string[] = [];
    const ctx = {
      filter: "none",
      globalCompositeOperation: "source-over",
      globalAlpha: 1,
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(() => ops.push("putImageData")),
      save: vi.fn(() => ops.push("save")),
      restore: vi.fn(() => ops.push("restore")),
      setTransform: vi.fn(),
      beginPath: vi.fn(() => ops.push("beginPath")),
      moveTo: vi.fn(),
      lineTo: vi.fn(),
      closePath: vi.fn(),
      clip: vi.fn(() => ops.push("clip")),
      drawImage: vi.fn(() => ops.push(`drawImage:${ctx.filter}`)),
    } as unknown as CanvasRenderingContext2D;

    const canvas = {
      width: 200,
      height: 200,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const createdTempCanvases: HTMLCanvasElement[] = [];
    const origCreateElement = document.createElement.bind(document);
    const createSpy = vi.spyOn(document, "createElement").mockImplementation(((tag: string) => {
      const el = origCreateElement(tag);
      if (tag === "canvas") {
        const tempCanvas = el as HTMLCanvasElement;
        const tempCtx = { drawImage: vi.fn() } as unknown as CanvasRenderingContext2D;
        vi.spyOn(tempCanvas, "getContext").mockReturnValue(tempCtx);
        createdTempCanvases.push(tempCanvas);
      }
      return el;
    }) as typeof document.createElement);

    // Quad 1: color photo [0.05..0.45, 0.05..0.45]; Quad 2: monochrome scan [0.55..0.95, 0.55..0.95]
    const coords = new Float32Array([
      0.05, 0.05, 0.05, 0.45, 0.45, 0.05,
      0.55, 0.55, 0.55, 0.95, 0.95, 0.55,
    ]);

    try {
      expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);

      // Only the color photo is composited back; monochrome scan keeps the dark remap
      expect(ctx.clip).toHaveBeenCalledTimes(1);
      expect(ctx.drawImage).toHaveBeenCalledTimes(1);
      expect(ops).toContain(`drawImage:brightness(${PRESERVE_COLOR_BRIGHTNESS})`);
      expect(ctx.moveTo).toHaveBeenCalledWith(expect.closeTo(10, 4), expect.closeTo(10, 4));
      expect(ctx.lineTo).toHaveBeenCalledWith(expect.closeTo(90, 4), expect.closeTo(10, 4));
      expect(ctx.lineTo).toHaveBeenCalledWith(expect.closeTo(90, 4), expect.closeTo(90, 4));
      expect(ctx.lineTo).toHaveBeenCalledWith(expect.closeTo(10, 4), expect.closeTo(90, 4));

      // Temporary canvas was allocated and zeroed before returning
      expect(createdTempCanvases).toHaveLength(1);
      expect(createdTempCanvases[0].width).toBe(0);
      expect(createdTempCanvases[0].height).toBe(0);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("zeroes temporary canvas in finally even if compositing throws", () => {
    const imgData = makeImageData(120, 120, (x, y) =>
      x >= 20 && x < 80 && y >= 20 && y < 80 ? [220, 60, 40] : [255, 255, 255],
    );
    const ctx = {
      filter: "none",
      globalCompositeOperation: "source-over",
      globalAlpha: 1,
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(),
      save: vi.fn(),
      restore: vi.fn(),
      setTransform: vi.fn(),
      beginPath: vi.fn(),
      moveTo: vi.fn(),
      lineTo: vi.fn(),
      closePath: vi.fn(),
      clip: vi.fn(),
      drawImage: vi.fn(() => {
        throw new Error("composite failed");
      }),
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: 120,
      height: 120,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const createdTempCanvases: HTMLCanvasElement[] = [];
    const origCreateElement = document.createElement.bind(document);
    const createSpy = vi.spyOn(document, "createElement").mockImplementation(((tag: string) => {
      const el = origCreateElement(tag);
      if (tag === "canvas") {
        const tempCanvas = el as HTMLCanvasElement;
        vi.spyOn(tempCanvas, "getContext").mockReturnValue({
          drawImage: vi.fn(),
        } as unknown as CanvasRenderingContext2D);
        createdTempCanvases.push(tempCanvas);
      }
      return el;
    }) as typeof document.createElement);

    const coords = new Float32Array([20 / 120, 20 / 120, 20 / 120, 80 / 120, 80 / 120, 20 / 120]);
    try {
      expect(() => applyImageSafeDarkTransform(canvas, coords)).toThrow("composite failed");
      expect(createdTempCanvases).toHaveLength(1);
      expect(createdTempCanvases[0].width).toBe(0);
      expect(createdTempCanvases[0].height).toBe(0);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("falls back to buffer-level dimmed restoration when offscreen 2D context is unavailable", () => {
    const imgData = makeImageData(120, 120, (x, y) =>
      x >= 20 && x < 80 && y >= 20 && y < 80 ? [200, 100, 50] : [255, 255, 255],
    );
    const putImageData = vi.fn();
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData,
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: 120,
      height: 120,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const coords = new Float32Array([20 / 120, 20 / 120, 20 / 120, 80 / 120, 80 / 120, 20 / 120]);
    expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);
    expect(putImageData).toHaveBeenCalledTimes(1);

    // Outside photo -> dark paper #1A1816
    expect(Array.from(imgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
    // Inside photo (50, 50) -> original RGB softly dimmed by 0.88
    const photoIdx = (50 * 120 + 50) * 4;
    expect(Array.from(imgData.data.slice(photoIdx, photoIdx + 3))).toEqual([
      Math.round(200 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(100 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(50 * PRESERVE_COLOR_BRIGHTNESS),
    ]);
  });

  it("skips pixel remapping for full-page preserved photos and handles rotated and overlapping quads accurately", () => {
    // 1. Full-page preserved color photo fast path: skips putImageData & JS remapping, dims via drawImage
    const fullImg = makeImageData(160, 160, () => [50, 140, 225]);
    const fullPut = vi.fn();
    const fullDraw = vi.fn();
    const fullCtx = {
      filter: "none",
      globalCompositeOperation: "source-over",
      globalAlpha: 1,
      getImageData: vi.fn(() => fullImg),
      putImageData: fullPut,
      save: vi.fn(),
      restore: vi.fn(),
      setTransform: vi.fn(),
      beginPath: vi.fn(),
      moveTo: vi.fn(),
      lineTo: vi.fn(),
      closePath: vi.fn(),
      clip: vi.fn(),
      drawImage: fullDraw,
    } as unknown as CanvasRenderingContext2D;
    const fullCanvas = {
      width: 160,
      height: 160,
      getContext: vi.fn(() => fullCtx),
    } as unknown as HTMLCanvasElement;

    const origCreateElement = document.createElement.bind(document);
    const createdTemps: HTMLCanvasElement[] = [];
    const createSpy = vi.spyOn(document, "createElement").mockImplementation(((tag: string) => {
      const el = origCreateElement(tag);
      if (tag === "canvas") {
        const tc = el as HTMLCanvasElement;
        vi.spyOn(tc, "getContext").mockReturnValue({
          drawImage: vi.fn(),
        } as unknown as CanvasRenderingContext2D);
        createdTemps.push(tc);
      }
      return el;
    }) as typeof document.createElement);

    try {
      expect(applyImageSafeDarkTransform(fullCanvas, new Float32Array([0, 0, 0, 1, 1, 0]))).toBe(true);
      expect(fullPut).not.toHaveBeenCalled();
      expect(fullDraw).toHaveBeenCalledTimes(1);
      // Interior pixel was never touched by JS remapper
      expect(Array.from(fullImg.data.slice(0, 3))).toEqual([50, 140, 225]);
      expect(createdTemps[0].width).toBe(0);
      expect(createdTemps[0].height).toBe(0);
    } finally {
      createSpy.mockRestore();
    }

    // 2. Overlapping + rotated preserved quads in buffer fallback: dimmed ONCE (not 0.88^2), surrounding text remapped
    const w = 200;
    const h = 200;
    const mixedImg = makeImageData(w, h, (x, y) => {
      // Top text stripe outside quads
      if (y >= 4 && y < 12 && x >= 10 && x < 190) return [0, 0, 0];
      // Chromatic region covering both overlapping quads
      if (x >= 30 && x < 170 && y >= 30 && y < 170) return [200, 120, 40];
      return [255, 255, 255];
    });
    const mixedCtx = {
      getImageData: vi.fn(() => mixedImg),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const mixedCanvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => mixedCtx),
    } as unknown as HTMLCanvasElement;

    // Quad A: axis-aligned [40..120, 40..120]; Quad B: rotated diamond centered at (110, 110) overlapping Quad A at (100, 100)
    const overlapCoords = new Float32Array([
      40 / w, 40 / h, 40 / w, 120 / h, 120 / w, 40 / h,
      110 / w, 60 / h, 60 / w, 110 / h, 160 / w, 110 / h,
    ]);
    expect(applyImageSafeDarkTransform(mixedCanvas, overlapCoords)).toBe(true);

    // Paper corner (5, 190) -> #1A1816
    const paperIdx = (190 * w + 5) * 4;
    expect(Array.from(mixedImg.data.slice(paperIdx, paperIdx + 3))).toEqual([...DARK_PAGE_RGB]);
    // Text outside quads (50, 8) -> #DBD2C4
    const textIdx = (8 * w + 50) * 4;
    expect(Array.from(mixedImg.data.slice(textIdx, textIdx + 3))).toEqual([...DARK_INK_RGB]);
    // Overlap pixel (100, 100) inside BOTH Quad A and rotated Quad B -> dimmed once by 0.88
    const overlapIdx = (100 * w + 100) * 4;
    expect(Array.from(mixedImg.data.slice(overlapIdx, overlapIdx + 3))).toEqual([
      Math.round(200 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(120 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(40 * PRESERVE_COLOR_BRIGHTNESS),
    ]);
    // Pixel inside rotated Quad B only (140, 110) -> dimmed once by 0.88
    const rotOnlyIdx = (110 * w + 140) * 4;
    expect(Array.from(mixedImg.data.slice(rotOnlyIdx, rotOnlyIdx + 3))).toEqual([
      Math.round(200 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(120 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(40 * PRESERVE_COLOR_BRIGHTNESS),
    ]);
    // Pixel outside both quads in bottom-right corner (165, 165) -> remapped, NOT dimmed original
    const outsideChromIdx = (165 * w + 165) * 4;
    expect(Array.from(mixedImg.data.slice(outsideChromIdx, outsideChromIdx + 3))).toEqual(
      transformSinglePixel(200, 120, 40),
    );
  });

  it("does not bypass clipping for nearly full-page photos with narrow uncovered paper margins", () => {
    // 2048x1024 canvas: 2px white margins at x=0..1 and x=2046..2047, color photo across x=2..2046
    const w = 2048;
    const h = 1024;
    const data = new Uint8ClampedArray(w * h * 4);
    for (let y = 0; y < h; y++) {
      const rowStart = y * w * 4;
      for (let x = 0; x < w; x++) {
        const idx = rowStart + (x << 2);
        if (x >= 2 && x < w - 2) {
          data[idx] = 60;
          data[idx + 1] = 140;
          data[idx + 2] = 220;
        } else {
          data[idx] = 255;
          data[idx + 1] = 255;
          data[idx + 2] = 255;
        }
        data[idx + 3] = 255;
      }
    }
    const imgData = { data, width: w, height: h, colorSpace: "srgb" } as ImageData;
    const putImageData = vi.fn();
    const clip = vi.fn();
    const drawImage = vi.fn();
    const ctx = {
      filter: "none",
      globalCompositeOperation: "source-over",
      globalAlpha: 1,
      getImageData: vi.fn(() => imgData),
      putImageData,
      save: vi.fn(),
      restore: vi.fn(),
      setTransform: vi.fn(),
      beginPath: vi.fn(),
      moveTo: vi.fn(),
      lineTo: vi.fn(),
      closePath: vi.fn(),
      clip,
      drawImage,
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const origCreateElement = document.createElement.bind(document);
    const createSpy = vi.spyOn(document, "createElement").mockImplementation(((tag: string) => {
      const el = origCreateElement(tag);
      if (tag === "canvas") {
        vi.spyOn(el as HTMLCanvasElement, "getContext").mockReturnValue({
          drawImage: vi.fn(),
        } as unknown as CanvasRenderingContext2D);
      }
      return el;
    }) as typeof document.createElement);

    const coords = new Float32Array([2 / w, 0, 2 / w, 1, (w - 2) / w, 0]);
    try {
      expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);
      // Must route through clipping + remapping (NOT the full-page bypass)
      expect(putImageData).toHaveBeenCalledTimes(1);
      expect(clip).toHaveBeenCalledTimes(1);
      expect(drawImage).toHaveBeenCalledTimes(1);

      // Uncovered 2px paper borders on left and right must be remapped to #1A1816
      const leftMarginIdx = (500 * w + 0) * 4;
      const rightMarginIdx = (500 * w + (w - 1)) * 4;
      expect(Array.from(imgData.data.slice(leftMarginIdx, leftMarginIdx + 3))).toEqual([
        ...DARK_PAGE_RGB,
      ]);
      expect(Array.from(imgData.data.slice(rightMarginIdx, rightMarginIdx + 3))).toEqual([
        ...DARK_PAGE_RGB,
      ]);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("remaps full-page aged yellowed scans to neutral Ember paper and warm ink without temporary canvases", () => {
    // Reproduces an antique MRC scanned book page (2 overlapping full-page image layers: yellowed paper + dark sepia ink)
    const imgData = makeImageData(160, 160, (x, y) =>
      y >= 40 && y < 48 && x >= 20 && x < 140 ? [34, 28, 22] : [236, 228, 184],
    );
    const putImageData = vi.fn();
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData,
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: 160,
      height: 160,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const createSpy = vi.spyOn(document, "createElement");
    // Two overlapping full-page quads (background JPEG + foreground JBIG2)
    const mrcCoords = new Float32Array([0, 0, 0, 1, 1, 0, 0, 0, 0, 1, 1, 0]);
    try {
      expect(applyImageSafeDarkTransform(canvas, mrcCoords)).toBe(true);
      expect(createSpy).not.toHaveBeenCalled();
      expect(putImageData).toHaveBeenCalledTimes(1);

      // Aged yellowed parchment normalizes cleanly to Ember dark paper #1A1816 (not olive-brown)
      expect(Array.from(imgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);

      // Dark sepia ink maps cleanly to bright warm Ember off-white ink
      const inkIdx = (44 * 160 + 50) * 4;
      const [ir, ig, ib] = imgData.data.slice(inkIdx, inkIdx + 3);
      expect(ir).toBeGreaterThan(190);
      expect(ir).toBeGreaterThanOrEqual(ig);
      expect(ig).toBeGreaterThanOrEqual(ib);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("handles mixed pages with a partial aged scan, a color photo, and colored vector text outside quads", () => {
    const w = 200;
    const h = 200;
    const imgData = makeImageData(w, h, (x, y) => {
      // Blue vector hyperlink outside all image quads
      if (y >= 4 && y < 12 && x >= 110 && x < 180) return [0, 0, 238];
      // Color photo quad [10..90, 10..90]
      if (x >= 10 && x < 90 && y >= 10 && y < 90) return [50, 145, 225];
      // Partial aged yellowed scan quad [110..190, 110..190]
      if (x >= 110 && x < 190 && y >= 110 && y < 190) {
        return y >= 145 && y < 152 && x >= 120 && x < 180 ? [30, 24, 20] : [236, 228, 184];
      }
      return [255, 255, 255];
    });
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const coords = new Float32Array([
      10 / w, 10 / h, 10 / w, 90 / h, 90 / w, 10 / h,
      110 / w, 110 / h, 110 / w, 190 / h, 190 / w, 110 / h,
    ]);
    expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);

    // Blue vector hyperlink outside quads keeps hue-preserving lifted blue
    const linkIdx = (8 * w + 140) * 4;
    expect(Array.from(imgData.data.slice(linkIdx, linkIdx + 3))).toEqual(
      transformSinglePixel(0, 0, 238),
    );

    // Color photo stays preserved at 0.88 brightness
    const photoIdx = (50 * w + 50) * 4;
    expect(Array.from(imgData.data.slice(photoIdx, photoIdx + 3))).toEqual([
      Math.round(50 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(145 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(225 * PRESERVE_COLOR_BRIGHTNESS),
    ]);

    // Partial aged yellowed scan normalizes paper to #1A1816 and ink to bright warm Ember
    const scanPaperIdx = (120 * w + 120) * 4;
    expect(Array.from(imgData.data.slice(scanPaperIdx, scanPaperIdx + 3))).toEqual([
      ...DARK_PAGE_RGB,
    ]);
    const scanInkIdx = (148 * w + 140) * 4;
    expect(imgData.data[scanInkIdx]).toBeGreaterThan(190);
    expect(imgData.data[scanInkIdx] - imgData.data[scanInkIdx + 2]).toBeLessThan(30);
  });

  it("remaps a full-page aged scan cleanly while preserving an overlaid small color figure quad", () => {
    const w = 160;
    const h = 160;
    // 28x28 color figure (~3.1% of page) drawn atop a full-page aged yellowed scan
    const imgData = makeImageData(w, h, (x, y) => {
      if (x >= 60 && x < 88 && y >= 60 && y < 88) return [40, 165, 95];
      if (y >= 16 && y < 22 && x >= 16 && x < 144) return [32, 26, 20];
      return [234, 224, 182];
    });
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const coords = new Float32Array([
      0, 0, 0, 1, 1, 0,
      60 / w, 60 / h, 60 / w, 88 / h, 88 / w, 60 / h,
    ]);
    expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);

    // Background aged parchment -> #1A1816
    expect(Array.from(imgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
    // Background dark ink -> warm bright Ember
    const inkIdx = (19 * w + 50) * 4;
    expect(imgData.data[inkIdx]).toBeGreaterThan(190);
    // Overlaid color figure -> preserved at 0.88 brightness
    const photoIdx = (74 * w + 74) * 4;
    expect(Array.from(imgData.data.slice(photoIdx, photoIdx + 3))).toEqual([
      Math.round(40 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(165 * PRESERVE_COLOR_BRIGHTNESS),
      Math.round(95 * PRESERVE_COLOR_BRIGHTNESS),
    ]);
  });

  it("remaps partial and overlapping monochrome scan quads exactly once without temporary canvases", () => {
    const w = 160;
    const h = 160;
    const imgData = makeImageData(w, h, (x, y) => {
      if (y >= 4 && y < 12 && x >= 10 && x < 100) return [0, 0, 238]; // vector blue link outside scans
      if (x >= 20 && x < 140 && y >= 40 && y < 140) {
        return y >= 85 && y < 92 && x >= 40 && x < 120 ? [28, 24, 20] : [236, 228, 184];
      }
      return [255, 255, 255];
    });
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    const createSpy = vi.spyOn(document, "createElement");
    // Two overlapping partial monochrome quads: [20..100, 40..140] and [60..140, 40..140]
    const coords = new Float32Array([
      20 / w, 40 / h, 20 / w, 140 / h, 100 / w, 40 / h,
      60 / w, 40 / h, 60 / w, 140 / h, 140 / w, 40 / h,
    ]);
    try {
      expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);
      expect(createSpy).not.toHaveBeenCalled();

      // Vector blue link outside scans stays lifted blue
      const linkIdx = (8 * w + 50) * 4;
      expect(Array.from(imgData.data.slice(linkIdx, linkIdx + 3))).toEqual(
        transformSinglePixel(0, 0, 238),
      );
      // Overlap paper pixel (80, 60) -> remapped ONCE to #1A1816 (NOT double-inverted back to white!)
      const overlapPaperIdx = (60 * w + 80) * 4;
      expect(Array.from(imgData.data.slice(overlapPaperIdx, overlapPaperIdx + 3))).toEqual([
        ...DARK_PAGE_RGB,
      ]);
      // Overlap ink pixel (80, 88) -> remapped ONCE to bright warm Ember (NOT double-inverted back to black!)
      const overlapInkIdx = (88 * w + 80) * 4;
      expect(imgData.data[overlapInkIdx]).toBeGreaterThan(190);
    } finally {
      createSpy.mockRestore();
    }
  });

  it("preserves chromatic vector marks drawn inside both white and yellowed monochrome scans", () => {
    const expectedBlue = transformSinglePixel(0, 0, 238);
    const expectedRed = transformSinglePixel(204, 24, 24);
    const fullCoords = new Float32Array([0, 0, 0, 1, 1, 0]);

    // 1. White B&W scan with ink lines and an overlaid 90x4 #0000EE blue link (no separate quad)
    const whiteScan = makeImageData(200, 200, (x, y) => {
      if (y >= 90 && y < 94 && x >= 40 && x < 130) return [0, 0, 238];
      if (y % 16 < 2 && x >= 12 && x < 188) return [24, 24, 24];
      return [255, 255, 255];
    });
    const whiteCtx = {
      getImageData: vi.fn(() => whiteScan),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const whiteCanvas = {
      width: 200,
      height: 200,
      getContext: vi.fn(() => whiteCtx),
    } as unknown as HTMLCanvasElement;

    expect(applyImageSafeDarkTransform(whiteCanvas, fullCoords)).toBe(true);
    expect(Array.from(whiteScan.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
    const whiteLinkIdx = (92 * 200 + 80) * 4;
    expect(Array.from(whiteScan.data.slice(whiteLinkIdx, whiteLinkIdx + 3))).toEqual(expectedBlue);

    // 2. Aged yellowed parchment scan with overlaid #0000EE blue link and #CC1818 red mark (no separate quad)
    const agedScan = makeImageData(200, 200, (x, y) => {
      if (y >= 90 && y < 94 && x >= 40 && x < 130) return [0, 0, 238];
      if (y >= 120 && y < 124 && x >= 40 && x < 130) return [204, 24, 24];
      if (y % 16 < 2 && x >= 12 && x < 188) return [36, 30, 24];
      return [236, 228, 184];
    });
    const agedCtx = {
      getImageData: vi.fn(() => agedScan),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const agedCanvas = {
      width: 200,
      height: 200,
      getContext: vi.fn(() => agedCtx),
    } as unknown as HTMLCanvasElement;

    expect(applyImageSafeDarkTransform(agedCanvas, fullCoords)).toBe(true);
    expect(Array.from(agedScan.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
    const agedBlueIdx = (92 * 200 + 80) * 4;
    expect(Array.from(agedScan.data.slice(agedBlueIdx, agedBlueIdx + 3))).toEqual(expectedBlue);
    const agedRedIdx = (122 * 200 + 80) * 4;
    expect(Array.from(agedScan.data.slice(agedRedIdx, agedRedIdx + 3))).toEqual(expectedRed);
  });

  it("preserves a warm-toned shaded raster gradient on a white page without inverting its tonal ordering", () => {
    const w = 400;
    const h = 400;
    const imgData = makeImageData(w, h, (x, y) => {
      if (x >= 100 && x < 300 && y >= 100 && y < 300) {
        const t = (x - 100) / 199;
        return [
          Math.round(160 + 80 * t),
          Math.round(140 + 80 * t),
          Math.round(110 + 80 * t),
        ];
      }
      return [255, 255, 255];
    });
    const ctx = {
      getImageData: vi.fn(() => imgData),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const canvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => ctx),
    } as unknown as HTMLCanvasElement;

    // Centered 200x200 warm gradient quad [100..300, 100..300]
    const coords = new Float32Array([100 / w, 100 / h, 100 / w, 300 / h, 300 / w, 100 / h]);
    expect(applyImageSafeDarkTransform(canvas, coords)).toBe(true);

    // Surrounding white page remaps to #1A1816
    expect(Array.from(imgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);

    // Inside warm gradient: dark end and light end stay softly dimmed in natural tonal order (NOT inverted)
    const darkEndIdx = (200 * w + 105) * 4;
    const lightEndIdx = (200 * w + 295) * 4;
    expect(imgData.data[lightEndIdx]).toBeGreaterThan(imgData.data[darkEndIdx] + 40);
    expect(imgData.data[lightEndIdx]).toBeGreaterThan(190);
    expect(Array.from(imgData.data.slice(lightEndIdx, lightEndIdx + 3))).not.toEqual([
      ...DARK_PAGE_RGB,
    ]);

    // Bright no-ink linear ramp [175,174,125] -> [255,254,205] on a 400x400 white page must also stay preserved
    const brightImgData = makeImageData(w, h, (x, y) => {
      if (x >= 100 && x < 300 && y >= 100 && y < 300) {
        const t = (x - 100) / 199;
        return [
          Math.round(175 + 80 * t),
          Math.round(174 + 80 * t),
          Math.round(125 + 80 * t),
        ];
      }
      return [255, 255, 255];
    });
    const brightCtx = {
      getImageData: vi.fn(() => brightImgData),
      putImageData: vi.fn(),
    } as unknown as CanvasRenderingContext2D;
    const brightCanvas = {
      width: w,
      height: h,
      getContext: vi.fn(() => brightCtx),
    } as unknown as HTMLCanvasElement;

    expect(applyImageSafeDarkTransform(brightCanvas, coords)).toBe(true);
    expect(Array.from(brightImgData.data.slice(0, 3))).toEqual([...DARK_PAGE_RGB]);
    expect(brightImgData.data[lightEndIdx]).toBeGreaterThan(brightImgData.data[darkEndIdx] + 50);
    expect(brightImgData.data[lightEndIdx]).toBeGreaterThan(210);
    expect(Array.from(brightImgData.data.slice(lightEndIdx, lightEndIdx + 3))).not.toEqual([
      ...DARK_PAGE_RGB,
    ]);
  });

  it("falls back safely when canvas is empty, has no 2D context, or getImageData throws", () => {
    const emptyCanvas = document.createElement("canvas");
    emptyCanvas.width = 0;
    emptyCanvas.height = 0;
    expect(applyImageSafeDarkTransform(emptyCanvas, null)).toBe(false);

    const noCtxCanvas = {
      width: 100,
      height: 100,
      getContext: () => null,
    } as unknown as HTMLCanvasElement;
    expect(applyImageSafeDarkTransform(noCtxCanvas, null)).toBe(false);

    const throwingCanvas = {
      width: 100,
      height: 100,
      getContext: () => ({
        getImageData: () => {
          throw new Error("tainted canvas");
        },
        putImageData: vi.fn(),
      }),
    } as unknown as HTMLCanvasElement;
    expect(applyImageSafeDarkTransform(throwingCanvas, null)).toBe(false);
  });
});
