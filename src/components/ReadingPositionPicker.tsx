import { useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, Check, GitBranch, Loader2, X } from "lucide-react";
import type {
  ReadingPositionOptionView,
  ReadingPositionsStateView,
} from "../platform/sync";

interface ReadingPositionPickerProps {
  open: boolean;
  positions: ReadingPositionsStateView;
  bookFormat: "epub" | "pdf";
  isDarkPaper: boolean;
  staleNotice: boolean;
  saving: boolean;
  triggerRef: React.RefObject<HTMLButtonElement | null>;
  resolveOptionLocation?: (option: ReadingPositionOptionView) => string | null;
  onClose: () => void;
  onConfirm: (option: ReadingPositionOptionView) => Promise<void>;
}

function stableOptionId(option: ReadingPositionOptionView): string {
  const tokens = [...option.versionTokens].sort().join("|");
  return tokens
    ? `tok:${tokens}`
    : `pos:${option.status}:${option.progress}:${option.locator ?? ""}`;
}

export default function ReadingPositionPicker({
  open,
  positions,
  isDarkPaper,
  staleNotice,
  saving,
  triggerRef,
  resolveOptionLocation,
  onClose,
  onConfirm,
}: ReadingPositionPickerProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const descId = useId();
  const popoverRef = useRef<HTMLDivElement>(null);
  const firstRadioRef = useRef<HTMLButtonElement>(null);
  const wasOpenRef = useRef(false);
  const lastStateTokenRef = useRef<string | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [needsFreshChoice, setNeedsFreshChoice] = useState(false);

  // Preserve selection across duplicate notifications with the same stateToken;
  // require a fresh explicit choice whenever stateToken genuinely changes while open.
  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      lastStateTokenRef.current = null;
      setNeedsFreshChoice(false);
      return;
    }
    if (!wasOpenRef.current) {
      wasOpenRef.current = true;
      lastStateTokenRef.current = positions.stateToken;
      const currentOpt =
        positions.options.find((o) => o.isCurrentSession) ?? positions.options[0] ?? null;
      setSelectedId(currentOpt ? stableOptionId(currentOpt) : null);
      setNeedsFreshChoice(false);
      return;
    }
    if (lastStateTokenRef.current !== positions.stateToken) {
      lastStateTokenRef.current = positions.stateToken;
      setNeedsFreshChoice(true);
      setSelectedId((prev) =>
        prev && positions.options.some((o) => stableOptionId(o) === prev) ? prev : null,
      );
    }
  }, [open, positions.stateToken, positions.options]);

  // Focus first option only when opening; async label updates must not steal keyboard focus.
  useEffect(() => {
    if (!open) return;
    const raf = window.requestAnimationFrame(() => {
      if (!popoverRef.current?.contains(document.activeElement)) {
        firstRadioRef.current?.focus();
      }
    });
    return () => {
      window.cancelAnimationFrame(raf);
    };
  }, [open]);

  // Dismiss on outside click or Escape and return focus to the trigger.
  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (popoverRef.current?.contains(target)) return;
      if (triggerRef.current?.contains(target)) return;
      onClose();
      triggerRef.current?.focus();
    };
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
        triggerRef.current?.focus();
      }
    };
    document.addEventListener("mousedown", handlePointerDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("mousedown", handlePointerDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [open, onClose, triggerRef]);

  if (!open || positions.options.length === 0) return null;

  const selectedIndex = selectedId
    ? positions.options.findIndex((o) => stableOptionId(o) === selectedId)
    : -1;
  const selected =
    selectedIndex >= 0
      ? positions.options[selectedIndex]
      : needsFreshChoice
        ? null
        : positions.options[0] ?? null;

  const getLocationLabel = (opt: ReadingPositionOptionView): string | null => {
    const raw = resolveOptionLocation?.(opt)?.trim();
    return raw && raw.length > 0 ? raw : null;
  };

  const hasDuplicateDisplayTitle = (target: ReadingPositionOptionView): boolean => {
    const targetLabel = getLocationLabel(target);
    return positions.options.some(
      (other) =>
        other !== target &&
        target.status === other.status &&
        target.progress === other.progress &&
        target.locator !== other.locator &&
        getLocationLabel(other) === targetLabel,
    );
  };

  const formatOptionTitleParts = (
    opt: ReadingPositionOptionView,
  ): { prefix?: string; primary: string; suffix?: string } => {
    const locLabel = getLocationLabel(opt);
    if (opt.status === "finished") {
      const base = t("syncConflict.positions.finishedTitle", { progress: 100 });
      return locLabel ? { prefix: `${base} · `, primary: locLabel } : { primary: base };
    }
    if (opt.status === "unread") {
      const base =
        opt.progress > 0
          ? t("syncConflict.positions.unreadWithProgress", { progress: opt.progress })
          : t("syncConflict.positions.unreadTitle");
      return locLabel ? { prefix: `${base} · `, primary: locLabel } : { primary: base };
    }
    if (locLabel) {
      return { primary: locLabel, suffix: ` · ${opt.progress}%` };
    }
    return { primary: t("syncConflict.positions.percentThrough", { progress: opt.progress }) };
  };

  const formatOptionDetail = (opt: ReadingPositionOptionView, idx: number): string => {
    const parts: string[] = [];
    if (opt.isCurrentSession) {
      parts.push(t("syncConflict.positions.openOnThisMac"));
    } else if (opt.origin === "other_device") {
      parts.push(t("syncConflict.positions.savedOnAnotherDevice"));
    } else if (opt.origin === "this_device") {
      parts.push(t("syncConflict.positions.savedOnThisMac"));
    } else {
      parts.push(t("syncConflict.positions.anotherSavedPosition"));
    }
    const needsDistinctLocation = hasDuplicateDisplayTitle(opt) && Boolean(opt.locator);
    if (opt.status === "finished" && opt.locator) {
      if (needsDistinctLocation) {
        parts.push(t("syncConflict.positions.distinctLocation", { index: idx + 1 }));
      } else {
        parts.push(t("syncConflict.positions.resumeLastSaved"));
      }
    } else if (needsDistinctLocation) {
      parts.push(t("syncConflict.positions.distinctLocation", { index: idx + 1 }));
    }
    return parts.join(" · ");
  };

  const selectOptionAt = (index: number) => {
    const opt = positions.options[index];
    if (!opt) return;
    setSelectedId(stableOptionId(opt));
    setNeedsFreshChoice(false);
  };

  const handleRadioKeyDown = (e: React.KeyboardEvent, idx: number) => {
    const count = positions.options.length;
    if (e.key === "ArrowDown" || e.key === "ArrowRight") {
      e.preventDefault();
      e.stopPropagation();
      const next = (idx + 1) % count;
      selectOptionAt(next);
      const btns = popoverRef.current?.querySelectorAll<HTMLButtonElement>('[role="radio"]');
      btns?.[next]?.focus();
    } else if (e.key === "ArrowUp" || e.key === "ArrowLeft") {
      e.preventDefault();
      e.stopPropagation();
      const next = (idx - 1 + count) % count;
      selectOptionAt(next);
      const btns = popoverRef.current?.querySelectorAll<HTMLButtonElement>('[role="radio"]');
      btns?.[next]?.focus();
    }
  };

  return (
    <div
      ref={popoverRef}
      role="dialog"
      aria-labelledby={titleId}
      aria-describedby={descId}
      data-testid="reading-position-picker"
      onClick={(e) => e.stopPropagation()}
      className={`pointer-events-auto absolute bottom-[64px] left-1/2 -translate-x-1/2 z-30 w-[360px] max-w-[calc(100%-24px)] rounded-surface border p-4 shadow-[var(--shadow-menu)] reader-popover flex flex-col gap-3 ${
        isDarkPaper
          ? "bg-[#22201E]/95 border-white/12 text-[#F0EAE1]"
          : "bg-surface-popover border-surface-glass-border text-text-primary"
      }`}
    >
      <div className="flex flex-col gap-1">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2 min-w-0">
            <GitBranch size={14} className="text-accent-fg shrink-0" />
            <h2 id={titleId} className="text-[14px] font-semibold leading-snug truncate">
              {positions.options.length === 2
                ? t("syncConflict.positions.twoTitle")
                : t("syncConflict.positions.manyTitle", { count: positions.options.length })}
            </h2>
          </div>
          <button
            type="button"
            onClick={() => {
              onClose();
              triggerRef.current?.focus();
            }}
            aria-label={t("common.dismiss")}
            className={`size-6 rounded-control flex items-center justify-center shrink-0 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[2px] focus-visible:ring-focus-ring ${
              isDarkPaper
                ? "text-[#A39A8E] hover:text-[#F0EAE1] hover:bg-white/10"
                : "text-text-tertiary hover:text-text-primary hover:bg-surface-hover"
            }`}
          >
            <X size={13.5} />
          </button>
        </div>
        <p
          id={descId}
          className={`text-[12px] leading-[1.45] ${
            isDarkPaper ? "text-[#B5ABA0]" : "text-text-secondary"
          }`}
        >
          {t("syncConflict.positions.subtitle")}
        </p>
      </div>

      {(staleNotice || needsFreshChoice) && (
        <div
          role="alert"
          className="rounded-[8px] px-2.5 py-2 bg-warning-tint border border-warning/30 flex items-start gap-2 text-[12px] text-warning"
        >
          <AlertCircle size={14} className="shrink-0 mt-0.5" />
          <span>{t("syncConflict.positions.staleNotice")}</span>
        </div>
      )}

      <div
        role="radiogroup"
        aria-labelledby={titleId}
        className="flex flex-col gap-1.5 max-h-[240px] overflow-y-auto"
      >
        {positions.options.map((opt, idx) => {
          const optId = stableOptionId(opt);
          const isSelected = !needsFreshChoice && selected !== null && stableOptionId(selected) === optId;
          return (
            <button
              key={`${optId}:${idx}`}
              ref={idx === 0 ? firstRadioRef : undefined}
              type="button"
              role="radio"
              aria-checked={isSelected}
              onClick={() => selectOptionAt(idx)}
              onKeyDown={(e) => handleRadioKeyDown(e, idx)}
              className={`w-full text-left px-3 py-2.5 rounded-[10px] border flex items-start gap-2.5 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-[2px] focus-visible:ring-focus-ring ${
                isSelected
                  ? "bg-accent-tint border-accent/45"
                  : isDarkPaper
                    ? "bg-white/[0.04] border-white/10 hover:bg-white/[0.08]"
                    : "bg-surface-inset border-border-subtle hover:bg-surface-solid"
              }`}
            >
              <span
                className={`mt-0.5 size-4 rounded-full border flex items-center justify-center shrink-0 transition-colors ${
                  isSelected
                    ? "border-accent bg-accent text-text-on-accent"
                    : isDarkPaper
                      ? "border-white/30"
                      : "border-border-default"
                }`}
              >
                {isSelected && <Check size={10} strokeWidth={3} />}
              </span>
              <span className="min-w-0 flex-1 flex flex-col gap-0.5">
                {(() => {
                  const titleParts = formatOptionTitleParts(opt);
                  return (
                    <span
                      className={`text-[13px] font-semibold leading-snug flex items-baseline min-w-0 ${
                        isSelected
                          ? "text-accent-on-tint"
                          : isDarkPaper
                            ? "text-[#F0EAE1]"
                            : "text-text-primary"
                      }`}
                    >
                      {titleParts.prefix && (
                        <span className="shrink-0 whitespace-pre">{titleParts.prefix}</span>
                      )}
                      <span className="truncate">{titleParts.primary}</span>
                      {titleParts.suffix && (
                        <span className="shrink-0 whitespace-pre">{titleParts.suffix}</span>
                      )}
                    </span>
                  );
                })()}
                <span
                  className={`text-[11.5px] leading-snug truncate ${
                    isDarkPaper ? "text-[#A39A8E]" : "text-text-tertiary"
                  }`}
                >
                  {formatOptionDetail(opt, idx)}
                </span>
              </span>
            </button>
          );
        })}
      </div>

      <div className="flex items-center justify-end gap-2 pt-1">
        <button
          type="button"
          onClick={() => {
            onClose();
            triggerRef.current?.focus();
          }}
          className={`h-8 px-3.5 rounded-control border text-[12.5px] font-medium cursor-pointer transition-colors ${
            isDarkPaper
              ? "bg-white/[0.08] border-white/12 text-[#DBD2C4] hover:bg-white/15"
              : "bg-surface-chip border-border-default text-text-primary hover:bg-surface-solid"
          }`}
        >
          {t("syncConflict.positions.later")}
        </button>
        <button
          type="button"
          disabled={saving || !selected || needsFreshChoice}
          onClick={() => {
            if (selected && !needsFreshChoice) void onConfirm(selected);
          }}
          className="h-8 px-3.5 rounded-control bg-accent hover:bg-accent-hover text-text-on-accent text-[12.5px] font-semibold inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-60 transition-colors"
        >
          {saving && <Loader2 size={12} className="animate-spin" />}
          <span>{t("syncConflict.positions.useThis")}</span>
        </button>
      </div>
    </div>
  );
}
