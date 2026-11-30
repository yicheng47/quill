import { describe, expect, it, vi } from "vitest";
import type { PDFPageProxy, PageViewport, RenderTask } from "pdfjs-dist";
import {
  MAX_CANVAS_DIM,
  MAX_CANVAS_PIXELS,
  PdfRenderScheduler,
  computeCanvasRenderMetrics,
} from "./pdfRenderScheduler";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
}

function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeFakeCanvas(): HTMLCanvasElement {
  return { width: 0, height: 0 } as unknown as HTMLCanvasElement;
}

function makeFakeViewport(width = 612, height = 792): PageViewport {
  return { width, height, scale: 1, rotation: 0 } as unknown as PageViewport;
}

describe("computeCanvasRenderMetrics", () => {
  it("preserves full 2x Retina sharpness when under MAX_CANVAS_PIXELS and MAX_CANVAS_DIM", () => {
    const metrics = computeCanvasRenderMetrics(612 * 1.5, 792 * 1.5, 2);
    expect(metrics.clamped).toBe(false);
    expect(metrics.outputScale).toBe(2);
    expect(metrics.canvasWidth).toBe(1836);
    expect(metrics.canvasHeight).toBe(2376);
    expect(metrics.canvasWidth * metrics.canvasHeight).toBeLessThanOrEqual(MAX_CANVAS_PIXELS);
    expect(metrics.transform).toEqual([2, 0, 0, 2, 0, 0]);
  });

  it("clamps backing pixels to MAX_CANVAS_PIXELS at high zoom on Retina displays", () => {
    // Letter page at 300% zoom on 2x Retina would be 3672 x 4752 = 17.45M px uncapped
    const metrics = computeCanvasRenderMetrics(612 * 3, 792 * 3, 2);
    expect(metrics.clamped).toBe(true);
    expect(metrics.canvasWidth).toBeLessThanOrEqual(MAX_CANVAS_DIM);
    expect(metrics.canvasHeight).toBeLessThanOrEqual(MAX_CANVAS_DIM);
    expect(metrics.canvasWidth * metrics.canvasHeight).toBeLessThanOrEqual(MAX_CANVAS_PIXELS);
    expect(metrics.canvasWidth * metrics.canvasHeight).toBeGreaterThan(MAX_CANVAS_PIXELS * 0.95);
  });

  it("clamps extreme aspect ratios to MAX_CANVAS_DIM", () => {
    const metrics = computeCanvasRenderMetrics(3000, 400, 2);
    expect(metrics.clamped).toBe(true);
    expect(metrics.canvasWidth).toBeLessThanOrEqual(MAX_CANVAS_DIM);
    expect(metrics.canvasHeight).toBeLessThanOrEqual(MAX_CANVAS_DIM);
  });
});

