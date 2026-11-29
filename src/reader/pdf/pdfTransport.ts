import type {
  DocumentInitParameters,
  PDFDocumentLoadingTask,
  PDFDocumentProxy,
} from "pdfjs-dist/types/src/display/api";
import { ensurePdfjsWorkerConfigured, getPdfDocumentBaseOptions, pdfjsLib } from "./pdfjs";

export const PDF_RANGE_CHUNK_SIZE = 65536;

export interface ParsedContentRange {
  start: number;
  end: number;
  total: number;
}

export function parseContentRange(header: string | null): ParsedContentRange | null {
  if (!header) return null;
  const match = /^bytes\s+(\d+)-(\d+)\/(\d+)$/i.exec(header.trim());
  if (!match) return null;
  const start = Number.parseInt(match[1], 10);
  const end = Number.parseInt(match[2], 10);
  const total = Number.parseInt(match[3], 10);
  if (
    !Number.isSafeInteger(start) ||
    !Number.isSafeInteger(end) ||
    !Number.isSafeInteger(total) ||
    start < 0 ||
    end < start ||
    total <= 0 ||
    end >= total
  ) {
    return null;
  }
  return { start, end, total };
}

export interface FetchPdfRangeTransportOptions {
  fetchImpl?: typeof fetch;
  onRangeError?: (error: Error) => void;
}

export class FetchPdfRangeTransport extends pdfjsLib.PDFDataRangeTransport {
  private readonly fileUrl: string;
  private readonly fetchImpl: typeof fetch;
  private readonly onRangeError?: (error: Error) => void;
  private readonly inFlight = new Set<AbortController>();
  private aborted = false;

  constructor(
    fileUrl: string,
    length: number,
    initialData: Uint8Array | null,
    options: FetchPdfRangeTransportOptions = {},
  ) {
    // progressiveDone = true because we serve bytes purely via initialData + Range requests.
    super(length, initialData, true);
    this.fileUrl = fileUrl;
    this.fetchImpl = options.fetchImpl ?? globalThis.fetch.bind(globalThis);
    this.onRangeError = options.onRangeError;
  }

  get isAborted(): boolean {
    return this.aborted;
  }

  override requestDataRange(begin: number, end: number): void {
    if (this.aborted) return;
    const clampedEnd = Math.min(end, this.length);
    if (begin < 0 || clampedEnd <= begin) {
      this.reportError(new Error(`Invalid PDF byte range requested: ${begin}-${end}`));
      return;
    }

    const controller = new AbortController();
    this.inFlight.add(controller);

    const inclusiveEnd = clampedEnd - 1;
    void this.fetchImpl(this.fileUrl, {
      headers: { Range: `bytes=${begin}-${inclusiveEnd}` },
      signal: controller.signal,
    })
      .then(async (response) => {
        if (this.aborted || controller.signal.aborted) return;

        if (response.status === 206) {
          const contentRangeHeader = response.headers?.get("Content-Range") ?? null;
          const contentRange = parseContentRange(contentRangeHeader);
          if (
            !contentRange ||
            contentRange.start !== begin ||
            contentRange.end !== inclusiveEnd ||
            contentRange.total !== this.length
          ) {
            throw new Error(
              `Invalid 206 Content-Range for bytes=${begin}-${inclusiveEnd} (got ${contentRangeHeader ?? "missing"})`,
            );
          }
          const buf = await response.arrayBuffer();
          if (this.aborted || controller.signal.aborted) return;
          const bytes = new Uint8Array(buf);
          const expected = clampedEnd - begin;
          if (bytes.byteLength !== expected) {
            throw new Error(
              `Mismatched 206 range body for bytes=${begin}-${inclusiveEnd}: expected ${expected} bytes, got ${bytes.byteLength}`,
            );
          }
          this.onDataRange(begin, bytes);
          return;
        }

        if (response.status === 200) {
          const buf = await response.arrayBuffer();
          if (this.aborted || controller.signal.aborted) return;
          if (buf.byteLength < clampedEnd) {
            throw new Error(
              `Short 200 response for bytes=${begin}-${inclusiveEnd}: expected at least ${clampedEnd} bytes, got ${buf.byteLength}`,
            );
          }
          const sliced = new Uint8Array(buf.slice(begin, clampedEnd));
          this.onDataRange(begin, sliced);
          return;
        }

        throw new Error(`Failed to fetch PDF range bytes=${begin}-${inclusiveEnd} (${response.status})`);
      })
      .catch((err: unknown) => {
        if (this.aborted || controller.signal.aborted) return;
        const error = err instanceof Error ? err : new Error(String(err));
        this.reportError(error);
      })
      .finally(() => {
        this.inFlight.delete(controller);
      });
  }

  override abort(): void {
    if (this.aborted) return;
    this.aborted = true;
    for (const controller of this.inFlight) {
      controller.abort();
    }
    this.inFlight.clear();
  }

  private reportError(error: Error): void {
    if (this.aborted) return;
    this.abort();
    this.onRangeError?.(error);
  }
}

export interface OpenPdfDocumentOptions {
  signal?: AbortSignal;
  fetchImpl?: typeof fetch;
  getDocumentImpl?: (params: DocumentInitParameters) => PDFDocumentLoadingTask;
  chunkSize?: number;
  onRuntimeError?: (error: Error) => void;
}

export interface OpenedPdfDocument {
  pdf: PDFDocumentProxy;
  loadingTask: PDFDocumentLoadingTask;
  mode: "range" | "buffer";
  destroy: () => Promise<void>;
}

function createAbortError(): Error {
  const err = new Error("PDF loading aborted");
  err.name = "AbortError";
  return err;
}

