import type { ReaderTheme } from "../../components/ReaderSettings";

export interface PdfThemeAppearance {
  effectivePageTheme: ReaderTheme;
  isDarkPage: boolean;
  gutterBg: string;
  pageBg: string;
  canvasTint: string | null;
}

export interface PdfPoint {
  x: number;
  y: number;
}

export interface PdfImageQuad {
  /** Parallelogram vertices in perimeter order: topLeft -> topRight -> bottomRight -> bottomLeft. */
  points: [PdfPoint, PdfPoint, PdfPoint, PdfPoint];
  /** Integer pixel bounding box clamped to [0, canvasWidth] x [0, canvasHeight]. */
  bbox: {
    x: number;
    y: number;
    width: number;
    height: number;
  };
  /** Area of the parallelogram in canvas pixels. */
  area: number;
  /** Fraction of total canvas area (0..1). */
  areaFraction: number;
}

export type ImageRegionClassification = "monochrome-scan" | "preserve-color";

export const DARK_PAGE_RGB: readonly [number, number, number] = [26, 24, 22]; // #1A1816
export const DARK_INK_RGB: readonly [number, number, number] = [219, 210, 196]; // #DBD2C4
export const PRESERVE_COLOR_BRIGHTNESS = 0.88;

const MIN_IMAGE_SIDE_PX = 24;
const MIN_IMAGE_AREA_PX = MIN_IMAGE_SIDE_PX * MIN_IMAGE_SIDE_PX;
const SMALL_AREA_FRACTION = 0.005;
const MAX_SAMPLE_AXIS = 16;
const CHROMATIC_PIXEL_THRESHOLD = 0.18;
const LIGHT_PIXEL_LUMA = 0.65;
const BRIGHT_PAPER_LUMA = 0.8;
const DARK_INK_LUMA = 0.4;
const PAPER_CLUSTER_RADIUS = 0.06;
const LIGHT_BACKGROUND_MIN_RATIO = 0.4;
const WARM_PAPER_MIN_HUE_CHROMA = 0.08;
const WARM_PAPER_MAX_MEAN_CHROMA = 0.26;
const WARM_PAPER_VIVID_CHROMA = 0.35;
const WARM_PAPER_MAX_VIVID_RATIO = 0.04;
const WARM_PAPER_MIN_TINTED_LIGHT_RATIO = 0.5;
const WARM_PAPER_MIN_HUE_CONCENTRATION = 0.9;
const WARM_PAPER_MIN_HUE_DEG = 15;
const WARM_PAPER_MAX_HUE_DEG = 75;
const WARM_PAPER_MIN_CLUSTER_RATIO = 0.6;
const WARM_PAPER_MIN_BRIGHT_RATIO = 0.3;
const WARM_PAPER_MIN_BIMODAL_RATIO = 0.52;
const MONO_NEUTRAL_CHROMA_BYTES = 16;
const WARM_PAPER_MAX_PIXEL_CHROMA_BYTES = 90;
const SCAN_WHITE_POINT_MIN = 0.75;
const CLIP_EDGE_INSET_PX = 1.5;
const INV_255 = 1 / 255;
const TWO_PI = Math.PI * 2;
const RAD_TO_DEG = 180 / Math.PI;

const DARK_PAGE_R = DARK_PAGE_RGB[0];
const DARK_PAGE_G = DARK_PAGE_RGB[1];
const DARK_PAGE_B = DARK_PAGE_RGB[2];
const DARK_DELTA_R = DARK_INK_RGB[0] - DARK_PAGE_R;
const DARK_DELTA_G = DARK_INK_RGB[1] - DARK_PAGE_G;
const DARK_DELTA_B = DARK_INK_RGB[2] - DARK_PAGE_B;

// Precomputed Ember ramp for achromatic (grayscale) pixels.
const GRAY_R = new Uint8Array(256);
const GRAY_G = new Uint8Array(256);
const GRAY_B = new Uint8Array(256);
for (let v = 0; v < 256; v++) {
  const t = 1 - v * INV_255;
  GRAY_R[v] = Math.round(DARK_PAGE_R + DARK_DELTA_R * t);
  GRAY_G[v] = Math.round(DARK_PAGE_G + DARK_DELTA_G * t);
  GRAY_B[v] = Math.round(DARK_PAGE_B + DARK_DELTA_B * t);
}

// Precomputed 0.88 brightness LUT for fast buffer-fallback dimming.
const DIM_LUT = new Uint8Array(256);
for (let v = 0; v < 256; v++) {
  DIM_LUT[v] = Math.round(v * PRESERVE_COLOR_BRIGHTNESS);
}

export function resolvePdfThemeAppearance(
  theme: ReaderTheme,
  adaptPageColors: boolean,
): PdfThemeAppearance {
  switch (theme) {
    case "paper":
      return adaptPageColors
        ? {
            effectivePageTheme: "paper",
            isDarkPage: false,
            gutterBg: "#EAE0CC",
            pageBg: "#F4ECD8",
            canvasTint: "#F4ECD8",
          }
        : {
            effectivePageTheme: "original",
            isDarkPage: false,
            gutterBg: "#EAE0CC",
            pageBg: "#FFFFFF",
            canvasTint: null,
          };
    case "quiet":
      return adaptPageColors
        ? {
            effectivePageTheme: "quiet",
            isDarkPage: false,
            gutterBg: "#D2D2D8",
            pageBg: "#E4E4E8",
            canvasTint: "#E4E4E8",
          }
        : {
            effectivePageTheme: "original",
            isDarkPage: false,
            gutterBg: "#D2D2D8",
            pageBg: "#FFFFFF",
            canvasTint: null,
          };
    case "dark":
      return adaptPageColors
        ? {
            effectivePageTheme: "dark",
            isDarkPage: true,
            gutterBg: "#0F0E0D",
            pageBg: "#1A1816",
            canvasTint: null,
          }
        : {
            effectivePageTheme: "original",
            isDarkPage: false,
            gutterBg: "#0F0E0D",
            pageBg: "#FFFFFF",
            canvasTint: null,
          };
    default:
      return {
        effectivePageTheme: "original",
        isDarkPage: false,
        gutterBg: "#EFEBF7",
        pageBg: "#FFFFFF",
        canvasTint: null,
      };
  }
}

