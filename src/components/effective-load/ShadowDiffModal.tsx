import { useEffect, useId, useRef, useState } from "react";
import { AlertTriangle, CheckCircle2, Copy, GitCompare, Loader2, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { compactHomePath } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import {
  compareEffectiveSkillPaths,
  type CollisionPolicy,
  type CompareEffectiveSkillPathsDto,
  type EffectiveEntryStatus,
} from "../../lib/effectiveLoadApi";

export interface ShadowDiffInspectTarget {
  skillName: string;
  winnerPath: string;
  shadowedPath: string;
  sourceRootLabel: string;
  entryStatus: EffectiveEntryStatus;
  collisionPolicy: CollisionPolicy;
  winnerStatus?: EffectiveEntryStatus | null;
  isVendorTier?: boolean;
}

interface ShadowDiffModalProps {
  target: ShadowDiffInspectTarget | null;
  onClose: () => void;
}

export function ShadowDiffModal({ target, onClose }: ShadowDiffModalProps) {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();
  const targetKey = target ? `${target.winnerPath}::${target.shadowedPath}` : "";
  const [compareState, setCompareState] = useState<{
    key: string;
    result: CompareEffectiveSkillPathsDto | null;
    error: string | null;
  }>({ key: "", result: null, error: null });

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

  useEffect(() => {
    if (!target) return;
    let active = true;
    const key = `${target.winnerPath}::${target.shadowedPath}`;
    compareEffectiveSkillPaths(target.winnerPath, target.shadowedPath)
      .then((result) => {
        if (!active) return;
        setCompareState({ key, result, error: null });
      })
      .catch((error) => {
        if (!active) return;
        setCompareState({
          key,
          result: null,
          error: getErrorMessage(
            error,
            t("effectiveLoad.shadowDiff.compareFailed", {
              defaultValue: "Could not compare SKILL.md files.",
            })
          ),
        });
      });
    return () => {
      active = false;
    };
  }, [target, t]);

  if (!target) return null;

  const loadingComparison = compareState.key !== targetKey;
  const comparison =
    compareState.key === targetKey ? compareState.result : null;
  const compareError =
    compareState.key === targetKey ? compareState.error : null;

  const isDuplicateLoaded =
    target.entryStatus === "duplicate_loaded" ||
    target.collisionPolicy === "loads_all_duplicates";
  const isNamespacedCoexist =
    target.collisionPolicy === "namespaced_vendor" && Boolean(target.isVendorTier);
  const isDmiWinner = !isDuplicateLoaded && !isNamespacedCoexist && target.winnerStatus === "hidden_dmi";

  const modalTitle = isDuplicateLoaded
    ? t("effectiveLoad.shadowDiff.duplicateTitle", {
        name: target.skillName,
        defaultValue: "Both Copies Loaded · {{name}}",
      })
    : isNamespacedCoexist
      ? t("effectiveLoad.shadowDiff.coexistTitle", {
          name: target.skillName,
          defaultValue: "Coexisting Namespaced Skill · {{name}}",
        })
      : isDmiWinner
        ? t("effectiveLoad.shadowDiff.dmiWinnerTitle", {
            name: target.skillName,
            defaultValue: "Shadowed by DMI-Hidden Winner · {{name}}",
          })
        : t("effectiveLoad.shadowDiff.title", {
            name: target.skillName,
            defaultValue: "Shadowed Override · {{name}}",
          });

  const modalDescription = isDuplicateLoaded
    ? t("effectiveLoad.shadowDiff.duplicateDescription", {
        defaultValue:
          "This surface loads all duplicate copies sharing this frontmatter name into the session prompt.",
      })
    : isNamespacedCoexist
      ? t("effectiveLoad.shadowDiff.coexistDescription", {
          root: target.sourceRootLabel,
          defaultValue:
            "Vendor skills are namespaced on this surface and coexist alongside the user-root copy in {{root}}.",
        })
      : isDmiWinner
        ? t("effectiveLoad.shadowDiff.dmiWinnerDescription", {
            root: target.sourceRootLabel,
            defaultValue:
              "A higher-precedence skill with disable-model-invocation: true claimed this frontmatter name first, shadowing the copy in {{root}}.",
          })
        : t("effectiveLoad.shadowDiff.description", {
            root: target.sourceRootLabel,
            defaultValue:
              "A higher-precedence root resolved this frontmatter name first, shadowing the copy in {{root}}.",
          });

  const leftCardLabel = isDuplicateLoaded
    ? t("effectiveLoad.shadowDiff.firstLoadedLabel", {
        defaultValue: "First Loaded Copy",
      })
    : isNamespacedCoexist
      ? t("effectiveLoad.shadowDiff.userCopyLabel", {
          defaultValue: "User Root Copy",
        })
      : isDmiWinner
        ? t("effectiveLoad.shadowDiff.dmiWinnerLabel", {
            defaultValue: "Winning Path (Hidden · DMI)",
          })
        : t("effectiveLoad.shadowDiff.winnerLabel", {
            defaultValue: "Winning Path (Loaded)",
          });

  const rightCardLabel = isDuplicateLoaded
    ? t("effectiveLoad.shadowDiff.alsoLoadedLabel", {
        defaultValue: "Also Loaded Copy",
      })
    : isNamespacedCoexist
      ? t("effectiveLoad.shadowDiff.vendorCopyLabel", {
          defaultValue: "Namespaced Vendor Copy",
        })
      : t("effectiveLoad.shadowDiff.shadowedLabel", {
          defaultValue: "Shadowed Path (Ignored)",
        });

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
      className="w-full max-w-3xl rounded-xl border border-border bg-surface p-0 text-primary shadow-2xl backdrop:bg-black/60 overscroll-contain"
    >
      <div className="flex max-h-[85vh] flex-col">
        <div className="flex items-start justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="flex items-center gap-2">
            <GitCompare className="h-4 w-4 text-amber-600 dark:text-amber-400" />
            <h1 id={titleId} className="text-[14px] font-semibold text-primary">
              {modalTitle}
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

        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto p-5">
          <p className="text-[13px] text-muted">{modalDescription}</p>

          {loadingComparison ? (
            <div
              data-testid="shadow-compare-loading"
              className="flex items-center gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px] text-muted"
            >
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
              {t("effectiveLoad.shadowDiff.comparing", {
                defaultValue: "Comparing SKILL.md files...",
              })}
            </div>
          ) : compareError ? (
            <div
              role="alert"
              data-testid="shadow-compare-error"
              className="flex items-center gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-[12px] text-red-700 dark:text-red-300"
            >
              <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
              <span>{compareError}</span>
            </div>
          ) : comparison ? (
            (() => {
              const comparisonStatus =
                comparison.comparison_status ??
                (!comparison.left_exists || !comparison.right_exists
                  ? "incomplete"
                  : comparison.identical_content
                    ? "identical"
                    : "different");
              const verdictClass =
                comparisonStatus === "identical"
                  ? "inline-flex items-center gap-1.5 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-1 text-[12px] font-medium text-emerald-700 dark:text-emerald-300"
                  : comparisonStatus === "different"
                    ? "inline-flex items-center gap-1.5 rounded-full border border-amber-500/30 bg-amber-500/10 px-2.5 py-1 text-[12px] font-medium text-amber-700 dark:text-amber-300"
                    : "inline-flex items-center gap-1.5 rounded-full border border-border-subtle bg-bg-secondary px-2.5 py-1 text-[12px] font-medium text-secondary";
              const verdictText =
                comparisonStatus === "identical"
                  ? t("effectiveLoad.shadowDiff.identicalContent", {
                      defaultValue: "Identical SKILL.md content",
                    })
                  : comparisonStatus === "different"
                    ? t("effectiveLoad.shadowDiff.differentContent", {
                        defaultValue: "Different SKILL.md content",
                      })
                    : t("effectiveLoad.shadowDiff.incompleteContent", {
                        defaultValue:
                          "Comparison incomplete (file unavailable or exceeds 256 KB preview limit)",
                      });
              return (
                <div className="space-y-2">
                  <div
                    data-testid="shadow-compare-verdict"
                    data-status={comparisonStatus}
                    className={verdictClass}
                  >
                    {comparisonStatus === "identical" ? (
                      <CheckCircle2 className="h-3.5 w-3.5" />
                    ) : (
                      <AlertTriangle className="h-3.5 w-3.5" />
                    )}
                    <span>{verdictText}</span>
                  </div>
                  {comparison.warning && (
                    <p
                      data-testid="shadow-compare-warning"
                      className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[12px] text-amber-700 dark:text-amber-300"
                    >
                      {comparison.warning}
                    </p>
                  )}
                </div>
              );
            })()
          ) : null}

          <div className="grid gap-3 md:grid-cols-2">
            <div className="rounded-lg border border-emerald-500/30 bg-emerald-500/10 p-3 space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[12px] font-semibold text-emerald-700 dark:text-emerald-300">
                  {leftCardLabel}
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
                className="break-all font-mono text-[11px] text-primary"
                title={target.winnerPath}
              >
                {compactHomePath(target.winnerPath)}
              </p>
              {comparison && (
                <div className="space-y-1.5">
                  <div className="flex flex-wrap items-center gap-2 text-[11px] text-muted tabular-nums">
                    {comparison.left_name && (
                      <span className="font-mono text-secondary">
                        name: {comparison.left_name}
                      </span>
                    )}
                    {comparison.left_bytes != null && (
                      <span>{comparison.left_bytes.toLocaleString("en-US")} B</span>
                    )}
                  </div>
                  {comparison.left_exists && comparison.left_excerpt ? (
                    <pre
                      data-testid="shadow-left-excerpt"
                      className="max-h-56 overflow-auto rounded-md border border-border-subtle bg-surface p-2.5 font-mono text-[11px] leading-relaxed text-secondary whitespace-pre-wrap break-words"
                    >
                      {comparison.left_excerpt}
                    </pre>
                  ) : (
                    <p className="text-[11px] text-muted">
                      {t("effectiveLoad.shadowDiff.missingFile", {
                        defaultValue: "SKILL.md not found at this path.",
                      })}
                    </p>
                  )}
                </div>
              )}
            </div>

            <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[12px] font-semibold text-amber-700 dark:text-amber-300">
                  {rightCardLabel}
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
                className="break-all font-mono text-[11px] text-primary"
                title={target.shadowedPath}
              >
                {compactHomePath(target.shadowedPath)}
              </p>
              {comparison && (
                <div className="space-y-1.5">
                  <div className="flex flex-wrap items-center gap-2 text-[11px] text-muted tabular-nums">
                    {comparison.right_name && (
                      <span className="font-mono text-secondary">
                        name: {comparison.right_name}
                      </span>
                    )}
                    {comparison.right_bytes != null && (
                      <span>{comparison.right_bytes.toLocaleString("en-US")} B</span>
                    )}
                  </div>
                  {comparison.right_exists && comparison.right_excerpt ? (
                    <pre
                      data-testid="shadow-right-excerpt"
                      className="max-h-56 overflow-auto rounded-md border border-border-subtle bg-surface p-2.5 font-mono text-[11px] leading-relaxed text-secondary whitespace-pre-wrap break-words"
                    >
                      {comparison.right_excerpt}
                    </pre>
                  ) : (
                    <p className="text-[11px] text-muted">
                      {t("effectiveLoad.shadowDiff.missingFile", {
                        defaultValue: "SKILL.md not found at this path.",
                      })}
                    </p>
                  )}
                </div>
              )}
            </div>
          </div>
        </div>

        <div className="flex justify-end border-t border-border-subtle px-5 py-3.5">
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
