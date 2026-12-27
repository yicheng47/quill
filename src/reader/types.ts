import type { ResolveSavedItemPages } from "../utils/savedItemPages";

export interface TocChapter {
  title: string;
  breadcrumb?: string;
  href?: string;
  targetHref?: string;
  depth: number;
}

export interface ReaderAnnotationInput {
  value: string;
  color?: string;
  textContent?: string | null;
  flash?: boolean;
}

export interface ReaderHistoryHandle {
  readonly canGoBack: boolean;
  readonly canGoForward: boolean;
  back(): void;
  forward(): void;
}

export interface ReaderViewerHandle {
  goTo(target: string | number): Promise<boolean | void>;
  prev(): Promise<void>;
  next(): Promise<void>;
  readonly history: ReaderHistoryHandle;
  addAnnotation(annotation: ReaderAnnotationInput): Promise<void>;
  deleteAnnotation(annotation: { value: string; flash?: boolean }): Promise<void>;
  redrawAnnotations(): void;
  deselect(): void;
  setResizeDragging(dragging: boolean): void;
  setZoom?(zoom: number | "fit"): void;
  relayout?(): void;
  getPageCount(): number;
  close(): void;
}

export interface ViewerReadyPayload {
  chapters: TocChapter[];
  pageCount: number;
  resolveSavedItemPages: ResolveSavedItemPages;
}

export interface ViewerRelocatePayload {
  cfi: string | null;
  fraction: number;
  pageInfo: { current: number; total: number } | null;
  spreadRange?: { start: number; end: number } | null;
  chapterIndex?: number;
  timeLeftMinutes?: number | null;
  isInitialLayout?: boolean;
}

export interface ViewerSelectionContextMenuPayload {
  x: number;
  y: number;
  text: string;
  sentence: string;
  sentenceOffset?: number;
  cfiRange?: string;
  sectionIndex?: number;
}

export interface ViewerShowAnnotationPayload {
  value: string;
  x: number;
  y: number;
  sectionIndex?: number;
}

export interface ViewerHistoryChangePayload {
  canGoBack: boolean;
  canGoForward: boolean;
}
