import { useEffect, useId } from "react";
import { FileDiff, Loader2, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { TargetSkillDiffDto, TargetSkillDiffFileDto } from "../../lib/targetSyncApi";
import { DocumentDiffViewer } from "../DocumentDiffViewer";

export interface TargetDiffModalState {
  title: string;
  loading: boolean;
  error: string | null;
  diff: TargetSkillDiffDto | null;
}

interface TargetDiffModalProps {
  state: TargetDiffModalState | null;
  onClose: () => void;
}

const FILE_STATUS_TONE: Record<TargetSkillDiffFileDto["status"], string> = {
  added:
    "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
  removed: "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
  modified: "border-sky-500/30 bg-sky-500/10 text-sky-700 dark:text-sky-300",
};

function renderContentKindNotice(
  file: TargetSkillDiffFileDto,
  t: ReturnType<typeof useTranslation>["t"]
): string {
  switch (file.content_kind) {
    case "binary":
      return t("syncInbox.diff.binaryNotice", {
        defaultValue: "Binary file differs between Library and Target.",
      });
    case "too_large":
      return t("syncInbox.diff.tooLargeNotice", {
        defaultValue: "File is too large to render an inline text diff.",
      });
    case "permission_only":
      return t("syncInbox.diff.permissionOnlyNotice", {
        defaultValue: "File content matches; only executable permissions differ.",
      });
    default:
      return "";
  }
}

export function TargetDiffModal({ state, onClose }: TargetDiffModalProps) {
  const { t } = useTranslation();
  const titleId = useId();

  useEffect(() => {
    if (!state) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [state, onClose]);

  if (!state) return null;

  const diff = state.diff;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      data-testid="target-diff-modal"
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={onClose}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-4xl flex-col overflow-hidden rounded-xl border border-border bg-surface shadow-2xl">
        <div className="flex items-center justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="min-w-0">
            <h2
              id={titleId}
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <FileDiff className="h-4 w-4 text-accent" />
              {t("syncInbox.diff.title", {
                defaultValue: "Library vs Target Diff · {{name}}",
                name: diff?.skill_name || state.title,
              })}
            </h2>
            {diff && (
              <p className="mt-0.5 truncate text-[12px] text-muted" title={diff.target_path}>
                {diff.target_display_name} ·{" "}
                <span className="font-mono">{diff.relative_path}</span>
              </p>
            )}
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-muted transition-colors hover:text-secondary"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto px-5 py-4">
          {state.loading ? (
            <div className="flex items-center justify-center gap-2 py-12 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : state.error ? (
            <div
              role="alert"
              className="rounded-xl border border-red-500/40 bg-red-500/10 p-4 text-[13px] text-primary"
            >
              {state.error}
            </div>
          ) : !diff || diff.files.length === 0 ? (
            <div className="rounded-xl border border-border-subtle bg-bg-secondary px-4 py-8 text-center text-[13px] text-muted">
              {t("syncInbox.diff.noChanges", {
                defaultValue: "No file differences between Library and Target.",
              })}
            </div>
          ) : (
            <div className="space-y-4">
              {diff.files.map((file) => (
                <div
                  key={file.path}
                  data-diff-file={file.path}
                  className="overflow-hidden rounded-xl border border-border-subtle"
                >
                  <div className="flex flex-wrap items-center gap-2 border-b border-border-subtle bg-bg-secondary px-3 py-2">
                    <span
                      className={cn(
                        "inline-flex items-center rounded-full border px-2 py-0.5 text-[11px] font-medium",
                        FILE_STATUS_TONE[file.status]
                      )}
                    >
                      {file.status === "added"
                        ? t("syncInbox.diff.statusAdded", { defaultValue: "Added in Target" })
                        : file.status === "removed"
                          ? t("syncInbox.diff.statusRemoved", {
                              defaultValue: "Removed in Target",
                            })
                          : t("syncInbox.diff.statusModified", { defaultValue: "Modified" })}
                    </span>
                    <span
                      className="min-w-0 flex-1 truncate font-mono text-[12px] font-medium text-primary"
                      title={file.path}
                    >
                      {file.path}
                    </span>
                    {file.executable_library !== file.executable_target && (
                      <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-muted">
                        {t("syncInbox.diff.execBit", {
                          defaultValue: "mode {{library}} -> {{target}}",
                          library: file.executable_library ? "0755" : "0644",
                          target: file.executable_target ? "0755" : "0644",
                        })}
                      </span>
                    )}
                  </div>

                  {file.content_kind === "text" ? (
                    file.library_text !== null || file.target_text !== null ? (
                      <DocumentDiffViewer
                        original={file.library_text ?? ""}
                        updated={file.target_text ?? ""}
                        className="!space-y-0 !rounded-none !border-0"
                      />
                    ) : file.unified_diff ? (
                      <pre className="overflow-x-auto bg-bg-secondary p-3 font-mono text-[12px] leading-5 text-secondary whitespace-pre-wrap break-words">
                        {file.unified_diff}
                      </pre>
                    ) : null
                  ) : (
                    <div className="px-4 py-3 text-[12px] text-muted">
                      {renderContentKindNotice(file, t)}
                    </div>
                  )}
                </div>
              ))}
            </div>
          )}
        </div>

        <div className="flex items-center justify-end border-t border-border-subtle px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            className="app-button-secondary py-2"
          >
            {t("common.close")}
          </button>
        </div>
      </div>
    </div>
  );
}