describe("PdfRenderScheduler", () => {
  it("limits concurrent renders to maxConcurrent and prioritizes visible pages closest to center", async () => {
    const started: number[] = [];
    const deferredByPage = new Map<number, Deferred<void>>();

    const pdf = {
      getPage: vi.fn(async (pageNumber: number) => {
        return {
          pageNumber,
          cleanup: vi.fn(),
          render: vi.fn(() => {
            started.push(pageNumber);
            const d = createDeferred<void>();
            deferredByPage.set(pageNumber, d);
            return {
              promise: d.promise,
              cancel: vi.fn(() => {
                const err = new Error("Cancelled");
                err.name = "RenderingCancelledException";
                d.reject(err);
              }),
            } as unknown as RenderTask;
          }),
        } as unknown as PDFPageProxy;
      }),
    };

    const scheduler = new PdfRenderScheduler(pdf, { maxConcurrent: 2 });

    // Start 2 renders immediately to saturate concurrency
    const r1 = scheduler.scheduleRender({
      pageNumber: 1,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });
    const r2 = scheduler.scheduleRender({
      pageNumber: 2,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 10 },
    });

    await vi.waitFor(() => expect(started).toEqual([1, 2]));
    expect(scheduler.activeRenderCount).toBe(2);

    // Queue 3 more jobs with mixed visibility and center distance
    const r3Offscreen = scheduler.scheduleRender({
      pageNumber: 3,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: false, distanceFromCenter: 50 },
    });
    const r4VisibleFar = scheduler.scheduleRender({
      pageNumber: 4,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 200 },
    });
    const r5VisibleNear = scheduler.scheduleRender({
      pageNumber: 5,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 20 },
    });

    expect(scheduler.queuedRenderCount).toBe(3);

    // Free first slot -> visible nearest (page 5) runs first
    deferredByPage.get(1)!.resolve();
    await expect(r1).resolves.toMatchObject({ status: "completed" });
    await vi.waitFor(() => expect(started).toEqual([1, 2, 5]));

    // Free second slot -> visible farther (page 4) runs before offscreen (page 3)
    deferredByPage.get(2)!.resolve();
    await expect(r2).resolves.toMatchObject({ status: "completed" });
    await vi.waitFor(() => expect(started).toEqual([1, 2, 5, 4]));

    // Free page 5 -> offscreen (page 3) runs last
    deferredByPage.get(5)!.resolve();
    await expect(r5VisibleNear).resolves.toMatchObject({ status: "completed" });
    await vi.waitFor(() => expect(started).toEqual([1, 2, 5, 4, 3]));

    deferredByPage.get(4)!.resolve();
    deferredByPage.get(3)!.resolve();
    await expect(r4VisibleFar).resolves.toMatchObject({ status: "completed" });
    await expect(r3Offscreen).resolves.toMatchObject({ status: "completed" });
  });

  it("cancels in-flight RenderTask and supersedes stale generations when the same page re-renders", async () => {
    const cancelSpy = vi.fn();
    let callCount = 0;
    const firstRender = createDeferred<void>();
    const secondRender = createDeferred<void>();

    const pdf = {
      getPage: vi.fn(async () => ({
        cleanup: vi.fn(),
        render: vi.fn(() => {
          callCount += 1;
          if (callCount === 1) {
            return {
              promise: firstRender.promise,
              cancel: () => {
                cancelSpy();
                const err = new Error("Rendering cancelled");
                err.name = "RenderingCancelledException";
                firstRender.reject(err);
              },
            } as unknown as RenderTask;
          }
          return {
            promise: secondRender.promise,
            cancel: vi.fn(),
          } as unknown as RenderTask;
        }),
      }) as unknown as PDFPageProxy),
    };

    const scheduler = new PdfRenderScheduler(pdf, { maxConcurrent: 2 });

    const job1 = scheduler.scheduleRender({
      pageNumber: 7,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(612, 792),
      priority: { visible: true, distanceFromCenter: 0 },
    });

    await vi.waitFor(() => expect(callCount).toBe(1));

    // Zoom triggers a new render for the same page while job1 is still running
    const job2 = scheduler.scheduleRender({
      pageNumber: 7,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(1224, 1584),
      priority: { visible: true, distanceFromCenter: 0 },
    });

    expect(cancelSpy).toHaveBeenCalledTimes(1);
    await expect(job1).resolves.toMatchObject({ status: "cancelled", generation: 1 });

    await vi.waitFor(() => expect(callCount).toBe(2));
    secondRender.resolve();
    await expect(job2).resolves.toMatchObject({ status: "completed", generation: 2 });
  });

  it("evicts least-recently-used PDFPageProxy handles past capacity and calls page.cleanup()", async () => {
    const cleanupSpies = new Map<number, ReturnType<typeof vi.fn>>();
    const pdf = {
      getPage: vi.fn(async (pageNumber: number) => {
        const cleanup = vi.fn();
        cleanupSpies.set(pageNumber, cleanup);
        return { pageNumber, cleanup, render: vi.fn() } as unknown as PDFPageProxy;
      }),
    };

    const scheduler = new PdfRenderScheduler(pdf, { pageCacheCapacity: 3 });

    await scheduler.getPage(1);
    await scheduler.getPage(2);
    await scheduler.getPage(3);
    // Touch page 1 so page 2 becomes the LRU entry
    await scheduler.getPage(1);
    expect(pdf.getPage).toHaveBeenCalledTimes(3);

    // Loading page 4 evicts page 2 and invokes its cleanup()
    await scheduler.getPage(4);
    expect(scheduler.cachedPageCount).toBe(3);
    expect(cleanupSpies.get(2)).toHaveBeenCalledTimes(1);
    expect(cleanupSpies.get(1)).not.toHaveBeenCalled();

    // Pinned page 3 survives eviction; unpinned page 1 gets evicted next
    scheduler.pinPage(3);
    await scheduler.getPage(5);
    expect(cleanupSpies.get(3)).not.toHaveBeenCalled();
    expect(cleanupSpies.get(1)).toHaveBeenCalledTimes(1);

    // Releasing pinned page 3 calls cleanup immediately
    scheduler.releasePage(3);
    expect(cleanupSpies.get(3)).toHaveBeenCalledTimes(1);

    // Disposing cleans up all remaining cached pages
    scheduler.dispose();
    expect(cleanupSpies.get(4)).toHaveBeenCalledTimes(1);
    expect(cleanupSpies.get(5)).toHaveBeenCalledTimes(1);
    expect(scheduler.cachedPageCount).toBe(0);
  });

  it("defers page.cleanup() until an active render settles when releasePage() is called mid-render", async () => {
    const cleanup = vi.fn();
    const renderDeferred = createDeferred<void>();
    const cancelSpy = vi.fn(() => {
      const err = new Error("Cancelled");
      err.name = "RenderingCancelledException";
      renderDeferred.reject(err);
    });
    let renderStarted = false;

    const pdf = {
      getPage: vi.fn(async (pageNumber: number) => ({
        pageNumber,
        cleanup,
        render: vi.fn(() => {
          renderStarted = true;
          return { promise: renderDeferred.promise, cancel: cancelSpy } as unknown as RenderTask;
        }),
      }) as unknown as PDFPageProxy),
    };

    const scheduler = new PdfRenderScheduler(pdf, { maxConcurrent: 2 });
    scheduler.pinPage(9);
    const job = scheduler.scheduleRender({
      pageNumber: 9,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });

    await vi.waitFor(() => expect(renderStarted).toBe(true));
    expect(scheduler.activeRenderCount).toBe(1);
    expect(scheduler.cachedPageCount).toBe(1);

    // Release while render is active: cancels render, waits to cleanup until settled
    scheduler.releasePage(9);
    expect(cancelSpy).toHaveBeenCalledTimes(1);
    expect(cleanup).not.toHaveBeenCalled();

    await expect(job).resolves.toMatchObject({ status: "cancelled" });
    expect(scheduler.activeRenderCount).toBe(0);
    expect(scheduler.cachedPageCount).toBe(0);
    expect(cleanup).toHaveBeenCalledTimes(1);
  });

  it("cleans up without caching when releasePage() is called while getPage() is still in flight", async () => {
    const cleanup = vi.fn();
    const pageDeferred = createDeferred<PDFPageProxy>();
    const pdf = {
      getPage: vi.fn(() => pageDeferred.promise),
    };

    const scheduler = new PdfRenderScheduler(pdf);
    scheduler.pinPage(12);
    const pending = scheduler.getPage(12);
    scheduler.releasePage(12);

    pageDeferred.resolve({
      pageNumber: 12,
      cleanup,
      render: vi.fn(),
    } as unknown as PDFPageProxy);

    await pending;
    expect(scheduler.cachedPageCount).toBe(0);
    expect(cleanup).toHaveBeenCalledTimes(1);
  });

  it("preserves a rapidly re-mounted page when an older cancelled render settles", async () => {
    const cleanup = vi.fn();
    const firstRender = createDeferred<void>();
    const secondRender = createDeferred<void>();
    let renderCount = 0;

    const pdf = {
      getPage: vi.fn(async (pageNumber: number) => ({
        pageNumber,
        cleanup,
        render: vi.fn(() => {
          renderCount += 1;
          if (renderCount === 1) {
            return {
              promise: firstRender.promise,
              cancel: vi.fn(),
            } as unknown as RenderTask;
          }
          return {
            promise: secondRender.promise,
            cancel: vi.fn(),
          } as unknown as RenderTask;
        }),
      }) as unknown as PDFPageProxy),
    };

    const scheduler = new PdfRenderScheduler(pdf, { maxConcurrent: 2 });
    scheduler.pinPage(4);
    const job1 = scheduler.scheduleRender({
      pageNumber: 4,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });

    await vi.waitFor(() => expect(renderCount).toBe(1));

    // Unmount then immediately re-mount before job1's promise rejects
    scheduler.releasePage(4);
    scheduler.pinPage(4);
    const job2 = scheduler.scheduleRender({
      pageNumber: 4,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(1224, 1584),
      priority: { visible: true, distanceFromCenter: 0 },
    });

    const cancelErr = new Error("Cancelled");
    cancelErr.name = "RenderingCancelledException";
    firstRender.reject(cancelErr);

    await expect(job1).resolves.toMatchObject({ status: "cancelled" });
    expect(cleanup).not.toHaveBeenCalled();
    expect(scheduler.cachedPageCount).toBe(1);

    await vi.waitFor(() => expect(renderCount).toBe(2));
    secondRender.resolve();
    await expect(job2).resolves.toMatchObject({ status: "completed" });
    expect(cleanup).not.toHaveBeenCalled();
  });

  it("passes recordImages: true only until page.imageCoordinates is populated and returns cached coordinates", async () => {
    const renderParams: Array<Record<string, unknown>> = [];
    const coords = new Float32Array([0.1, 0.2, 0.1, 0.5, 0.6, 0.2]);
    const pageObj = {
      pageNumber: 1,
      imageCoordinates: null as Float32Array | null,
      cleanup: vi.fn(),
      render: vi.fn((params: Record<string, unknown>) => {
        renderParams.push(params);
        return {
          promise: Promise.resolve().then(() => {
            if (params.recordImages) {
              pageObj.imageCoordinates = coords;
            }
          }),
          cancel: vi.fn(),
        } as unknown as RenderTask;
      }),
    };

    const emptyPageObj = {
      pageNumber: 2,
      imageCoordinates: new Float32Array(0),
      cleanup: vi.fn(),
      render: vi.fn((params: Record<string, unknown>) => {
        renderParams.push(params);
        return { promise: Promise.resolve(), cancel: vi.fn() } as unknown as RenderTask;
      }),
    };

    const pdf = {
      getPage: vi.fn(async (pageNumber: number) =>
        (pageNumber === 1 ? pageObj : emptyPageObj) as unknown as PDFPageProxy,
      ),
    };

    const scheduler = new PdfRenderScheduler(pdf, { maxConcurrent: 2 });

    const first = await scheduler.scheduleRender({
      pageNumber: 1,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });
    expect(renderParams[0].recordImages).toBe(true);
    expect(first).toEqual({
      status: "completed",
      generation: 1,
      imageCoordinates: coords,
    });

    // Second render on page 1 already has cached imageCoordinates -> omits recordImages
    const second = await scheduler.scheduleRender({
      pageNumber: 1,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });
    expect(renderParams[1].recordImages).toBeUndefined();
    expect(second).toEqual({
      status: "completed",
      generation: 2,
      imageCoordinates: coords,
    });

    // Text-only page with empty cached Float32Array(0) also skips re-recording
    const emptyRes = await scheduler.scheduleRender({
      pageNumber: 2,
      canvas: makeFakeCanvas(),
      viewport: makeFakeViewport(),
      priority: { visible: true, distanceFromCenter: 0 },
    });
    expect(renderParams[2].recordImages).toBeUndefined();
    expect(emptyRes).toEqual({
      status: "completed",
      generation: 1,
      imageCoordinates: emptyPageObj.imageCoordinates,
    });
  });
});