export function extractImageQuads(
  imageCoordinates: ArrayLike<number> | null | undefined,
  canvasWidth: number,
  canvasHeight: number,
): PdfImageQuad[] {
  if (
    !imageCoordinates ||
    imageCoordinates.length < 6 ||
    !Number.isFinite(canvasWidth) ||
    !Number.isFinite(canvasHeight) ||
    canvasWidth <= 0 ||
    canvasHeight <= 0
  ) {
    return [];
  }

  const canvasArea = canvasWidth * canvasHeight;
  const quads: PdfImageQuad[] = [];

  for (let i = 0; i + 5 < imageCoordinates.length; i += 6) {
    const nx0 = imageCoordinates[i];
    const ny0 = imageCoordinates[i + 1];
    const nx1 = imageCoordinates[i + 2];
    const ny1 = imageCoordinates[i + 3];
    const nx2 = imageCoordinates[i + 4];
    const ny2 = imageCoordinates[i + 5];

    if (
      !Number.isFinite(nx0) ||
      !Number.isFinite(ny0) ||
      !Number.isFinite(nx1) ||
      !Number.isFinite(ny1) ||
      !Number.isFinite(nx2) ||
      !Number.isFinite(ny2)
    ) {
      continue;
    }

    // pdfjs-dist CanvasImagesTracker encodes [topLeft, bottomLeft, topRight] normalized to canvas dimensions.
    const topLeft: PdfPoint = { x: nx0 * canvasWidth, y: ny0 * canvasHeight };
    const bottomLeft: PdfPoint = { x: nx1 * canvasWidth, y: ny1 * canvasHeight };
    const topRight: PdfPoint = { x: nx2 * canvasWidth, y: ny2 * canvasHeight };
    const bottomRight: PdfPoint = {
      x: bottomLeft.x + topRight.x - topLeft.x,
      y: bottomLeft.y + topRight.y - topLeft.y,
    };

    const minX = Math.min(topLeft.x, bottomLeft.x, topRight.x, bottomRight.x);
    const maxX = Math.max(topLeft.x, bottomLeft.x, topRight.x, bottomRight.x);
    const minY = Math.min(topLeft.y, bottomLeft.y, topRight.y, bottomRight.y);
    const maxY = Math.max(topLeft.y, bottomLeft.y, topRight.y, bottomRight.y);

    const bx0 = Math.max(0, Math.floor(minX));
    const by0 = Math.max(0, Math.floor(minY));
    const bx1 = Math.min(canvasWidth, Math.ceil(maxX));
    const by1 = Math.min(canvasHeight, Math.ceil(maxY));
    const bw = bx1 - bx0;
    const bh = by1 - by0;

    if (bw < MIN_IMAGE_SIDE_PX || bh < MIN_IMAGE_SIDE_PX) {
      continue;
    }

    const area = Math.abs(
      (topRight.x - topLeft.x) * (bottomLeft.y - topLeft.y) -
        (topRight.y - topLeft.y) * (bottomLeft.x - topLeft.x),
    );
    if (!Number.isFinite(area) || area < MIN_IMAGE_AREA_PX) {
      continue;
    }

    quads.push({
      points: [topLeft, topRight, bottomRight, bottomLeft],
      bbox: { x: bx0, y: by0, width: bw, height: bh },
      area,
      areaFraction: Math.min(1, area / canvasArea),
    });
  }

  return quads;
}

interface ImageRegionAnalysis {
  classification: ImageRegionClassification;
  whitePoint: number;
  isWarmTinted: boolean;
}

function resolveScanWhitePointFromSorted(sortedLumas: Float32Array): number {
  const sampleCount = sortedLumas.length;
  if (sampleCount === 0) return 1;
  const p85 = sortedLumas[Math.min(sampleCount - 1, Math.floor((sampleCount - 1) * 0.85))];
  if (p85 < LIGHT_PIXEL_LUMA) {
    return 1;
  }
  return Math.max(SCAN_WHITE_POINT_MIN, Math.min(1, p85));
}

function hasPaperLikeTonalStructure(
  sortedLumas: Float32Array,
  brightPaperCount: number,
  darkInkCount: number,
): boolean {
  const sampleCount = sortedLumas.length;
  if (sampleCount === 0) return false;

  const brightPaperRatio = brightPaperCount / sampleCount;
  const darkInkRatio = darkInkCount / sampleCount;
  if (
    darkInkCount > 0 &&
    brightPaperRatio >= WARM_PAPER_MIN_BRIGHT_RATIO &&
    brightPaperRatio + darkInkRatio >= WARM_PAPER_MIN_BIMODAL_RATIO
  ) {
    return true;
  }

  // Uniform blank or lightly marked parchment (e.g. aged flyleaf) clusters tightly around its median light tone.
  let firstLight = sampleCount;
  for (let i = 0; i < sampleCount; i++) {
    if (sortedLumas[i] >= LIGHT_PIXEL_LUMA) {
      firstLight = i;
      break;
    }
  }
  const lightLen = sampleCount - firstLight;
  if (lightLen <= 0) return false;

  const lightMedian = sortedLumas[firstLight + ((lightLen - 1) >> 1)];
  let clusterCount = 0;
  for (let i = 0; i < sampleCount; i++) {
    if (Math.abs(sortedLumas[i] - lightMedian) <= PAPER_CLUSTER_RADIUS) {
      clusterCount += 1;
    }
  }
  return clusterCount / sampleCount >= WARM_PAPER_MIN_CLUSTER_RATIO;
}

