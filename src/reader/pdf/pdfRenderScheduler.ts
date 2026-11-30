import type { PDFDocumentProxy, PDFPageProxy, PageViewport, RenderTask } from "pdfjs-dist";

export const MAX_CANVAS_PIXELS = 8_388_608;
export const MAX_CANVAS_DIM = 4096;
export const MAX_CONCURRENT_RENDERS = 2;
export const PAGE_CACHE_CAPACITY = 24;

export interface CanvasRenderMetrics {
  canvasWidth: number;
  canvasHeight: number;
  outputScale: number;
  transform: [number, number, number, number, number, number] | undefined;
  clamped: boolean;
}

export function computeCanvasRenderMetrics(
  logicalWidth: number,
  logicalHeight: number,
  devicePixelRatio = typeof window !== "undefined" ? window.devicePixelRatio || 1 : 1,
  maxPixels = MAX_CANVAS_PIXELS,
  maxDim = MAX_CANVAS_DIM,
): CanvasRenderMetrics {
  const safeW = Math.max(1, logicalWidth);
  const safeH = Math.max(1, logicalHeight);
  const desiredScale = Math.max(1, Number.isFinite(devicePixelRatio) ? devicePixelRatio : 1);

  let outputScale = desiredScale;
  if (safeW * outputScale > maxDim) {
    outputScale = Math.min(outputScale, maxDim / safeW);
  }
  if (safeH * outputScale > maxDim) {
    outputScale = Math.min(outputScale, maxDim / safeH);
  }
  const projectedPixels = safeW * outputScale * (safeH * outputScale);
  if (projectedPixels > maxPixels) {
    outputScale = Math.min(outputScale, Math.sqrt(maxPixels / (safeW * safeH)));
  }

  const canvasWidth = Math.max(1, Math.min(maxDim, Math.floor(safeW * outputScale)));
  const canvasHeight = Math.max(1, Math.min(maxDim, Math.floor(safeH * outputScale)));

  const scaleX = canvasWidth / safeW;
  const scaleY = canvasHeight / safeH;
  const transform: [number, number, number, number, number, number] | undefined =
    Math.abs(scaleX - 1) > 1e-4 || Math.abs(scaleY - 1) > 1e-4
      ? [scaleX, 0, 0, scaleY, 0, 0]
      : undefined;

  return {
    canvasWidth,
    canvasHeight,
    outputScale,
    transform,
    clamped: outputScale < desiredScale - 1e-6,
  };
}

export interface RenderPriority {
  visible: boolean;
  distanceFromCenter: number;
}

export interface ScheduledRenderRequest {
  pageNumber: number;
  canvas: HTMLCanvasElement;
  viewport: PageViewport;
  transform?: [number, number, number, number, number, number];
  priority: RenderPriority;
}

export type ScheduledRenderResult =
  | {
      status: "completed";
      generation: number;
      imageCoordinates?: ArrayLike<number> | null;
    }
  | { status: "cancelled"; generation: number };

interface QueuedRenderJob {
  pageNumber: number;
  generation: number;
  canvas: HTMLCanvasElement;
  viewport: PageViewport;
  transform?: [number, number, number, number, number, number];
  priority: RenderPriority;
  resolve: (result: ScheduledRenderResult) => void;
  reject: (error: unknown) => void;
}

interface ActiveRenderJob {
  generation: number;
  task: RenderTask | null;
  cancelled: boolean;
}

export function isRenderCancelledError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const name = (err as { name?: unknown }).name;
  return name === "RenderingCancelledException" || name === "AbortException";
}

export interface PdfRenderSchedulerOptions {
  maxConcurrent?: number;
  pageCacheCapacity?: number;
}

export class PdfRenderScheduler {
  private readonly pdf: Pick<PDFDocumentProxy, "getPage">;
  private readonly maxConcurrent: number;
  private readonly pageCacheCapacity: number;

  private readonly pageCache = new Map<number, PDFPageProxy>();
  private readonly inFlightPages = new Map<number, Promise<PDFPageProxy>>();
  private readonly pinnedPages = new Set<number>();
  private readonly pendingRelease = new Set<number>();

  private readonly generations = new Map<number, number>();
  private readonly queuedByPage = new Map<number, QueuedRenderJob>();
  private readonly activeByPage = new Map<number, ActiveRenderJob>();

  private disposed = false;

  constructor(
    pdf: Pick<PDFDocumentProxy, "getPage">,
    options: PdfRenderSchedulerOptions = {},
  ) {
    this.pdf = pdf;
    this.maxConcurrent = Math.max(1, options.maxConcurrent ?? MAX_CONCURRENT_RENDERS);
    this.pageCacheCapacity = Math.max(1, options.pageCacheCapacity ?? PAGE_CACHE_CAPACITY);
  }

  get cachedPageCount(): number {
    return this.pageCache.size;
  }

  get activeRenderCount(): number {
    return this.activeByPage.size;
  }

  get queuedRenderCount(): number {
    return this.queuedByPage.size;
  }

