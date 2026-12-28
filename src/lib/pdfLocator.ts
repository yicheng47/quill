export type PdfRect = readonly [number, number, number, number];

export type PdfQuadPoints = readonly [
  number,
  number,
  number,
  number,
  number,
  number,
  number,
  number,
];

export interface PdfPageRects {
  page: number;
  rects: PdfRect[];
}

export type ParsedPdfLocator =
  | { kind: "page"; page: number }
  | { kind: "range"; startPage: number; endPage: number; pages: PdfPageRects[] }
  | { kind: "legacy"; page: number; raw: string };

export interface ClientBox {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export interface PdfPointConverter {
  convertToPdfPoint(x: number, y: number): number[];
}

export interface ViewportPointConverter {
  convertToViewportPoint(x: number, y: number): number[];
}

const PDF_V1_PREFIX = "pdf:v1:";
const PDF_IOS_PAGE_PREFIX = "pdf:page:";
const PDF_PAGE_RE = /^pdf:v1:p([1-9]\d*)$/;
const PDF_RANGE_RE = /^pdf:v1:p([1-9]\d*)(?:-([1-9]\d*))?;r=(.+)$/;
const PDF_IOS_PAGE_RE = /^pdf:page:([1-9]\d*)$/;
const PDF_IOS_RECT_RE = /^pdf:page:([1-9]\d*):(.+)$/;
const LEGACY_EPUBCFI_RE = /^epubcfi\(\/6\/(\d+)(?:\[[^\]]*\])?(?:!\/.+)?\)$/;
const LEGACY_PAGE_RE = /^(?:page:)?(\d+)$/i;
const COORD_RE = /^-?(?:\d+(?:\.\d+)?|\.\d+)$/;

function isSafeCoord(value: number): boolean {
  return Number.isFinite(value) && Math.abs(value) <= Number.MAX_SAFE_INTEGER;
}

function normalizeZero(value: number): number {
  return Object.is(value, -0) ? 0 : value;
}

function roundCoord(value: number): number {
  const rounded = Math.round(value * 100) / 100;
  return Object.is(rounded, -0) ? 0 : rounded;
}

function formatCoord(value: number): string {
  return String(roundCoord(value));
}

function normalizePdfRect(rect: PdfRect): PdfRect | null {
  const [rawX1, rawY1, rawX2, rawY2] = rect;
  if (
    !Number.isFinite(rawX1) ||
    !Number.isFinite(rawY1) ||
    !Number.isFinite(rawX2) ||
    !Number.isFinite(rawY2)
  ) {
    return null;
  }
  const x1 = roundCoord(Math.min(rawX1, rawX2));
  const y1 = roundCoord(Math.min(rawY1, rawY2));
  const x2 = roundCoord(Math.max(rawX1, rawX2));
  const y2 = roundCoord(Math.max(rawY1, rawY2));
  if (x2 <= x1 || y2 <= y1) return null;
  return [x1, y1, x2, y2];
}

function comparePdfRectsTopToBottom(a: PdfRect, b: PdfRect): number {
  if (a[3] !== b[3]) return b[3] - a[3];
  if (a[0] !== b[0]) return a[0] - b[0];
  if (a[1] !== b[1]) return b[1] - a[1];
  return a[2] - b[2];
}

export function isPdfV1Locator(raw: string): boolean {
  return raw.startsWith(PDF_V1_PREFIX);
}

export function formatPdfPageLocator(page: number): string {
  if (!Number.isSafeInteger(page) || page < 1) {
    throw new RangeError(`PDF page number must be a positive integer, got ${page}`);
  }
  return `${PDF_V1_PREFIX}p${page}`;
}

export function formatPdfRangeLocator(pages: readonly PdfPageRects[]): string | null {
  const grouped = new Map<number, PdfRect[]>();

  for (const entry of pages) {
    if (!Number.isSafeInteger(entry.page) || entry.page < 1) continue;
    for (const rawRect of entry.rects) {
      const normalized = normalizePdfRect(rawRect);
      if (!normalized) continue;
      const list = grouped.get(entry.page);
      if (list) {
        list.push(normalized);
      } else {
        grouped.set(entry.page, [normalized]);
      }
    }
  }

  if (grouped.size === 0) return null;

  const sortedPages = Array.from(grouped.keys()).sort((a, b) => a - b);
  const startPage = sortedPages[0];
  const endPage = sortedPages[sortedPages.length - 1];
  const pageHeader = startPage === endPage ? `p${startPage}` : `p${startPage}-${endPage}`;

  const encodedPages = sortedPages.map((page) => {
    const rects = grouped.get(page)!;
    rects.sort(comparePdfRectsTopToBottom);
    const encodedRects = rects
      .map(([x1, y1, x2, y2]) => `${formatCoord(x1)},${formatCoord(y1)},${formatCoord(x2)},${formatCoord(y2)}`)
      .join("|");
    return `${page}:${encodedRects}`;
  });

  return `${PDF_V1_PREFIX}${pageHeader};r=${encodedPages.join(";")}`;
}