function analyzeImageRegion(
  imageData: Pick<ImageData, "data" | "width" | "height">,
  quad: PdfImageQuad,
): ImageRegionAnalysis {
  const { data, width, height } = imageData;
  if (width <= 0 || height <= 0 || data.length < width * height * 4) {
    return { classification: "monochrome-scan", whitePoint: 1, isWarmTinted: false };
  }

  const [topLeft, topRight, , bottomLeft] = quad.points;
  const dxU = topRight.x - topLeft.x;
  const dyU = topRight.y - topLeft.y;
  const dxV = bottomLeft.x - topLeft.x;
  const dyV = bottomLeft.y - topLeft.y;

  const edgeU = Math.hypot(dxU, dyU);
  const edgeV = Math.hypot(dxV, dyV);
  const cols = Math.min(MAX_SAMPLE_AXIS, Math.max(1, Math.round(edgeU)));
  const rows = Math.min(MAX_SAMPLE_AXIS, Math.max(1, Math.round(edgeV)));
  const lumas = new Float32Array(rows * cols);
  const oneSixth = 1 / 6;

  let sampleCount = 0;
  let chromaSum = 0;
  let chromaticCount = 0;
  let vividCount = 0;
  let lightCount = 0;
  let brightPaperCount = 0;
  let darkInkCount = 0;
  let tintedLightCount = 0;
  let hueCount = 0;
  let hueCosSum = 0;
  let hueSinSum = 0;

  for (let row = 0; row < rows; row++) {
    const v = (row + 0.5) / rows;
    for (let col = 0; col < cols; col++) {
      const u = (col + 0.5) / cols;
      const px = Math.floor(topLeft.x + u * dxU + v * dxV);
      const py = Math.floor(topLeft.y + u * dyU + v * dyV);
      if (px < 0 || px >= width || py < 0 || py >= height) continue;

      const offset = (py * width + px) * 4;
      if (data[offset + 3] < 16) continue;

      const r = data[offset] * INV_255;
      const g = data[offset + 1] * INV_255;
      const b = data[offset + 2] * INV_255;
      const maxC = r > g ? (r > b ? r : b) : g > b ? g : b;
      const minC = r < g ? (r < b ? r : b) : g < b ? g : b;
      const chroma = maxC - minC;
      const luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;

      lumas[sampleCount] = luma;
      sampleCount += 1;
      chromaSum += chroma;
      if (chroma >= CHROMATIC_PIXEL_THRESHOLD) {
        chromaticCount += 1;
      }
      if (chroma >= WARM_PAPER_VIVID_CHROMA) {
        vividCount += 1;
      }
      if (luma >= BRIGHT_PAPER_LUMA) {
        brightPaperCount += 1;
      }
      if (luma < DARK_INK_LUMA) {
        darkInkCount += 1;
      }
      if (luma >= LIGHT_PIXEL_LUMA) {
        lightCount += 1;
        if (chroma >= WARM_PAPER_MIN_HUE_CHROMA) {
          tintedLightCount += 1;
        }
      }
      if (chroma >= WARM_PAPER_MIN_HUE_CHROMA) {
        let hue: number;
        if (maxC === r) {
          hue = ((g - b) / chroma + (g < b ? 6 : 0)) * oneSixth;
        } else if (maxC === g) {
          hue = ((b - r) / chroma + 2) * oneSixth;
        } else {
          hue = ((r - g) / chroma + 4) * oneSixth;
        }
        const rad = hue * TWO_PI;
        hueCosSum += Math.cos(rad);
        hueSinSum += Math.sin(rad);
        hueCount += 1;
      }
    }
  }

  if (sampleCount === 0) {
    return { classification: "monochrome-scan", whitePoint: 1, isWarmTinted: false };
  }

  const meanChroma = chromaSum / sampleCount;
  const chromaticRatio = chromaticCount / sampleCount;
  const vividRatio = vividCount / sampleCount;
  const lightRatio = lightCount / sampleCount;
  const tintedLightRatio = lightCount > 0 ? tintedLightCount / lightCount : 0;

  let isWarmHueUniform = false;
  if (tintedLightRatio >= WARM_PAPER_MIN_TINTED_LIGHT_RATIO && hueCount > 0) {
    const hueConcentration = Math.hypot(hueCosSum, hueSinSum) / hueCount;
    const meanHueDeg = (Math.atan2(hueSinSum, hueCosSum) * RAD_TO_DEG + 360) % 360;
    isWarmHueUniform =
      hueConcentration >= WARM_PAPER_MIN_HUE_CONCENTRATION &&
      meanHueDeg >= WARM_PAPER_MIN_HUE_DEG &&
      meanHueDeg <= WARM_PAPER_MAX_HUE_DEG;
  }

  // Small regions (< 0.5% of page area) must be clearly chromatic to avoid preserving tiny B&W icons/masks.
  if (quad.areaFraction < SMALL_AREA_FRACTION) {
    if (meanChroma >= 0.13 || chromaticRatio >= 0.15) {
      return { classification: "preserve-color", whitePoint: 1, isWarmTinted: false };
    }
    const sorted = lumas.subarray(0, sampleCount).sort();
    return {
      classification: "monochrome-scan",
      whitePoint: resolveScanWhitePointFromSorted(sorted),
      isWarmTinted: isWarmHueUniform,
    };
  }

  if (meanChroma < 0.13 && chromaticRatio < 0.06) {
    if (lightRatio >= LIGHT_BACKGROUND_MIN_RATIO) {
      const sorted = lumas.subarray(0, sampleCount).sort();
      return {
        classification: "monochrome-scan",
        whitePoint: resolveScanWhitePointFromSorted(sorted),
        isWarmTinted: isWarmHueUniform,
      };
    }
    return { classification: "preserve-color", whitePoint: 1, isWarmTinted: false };
  }

  // Aged yellowed parchment scans share a single uniform warm hue AND a paper-like tonal structure
  // (clustered blank/text parchment or bright paper + dark ink), distinguishing them from warm shaded gradients.
  if (
    lightRatio >= LIGHT_BACKGROUND_MIN_RATIO &&
    meanChroma < WARM_PAPER_MAX_MEAN_CHROMA &&
    vividRatio < WARM_PAPER_MAX_VIVID_RATIO &&
    isWarmHueUniform
  ) {
    const sorted = lumas.subarray(0, sampleCount).sort();
    if (hasPaperLikeTonalStructure(sorted, brightPaperCount, darkInkCount)) {
      return {
        classification: "monochrome-scan",
        whitePoint: resolveScanWhitePointFromSorted(sorted),
        isWarmTinted: true,
      };
    }
  }

  return { classification: "preserve-color", whitePoint: 1, isWarmTinted: false };
}