  getGeneration(pageNumber: number): number {
    return this.generations.get(pageNumber) ?? 0;
  }

  pinPage(pageNumber: number): void {
    this.pendingRelease.delete(pageNumber);
    this.pinnedPages.add(pageNumber);
    const cached = this.pageCache.get(pageNumber);
    if (cached) {
      this.touchPage(pageNumber, cached);
    }
  }

  releasePage(pageNumber: number): void {
    this.pinnedPages.delete(pageNumber);
    this.cancelPage(pageNumber);
    if (this.activeByPage.has(pageNumber) || this.inFlightPages.has(pageNumber)) {
      // Defer cleanup until active render or in-flight getPage settles.
      this.pendingRelease.add(pageNumber);
    } else {
      this.pendingRelease.delete(pageNumber);
      const cached = this.pageCache.get(pageNumber);
      if (cached) {
        this.pageCache.delete(pageNumber);
        try {
          cached.cleanup();
        } catch {
          // Ignore cleanup failures on already-destroyed pages.
        }
      }
    }
    this.evictOverflow();
  }

  async getPage(pageNumber: number): Promise<PDFPageProxy> {
    if (this.disposed) {
      throw new Error("PdfRenderScheduler has been disposed");
    }

    this.pendingRelease.delete(pageNumber);

    const cached = this.pageCache.get(pageNumber);
    if (cached) {
      this.touchPage(pageNumber, cached);
      return cached;
    }

    const existing = this.inFlightPages.get(pageNumber);
    if (existing) {
      return existing;
    }

    const promise = Promise.resolve(this.pdf.getPage(pageNumber))
      .then((page) => {
        this.inFlightPages.delete(pageNumber);
        if (this.disposed) {
          try {
            page.cleanup();
          } catch {
            // Ignore cleanup errors on dispose.
          }
          throw new Error("PdfRenderScheduler has been disposed");
        }
        if (
          this.pendingRelease.has(pageNumber) &&
          !this.pinnedPages.has(pageNumber) &&
          !this.queuedByPage.has(pageNumber) &&
          !this.activeByPage.has(pageNumber)
        ) {
          this.pendingRelease.delete(pageNumber);
          try {
            page.cleanup();
          } catch {
            // Ignore cleanup errors on released pages.
          }
          return page;
        }
        this.touchPage(pageNumber, page);
        this.evictOverflow();
        return page;
      })
      .catch((err) => {
        this.inFlightPages.delete(pageNumber);
        this.flushPendingRelease(pageNumber);
        throw err;
      });

    this.inFlightPages.set(pageNumber, promise);
    return promise;
  }

  scheduleRender(request: ScheduledRenderRequest): Promise<ScheduledRenderResult> {
    if (this.disposed) {
      return Promise.resolve({
        status: "cancelled",
        generation: this.bumpGeneration(request.pageNumber),
      });
    }

    this.pendingRelease.delete(request.pageNumber);
    const generation = this.bumpGeneration(request.pageNumber);

    // Supersede any queued job for this page.
    const existingQueued = this.queuedByPage.get(request.pageNumber);
    if (existingQueued) {
      this.queuedByPage.delete(request.pageNumber);
      existingQueued.resolve({ status: "cancelled", generation: existingQueued.generation });
    }

    // Cancel any active RenderTask for this page; the new job will start once it settles.
    const active = this.activeByPage.get(request.pageNumber);
    if (active && !active.cancelled) {
      active.cancelled = true;
      active.task?.cancel();
    }

    return new Promise<ScheduledRenderResult>((resolve, reject) => {
      this.queuedByPage.set(request.pageNumber, {
        pageNumber: request.pageNumber,
        generation,
        canvas: request.canvas,
        viewport: request.viewport,
        transform: request.transform,
        priority: { ...request.priority },
        resolve,
        reject,
      });
      this.pumpQueue();
    });
  }

  updatePriorities(priorities: ReadonlyMap<number, RenderPriority>): void {
    for (const [pageNumber, priority] of priorities) {
      const queued = this.queuedByPage.get(pageNumber);
      if (queued) {
        queued.priority = { ...priority };
      }
    }
  }

  cancelPage(pageNumber: number): void {
    this.bumpGeneration(pageNumber);

    const queued = this.queuedByPage.get(pageNumber);
    if (queued) {
      this.queuedByPage.delete(pageNumber);
      queued.resolve({ status: "cancelled", generation: queued.generation });
    }

    const active = this.activeByPage.get(pageNumber);
    if (active && !active.cancelled) {
      active.cancelled = true;
      active.task?.cancel();
    }
  }

  cancelAll(): void {
    const pages = new Set<number>([
      ...this.queuedByPage.keys(),
      ...this.activeByPage.keys(),
    ]);
    for (const pageNumber of pages) {
      this.cancelPage(pageNumber);
    }
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.cancelAll();
    this.pinnedPages.clear();
    this.pendingRelease.clear();
    for (const page of this.pageCache.values()) {
      try {
        page.cleanup();
      } catch {
        // Ignore cleanup errors during dispose.
      }
    }
    this.pageCache.clear();
    this.inFlightPages.clear();
  }

