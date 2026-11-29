import * as pdfjsLib from "pdfjs-dist";
import type { DocumentInitParameters } from "pdfjs-dist/types/src/display/api";
import pdfWorkerUrl from "pdfjs-dist/build/pdf.worker.min.mjs?url";

let workerConfigured = false;

export function ensurePdfjsWorkerConfigured(): void {
  if (workerConfigured) return;
  pdfjsLib.GlobalWorkerOptions.workerSrc = pdfWorkerUrl;
  workerConfigured = true;
}

function resolvePdfAssetUrl(subdir: string): string {
  const assetPath = `/pdfjs-assets/${subdir}/`;
  if (
    typeof window !== "undefined" &&
    window.location?.origin &&
    window.location.origin !== "null"
  ) {
    return new URL(assetPath, window.location.origin).href;
  }
  return assetPath;
}

export function getPdfDocumentBaseOptions(): Pick<
  DocumentInitParameters,
  | "cMapUrl"
  | "cMapPacked"
  | "standardFontDataUrl"
  | "wasmUrl"
  | "iccUrl"
  | "enableXfa"
> {
  return {
    cMapUrl: resolvePdfAssetUrl("cmaps"),
    cMapPacked: true,
    standardFontDataUrl: resolvePdfAssetUrl("standard_fonts"),
    wasmUrl: resolvePdfAssetUrl("wasm"),
    iccUrl: resolvePdfAssetUrl("iccs"),
    enableXfa: false,
  };
}

export { pdfjsLib };