export function classifyImageRegion(
  imageData: Pick<ImageData, "data" | "width" | "height">,
  quad: PdfImageQuad,
): ImageRegionClassification {
  return analyzeImageRegion(imageData, quad).classification;
}

function remapChromaticPixel(
  data: Uint8ClampedArray,
  i: number,
  rByte: number,
  gByte: number,
  bByte: number,
): void {
  const oneSixth = 1 / 6;
  const oneThird = 1 / 3;
  const twoThirds = 2 / 3;

  const r = rByte * INV_255;
  const g = gByte * INV_255;
  const b = bByte * INV_255;
  const maxC = r > g ? (r > b ? r : b) : g > b ? g : b;
  const minC = r < g ? (r < b ? r : b) : g < b ? g : b;
  const d = maxC - minC;
  const sum = maxC + minC;
  const l = sum * 0.5;
  const s = l > 0.5 ? d / (2 - sum) : d / sum;

  let h: number;
  if (maxC === r) {
    h = ((g - b) / d + (g < b ? 6 : 0)) * oneSixth;
  } else if (maxC === g) {
    h = ((b - r) / d + 2) * oneSixth;
  } else {
    h = ((r - g) / d + 4) * oneSixth;
  }

  // Blend HSL lightness with Rec. 709 luma so dark-hued links (e.g. #0000EE) lift cleanly while preserving exact hue.
  const luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  const lInv = 1 - 0.5 * (l + luma);
  const q = lInv < 0.5 ? lInv * (1 + s) : lInv + s - lInv * s;
  const p = 2 * lInv - q;
  const qp6 = (q - p) * 6;

  let tr = h + oneThird;
  if (tr > 1) tr -= 1;
  const hr =
    tr < oneSixth ? p + qp6 * tr : tr < 0.5 ? q : tr < twoThirds ? p + qp6 * (twoThirds - tr) : p;

  const tg = h;
  const hg =
    tg < oneSixth ? p + qp6 * tg : tg < 0.5 ? q : tg < twoThirds ? p + qp6 * (twoThirds - tg) : p;

  let tb = h - oneThird;
  if (tb < 0) tb += 1;
  const hb =
    tb < oneSixth ? p + qp6 * tb : tb < 0.5 ? q : tb < twoThirds ? p + qp6 * (twoThirds - tb) : p;

  data[i] = (DARK_PAGE_R + DARK_DELTA_R * hr + 0.5) | 0;
  data[i + 1] = (DARK_PAGE_G + DARK_DELTA_G * hg + 0.5) | 0;
  data[i + 2] = (DARK_PAGE_B + DARK_DELTA_B * hb + 0.5) | 0;
}

function remapPixelSpan(
  data: Uint8ClampedArray,
  rowOffset: number,
  xStart: number,
  xEnd: number,
): void {
  const startByte = rowOffset + (xStart << 2);
  const endByte = rowOffset + (xEnd << 2);

  for (let i = startByte; i < endByte; i += 4) {
    const rByte = data[i];
    const gByte = data[i + 1];
    const bByte = data[i + 2];

    if (rByte === gByte && gByte === bByte) {
      data[i] = GRAY_R[rByte];
      data[i + 1] = GRAY_G[rByte];
      data[i + 2] = GRAY_B[rByte];
      continue;
    }

    remapChromaticPixel(data, i, rByte, gByte, bByte);
  }
}