export function coalesceLineRects(rects: readonly ClientBox[]): ClientBox[] {
  const valid: ClientBox[] = [];
  for (const r of rects) {
    if (
      !Number.isFinite(r.left) ||
      !Number.isFinite(r.top) ||
      !Number.isFinite(r.right) ||
      !Number.isFinite(r.bottom)
    ) {
      continue;
    }
    const left = Math.min(r.left, r.right);
    const right = Math.max(r.left, r.right);
    const top = Math.min(r.top, r.bottom);
    const bottom = Math.max(r.top, r.bottom);
    if (right - left <= 0 || bottom - top <= 0) continue;
    valid.push({ left, top, right, bottom });
  }

  if (valid.length <= 1) return valid;

  // Group into visual lines where vertical overlap is >= 50% of the taller box,
  // so tall rotated margin text (e.g. vertical printer slugs) never merges with horizontal lines.
  valid.sort((a, b) => a.top - b.top || a.left - b.left);

  interface LineGroup {
    top: number;
    bottom: number;
    boxes: ClientBox[];
  }

  const lines: LineGroup[] = [];
  for (const box of valid) {
    let targetLine: LineGroup | null = null;
    let bestOverlapRatio = 0;

    for (const line of lines) {
      const overlap = Math.min(line.bottom, box.bottom) - Math.max(line.top, box.top);
      if (overlap <= 0) continue;
      const maxHeight = Math.max(line.bottom - line.top, box.bottom - box.top);
      const ratio = maxHeight > 0 ? overlap / maxHeight : 0;
      if (ratio >= 0.5 && ratio > bestOverlapRatio) {
        bestOverlapRatio = ratio;
        targetLine = line;
      }
    }

    if (targetLine) {
      targetLine.boxes.push(box);
      targetLine.top = Math.min(targetLine.top, box.top);
      targetLine.bottom = Math.max(targetLine.bottom, box.bottom);
    } else {
      lines.push({ top: box.top, bottom: box.bottom, boxes: [box] });
    }
  }

  const merged: ClientBox[] = [];
  for (const line of lines) {
    line.boxes.sort((a, b) => a.left - b.left || a.top - b.top);
    let current = { ...line.boxes[0] };
    for (let i = 1; i < line.boxes.length; i++) {
      const next = line.boxes[i];
      const curHeight = current.bottom - current.top;
      const nextHeight = next.bottom - next.top;
      const overlap = Math.min(current.bottom, next.bottom) - Math.max(current.top, next.top);
      const maxHeight = Math.max(curHeight, nextHeight);
      const verticalRatio = maxHeight > 0 ? overlap / maxHeight : 0;
      const minHeight = Math.min(curHeight, nextHeight);
      const gap = next.left - current.right;
      if (verticalRatio >= 0.5 && gap <= 0.45 * minHeight) {
        current = {
          left: Math.min(current.left, next.left),
          top: Math.min(current.top, next.top),
          right: Math.max(current.right, next.right),
          bottom: Math.max(current.bottom, next.bottom),
        };
      } else {
        merged.push(current);
        current = { ...next };
      }
    }
    merged.push(current);
  }

  merged.sort((a, b) => a.top - b.top || a.left - b.left);
  return merged;
}

