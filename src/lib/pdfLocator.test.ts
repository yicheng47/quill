import { describe, expect, it } from "vitest";
import {
  clientRectsToPdfRects,
  coalesceLineRects,
  formatPdfPageLocator,
  formatPdfRangeLocator,
  getPdfLocatorPage,
  getPdfLocatorRectsForPage,
  isPdfV1Locator,
  isSamePdfPageLocator,
  parsePdfLocator,
  pdfRectToQuadPoints,
  pdfRectToViewportRect,
} from "./pdfLocator";

describe("pdfLocator", () => {
  it("formats and parses page-only pdf:v1 locators", () => {
    expect(formatPdfPageLocator(1)).toBe("pdf:v1:p1");
    expect(formatPdfPageLocator(42)).toBe("pdf:v1:p42");
    expect(isPdfV1Locator("pdf:v1:p42")).toBe(true);
    expect(isPdfV1Locator("epubcfi(/6/2)")).toBe(false);

    expect(parsePdfLocator("pdf:v1:p1")).toEqual({ kind: "page", page: 1 });
    expect(parsePdfLocator("pdf:v1:p1298")).toEqual({ kind: "page", page: 1298 });
    expect(() => formatPdfPageLocator(0)).toThrow(RangeError);
    expect(() => formatPdfPageLocator(-3)).toThrow(RangeError);
    expect(() => formatPdfPageLocator(1.5)).toThrow(RangeError);
  });

  it("formats and parses single-page and multi-page pdf:v1 range locators with 2-decimal precision and top-to-bottom ordering", () => {
    const single = formatPdfRangeLocator([
      {
        page: 5,
        rects: [
          [72.126, 684.004, 320.254, 698.499],
          [72, 700, 540, 714.5],
        ],
      },
    ]);
    expect(single).toBe("pdf:v1:p5;r=5:72,700,540,714.5|72.13,684,320.25,698.5");

    const parsedSingle = parsePdfLocator(single!);
    expect(parsedSingle).toEqual({
      kind: "range",
      startPage: 5,
      endPage: 5,
      pages: [
        {
          page: 5,
          rects: [
            [72, 700, 540, 714.5],
            [72.13, 684, 320.25, 698.5],
          ],
        },
      ],
    });
    expect(getPdfLocatorPage(parsedSingle!)).toBe(5);
    expect(getPdfLocatorRectsForPage(parsedSingle!, 5)).toHaveLength(2);
    expect(getPdfLocatorRectsForPage(parsedSingle!, 6)).toEqual([]);

    const multi = formatPdfRangeLocator([
      { page: 6, rects: [[72, 720, 300, 734]] },
      { page: 5, rects: [[72, 60, 540, 74]] },
    ]);
    expect(multi).toBe("pdf:v1:p5-6;r=5:72,60,540,74;6:72,720,300,734");

    const parsedMulti = parsePdfLocator(multi!);
    expect(parsedMulti).toEqual({
      kind: "range",
      startPage: 5,
      endPage: 6,
      pages: [
        { page: 5, rects: [[72, 60, 540, 74]] },
        { page: 6, rects: [[72, 720, 300, 734]] },
      ],
    });
    expect(getPdfLocatorPage(parsedMulti!)).toBe(5);
    expect(getPdfLocatorRectsForPage(parsedMulti!, 6)).toEqual([[72, 720, 300, 734]]);
  });

  it("normalizes inverted coordinates, filters zero-area rects, and returns null when empty", () => {
    expect(
      formatPdfRangeLocator([
        {
          page: 1,
          rects: [
            [10, 10, 10, 20],
            [20, 30, 10, 10],
          ],
        },
      ]),
    ).toBe("pdf:v1:p1;r=1:10,10,20,30");

    expect(formatPdfRangeLocator([{ page: 1, rects: [[10, 10, 10, 10]] }])).toBeNull();
    expect(formatPdfRangeLocator([])).toBeNull();
  });

  it("coalesces same-line glyph rects while keeping separate lines and columns distinct", () => {
    const coalesced = coalesceLineRects([
      // Zero-area <br> noise
      { left: 100, top: 10, right: 100, bottom: 24 },
      // Line 1: two nearby words (gap 4px <= 0.45 * 14 = 6.3px)
      { left: 50, top: 10, right: 110, bottom: 24 },
      { left: 114, top: 11, right: 180, bottom: 24 },
      // Line 1 right column: wide gap (80px > 6.3px) — must stay separate
      { left: 260, top: 10, right: 340, bottom: 24 },
      // Line 2: below line 1 (no vertical overlap)
      { left: 50, top: 28, right: 150, bottom: 42 },
      // Line 1 out-of-order overlapping glyph
      { left: 175, top: 10, right: 200, bottom: 24 },
    ]);

    expect(coalesced).toEqual([
      { left: 50, top: 10, right: 200, bottom: 24 },
      { left: 260, top: 10, right: 340, bottom: 24 },
      { left: 50, top: 28, right: 150, bottom: 42 },
    ]);
  });

  it("does not merge tall rotated margin slugs into overlapping horizontal body or footer lines", () => {
    // Reproduces US Constitution page 5 @ 50% zoom: horizontal body lines + bottom footer
    // overlapped vertically by a 90-degree rotated margin printer slug.
    const coalesced = coalesceLineRects([
      { left: 73.5, top: 329.5, right: 232.5, bottom: 334.5 },
      { left: 73.5, top: 334.5, right: 232.5, bottom: 339.5 },
      { left: 8.5, top: 336.3, right: 11, bottom: 387 },
      { left: 12.5, top: 382.75, right: 43.75, bottom: 386 },
      { left: 48.16, top: 382.75, right: 76.5, bottom: 386 },
    ]);

    expect(coalesced).toEqual([
      { left: 73.5, top: 329.5, right: 232.5, bottom: 334.5 },
      { left: 73.5, top: 334.5, right: 232.5, bottom: 339.5 },
      { left: 8.5, top: 336.3, right: 11, bottom: 387 },
      { left: 12.5, top: 382.75, right: 43.75, bottom: 386 },
      { left: 48.16, top: 382.75, right: 76.5, bottom: 386 },
    ]);
  });

  it("clips client rects to page bounds, coalesces, and converts to PDF user-space rects", () => {
    // Simple 2x viewport on a 612x792 pt page (y-flipped)
    const scale = 2;
    const pageHeight = 792;
    const viewport = {
      convertToPdfPoint: (x: number, y: number) => [x / scale, pageHeight - y / scale],
      convertToViewportPoint: (x: number, y: number) => [x * scale, (pageHeight - y) * scale],
    };

    const pageOrigin = { left: 100, top: 50, width: 612 * scale, height: pageHeight * scale };
    const pdfRects = clientRectsToPdfRects(
      [
        // Two spans on same line inside page
        { left: 200, top: 150, right: 300, bottom: 178 },
        { left: 304, top: 150, right: 420, bottom: 178 },
        // Outside page (e.g. another page in cross-page selection)
        { left: 200, top: 2000, right: 400, bottom: 2028 },
      ],
      pageOrigin,
      viewport,
    );

    expect(pdfRects).toEqual([[50, 728, 160, 742]]);
    expect(pdfRectToViewportRect(viewport, pdfRects[0])).toEqual({
      left: 100,
      top: 100,
      width: 220,
      height: 28,
    });
  });

  it("converts PDF rects into standard ISO 32000 QuadPoints", () => {
    expect(pdfRectToQuadPoints([72, 700, 540, 714.5])).toEqual([
      72, 714.5, 540, 714.5, 72, 700, 540, 700,
    ]);
    // Normalizes swapped corners
    expect(pdfRectToQuadPoints([540, 714.5, 72, 700])).toEqual([
      72, 714.5, 540, 714.5, 72, 700, 540, 700,
    ]);
  });

  it("parses legacy epubcfi and page:<idx> locators and rejects malformed inputs", () => {
    expect(parsePdfLocator("epubcfi(/6/2)")).toEqual({
      kind: "legacy",
      page: 1,
      raw: "epubcfi(/6/2)",
    });
    expect(parsePdfLocator("epubcfi(/6/10!/4/2/1:0)")).toEqual({
      kind: "legacy",
      page: 5,
      raw: "epubcfi(/6/10!/4/2/1:0)",
    });
    expect(parsePdfLocator("page:0")).toEqual({ kind: "legacy", page: 1, raw: "page:0" });
    expect(parsePdfLocator("page:14")).toEqual({ kind: "legacy", page: 15, raw: "page:14" });
    expect(parsePdfLocator("0")).toEqual({ kind: "legacy", page: 1, raw: "0" });

    // Malformed / rejected inputs
    const invalid = [
      "",
      "pdf:v1:",
      "pdf:v1:p0",
      "pdf:v1:p-1",
      "pdf:v1:p01",
      "pdf:v1:p5-3;r=5:0,0,10,10",
      "pdf:v1:p5;r=",
      "pdf:v1:p5;r=5:10,20,10,30", // zero width
      "pdf:v1:p5;r=5:20,10,10,30", // x2 < x1
      "pdf:v1:p5;r=5:10,20,30", // 3 coords
      "pdf:v1:p5;r=6:10,20,30,40", // page outside header
      "pdf:v1:p5-6;r=5:10,20,30,40", // endPage mismatch
      "pdf:v1:p5;r=5:10,20,30,40;5:50,60,70,80", // duplicate page
      "epubcfi(/6/0)",
      "epubcfi(/6/101)",
      "epubcfi(/6/102!)",
      "epubcfi(/6/102",
      "not-a-locator",
    ];
    for (const raw of invalid) {
      expect(parsePdfLocator(raw), `expected null for ${raw}`).toBeNull();
    }
  });

  it("matches pdf:v1 page locators against legacy PDF bookmarks without weakening EPUB CFI equality", () => {
    expect(isSamePdfPageLocator("pdf:v1:p5", "pdf:v1:p5")).toBe(true);
    expect(isSamePdfPageLocator("epubcfi(/6/10)", "pdf:v1:p5")).toBe(true);
    expect(isSamePdfPageLocator("epubcfi(/6/10!/4/2/1:0)", "pdf:v1:p5")).toBe(true);
    expect(isSamePdfPageLocator("page:4", "pdf:v1:p5")).toBe(true);
    expect(isSamePdfPageLocator("epubcfi(/6/10)", "pdf:v1:p6")).toBe(false);
    expect(isSamePdfPageLocator("epubcfi(/6/10!/4/2)", "epubcfi(/6/10!/4/8)")).toBe(false);
    expect(isSamePdfPageLocator("epubcfi(/6/10!/4/2)", "epubcfi(/6/10!/4/2)")).toBe(true);
  });

  it("parses iOS pdf:page locators into internal page/range rects while preserving desktop writes and rejecting unsafe values", () => {
    // Exact interoperability samples from /tmp/quill-370-interop.ilWHtpIq/locators.json
    expect(isPdfV1Locator("pdf:page:12")).toBe(false);
    expect(isPdfV1Locator("pdf:page:12:10.0,20.0,100.0,20.0")).toBe(false);
    expect(parsePdfLocator("pdf:page:12")).toEqual({ kind: "page", page: 12 });
    expect(parsePdfLocator("pdf:page:12:10.0,20.0,100.0,20.0")).toEqual({
      kind: "range",
      startPage: 12,
      endPage: 12,
      pages: [{ page: 12, rects: [[10, 20, 110, 40]] }],
    });
    expect(parsePdfLocator("pdf:v1:p12")).toEqual({ kind: "page", page: 12 });
    expect(parsePdfLocator("pdf:v1:p12;r=12:10,20,110,40")).toEqual({
      kind: "range",
      startPage: 12,
      endPage: 12,
      pages: [{ page: 12, rects: [[10, 20, 110, 40]] }],
    });
    expect(
      parsePdfLocator("pdf:v1:p12-13;r=12:10,20,110,40|12,4,100,16;13:30,680,66,702"),
    ).toEqual({
      kind: "range",
      startPage: 12,
      endPage: 13,
      pages: [
        {
          page: 12,
          rects: [
            [10, 20, 110, 40],
            [12, 4, 100, 16],
          ],
        },
        { page: 13, rects: [[30, 680, 66, 702]] },
      ],
    });

    // Negative origin (valid PDF bleed/CropBox) and -0 normalization
    expect(parsePdfLocator("pdf:page:1:-0,-5.5,12.5,20")).toEqual({
      kind: "range",
      startPage: 1,
      endPage: 1,
      pages: [{ page: 1, rects: [[0, -5.5, 12.5, 14.5]] }],
    });

    // Desktop writers continue emitting pdf:v1:*
    expect(formatPdfPageLocator(12)).toBe("pdf:v1:p12");
    expect(formatPdfRangeLocator([{ page: 12, rects: [[10, 20, 110, 40]] }])).toBe(
      "pdf:v1:p12;r=12:10,20,110,40",
    );

    // Bookmark/page equivalence across iOS pdf:page:, desktop pdf:v1:, and legacy forms
    expect(isSamePdfPageLocator("pdf:page:12", "pdf:v1:p12")).toBe(true);
    expect(isSamePdfPageLocator("pdf:page:12:10.0,20.0,100.0,20.0", "pdf:v1:p12")).toBe(true);
    expect(isSamePdfPageLocator("pdf:page:12", "pdf:page:12:10.0,20.0,100.0,20.0")).toBe(true);
    expect(isSamePdfPageLocator("pdf:page:12", "epubcfi(/6/24)")).toBe(true);
    expect(isSamePdfPageLocator("pdf:page:12", "page:11")).toBe(true);
    expect(isSamePdfPageLocator("pdf:page:12", "pdf:v1:p13")).toBe(false);
    expect(isSamePdfPageLocator("pdf:page:12", "pdf:page:bad")).toBe(false);

    // Malformed & unsafe numeric rejections
    const invalidPhone = [
      "pdf:page:",
      "pdf:page:0",
      "pdf:page:-1",
      "pdf:page:01",
      "pdf:page:012",
      "pdf:page:12.5",
      "pdf:page:9007199254740992", // MAX_SAFE_INTEGER + 1
      "pdf:page:12:",
      "pdf:page:12:10,20,100",
      "pdf:page:12:10,20,100,20,5",
      "pdf:page:12:10,20,0,20", // zero width
      "pdf:page:12:10,20,100,0", // zero height
      "pdf:page:12:10,20,-10,20", // negative width
      "pdf:page:12:10,20,100,-20", // negative height
      "pdf:page:12:10,20,NaN,20",
      "pdf:page:12:10,20,Infinity,20",
      "pdf:page:12:1e2,20,100,20",
      "pdf:page:12:+10,20,100,20",
      "pdf:page:12:10.,20,100,20",
      "pdf:page:12:10, 20, 100, 20",
      "pdf:page:12:9007199254740991,20,10,20", // x2 exceeds MAX_SAFE_INTEGER
      "pdf:page:12:9007199254740990,20,0.00001,20", // precision loss (x2 <= x1)
      "pdf:page:12:99999999999999999999,0,10,10", // unsafe coord magnitude
      "pdf:page:12:10,20,100,20|30,40,50,60",
      "pdf:page:12:10,20,100,20;13:10,20,100,20",
      "pdf:page:0:10,20,100,20",
      "PDF:page:12",
      "pdf:v1:p12;r=12:0,0,99999999999999999999,10",
    ];
    for (const raw of invalidPhone) {
      expect(parsePdfLocator(raw), `expected null for ${raw}`).toBeNull();
    }
  });
});