function remapMonochromeSpan(
  data: Uint8ClampedArray,
  rowOffset: number,
  xStart: number,
  xEnd: number,
  whitePoint: number,
  isWarmTinted: boolean,
): void {
  const startByte = rowOffset + (xStart << 2);
  const endByte = rowOffset + (xEnd << 2);
  const invWhitePoint = whitePoint > 0 ? 1 / whitePoint : 1;
  const wr = 0.2126 * invWhitePoint;
  const wg = 0.7152 * invWhitePoint;
  const wb = 0.0722 * invWhitePoint;

  for (let i = startByte; i < endByte; i += 4) {
    const rByte = data[i];
    const gByte = data[i + 1];
    const bByte = data[i + 2];
    const maxB = rByte > gByte ? (rByte > bByte ? rByte : bByte) : gByte > bByte ? gByte : bByte;
    const minB = rByte < gByte ? (rByte < bByte ? rByte : bByte) : gByte < bByte ? gByte : bByte;
    const deltaB = maxB - minB;

    // Normalize neutral/near-gray scan pixels and warm parchment paper through the Ember luminance ramp,
    // while keeping clearly chromatic marks drawn over the scan (e.g. #0000EE links) hue-preserved.
    const isPaperOrNeutral =
      deltaB <= MONO_NEUTRAL_CHROMA_BYTES ||
      (isWarmTinted &&
        deltaB < WARM_PAPER_MAX_PIXEL_CHROMA_BYTES &&
        minB === bByte &&
        (maxB === rByte
          ? ((gByte - bByte) << 2) >= deltaB
          : ((gByte - rByte) << 2) <= deltaB));

    if (isPaperOrNeutral) {
      const luma = (rByte * wr + gByte * wg + bByte * wb + 0.5) | 0;
      const v = luma > 255 ? 255 : luma;
      data[i] = GRAY_R[v];
      data[i + 1] = GRAY_G[v];
      data[i + 2] = GRAY_B[v];
    } else {
      remapChromaticPixel(data, i, rByte, gByte, bByte);
    }
  }
}

function dimPixelSpan(
  data: Uint8ClampedArray,
  rowOffset: number,
  xStart: number,
  xEnd: number,
): void {
  const startByte = rowOffset + (xStart << 2);
  const endByte = rowOffset + (xEnd << 2);
  for (let i = startByte; i < endByte; i += 4) {
    data[i] = DIM_LUT[data[i]];
    data[i + 1] = DIM_LUT[data[i + 1]];
    data[i + 2] = DIM_LUT[data[i + 2]];
  }
}

function quadCoversCanvas(quad: PdfImageQuad, width: number, height: number): boolean {
  const [topLeft, topRight, , bottomLeft] = quad.points;
  const dxU = topRight.x - topLeft.x;
  const dyU = topRight.y - topLeft.y;
  const dxV = bottomLeft.x - topLeft.x;
  const dyV = bottomLeft.y - topLeft.y;
  const det = dxU * dyV - dyU * dxV;
  if (Math.abs(det) < 1e-6) return false;

  // Require actual coverage of all four canvas corners (tolerate only IEEE-754 rounding noise)
  // so narrow uncovered margins (e.g. 1–2px paper borders) still go through clipping and remapping.
  const eps = 1e-7;
  const cornersX = [0, width, width, 0];
  const cornersY = [0, 0, height, height];
  for (let c = 0; c < 4; c++) {
    const px = cornersX[c] - topLeft.x;
    const py = cornersY[c] - topLeft.y;
    const u = (px * dyV - py * dxV) / det;
    const v = (dxU * py - dyU * px) / det;
    if (u < -eps || u > 1 + eps || v < -eps || v > 1 + eps) {
      return false;
    }
  }
  return true;
}

interface ScanlineQuad {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
  x3: number;
  y3: number;
  minY: number;
  maxY: number;
}

interface MonochromeQuad {
  quad: PdfImageQuad;
  whitePoint: number;
  isWarmTinted: boolean;
}

interface MonochromeScanlineQuad extends ScanlineQuad {
  whitePoint: number;
  isWarmTinted: boolean;
}

interface FullCanvasMonochrome {
  whitePoint: number;
  isWarmTinted: boolean;
}

function buildScanlineQuad(quad: PdfImageQuad, insetPx: number): ScanlineQuad | null {
  const [topLeft, topRight, , bottomLeft] = quad.points;
  const dxU = topRight.x - topLeft.x;
  const dyU = topRight.y - topLeft.y;
  const dxV = bottomLeft.x - topLeft.x;
  const dyV = bottomLeft.y - topLeft.y;

  let mU = 0;
  let mV = 0;
  if (insetPx > 0) {
    const edgeU = Math.hypot(dxU, dyU);
    const edgeV = Math.hypot(dxV, dyV);
    if (edgeU <= insetPx * 2 || edgeV <= insetPx * 2) {
      return null;
    }
    mU = insetPx / edgeU;
    mV = insetPx / edgeV;
  }

  const x0 = topLeft.x + mU * dxU + mV * dxV;
  const y0 = topLeft.y + mU * dyU + mV * dyV;
  const x1 = topLeft.x + (1 - mU) * dxU + mV * dxV;
  const y1 = topLeft.y + (1 - mU) * dyU + mV * dyV;
  const x2 = topLeft.x + (1 - mU) * dxU + (1 - mV) * dxV;
  const y2 = topLeft.y + (1 - mU) * dyU + (1 - mV) * dyV;
  const x3 = topLeft.x + mU * dxU + (1 - mV) * dxV;
  const y3 = topLeft.y + mU * dyU + (1 - mV) * dyV;

  return {
    x0,
    y0,
    x1,
    y1,
    x2,
    y2,
    x3,
    y3,
    minY: Math.min(y0, y1, y2, y3),
    maxY: Math.max(y0, y1, y2, y3),
  };
}

function buildScanlineQuads(quads: PdfImageQuad[], insetPx: number): ScanlineQuad[] {
  const out: ScanlineQuad[] = [];
  for (const quad of quads) {
    const sq = buildScanlineQuad(quad, insetPx);
    if (sq) out.push(sq);
  }
  return out;
}