export function clientRectsToPdfRects(
  clientRects: readonly ClientBox[],
  pageClientOrigin: { left: number; top: number; width: number; height: number },
  viewport: PdfPointConverter,
): PdfRect[] {
  const pageRight = pageClientOrigin.left + pageClientOrigin.width;
  const pageBottom = pageClientOrigin.top + pageClientOrigin.height;
  const clipped: ClientBox[] = [];

  for (const r of clientRects) {
    const left = Math.max(pageClientOrigin.left, Math.min(r.left, r.right));
    const right = Math.min(pageRight, Math.max(r.left, r.right));
    const top = Math.max(pageClientOrigin.top, Math.min(r.top, r.bottom));
    const bottom = Math.min(pageBottom, Math.max(r.top, r.bottom));
    if (right - left <= 0 || bottom - top <= 0) continue;
    clipped.push({
      left: left - pageClientOrigin.left,
      top: top - pageClientOrigin.top,
      right: right - pageClientOrigin.left,
      bottom: bottom - pageClientOrigin.top,
    });
  }

  const coalesced = coalesceLineRects(clipped);
  const pdfRects: PdfRect[] = [];
  for (const box of coalesced) {
    const [px1, py1] = viewport.convertToPdfPoint(box.left, box.top);
    const [px2, py2] = viewport.convertToPdfPoint(box.right, box.bottom);
    const normalized = normalizePdfRect([px1, py1, px2, py2]);
    if (normalized) {
      pdfRects.push(normalized);
    }
  }
  pdfRects.sort(comparePdfRectsTopToBottom);
  return pdfRects;
}

/**
 * ISO 32000 QuadPoints order: top-left, top-right, bottom-left, bottom-right.
 */
export function pdfRectToQuadPoints(rect: PdfRect): PdfQuadPoints {
  const x1 = Math.min(rect[0], rect[2]);
  const y1 = Math.min(rect[1], rect[3]);
  const x2 = Math.max(rect[0], rect[2]);
  const y2 = Math.max(rect[1], rect[3]);
  return [x1, y2, x2, y2, x1, y1, x2, y1];
}

export function pdfRectToViewportRect(
  viewport: ViewportPointConverter,
  rect: PdfRect,
): { left: number; top: number; width: number; height: number } {
  const [vx1, vy1] = viewport.convertToViewportPoint(rect[0], rect[1]);
  const [vx2, vy2] = viewport.convertToViewportPoint(rect[2], rect[3]);
  return {
    left: Math.min(vx1, vx2),
    top: Math.min(vy1, vy2),
    width: Math.abs(vx2 - vx1),
    height: Math.abs(vy2 - vy1),
  };
}

