import { useEffect, useId, useRef } from "react";
import { Copy, GitCompare, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { compactHomePath } from "../../utils";

export interface ShadowDiffInspectTarget {
  skillName: string;
  winnerPath: string;
  shadowedPath: string;
  sourceRootLabel: string;
}

interface ShadowDiffModalProps {
  target: ShadowDiffInspectTarget | null;
  onClose: () => void;
}

export function ShadowDiffModal({ target, onClose }: ShadowDiffModalProps) {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) return;
    if (target) {
      if (!dialog.open) {
        if (typeof dialog.showModal === "function") {
          dialog.showModal();
        } else {
          dialog.setAttribute("open", "");
        }
      }
    } else if (dialog.open) {
      if (typeof dialog.close === "function") {
        dialog.close();
      } else {
        dialog.removeAttribute("open");
      }
    }
  }, [target]);

  if (!target) return null;

  const copyPath = async (path: string) => {
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(path);
        toast.success(
          t("effectiveLoad.shadowDiff.copied", {
            defaultValue: "Path copied to clipboard.",
          })
        );
      }
    } catch {
      toast.error(
        t("effectiveLoad.shadowDiff.copyFailed", {
          defaultValue: "Could not copy path.",
        })
      );
    }
  };

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      data-testid="shadow-diff-modal"
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      onClick={(e) => {
        if (e.target === dialogRef.current) onClose();
      }}
      className="w-full max-w-2xl rounded-xl border border-border bg-surface p-0 text-primary shadow-2xl backdrop:bg-black/60 overscroll-contain"
    >
      <div className="p-5 space-y-4">
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-2">
            <GitCompare className="h-4 w-4 text-amber-600 dark:text-amber-400" />
            <h1 id={titleId} className="text-[14px] font-semibold text-primary">
              {t("effectiveLoad.shadowDiff.title", {
                name: target.skillName,
                defaultValue: "Shadowed Override · {{name}}",
              })}
            </h1>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close", { defaultValue: "Close" })}
            className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-primary outline-none"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <p className="text-[13px] text-muted">
          {t("effectiveLoad.shadowDiff.description", {
            root: target.sourceRootLabel,
            defaultValue:
              "A higher-precedence root resolved this frontmatter name first, shadowing the copy in {{root}}.",
          })}
        </p>

        <div className="space-y-3">
          <div className="rounded-lg border border-emerald-500/30 bg-emerald-500/10 p-3 space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[12px] font-semibold text-emerald-700 dark:text-emerald-300">
                {t("effectiveLoad.shadowDiff.winnerLabel", {
                  defaultValue: "Winning Path (Loaded)",
                })}
              </span>
              <button
                type="button"
                onClick={() => void copyPath(target.winnerPath)}
                data-testid="copy-winner-path-btn"
                className="inline-flex items-center gap-1 rounded-md border border-emerald-500/30 bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary hover:bg-surface-hover"
              >
                <Copy className="h-3 w-3" />
                {t("effectiveLoad.shadowDiff.copyPath", {
                  defaultValue: "Copy Path",
                })}
              </button>
            </div>
            <p
              data-testid="shadow-winner-path"
              className="break-all font-mono text-[12px] text-primary"
              title={target.winnerPath}
            >
              {compactHomePath(target.winnerPath)}
            </p>
          </div>

          <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[12px] font-semibold text-amber-700 dark:text-amber-300">
                {t("effectiveLoad.shadowDiff.shadowedLabel", {
                  defaultValue: "Shadowed Path (Ignored)",
                })}
              </span>
              <button
                type="button"
                onClick={() => void copyPath(target.shadowedPath)}
                data-testid="copy-shadowed-path-btn"
                className="inline-flex items-center gap-1 rounded-md border border-amber-500/30 bg-surface px-2 py-0.5 text-[11px] font-medium text-secondary hover:bg-surface-hover"
              >
                <Copy className="h-3 w-3" />
                {t("effectiveLoad.shadowDiff.copyPath", {
                  defaultValue: "Copy Path",
                })}
              </button>
            </div>
            <p
              data-testid="shadow-loser-path"
              className="break-all font-mono text-[12px] text-primary"
              title={target.shadowedPath}
            >
              {compactHomePath(target.shadowedPath)}
            </p>
          </div>
        </div>

        <div className="flex justify-end pt-1">
          <button
            type="button"
            autoFocus
            onClick={onClose}
            className="app-button-secondary px-3 py-1.5 text-[13px]"
          >
            {t("common.close", { defaultValue: "Close" })}
          </button>
        </div>
      </div>
    </dialog>
  );
}