function buildMonochromeScanlineQuads(quads: MonochromeQuad[]): MonochromeScanlineQuad[] {
  const out: MonochromeScanlineQuad[] = [];
  for (const entry of quads) {
    const sq = buildScanlineQuad(entry.quad, 0);
    if (sq) out.push({ ...sq, whitePoint: entry.whitePoint, isWarmTinted: entry.isWarmTinted });
  }
  return out;
}

function intersectConvexQuadScanline(
  quad: ScanlineQuad,
  py: number,
  width: number,
  outMinMax: [number, number],
): boolean {
  let minX = Infinity;
  let maxX = -Infinity;
  let hits = 0;

  // Edge 0 -> 1
  if ((quad.y0 <= py && quad.y1 > py) || (quad.y1 <= py && quad.y0 > py)) {
    const x = quad.x0 + ((py - quad.y0) / (quad.y1 - quad.y0)) * (quad.x1 - quad.x0);
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    hits += 1;
  }
  // Edge 1 -> 2
  if ((quad.y1 <= py && quad.y2 > py) || (quad.y2 <= py && quad.y1 > py)) {
    const x = quad.x1 + ((py - quad.y1) / (quad.y2 - quad.y1)) * (quad.x2 - quad.x1);
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    hits += 1;
  }
  // Edge 2 -> 3
  if ((quad.y2 <= py && quad.y3 > py) || (quad.y3 <= py && quad.y2 > py)) {
    const x = quad.x2 + ((py - quad.y2) / (quad.y3 - quad.y2)) * (quad.x3 - quad.x2);
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    hits += 1;
  }
  // Edge 3 -> 0
  if ((quad.y3 <= py && quad.y0 > py) || (quad.y0 <= py && quad.y3 > py)) {
    const x = quad.x3 + ((py - quad.y3) / (quad.y0 - quad.y3)) * (quad.x0 - quad.x3);
    if (x < minX) minX = x;
    if (x > maxX) maxX = x;
    hits += 1;
  }

  if (hits < 2) return false;
  // Pixel x covers [x, x+1) with center at x+0.5: strictly inside [minX, maxX] -> ceil(minX - 0.5) .. floor(maxX + 0.5)
  const start = Math.max(0, Math.ceil(minX - 0.5));
  const end = Math.min(width, Math.floor(maxX + 0.5));
  if (end <= start) return false;
  outMinMax[0] = start;
  outMinMax[1] = end;
  return true;
}

function remapBackgroundInterval(
  data: Uint8ClampedArray,
  rowOffset: number,
  xStart: number,
  xEnd: number,
  monoStarts: Int32Array,
  monoEnds: Int32Array,
  monoWhitePoints: Float32Array,
  monoWarmFlags: Uint8Array,
  monoSpanCount: number,
  fullCanvasMono: FullCanvasMonochrome | null,
): void {
  if (fullCanvasMono !== null) {
    remapMonochromeSpan(
      data,
      rowOffset,
      xStart,
      xEnd,
      fullCanvasMono.whitePoint,
      fullCanvasMono.isWarmTinted,
    );
    return;
  }
  if (monoSpanCount === 0) {
    remapPixelSpan(data, rowOffset, xStart, xEnd);
    return;
  }

  let cursor = xStart;
  for (let i = 0; i < monoSpanCount; i++) {
    const s = monoStarts[i] < xStart ? xStart : monoStarts[i];
    const e = monoEnds[i] > xEnd ? xEnd : monoEnds[i];
    if (e <= cursor) continue;
    if (s >= xEnd) break;
    if (s > cursor) {
      remapPixelSpan(data, rowOffset, cursor, s);
      cursor = s;
    }
    if (e > cursor) {
      remapMonochromeSpan(
        data,
        rowOffset,
        cursor,
        e,
        monoWhitePoints[i],
        monoWarmFlags[i] === 1,
      );
      cursor = e;
    }
  }
  if (cursor < xEnd) {
    remapPixelSpan(data, rowOffset, cursor, xEnd);
  }
}

/**
 * Remaps all pixels outside `scanQuads` to Ember dark.
 * Monochrome scan regions normalize neutral/paper-colored pixels through the Ember luminance ramp
 * (scaled to paper white-point) while keeping clearly chromatic marks hue-preserved; other regions
 * use hue-preserving chromatic remapping. Inside `scanQuads`: skips work when `insideMode === "skip"`
 * (canvas clip/drawImage will overwrite), or dims in place by PRESERVE_COLOR_BRIGHTNESS
 * when `insideMode === "dim"` (buffer fallback).
 */
