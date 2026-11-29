import { describe, expect, it, vi } from "vitest";
import type {
  DocumentInitParameters,
  PDFDocumentLoadingTask,
  PDFDocumentProxy,
} from "pdfjs-dist/types/src/display/api";
import {
  FetchPdfRangeTransport,
  openPdfDocument,
  parseContentRange,
} from "./pdfTransport";

function makeFakeTask(
  pdf: Partial<PDFDocumentProxy> = { numPages: 10 },
  promiseOverride?: Promise<PDFDocumentProxy>,
) {
  const destroy = vi.fn(async () => {});
  const task = {
    promise: promiseOverride ?? Promise.resolve(pdf as PDFDocumentProxy),
    destroy,
  } as unknown as PDFDocumentLoadingTask;
  return { task, destroy };
}

function makeResponse(
  status: number,
  body: Uint8Array,
  headers: Record<string, string> = {},
): Response {
  return {
    status,
    ok: status >= 200 && status < 300,
    headers: new Headers(headers),
    arrayBuffer: async () =>
      body.buffer.slice(body.byteOffset, body.byteOffset + body.byteLength),
  } as unknown as Response;
}

describe("parseContentRange", () => {
  it("parses valid Content-Range headers and rejects malformed ones", () => {
    expect(parseContentRange("bytes 0-65535/200000")).toEqual({
      start: 0,
      end: 65535,
      total: 200000,
    });
    expect(parseContentRange("bytes 0-0/1")).toEqual({ start: 0, end: 0, total: 1 });
    expect(parseContentRange(null)).toBeNull();
    expect(parseContentRange("bytes */100")).toBeNull();
    expect(parseContentRange("bytes 10-5/100")).toBeNull();
    expect(parseContentRange("bytes 0-100/100")).toBeNull();
    expect(parseContentRange("items 0-10/20")).toBeNull();
  });
});