export async function openPdfDocument(
  fileUrl: string,
  options: OpenPdfDocumentOptions = {},
): Promise<OpenedPdfDocument> {
  ensurePdfjsWorkerConfigured();

  const fetchImpl = options.fetchImpl ?? globalThis.fetch.bind(globalThis);
  const getDocumentImpl = options.getDocumentImpl ?? pdfjsLib.getDocument;
  const chunkSize = options.chunkSize ?? PDF_RANGE_CHUNK_SIZE;
  const probeController = new AbortController();

  if (options.signal?.aborted) {
    throw createAbortError();
  }

  let transport: FetchPdfRangeTransport | null = null;
  let loadingTask: PDFDocumentLoadingTask | null = null;
  let destroyed = false;
  let cleanupPromise: Promise<void> | null = null;
  let runtimeErrorReported = false;

  const cleanup = (): Promise<void> => {
    if (cleanupPromise) return cleanupPromise;
    destroyed = true;
    probeController.abort();
    transport?.abort();
    cleanupPromise = (async () => {
      if (loadingTask) {
        try {
          await loadingTask.destroy();
        } catch {
          // Ignore teardown errors when task already failed or was destroyed.
        }
      }
    })();
    return cleanupPromise;
  };

  let rejectAbort: ((err: Error) => void) | null = null;
  const abortPromise = new Promise<never>((_resolve, reject) => {
    rejectAbort = reject;
  });
  abortPromise.catch(() => {});

  const onExternalAbort = () => {
    rejectAbort?.(createAbortError());
    void cleanup();
  };
  options.signal?.addEventListener("abort", onExternalAbort, { once: true });

  try {
    const initialEnd = Math.max(0, chunkSize - 1);
    const probeResponse = await fetchImpl(fileUrl, {
      headers: { Range: `bytes=0-${initialEnd}` },
      signal: probeController.signal,
    });

    if (options.signal?.aborted || destroyed) {
      throw createAbortError();
    }

    const baseOptions = getPdfDocumentBaseOptions();
    let mode: "range" | "buffer" = "buffer";
    let settled = false;
    let rejectPendingTransportError: ((err: Error) => void) | null = null;
    const transportErrorPromise = new Promise<never>((_resolve, reject) => {
      rejectPendingTransportError = reject;
    });
    // Prevent unhandled rejection if transport errors only happen after open resolves.
    transportErrorPromise.catch(() => {});

    if (probeResponse.status === 206) {
      const contentRange = parseContentRange(probeResponse.headers?.get("Content-Range") ?? null);
      const initialBuf = await probeResponse.arrayBuffer();
      if (options.signal?.aborted || destroyed) {
        throw createAbortError();
      }
      const initialBytes = new Uint8Array(initialBuf);

      if (
        contentRange &&
        contentRange.start === 0 &&
        initialBytes.byteLength === contentRange.end - contentRange.start + 1
      ) {
        if (initialBytes.byteLength >= contentRange.total) {
          mode = "buffer";
          loadingTask = getDocumentImpl({
            ...baseOptions,
            data: initialBytes.subarray(0, contentRange.total),
          });
        } else {
          mode = "range";
          transport = new FetchPdfRangeTransport(fileUrl, contentRange.total, initialBytes, {
            fetchImpl,
            onRangeError: (err) => {
              if (!settled) {
                rejectPendingTransportError?.(err);
                void cleanup();
              } else if (!destroyed && !runtimeErrorReported) {
                runtimeErrorReported = true;
                void cleanup();
                options.onRuntimeError?.(err);
              }
            },
          });
          loadingTask = getDocumentImpl({
            ...baseOptions,
            range: transport,
            rangeChunkSize: chunkSize,
            disableStream: true,
            disableAutoFetch: true,
          });
        }
      } else {
        // Malformed 206 Content-Range: fall back to a full buffer fetch.
        const fullResponse = await fetchImpl(fileUrl, { signal: probeController.signal });
        if (options.signal?.aborted || destroyed) {
          throw createAbortError();
        }
        if (fullResponse.ok === false || (fullResponse.status !== 200 && fullResponse.status !== 206)) {
          throw new Error(`Failed to fetch PDF file (${fullResponse.status})`);
        }
        const fullBuf = await fullResponse.arrayBuffer();
        if (options.signal?.aborted || destroyed) {
          throw createAbortError();
        }
        mode = "buffer";
        loadingTask = getDocumentImpl({
          ...baseOptions,
          data: new Uint8Array(fullBuf),
        });
      }
    } else if (probeResponse.status === 200 || (probeResponse.status === undefined && probeResponse.ok !== false)) {
      const fullBuf = await probeResponse.arrayBuffer();
      if (options.signal?.aborted || destroyed) {
        throw createAbortError();
      }
      mode = "buffer";
      loadingTask = getDocumentImpl({
        ...baseOptions,
        data: new Uint8Array(fullBuf),
      });
    } else {
      throw new Error(`Failed to fetch PDF file (${probeResponse.status})`);
    }

    // Suppress unhandled rejection if abortPromise/transportErrorPromise settles before loadingTask.
    loadingTask.promise.catch(() => {});
    const pdf = await Promise.race([
      loadingTask.promise,
      transportErrorPromise,
      abortPromise,
    ]);
    settled = true;

    if (options.signal?.aborted || destroyed) {
      await cleanup();
      throw createAbortError();
    }

    options.signal?.removeEventListener("abort", onExternalAbort);

    return {
      pdf,
      loadingTask,
      mode,
      destroy: cleanup,
    };
  } catch (err) {
    options.signal?.removeEventListener("abort", onExternalAbort);
    await cleanup();
    throw err;
  }
}