export function parsePdfLocator(raw: string): ParsedPdfLocator | null {
  if (!raw) return null;

  if (raw.startsWith(PDF_V1_PREFIX)) {
    const pageMatch = PDF_PAGE_RE.exec(raw);
    if (pageMatch) {
      const page = Number.parseInt(pageMatch[1], 10);
      if (!Number.isSafeInteger(page) || page < 1) return null;
      return { kind: "page", page };
    }

    const rangeMatch = PDF_RANGE_RE.exec(raw);
    if (!rangeMatch) return null;

    const startPage = Number.parseInt(rangeMatch[1], 10);
    const endPage = rangeMatch[2] ? Number.parseInt(rangeMatch[2], 10) : startPage;
    if (
      !Number.isSafeInteger(startPage) ||
      !Number.isSafeInteger(endPage) ||
      startPage < 1 ||
      endPage < startPage
    ) {
      return null;
    }

    const rawSegments = rangeMatch[3].split(";");
    if (rawSegments.length === 0) return null;

    const pages: PdfPageRects[] = [];
    const seenPages = new Set<number>();

    for (const seg of rawSegments) {
      const colonIdx = seg.indexOf(":");
      if (colonIdx <= 0) return null;
      const pageStr = seg.slice(0, colonIdx);
      const rectsStr = seg.slice(colonIdx + 1);
      if (!/^[1-9]\d*$/.test(pageStr) || !rectsStr) return null;

      const page = Number.parseInt(pageStr, 10);
      if (
        !Number.isSafeInteger(page) ||
        page < startPage ||
        page > endPage ||
        seenPages.has(page)
      ) {
        return null;
      }
      seenPages.add(page);

      const rectTokens = rectsStr.split("|");
      const rects: PdfRect[] = [];
      for (const token of rectTokens) {
        const parts = token.split(",");
        if (parts.length !== 4) return null;
        if (!parts.every((part) => COORD_RE.test(part))) return null;
        const [x1, y1, x2, y2] = parts.map(Number);
        if (
          !isSafeCoord(x1) ||
          !isSafeCoord(y1) ||
          !isSafeCoord(x2) ||
          !isSafeCoord(y2) ||
          x2 <= x1 ||
          y2 <= y1
        ) {
          return null;
        }
        rects.push([normalizeZero(x1), normalizeZero(y1), normalizeZero(x2), normalizeZero(y2)]);
      }

      if (rects.length === 0) return null;
      pages.push({ page, rects });
    }

    if (pages.length === 0) return null;
    pages.sort((a, b) => a.page - b.page);
    if (pages[0].page !== startPage || pages[pages.length - 1].page !== endPage) {
      return null;
    }
    return { kind: "range", startPage, endPage, pages };
  }

  // Read-side interop for iOS PDF locators (`pdf:page:<1-based-page>` and
  // `pdf:page:<1-based-page>:<x>,<y>,<width>,<height>` in PDF user space).
  if (raw.startsWith(PDF_IOS_PAGE_PREFIX)) {
    const pageMatch = PDF_IOS_PAGE_RE.exec(raw);
    if (pageMatch) {
      const page = Number.parseInt(pageMatch[1], 10);
      if (!Number.isSafeInteger(page) || page < 1) return null;
      return { kind: "page", page };
    }

    const rectMatch = PDF_IOS_RECT_RE.exec(raw);
    if (!rectMatch) return null;

    const page = Number.parseInt(rectMatch[1], 10);
    if (!Number.isSafeInteger(page) || page < 1) return null;

    const parts = rectMatch[2].split(",");
    if (parts.length !== 4 || !parts.every((part) => COORD_RE.test(part))) {
      return null;
    }
    const [rawX, rawY, rawWidth, rawHeight] = parts.map(Number);
    if (
      !isSafeCoord(rawX) ||
      !isSafeCoord(rawY) ||
      !isSafeCoord(rawWidth) ||
      !isSafeCoord(rawHeight) ||
      rawWidth <= 0 ||
      rawHeight <= 0
    ) {
      return null;
    }
    const x1 = normalizeZero(rawX);
    const y1 = normalizeZero(rawY);
    const x2 = normalizeZero(x1 + rawWidth);
    const y2 = normalizeZero(y1 + rawHeight);
    if (!isSafeCoord(x2) || !isSafeCoord(y2) || x2 <= x1 || y2 <= y1) {
      return null;
    }
    return {
      kind: "range",
      startPage: page,
      endPage: page,
      pages: [{ page, rects: [[x1, y1, x2, y2]] }],
    };
  }

  const cfiMatch = LEGACY_EPUBCFI_RE.exec(raw);
  if (cfiMatch) {
    const step = Number.parseInt(cfiMatch[1], 10);
    if (!Number.isSafeInteger(step) || step < 2 || step % 2 !== 0) return null;
    return { kind: "legacy", page: step / 2, raw };
  }

  const legacyPageMatch = LEGACY_PAGE_RE.exec(raw);
  if (legacyPageMatch) {
    const zeroBased = Number.parseInt(legacyPageMatch[1], 10);
    if (!Number.isSafeInteger(zeroBased) || zeroBased < 0) return null;
    return { kind: "legacy", page: zeroBased + 1, raw };
  }

  return null;
}

export function getPdfLocatorPage(parsed: ParsedPdfLocator): number {
  return parsed.kind === "range" ? parsed.startPage : parsed.page;
}

export function getPdfLocatorRectsForPage(
  parsed: ParsedPdfLocator,
  page: number,
): PdfRect[] {
  if (parsed.kind !== "range") return [];
  const entry = parsed.pages.find((p) => p.page === page);
  return entry ? entry.rects : [];
}

function isExplicitPdfLocator(raw: string): boolean {
  return raw.startsWith(PDF_V1_PREFIX) || raw.startsWith(PDF_IOS_PAGE_PREFIX);
}

/**
 * Compare two saved bookmark/location identifiers: exact string equality for all
 * formats, plus page-level equivalence whenever either locator is an explicit
 * PDF locator (`pdf:v1:` or iOS `pdf:page:`), so phone and legacy PDF bookmarks
 * match desktop `pdf:v1:p<n>` without altering exact EPUB CFI matching.
 */
export function isSamePdfPageLocator(a: string, b: string): boolean {
  if (a === b) return true;
  if (!isExplicitPdfLocator(a) && !isExplicitPdfLocator(b)) return false;
  const parsedA = parsePdfLocator(a);
  const parsedB = parsePdfLocator(b);
  if (!parsedA || !parsedB) return false;
  return getPdfLocatorPage(parsedA) === getPdfLocatorPage(parsedB);
}