function applyEmberDarkRemapWithMask(
  data: Uint8ClampedArray,
  width: number,
  height: number,
  scanQuads: ScanlineQuad[],
  insideMode: "skip" | "dim",
  monoScanQuads: MonochromeScanlineQuad[],
  fullCanvasMono: FullCanvasMonochrome | null,
): void {
  if (scanQuads.length === 0 && monoScanQuads.length === 0) {
    if (fullCanvasMono !== null) {
      remapMonochromeSpan(
        data,
        0,
        0,
        width * height,
        fullCanvasMono.whitePoint,
        fullCanvasMono.isWarmTinted,
      );
    } else {
      remapPixelSpan(data, 0, 0, width * height);
    }
    return;
  }

  const quadCount = scanQuads.length;
  const spanStarts = new Int32Array(quadCount);
  const spanEnds = new Int32Array(quadCount);
  const monoCount = fullCanvasMono === null ? monoScanQuads.length : 0;
  const monoStarts = new Int32Array(monoCount);
  const monoEnds = new Int32Array(monoCount);
  const monoWhitePoints = new Float32Array(monoCount);
  const monoWarmFlags = new Uint8Array(monoCount);
  const bounds: [number, number] = [0, 0];

  for (let y = 0; y < height; y++) {
    const rowOffset = y * width * 4;
    const py = y + 0.5;
    let spanCount = 0;
    let monoSpanCount = 0;

    for (let q = 0; q < quadCount; q++) {
      const sq = scanQuads[q];
      if (py < sq.minY || py >= sq.maxY) continue;
      if (intersectConvexQuadScanline(sq, py, width, bounds)) {
        spanStarts[spanCount] = bounds[0];
        spanEnds[spanCount] = bounds[1];
        spanCount += 1;
      }
    }

    for (let m = 0; m < monoCount; m++) {
      const mq = monoScanQuads[m];
      if (py < mq.minY || py >= mq.maxY) continue;
      if (intersectConvexQuadScanline(mq, py, width, bounds)) {
        monoStarts[monoSpanCount] = bounds[0];
        monoEnds[monoSpanCount] = bounds[1];
        monoWhitePoints[monoSpanCount] = mq.whitePoint;
        monoWarmFlags[monoSpanCount] = mq.isWarmTinted ? 1 : 0;
        monoSpanCount += 1;
      }
    }

    // Insertion sort monochrome spans by start x when multiple scan quads overlap a scanline.
    for (let i = 1; i < monoSpanCount; i++) {
      const s = monoStarts[i];
      const e = monoEnds[i];
      const wp = monoWhitePoints[i];
      const wf = monoWarmFlags[i];
      let j = i - 1;
      while (j >= 0 && monoStarts[j] > s) {
        monoStarts[j + 1] = monoStarts[j];
        monoEnds[j + 1] = monoEnds[j];
        monoWhitePoints[j + 1] = monoWhitePoints[j];
        monoWarmFlags[j + 1] = monoWarmFlags[j];
        j -= 1;
      }
      monoStarts[j + 1] = s;
      monoEnds[j + 1] = e;
      monoWhitePoints[j + 1] = wp;
      monoWarmFlags[j + 1] = wf;
    }

    if (spanCount === 0) {
      remapBackgroundInterval(
        data,
        rowOffset,
        0,
        width,
        monoStarts,
        monoEnds,
        monoWhitePoints,
        monoWarmFlags,
        monoSpanCount,
        fullCanvasMono,
      );
      continue;
    }

    // Insertion sort spans by start x when multiple preserved quads overlap a scanline.
    for (let i = 1; i < spanCount; i++) {
      const s = spanStarts[i];
      const e = spanEnds[i];
      let j = i - 1;
      while (j >= 0 && spanStarts[j] > s) {
        spanStarts[j + 1] = spanStarts[j];
        spanEnds[j + 1] = spanEnds[j];
        j -= 1;
      }
      spanStarts[j + 1] = s;
      spanEnds[j + 1] = e;
    }

    let cursor = 0;
    for (let i = 0; i < spanCount; i++) {
      const s = spanStarts[i];
      const e = spanEnds[i];
      if (s > cursor) {
        remapBackgroundInterval(
          data,
          rowOffset,
          cursor,
          s,
          monoStarts,
          monoEnds,
          monoWhitePoints,
          monoWarmFlags,
          monoSpanCount,
          fullCanvasMono,
        );
        cursor = s;
      }
      if (e > cursor) {
        if (insideMode === "dim") {
          dimPixelSpan(data, rowOffset, cursor, e);
        }
        cursor = e;
      }
    }
    if (cursor < width) {
      remapBackgroundInterval(
        data,
        rowOffset,
        cursor,
        width,
        monoStarts,
        monoEnds,
        monoWhitePoints,
        monoWarmFlags,
        monoSpanCount,
        fullCanvasMono,
      );
    }
  }
}

