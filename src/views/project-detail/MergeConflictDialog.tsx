import { useEffect, useId, useState } from "react";
import { GitMerge, Loader2, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type {
  TargetFileResolution,
  TargetMergeConflictDto,
} from "../../lib/targetSyncApi";

export interface MergeConflictState {
  deploymentId: string;
  skillName: string;
  autoMergedFiles: string[];
  conflicts: TargetMergeConflictDto[];
}

interface MergeConflictDialogProps {
  state: MergeConflictState | null;
  submitting: boolean;
  onClose: () => void;
  onSubmitResolutions: (resolutions: TargetFileResolution[]) => Promise<void>;
}

type SideChoice = "keep_library" | "keep_target";
type ContentViewTab = "library" | "target" | "base";

export function MergeConflictDialog({
  state,
  submitting,
  onClose,
  onSubmitResolutions,
}: MergeConflictDialogProps) {
  if (!state) return null;
  const conflictKey = `${state.deploymentId}:${state.conflicts.map((c) => c.path).join("|")}`;
  return (
    <MergeConflictDialogBody
      key={conflictKey}
      state={state}
      submitting={submitting}
      onClose={onClose}
      onSubmitResolutions={onSubmitResolutions}
    />
  );
}

function MergeConflictDialogBody({
  state,
  submitting,
  onClose,
  onSubmitResolutions,
}: {
  state: MergeConflictState;
  submitting: boolean;
  onClose: () => void;
  onSubmitResolutions: (resolutions: TargetFileResolution[]) => Promise<void>;
}) {
  const { t } = useTranslation();
  const titleId = useId();

  const [choices, setChoices] = useState<Record<string, SideChoice>>({});
  const [selectedPath, setSelectedPath] = useState<string>(
    () => state.conflicts[0]?.path ?? ""
  );
  const [contentTab, setContentTab] = useState<ContentViewTab>("library");

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !submitting) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [submitting, onClose]);

  const activeConflict =
    state.conflicts.find((item) => item.path === selectedPath) ?? state.conflicts[0] ?? null;

  const resolvedCount = state.conflicts.filter((item) => !!choices[item.path]).length;
  const allResolved =
    state.conflicts.length > 0 && resolvedCount === state.conflicts.length;

  const handleApply = async () => {
    if (!allResolved) return;
    const resolutions: TargetFileResolution[] = state.conflicts.map((item) => ({
      path: item.path,
      strategy: choices[item.path],
    }));
    await onSubmitResolutions(resolutions);
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      data-testid="merge-conflict-dialog"
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={() => {
          if (!submitting) onClose();
        }}
      />

      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-4xl flex-col overflow-hidden rounded-xl border border-border bg-surface shadow-2xl">
        <div className="flex items-center justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="min-w-0">
            <h2
              id={titleId}
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <GitMerge className="h-4 w-4 text-violet-600 dark:text-violet-400" />
              {t("project.mergeDialog.title", {
                defaultValue: "Resolve 3-Way Merge Conflicts · {{name}}",
                name: state.skillName,
              })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("project.mergeDialog.subtitle", {
                defaultValue:
                  "No conflict markers have been written to disk. Choose Keep Library or Keep Target for each conflicted file.",
              })}
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            disabled={submitting}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-muted transition-colors hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {state.autoMergedFiles.length > 0 && (
          <div className="border-b border-border-subtle bg-bg-secondary px-5 py-2 text-[12px] text-muted">
            {t("project.mergeDialog.autoMergedSummary", {
              defaultValue: "Auto-merged cleanly: {{files}}",
              files: state.autoMergedFiles.join(", "),
            })}
          </div>
        )}

        <div className="grid min-h-0 flex-1 grid-cols-1 overflow-hidden md:grid-cols-[260px_minmax(0,1fr)]">
          {/* Conflicted file list */}
          <div className="overflow-y-auto border-b border-border-subtle bg-bg-secondary p-3 md:border-r md:border-b-0">
            <p className="mb-2 text-[11px] font-semibold uppercase tracking-[0.06em] text-muted">
              {t("project.mergeDialog.conflictedFiles", {
                defaultValue: "Conflicted Files ({{resolved}}/{{total}})",
                resolved: resolvedCount,
                total: state.conflicts.length,
              })}
            </p>
            <div className="space-y-1.5">
              {state.conflicts.map((conflict) => {
                const chosen = choices[conflict.path];
                const isSelected = activeConflict?.path === conflict.path;
                return (
                  <button
                    key={conflict.path}
                    type="button"
                    onClick={() => setSelectedPath(conflict.path)}
                    className={cn(
                      "flex w-full flex-col gap-1 rounded-lg border px-2.5 py-2 text-left transition-colors",
                      isSelected
                        ? "border-accent-border bg-surface text-primary"
                        : "border-transparent bg-transparent text-secondary hover:bg-surface-hover"
                    )}
                  >
                    <span className="truncate font-mono text-[12px] font-medium">
                      {conflict.path}
                    </span>
                    <span className="text-[11px] text-muted">
                      {chosen === "keep_library"
                        ? t("project.mergeDialog.chosenLibrary", { defaultValue: "Keep Library" })
                        : chosen === "keep_target"
                          ? t("project.mergeDialog.chosenTarget", { defaultValue: "Keep Target" })
                          : conflict.description}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>

          {/* Active file inspector */}
          <div className="flex min-h-0 flex-col overflow-hidden p-4">
            {activeConflict && (
              <>
                <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
                  <div className="min-w-0">
                    <p className="truncate font-mono text-[13px] font-semibold text-primary">
                      {activeConflict.path}
                    </p>
                    <p className="text-[12px] text-muted">{activeConflict.description}</p>
                  </div>

                  <div className="flex items-center gap-2">
                    <button
                      type="button"
                      disabled={submitting}
                      onClick={() =>
                        setChoices((prev) => ({
                          ...prev,
                          [activeConflict.path]: "keep_library",
                        }))
                      }
                      className={cn(
                        "rounded-lg border px-3 py-1.5 text-[12px] font-medium transition-colors",
                        choices[activeConflict.path] === "keep_library"
                          ? "border-accent-border bg-accent-dark text-white"
                          : "border-border-subtle bg-surface text-secondary hover:bg-surface-hover"
                      )}
                    >
                      {t("project.mergeDialog.keepLibrary", { defaultValue: "Keep Library" })}
                    </button>
                    <button
                      type="button"
                      disabled={submitting}
                      onClick={() =>
                        setChoices((prev) => ({
                          ...prev,
                          [activeConflict.path]: "keep_target",
                        }))
                      }
                      className={cn(
                        "rounded-lg border px-3 py-1.5 text-[12px] font-medium transition-colors",
                        choices[activeConflict.path] === "keep_target"
                          ? "border-accent-border bg-accent-dark text-white"
                          : "border-border-subtle bg-surface text-secondary hover:bg-surface-hover"
                      )}
                    >
                      {t("project.mergeDialog.keepTarget", { defaultValue: "Keep Target" })}
                    </button>
                  </div>
                </div>

                {activeConflict.is_binary ? (
                  <div className="rounded-lg border border-border-subtle bg-bg-secondary p-4 text-[12px] text-muted">
                    {t("project.mergeDialog.binaryHint", {
                      defaultValue:
                        "Binary file conflict. Pick Keep Library or Keep Target above to choose which version to preserve.",
                    })}
                  </div>
                ) : (
                  <>
                    <div role="tablist" className="mb-2 flex items-center gap-1.5">
                      {(["library", "target", "base"] as const).map((tab) => (
                        <button
                          key={tab}
                          type="button"
                          role="tab"
                          aria-selected={contentTab === tab}
                          onClick={() => setContentTab(tab)}
                          className={cn(
                            "rounded-full px-2.5 py-1 text-[12px] font-medium transition-colors",
                            contentTab === tab
                              ? "bg-accent text-white"
                              : "bg-surface-hover text-muted hover:text-secondary"
                          )}
                        >
                          {tab === "library"
                            ? t("project.mergeDialog.tabLibrary", { defaultValue: "Library" })
                            : tab === "target"
                              ? t("project.mergeDialog.tabTarget", { defaultValue: "Target (Project)" })
                              : t("project.mergeDialog.tabBase", { defaultValue: "Common Base" })}
                        </button>
                      ))}
                    </div>

                    <pre className="min-h-[200px] flex-1 overflow-auto rounded-lg border border-border-subtle bg-bg-secondary p-3 font-mono text-[12px] leading-5 text-secondary whitespace-pre-wrap break-words">
                      {contentTab === "library"
                        ? (activeConflict.library_content ??
                          t("project.mergeDialog.fileDeleted", {
                            defaultValue: "(File deleted on this side)",
                          }))
                        : contentTab === "target"
                          ? (activeConflict.target_content ??
                            t("project.mergeDialog.fileDeleted", {
                              defaultValue: "(File deleted on this side)",
                            }))
                          : (activeConflict.base_content ??
                            t("project.mergeDialog.noBaseContent", {
                              defaultValue: "(Not present in common base)",
                            }))}
                    </pre>
                  </>
                )}
              </>
            )}
          </div>
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-border-subtle px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            disabled={submitting}
            className="app-button-secondary py-2"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            disabled={!allResolved || submitting}
            onClick={() => void handleApply()}
            className="app-button-primary py-2"
          >
            {submitting ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <GitMerge className="h-3.5 w-3.5" />
            )}
            {t("project.mergeDialog.apply", { defaultValue: "Apply Merge" })}
          </button>
        </div>
      </div>
    </div>
  );
}
