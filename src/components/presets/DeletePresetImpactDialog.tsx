import { useCallback, useEffect, useRef, useState } from "react";
import { AlertTriangle, Layers, Link2, Loader2, RefreshCw, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../lib/tauri";
import type { Preset } from "../../lib/tauri";
import {
  previewDeletePreset,
  type BoundTargetSummaryRef,
  type PresetDeleteImpact,
  type PresetSummaryRef,
} from "../../lib/presetBindingsApi";
import { getErrorMessage } from "../../lib/error";
import { notifyPresetBindingsChanged } from "../../lib/presetStatus";
import { useOptionalApp } from "../../context/AppContext";

export interface DeletePresetImpactDialogProps {
  preset: Pick<Preset, "id" | "name"> | null;
  onClose: () => void;
  onDeleted?: (deletedPresetId: string) => Promise<void> | void;
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function isValidParentPresetRef(value: unknown): value is PresetSummaryRef {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const item = value as Record<string, unknown>;
  return isNonEmptyString(item.id) && isNonEmptyString(item.name);
}

function isValidBoundTargetRef(value: unknown): value is BoundTargetSummaryRef {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const item = value as Record<string, unknown>;
  return (
    isNonEmptyString(item.target_id) &&
    isNonEmptyString(item.display_name) &&
    isNonEmptyString(item.kind)
  );
}

function parseDeleteImpact(
  raw: unknown,
  expectedPresetId: string,
): PresetDeleteImpact | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const candidate = raw as Record<string, unknown>;
  if (candidate.preset_id !== expectedPresetId) return null;
  if (!Array.isArray(candidate.parent_presets) || !Array.isArray(candidate.bound_targets)) {
    return null;
  }
  if (
    !candidate.parent_presets.every(isValidParentPresetRef) ||
    !candidate.bound_targets.every(isValidBoundTargetRef)
  ) {
    return null;
  }
  return raw as PresetDeleteImpact;
}

export function DeletePresetImpactDialog({
  preset,
  onClose,
  onDeleted,
}: DeletePresetImpactDialogProps) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const [impact, setImpact] = useState<PresetDeleteImpact | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [deleteError, setDeleteError] = useState<string | null>(null);

  const reqSeqRef = useRef(0);
  const deletingRef = useRef(false);
  const tRef = useRef(t);
  tRef.current = t;

  const presetId = preset?.id ?? null;

  const loadImpact = useCallback(async (id: string) => {
    const seq = ++reqSeqRef.current;
    setImpact(null);
    setPreviewLoading(true);
    setPreviewError(null);
    try {
      const result = await previewDeletePreset(id);
      if (reqSeqRef.current !== seq) return;
      const parsed = parseDeleteImpact(result, id);
      if (!parsed) {
        setImpact(null);
        setPreviewError(
          tRef.current("presetComposition.deleteImpact.previewError", {
            defaultValue: "Could not inspect delete impact.",
          }),
        );
        return;
      }
      setImpact(parsed);
    } catch (error) {
      if (reqSeqRef.current !== seq) return;
      setImpact(null);
      setPreviewError(
        getErrorMessage(
          error,
          tRef.current("presetComposition.deleteImpact.previewError", {
            defaultValue: "Could not inspect delete impact.",
          }),
        ),
      );
    } finally {
      if (reqSeqRef.current === seq) {
        setPreviewLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    setDeleteError(null);
    if (!presetId) {
      reqSeqRef.current += 1;
      setImpact(null);
      setPreviewError(null);
      setPreviewLoading(false);
      return;
    }
    void loadImpact(presetId);
  }, [presetId, loadImpact]);

  useEffect(() => {
    if (!preset || deleting) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [preset, deleting, onClose]);

  if (!preset) return null;

  const validImpact = impact !== null && impact.preset_id === preset.id ? impact : null;
  const canConfirmDelete = !deleting && !previewLoading && !previewError && validImpact !== null;
  const parentPresets = validImpact?.parent_presets ?? [];
  const boundTargets = validImpact?.bound_targets ?? [];
  const hasImpact = parentPresets.length > 0 || boundTargets.length > 0;

  const handleClose = () => {
    if (!deletingRef.current) onClose();
  };

  const handleConfirmDelete = async () => {
    if (deletingRef.current || !canConfirmDelete) return;
    deletingRef.current = true;
    setDeleting(true);
    setDeleteError(null);
    try {
      await api.deletePreset(preset.id);
      if (onDeleted) {
        await onDeleted(preset.id);
      } else if (app) {
        await Promise.all([app.refreshPresets(), app.refreshManagedSkills()]);
      }
      notifyPresetBindingsChanged();
      onClose();
    } catch (error) {
      setDeleteError(
        getErrorMessage(
          error,
          t("presetComposition.deleteImpact.deleteError", {
            defaultValue: "Failed to delete preset.",
          }),
        ),
      );
    } finally {
      deletingRef.current = false;
      setDeleting(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="delete-preset-impact-title"
      data-testid="delete-preset-impact-dialog"
      className="fixed inset-0 z-50 flex items-center justify-center"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={handleClose}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-[440px] flex-col rounded-xl border border-border bg-surface p-5 shadow-2xl">
        <div className="mb-3 flex items-center justify-between gap-2">
          <h2
            id="delete-preset-impact-title"
            className="flex items-center gap-2 text-[14px] font-semibold text-primary"
          >
            <AlertTriangle className="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
            {t("presetComposition.deleteImpact.title", {
              name: preset.name,
              defaultValue: "Delete preset \"{{name}}\"?",
            })}
          </h2>
          <button
            type="button"
            onClick={handleClose}
            disabled={deleting}
            aria-label={t("common.cancel")}
            className="rounded-md p-1 text-muted transition-colors hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto pr-0.5">
          {previewLoading ? (
            <div
              data-testid="delete-preset-impact-loading"
              className="flex items-center gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-3 text-[13px] text-muted"
            >
              <Loader2 className="h-4 w-4 animate-spin shrink-0" />
              <span>
                {t("presetComposition.deleteImpact.loading", {
                  defaultValue: "Checking parent presets and bound targets...",
                })}
              </span>
            </div>
          ) : previewError ? (
            <div
              data-testid="delete-preset-preview-error"
              className="rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 text-[12px] text-amber-700 dark:text-amber-300"
            >
              <p className="font-medium">{previewError}</p>
              <button
                type="button"
                onClick={() => void loadImpact(preset.id)}
                className="mt-2 inline-flex items-center gap-1 rounded-md border border-amber-500/40 px-2 py-1 text-[12px] font-medium transition-colors hover:bg-amber-500/15"
              >
                <RefreshCw className="h-3 w-3" />
                {t("presetComposition.deleteImpact.retryPreview", {
                  defaultValue: "Retry check",
                })}
              </button>
            </div>
          ) : hasImpact ? (
            <>
              {parentPresets.length > 0 && (
                <section
                  data-testid="delete-preset-impact-parents"
                  className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3"
                >
                  <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-amber-700 dark:text-amber-300">
                    <Layers className="h-3.5 w-3.5 shrink-0" />
                    {t("presetComposition.deleteImpact.parentsHeading", {
                      count: parentPresets.length,
                      defaultValue: "Included by {{count}} preset(s)",
                    })}
                  </h3>
                  <p className="mt-1 text-[12px] text-secondary">
                    {t("presetComposition.deleteImpact.parentsDescription", {
                      defaultValue:
                        "Their include link to this preset will be removed, reducing their inherited skills.",
                    })}
                  </p>
                  <div className="mt-2 flex flex-wrap gap-1.5">
                    {parentPresets.map((parent) => (
                      <span
                        key={parent.id}
                        className="rounded-full border border-border-subtle bg-surface px-2.5 py-0.5 text-[11px] font-medium text-primary"
                      >
                        {parent.name}
                      </span>
                    ))}
                  </div>
                </section>
              )}

              {boundTargets.length > 0 && (
                <section
                  data-testid="delete-preset-impact-targets"
                  className="rounded-lg border border-sky-500/30 bg-sky-500/10 p-3"
                >
                  <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-sky-700 dark:text-sky-300">
                    <Link2 className="h-3.5 w-3.5 shrink-0" />
                    {t("presetComposition.deleteImpact.targetsHeading", {
                      count: boundTargets.length,
                      defaultValue: "Bound to {{count}} target(s)",
                    })}
                  </h3>
                  <p className="mt-1 text-[12px] text-secondary">
                    {t("presetComposition.deleteImpact.targetsDescription", {
                      defaultValue:
                        "Target bindings to this preset will be removed, while existing deployed skill files on disk remain untouched.",
                    })}
                  </p>
                  <div className="mt-2 flex flex-wrap gap-1.5">
                    {boundTargets.map((target) => (
                      <span
                        key={target.target_id}
                        className="rounded-full border border-border-subtle bg-surface px-2.5 py-0.5 text-[11px] font-medium text-primary"
                      >
                        {target.display_name}
                      </span>
                    ))}
                  </div>
                </section>
              )}
            </>
          ) : (
            <p
              data-testid="delete-preset-impact-clean"
              className="text-[13px] text-tertiary"
            >
              {t("presetComposition.deleteImpact.cleanConfirm", {
                name: preset.name,
                defaultValue:
                  "No other presets include \"{{name}}\" and no targets are bound to it. Deleting this preset will not remove any skill files from your library or targets.",
              })}
            </p>
          )}

          {deleteError && (
            <div
              data-testid="delete-preset-error"
              className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-[12px] text-red-700 dark:text-red-300"
            >
              {deleteError}
            </div>
          )}
        </div>

        <div className="mt-5 flex justify-end gap-2">
          <button
            type="button"
            onClick={handleClose}
            disabled={deleting}
            className="rounded-lg px-3 py-1.5 text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            data-testid="delete-preset-confirm-btn"
            onClick={() => void handleConfirmDelete()}
            disabled={!canConfirmDelete}
            className="rounded-lg border border-red-500/50 bg-red-600/90 px-3 py-1.5 text-[13px] font-medium text-white transition-colors hover:bg-red-500 disabled:cursor-not-allowed disabled:opacity-50"
          >
            {deleting ? t("common.loading") : t("common.delete")}
          </button>
        </div>
      </div>
    </div>
  );
}