describe("openPdfDocument", () => {
  it("opens via PDFDataRangeTransport when server returns 206 Partial Content and streams subsequent chunks", async () => {
    const fileBytes = new Uint8Array(1024);
    for (let i = 0; i < fileBytes.length; i++) fileBytes[i] = i % 251;

    const requestedRanges: string[] = [];
    const fetchImpl = vi.fn<typeof fetch>(async (_url, init) => {
      const range = new Headers(init?.headers).get("Range") ?? "";
      requestedRanges.push(range);
      const match = /^bytes=(\d+)-(\d+)$/.exec(range);
      if (!match) return makeResponse(400, new Uint8Array(0));
      const start = Number(match[1]);
      const end = Math.min(Number(match[2]), fileBytes.length - 1);
      return makeResponse(206, fileBytes.slice(start, end + 1), {
        "Content-Range": `bytes ${start}-${end}/${fileBytes.length}`,
      });
    });

    let capturedParams: DocumentInitParameters | undefined;
    const { task, destroy } = makeFakeTask({ numPages: 42 });
    const getDocumentImpl = vi.fn((params: DocumentInitParameters) => {
      capturedParams = params;
      return task;
    });

    const opened = await openPdfDocument("quill-file://local?path=/tmp/book.pdf", {
      fetchImpl,
      getDocumentImpl,
      chunkSize: 128,
    });

    expect(opened.mode).toBe("range");
    expect(opened.pdf.numPages).toBe(42);
    expect(requestedRanges).toEqual(["bytes=0-127"]);
    expect(capturedParams?.disableStream).toBe(true);
    expect(capturedParams?.disableAutoFetch).toBe(true);
    expect(capturedParams?.enableXfa).toBe(false);
    expect(capturedParams?.cMapPacked).toBe(true);
    expect(capturedParams?.range).toBeInstanceOf(FetchPdfRangeTransport);

    // Exercise subsequent range chunk request
    const transport = capturedParams!.range as FetchPdfRangeTransport;
    const received: Array<{ begin: number; chunk: Uint8Array }> = [];
    transport.transportReady((msg: { type: string; begin: number; chunk: Uint8Array }) => {
      if (msg.type === "range") received.push({ begin: msg.begin, chunk: msg.chunk });
    });

    transport.requestDataRange(256, 384);
    await vi.waitFor(() => expect(received).toHaveLength(1));
    expect(requestedRanges).toEqual(["bytes=0-127", "bytes=256-383"]);
    expect(received[0].begin).toBe(256);
    expect(Array.from(received[0].chunk)).toEqual(Array.from(fileBytes.slice(256, 384)));

    await opened.destroy();
    expect(transport.isAborted).toBe(true);
    expect(destroy).toHaveBeenCalledTimes(1);
  });

  it("falls back cleanly to full-buffer mode on 200 OK or when initial 206 covers the whole file", async () => {
    const fullBytes = new Uint8Array([37, 80, 68, 70, 45, 49, 46, 55]);
    const fetch200 = vi.fn<typeof fetch>(async () => makeResponse(200, fullBytes));

    let captured200: DocumentInitParameters | undefined;
    const { task: task200 } = makeFakeTask({ numPages: 3 });
    const opened200 = await openPdfDocument("quill-file://local?path=/tmp/small.pdf", {
      fetchImpl: fetch200,
      getDocumentImpl: (params) => {
        captured200 = params;
        return task200;
      },
    });
    expect(opened200.mode).toBe("buffer");
    expect(captured200?.range).toBeUndefined();
    expect(Array.from(captured200?.data as Uint8Array)).toEqual(Array.from(fullBytes));

    // Small file returning 206 bytes 0-7/8 also takes direct buffer fast path
    const fetchSmall206 = vi.fn<typeof fetch>(async () =>
      makeResponse(206, fullBytes, { "Content-Range": "bytes 0-7/8" }),
    );
    let capturedSmall: DocumentInitParameters | undefined;
    const { task: taskSmall } = makeFakeTask({ numPages: 1 });
    const openedSmall = await openPdfDocument("quill-file://local?path=/tmp/tiny.pdf", {
      fetchImpl: fetchSmall206,
      getDocumentImpl: (params) => {
        capturedSmall = params;
        return taskSmall;
      },
      chunkSize: 65536,
    });
    expect(openedSmall.mode).toBe("buffer");
    expect(capturedSmall?.range).toBeUndefined();
    expect(Array.from(capturedSmall?.data as Uint8Array)).toEqual(Array.from(fullBytes));
  });

  it("throws on non-OK HTTP responses and destroys loadingTask on parse failure or abort", async () => {
    const fetch404 = vi.fn<typeof fetch>(async () => makeResponse(404, new Uint8Array(0)));
    await expect(
      openPdfDocument("quill-file://local?path=/tmp/missing.pdf", {
        fetchImpl: fetch404,
      }),
    ).rejects.toThrow("404");

    // Abort mid-open destroys loadingTask and aborts transport
    const ac = new AbortController();
    const fetch206 = vi.fn<typeof fetch>(async () =>
      makeResponse(206, new Uint8Array(128), { "Content-Range": "bytes 0-127/1024" }),
    );
    let capturedTransport: FetchPdfRangeTransport | undefined;
    const { task, destroy } = makeFakeTask({}, new Promise<PDFDocumentProxy>(() => {}));
    const pending = openPdfDocument("quill-file://local?path=/tmp/abort.pdf", {
      signal: ac.signal,
      fetchImpl: fetch206,
      chunkSize: 128,
      getDocumentImpl: (params) => {
        capturedTransport = params.range as FetchPdfRangeTransport;
        return task;
      },
    });
    // Wait until getDocumentImpl has been called
    await vi.waitFor(() => expect(capturedTransport).toBeDefined());
    ac.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    expect(destroy).toHaveBeenCalledTimes(1);
    expect(capturedTransport!.isAborted).toBe(true);
  });

  it("rejects short 206 bodies and misaddressed Content-Range headers before delivering range bytes", async () => {
    const cases: Array<{ name: string; response: Response }> = [
      {
        name: "missing Content-Range",
        response: makeResponse(206, new Uint8Array(200)),
      },
      {
        name: "misaddressed start/end",
        response: makeResponse(206, new Uint8Array(200), {
          "Content-Range": "bytes 0-199/1000",
        }),
      },
      {
        name: "mismatched total length",
        response: makeResponse(206, new Uint8Array(200), {
          "Content-Range": "bytes 200-399/999",
        }),
      },
      {
        name: "short 206 body despite matching Content-Range",
        response: makeResponse(206, new Uint8Array(120), {
          "Content-Range": "bytes 200-399/1000",
        }),
      },
      {
        name: "short 200 fallback body",
        response: makeResponse(200, new Uint8Array(300)),
      },
    ];

    for (const testCase of cases) {
      const fetchImpl = vi.fn<typeof fetch>(async () => testCase.response);
      const onRangeError = vi.fn();
      const onRange = vi.fn();
      const transport = new FetchPdfRangeTransport(
        "quill-file://local?path=/tmp/bad206.pdf",
        1000,
        new Uint8Array(100),
        { fetchImpl, onRangeError },
      );
      transport.transportReady(onRange);

      transport.requestDataRange(200, 400);
      await vi.waitFor(() => expect(onRangeError, testCase.name).toHaveBeenCalledTimes(1));
      expect(onRange, testCase.name).not.toHaveBeenCalled();
      expect(transport.isAborted, testCase.name).toBe(true);
    }
  });

  it("destroys loadingTask and invokes onRuntimeError once on post-open range failure", async () => {
    let call = 0;
    const fetchImpl = vi.fn<typeof fetch>(async () => {
      call += 1;
      if (call === 1) {
        return makeResponse(206, new Uint8Array(128), {
          "Content-Range": "bytes 0-127/1024",
        });
      }
      return makeResponse(500, new Uint8Array(0));
    });

    let capturedTransport: FetchPdfRangeTransport | undefined;
    const { task, destroy } = makeFakeTask({ numPages: 12 });
    const onRuntimeError = vi.fn();

    await openPdfDocument("quill-file://local?path=/tmp/runtime-fail.pdf", {
      fetchImpl,
      chunkSize: 128,
      onRuntimeError,
      getDocumentImpl: (params) => {
        capturedTransport = params.range as FetchPdfRangeTransport;
        return task;
      },
    });

    expect(capturedTransport).toBeDefined();
    capturedTransport!.transportReady(() => {});

    // Trigger two concurrent failing range fetches after open has resolved.
    capturedTransport!.requestDataRange(256, 384);
    capturedTransport!.requestDataRange(384, 512);

    await vi.waitFor(() => expect(onRuntimeError).toHaveBeenCalledTimes(1));
    expect(destroy).toHaveBeenCalledTimes(1);
    expect(capturedTransport!.isAborted).toBe(true);
  });

  it("aborts in-flight range fetches and stops delivering chunks after transport.abort()", async () => {
    const abortedSignals: AbortSignal[] = [];
    const fetchImpl = vi.fn<typeof fetch>((_url, init) => {
      if (init?.signal) abortedSignals.push(init.signal);
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new DOMException("Aborted", "AbortError")));
      });
    });

    const onRangeError = vi.fn();
    const transport = new FetchPdfRangeTransport(
      "quill-file://local?path=/tmp/a.pdf",
      1000,
      new Uint8Array(100),
      { fetchImpl, onRangeError },
    );
    const onRange = vi.fn();
    transport.transportReady(onRange);

    transport.requestDataRange(200, 400);
    expect(abortedSignals).toHaveLength(1);
    expect(abortedSignals[0].aborted).toBe(false);

    transport.abort();
    expect(abortedSignals[0].aborted).toBe(true);
    await Promise.resolve();
    expect(onRange).not.toHaveBeenCalled();
    expect(onRangeError).not.toHaveBeenCalled();
  });

  it("reports non-aborted range fetch errors instead of leaving range readers hanging", async () => {
    const fetchImpl = vi.fn<typeof fetch>(async () => makeResponse(500, new Uint8Array(0)));
    const onRangeError = vi.fn();
    const transport = new FetchPdfRangeTransport(
      "quill-file://local?path=/tmp/broken.pdf",
      1000,
      new Uint8Array(100),
      { fetchImpl, onRangeError },
    );
    transport.transportReady(() => {});

    transport.requestDataRange(200, 400);
    await vi.waitFor(() => expect(onRangeError).toHaveBeenCalledTimes(1));
    expect(transport.isAborted).toBe(true);
  });
});
