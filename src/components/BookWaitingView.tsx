import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  ArrowLeft,
  CloudOff,
  HardDrive,
  Loader2,
  RefreshCw,
  Settings,
  WifiOff,
} from "lucide-react";
import type { Book } from "../hooks/useBooks";
import type { BookAvailability } from "../platform/sync";
import BookCover from "./ui/BookCover";

interface BookWaitingViewProps {
  book: Book;
  availability: BookAvailability | string;
  errorCode?: string | null;
  coverVersion?: number;
  retrying?: boolean;
  syncControlsEnabled?: boolean;
  isDarkPaper?: boolean;
  onBackToLibrary: () => void;
  onRetryDownload?: () => void;
  onOpenLibrarySync?: () => void;
}

export default function BookWaitingView({
  book,
  availability,
  errorCode,
  coverVersion = 0,
  retrying = false,
  syncControlsEnabled = false,
  isDarkPaper = false,
  onBackToLibrary,
  onRetryDownload,
  onOpenLibrarySync,
}: BookWaitingViewProps) {
  const { t } = useTranslation();

  const renderState = () => {
    switch (availability) {
      case "downloading":
        return {
          pillClass: "bg-accent-tint text-accent-on-tint border-accent/25",
          pillIcon: <Loader2 size={12} className="animate-spin shrink-0" />,
          pillText: t("syncAvailability.pill.downloading"),
          heading: t("syncAvailability.waiting.downloadingTitle"),
          body: t("syncAvailability.waiting.downloadingBody"),
          showRetry: false,
          showSettings: false,
        };
      case "failed":
        return {
          pillClass: "bg-warning-tint text-warning border-warning/30",
          pillIcon: <AlertTriangle size={12} className="shrink-0" />,
          pillText: t("syncAvailability.pill.downloadFailed"),
          heading:
            errorCode === "verification_failed"
              ? t("syncAvailability.waiting.verificationFailedTitle")
              : t("syncAvailability.waiting.failedTitle"),
          body:
            errorCode === "verification_failed"
              ? t("syncAvailability.waiting.verificationFailedBody")
              : t("syncAvailability.waiting.failedBody"),
          showRetry: syncControlsEnabled && Boolean(onRetryDownload),
          showSettings: false,
        };
      case "offline":
        return {
          pillClass: isDarkPaper
            ? "bg-white/10 text-[#DBD2C4] border-white/15"
            : "bg-surface-chip text-text-secondary border-border-default",
          pillIcon: <WifiOff size={12} className="shrink-0" />,
          pillText: t("syncAvailability.pill.offline"),
          heading: t("syncAvailability.waiting.offlineTitle"),
          body: t("syncAvailability.waiting.offlineBody"),
          showRetry: syncControlsEnabled && Boolean(onRetryDownload),
          showSettings: false,
        };
      case "low_space":
        return {
          pillClass: "bg-warning-tint text-warning border-warning/30",
          pillIcon: <HardDrive size={12} className="shrink-0" />,
          pillText: t("syncAvailability.pill.lowSpace"),
          heading: t("syncAvailability.waiting.lowSpaceTitle"),
          body: t("syncAvailability.waiting.lowSpaceBody"),
          showRetry: syncControlsEnabled && Boolean(onRetryDownload),
          showSettings: false,
        };
      case "disconnected":
        return {
          pillClass: isDarkPaper
            ? "bg-white/10 text-[#DBD2C4] border-white/15"
            : "bg-surface-chip text-text-secondary border-border-default",
          pillIcon: <CloudOff size={12} className="shrink-0" />,
          pillText: t("syncAvailability.pill.notOnThisMac"),
          heading: t("syncAvailability.waiting.disconnectedTitle"),
          body: syncControlsEnabled
            ? t("syncAvailability.waiting.disconnectedBody")
            : t("syncAvailability.waiting.missingLocalBody"),
          showRetry: false,
          showSettings: syncControlsEnabled && Boolean(onOpenLibrarySync),
        };
      default:
        return {
          pillClass: "bg-warning-tint text-warning border-warning/30",
          pillIcon: <AlertTriangle size={12} className="shrink-0" />,
          pillText: t("syncAvailability.pill.unavailable"),
          heading: t("syncAvailability.waiting.missingLocalTitle"),
          body: t("syncAvailability.waiting.missingLocalBody"),
          showRetry: false,
          showSettings: false,
        };
    }
  };

  const state = renderState();

  return (
    <div
      data-testid="book-waiting-view"
      data-availability={availability}
      className="absolute inset-0 z-20 flex items-center justify-center p-6 overflow-y-auto"
    >
      <div className="w-full max-w-[420px] flex flex-col items-center text-center gap-4 my-auto">
        <BookCover
          title={book.title}
          author={book.author}
          coverData={book.cover_data}
          coverPath={book.cover_path}
          coverVersion={coverVersion}
          className="w-[116px] aspect-[3/4] shrink-0"
        />

        <span
          className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full border text-[12px] font-semibold ${state.pillClass}`}
        >
          {state.pillIcon}
          <span>{state.pillText}</span>
        </span>

        <div className="flex flex-col gap-1.5 w-full">
          <h2
            className={`text-[18px] font-semibold leading-snug ${
              isDarkPaper ? "text-[#F0EAE1]" : "text-text-primary"
            }`}
          >
            {state.heading}
          </h2>
          <p
            className={`text-[13px] font-medium truncate ${
              isDarkPaper ? "text-[#DBD2C4]" : "text-text-primary"
            }`}
          >
            {book.title}
            {book.author ? ` · ${book.author}` : ""}
          </p>
          <p
            className={`text-[13.5px] leading-[1.5] ${
              isDarkPaper ? "text-[#B5ABA0]" : "text-text-secondary"
            }`}
          >
            {state.body}
          </p>
        </div>

        {availability === "downloading" && (
          <div
            role="progressbar"
            aria-label={state.heading}
            data-testid="book-waiting-indeterminate-progress"
            className={`w-full max-w-[260px] h-1.5 rounded-full overflow-hidden ${
              isDarkPaper ? "bg-white/15" : "bg-track"
            }`}
          >
            <div className="h-full rounded-full bg-accent quill-indeterminate-bar" />
          </div>
        )}

        <div className="flex flex-wrap items-center justify-center gap-2.5 pt-1">
          <button
            type="button"
            onClick={onBackToLibrary}
            className={`h-9 px-4 rounded-control border text-[13px] font-medium inline-flex items-center gap-1.5 cursor-pointer transition-colors ${
              isDarkPaper
                ? "bg-white/[0.08] border-white/15 text-[#F0EAE1] hover:bg-white/15"
                : "bg-surface-solid border-border-default text-text-primary hover:bg-surface-hover"
            }`}
          >
            <ArrowLeft size={14} />
            <span>{t("reader.backToLibrary")}</span>
          </button>

          {state.showRetry && onRetryDownload && (
            <button
              type="button"
              disabled={retrying}
              onClick={onRetryDownload}
              className="h-9 px-4 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[13px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60 transition-colors"
            >
              {retrying ? (
                <Loader2 size={14} className="animate-spin" />
              ) : (
                <RefreshCw size={14} />
              )}
              <span>{t("syncAvailability.action.retryDownload")}</span>
            </button>
          )}

          {state.showSettings && onOpenLibrarySync && (
            <button
              type="button"
              onClick={onOpenLibrarySync}
              className="h-9 px-4 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[13px] font-semibold inline-flex items-center gap-1.5 cursor-pointer transition-colors"
            >
              <Settings size={14} />
              <span>{t("syncAvailability.action.openLibrarySync")}</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