export function applyImageSafeDarkTransform(
  canvas: HTMLCanvasElement,
  imageCoordinates?: ArrayLike<number> | null,
): boolean {
  const { width, height } = canvas;
  if (!width || !height) return false;

  const ctx = canvas.getContext("2d");
  if (
    !ctx ||
    typeof ctx.getImageData !== "function" ||
    typeof ctx.putImageData !== "function"
  ) {
    return false;
  }

  let imageData: ImageData;
  try {
    imageData = ctx.getImageData(0, 0, width, height);
  } catch {
    return false;
  }
  if (!imageData || !imageData.data) return false;

  const quads = extractImageQuads(imageCoordinates, width, height);
  const preservedQuads: PdfImageQuad[] = [];
  const monochromeQuads: MonochromeQuad[] = [];
  for (const quad of quads) {
    const analysis = analyzeImageRegion(imageData, quad);
    if (analysis.classification === "preserve-color") {
      preservedQuads.push(quad);
    } else {
      monochromeQuads.push({
        quad,
        whitePoint: analysis.whitePoint,
        isWarmTinted: analysis.isWarmTinted,
      });
    }
  }

  let fullCanvasMono: FullCanvasMonochrome | null = null;
  for (const entry of monochromeQuads) {
    if (quadCoversCanvas(entry.quad, width, height)) {
      fullCanvasMono =
        fullCanvasMono === null
          ? { whitePoint: entry.whitePoint, isWarmTinted: entry.isWarmTinted }
          : {
              whitePoint: Math.max(fullCanvasMono.whitePoint, entry.whitePoint),
              isWarmTinted: fullCanvasMono.isWarmTinted || entry.isWarmTinted,
            };
    }
  }

  if (preservedQuads.length === 0) {
    if (fullCanvasMono !== null) {
      remapMonochromeSpan(
        imageData.data,
        0,
        0,
        width * height,
        fullCanvasMono.whitePoint,
        fullCanvasMono.isWarmTinted,
      );
    } else if (monochromeQuads.length === 0) {
      remapPixelSpan(imageData.data, 0, 0, width * height);
    } else {
      const monoScanQuads = buildMonochromeScanlineQuads(monochromeQuads);
      applyEmberDarkRemapWithMask(imageData.data, width, height, [], "skip", monoScanQuads, null);
    }
    ctx.putImageData(imageData, 0, 0);
    return true;
  }

  const isFullCanvasPreserved = preservedQuads.some((quad) =>
    quadCoversCanvas(quad, width, height),
  );

  let unionX0 = width;
  let unionY0 = height;
  let unionX1 = 0;
  let unionY1 = 0;
  if (isFullCanvasPreserved) {
    unionX0 = 0;
    unionY0 = 0;
    unionX1 = width;
    unionY1 = height;
  } else {
    for (const quad of preservedQuads) {
      unionX0 = Math.min(unionX0, quad.bbox.x);
      unionY0 = Math.min(unionY0, quad.bbox.y);
      unionX1 = Math.max(unionX1, quad.bbox.x + quad.bbox.width);
      unionY1 = Math.max(unionY1, quad.bbox.y + quad.bbox.height);
    }
  }
  const unionW = unionX1 - unionX0;
  const unionH = unionY1 - unionY0;

  let tempCanvas: HTMLCanvasElement | null = null;
  let tempCtx: CanvasRenderingContext2D | null = null;
  if (
    unionW > 0 &&
    unionH > 0 &&
    typeof document !== "undefined" &&
    typeof ctx.drawImage === "function" &&
    typeof ctx.clip === "function"
  ) {
    tempCanvas = document.createElement("canvas");
    tempCtx = tempCanvas.getContext("2d");
  }

  if (tempCanvas && tempCtx && typeof tempCtx.drawImage === "function") {
    try {
      tempCanvas.width = unionW;
      tempCanvas.height = unionH;
      tempCtx.drawImage(canvas, unionX0, unionY0, unionW, unionH, 0, 0, unionW, unionH);

      if (isFullCanvasPreserved) {
        // Full-page preserved photo: skip JS pixel remapping and dim directly via canvas drawImage.
        ctx.save();
        if (typeof ctx.setTransform === "function") {
          ctx.setTransform(1, 0, 0, 1, 0, 0);
        }
        ctx.globalCompositeOperation = "source-over";
        ctx.globalAlpha = 1;
        ctx.filter = `brightness(${PRESERVE_COLOR_BRIGHTNESS})`;
        ctx.drawImage(tempCanvas, 0, 0, unionW, unionH, 0, 0, width, height);
        ctx.restore();
        return true;
      }

      // Skip remapping interior pixels of preserved quads (inset slightly so antialiased clip edges stay dark).
      const skipQuads = buildScanlineQuads(preservedQuads, CLIP_EDGE_INSET_PX);
      const monoScanQuads =
        fullCanvasMono !== null ? [] : buildMonochromeScanlineQuads(monochromeQuads);
      applyEmberDarkRemapWithMask(
        imageData.data,
        width,
        height,
        skipQuads,
        "skip",
        monoScanQuads,
        fullCanvasMono,
      );
      ctx.putImageData(imageData, 0, 0);

      for (const quad of preservedQuads) {
        ctx.save();
        if (typeof ctx.setTransform === "function") {
          ctx.setTransform(1, 0, 0, 1, 0, 0);
        }
        ctx.globalCompositeOperation = "source-over";
        ctx.globalAlpha = 1;
        ctx.beginPath();
        ctx.moveTo(quad.points[0].x, quad.points[0].y);
        ctx.lineTo(quad.points[1].x, quad.points[1].y);
        ctx.lineTo(quad.points[2].x, quad.points[2].y);
        ctx.lineTo(quad.points[3].x, quad.points[3].y);
        ctx.closePath();
        ctx.clip();
        ctx.filter = `brightness(${PRESERVE_COLOR_BRIGHTNESS})`;
        ctx.drawImage(
          tempCanvas,
          quad.bbox.x - unionX0,
          quad.bbox.y - unionY0,
          quad.bbox.width,
          quad.bbox.height,
          quad.bbox.x,
          quad.bbox.y,
          quad.bbox.width,
          quad.bbox.height,
        );
        ctx.restore();
      }
      return true;
    } finally {
      tempCanvas.width = 0;
      tempCanvas.height = 0;
    }
  }

  if (tempCanvas) {
    tempCanvas.width = 0;
    tempCanvas.height = 0;
  }

  // Fallback when offscreen 2D canvas snapshotting is unavailable: remap outside and dim inside in one pass.
  if (isFullCanvasPreserved) {
    dimPixelSpan(imageData.data, 0, 0, width * height);
    ctx.putImageData(imageData, 0, 0);
    return true;
  }

  const exactQuads = buildScanlineQuads(preservedQuads, 0);
  const monoScanQuads =
    fullCanvasMono !== null ? [] : buildMonochromeScanlineQuads(monochromeQuads);
  applyEmberDarkRemapWithMask(
    imageData.data,
    width,
    height,
    exactQuads,
    "dim",
    monoScanQuads,
    fullCanvasMono,
  );
  ctx.putImageData(imageData, 0, 0);
  return true;
}