  private bumpGeneration(pageNumber: number): number {
    const next = (this.generations.get(pageNumber) ?? 0) + 1;
    this.generations.set(pageNumber, next);
    return next;
  }

  private touchPage(pageNumber: number, page: PDFPageProxy): void {
    this.pageCache.delete(pageNumber);
    this.pageCache.set(pageNumber, page);
  }

  private flushPendingRelease(pageNumber: number): void {
    if (
      this.disposed ||
      !this.pendingRelease.has(pageNumber) ||
      this.pinnedPages.has(pageNumber) ||
      this.queuedByPage.has(pageNumber) ||
      this.activeByPage.has(pageNumber) ||
      this.inFlightPages.has(pageNumber)
    ) {
      return;
    }
    this.pendingRelease.delete(pageNumber);
    const cached = this.pageCache.get(pageNumber);
    if (cached) {
      this.pageCache.delete(pageNumber);
      try {
        cached.cleanup();
      } catch {
        // Ignore cleanup failures on already-destroyed pages.
      }
    }
  }

  private evictOverflow(): void {
    if (this.pageCache.size <= this.pageCacheCapacity) return;
    for (const [pageNumber, page] of Array.from(this.pageCache.entries())) {
      if (this.pageCache.size <= this.pageCacheCapacity) break;
      if (this.activeByPage.has(pageNumber) || this.pinnedPages.has(pageNumber)) {
        continue;
      }
      this.pageCache.delete(pageNumber);
      try {
        page.cleanup();
      } catch {
        // Ignore cleanup errors on eviction.
      }
    }
  }

  private pickNextJob(): QueuedRenderJob | null {
    let best: QueuedRenderJob | null = null;
    for (const job of this.queuedByPage.values()) {
      // Wait for any cancelling render on this same page to finish before launching the replacement.
      if (this.activeByPage.has(job.pageNumber)) continue;
      if (!best) {
        best = job;
        continue;
      }
      if (job.priority.visible !== best.priority.visible) {
        if (job.priority.visible) best = job;
        continue;
      }
      if (job.priority.distanceFromCenter !== best.priority.distanceFromCenter) {
        if (job.priority.distanceFromCenter < best.priority.distanceFromCenter) {
          best = job;
        }
        continue;
      }
      if (job.pageNumber < best.pageNumber) {
        best = job;
      }
    }
    return best;
  }

  private pumpQueue(): void {
    if (this.disposed) return;
    while (this.activeByPage.size < this.maxConcurrent) {
      const next = this.pickNextJob();
      if (!next) break;
      this.queuedByPage.delete(next.pageNumber);
      void this.runJob(next);
    }
  }

  private async runJob(job: QueuedRenderJob): Promise<void> {
    if (this.disposed || this.generations.get(job.pageNumber) !== job.generation) {
      job.resolve({ status: "cancelled", generation: job.generation });
      this.pumpQueue();
      return;
    }

    const activeState: ActiveRenderJob = {
      generation: job.generation,
      task: null,
      cancelled: false,
    };
    this.activeByPage.set(job.pageNumber, activeState);

    try {
      const page = await this.getPage(job.pageNumber);
      if (
        this.disposed ||
        activeState.cancelled ||
        this.generations.get(job.pageNumber) !== job.generation
      ) {
        job.resolve({ status: "cancelled", generation: job.generation });
        return;
      }

      const shouldRecordImages = !page.imageCoordinates;
      const task = page.render({
        canvas: job.canvas,
        viewport: job.viewport,
        transform: job.transform,
        ...(shouldRecordImages ? { recordImages: true } : {}),
      });
      activeState.task = task;

      if (activeState.cancelled || this.disposed) {
        task.cancel();
      }

      await task.promise;

      if (
        this.disposed ||
        activeState.cancelled ||
        this.generations.get(job.pageNumber) !== job.generation
      ) {
        job.resolve({ status: "cancelled", generation: job.generation });
        return;
      }

      const imageCoordinates =
        (page.imageCoordinates as ArrayLike<number> | null | undefined) ??
        (task.imageCoordinates as ArrayLike<number> | null | undefined) ??
        null;

      job.resolve({ status: "completed", generation: job.generation, imageCoordinates });
    } catch (err) {
      if (
        this.disposed ||
        activeState.cancelled ||
        this.generations.get(job.pageNumber) !== job.generation ||
        isRenderCancelledError(err)
      ) {
        job.resolve({ status: "cancelled", generation: job.generation });
      } else {
        job.reject(err);
      }
    } finally {
      if (this.activeByPage.get(job.pageNumber) === activeState) {
        this.activeByPage.delete(job.pageNumber);
      }
      if (!this.disposed) {
        this.flushPendingRelease(job.pageNumber);
        this.evictOverflow();
        this.pumpQueue();
      }
    }
  }
}
