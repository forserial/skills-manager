import { useCallback, useEffect, useId, useRef, useState } from "react";
import { AlertTriangle, Loader2, Plus, RotateCcw, SlidersHorizontal, Trash2, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import {
  listEffectiveLoadSurfaces,
  loadSurfaceReadsetOverridesSnapshot,
  resetSurfaceReadsetOverride,
  saveSurfaceReadsetOverrides,
  type AgentSurfaceSpec,
  type ExtraReadRootOverride,
  type SurfaceOverrideConfig,
  type SurfaceOverridesMap,
} from "../../lib/effectiveLoadApi";
import { ToggleSwitch } from "../ToggleSwitch";

interface SurfaceOverridesModalProps {
  open: boolean;
  initialSurfaceId: string | null;
  onClose: () => void;
  onSaved: () => Promise<void> | void;
}

interface EditableSurfaceDraft {
  hidden: boolean;
  ceilingInput: string;
  extraRoots: ExtraReadRootOverride[];
}

function getBaseHidden(surface: AgentSurfaceSpec): boolean {
  return Boolean(surface.default_hidden ?? false);
}

function buildInitialDrafts(
  surfaces: AgentSurfaceSpec[],
  overrides: SurfaceOverridesMap
): Record<string, EditableSurfaceDraft> {
  const drafts: Record<string, EditableSurfaceDraft> = {};
  for (const surface of surfaces) {
    const existing = overrides[surface.surface_id];
    const baseHidden = getBaseHidden(surface);
    // Derive override state from the atomic `getSettings()` snapshot backing
    // `loadedRawOverridesJson` and fall back to unoverridden `default_hidden`
    // (never `surface.hidden`), avoiding split-read skew (`CODEX-W8-W3-4`).
    drafts[surface.surface_id] = {
      hidden:
        existing?.hidden !== undefined && existing?.hidden !== null
          ? Boolean(existing.hidden)
          : baseHidden,
      ceilingInput:
        existing?.ceiling_tokens_override !== undefined &&
        existing.ceiling_tokens_override !== null
          ? String(existing.ceiling_tokens_override)
          : "",
      extraRoots: existing?.extra_read_roots
        ? existing.extra_read_roots.map((r) => ({ ...r }))
        : [],
    };
  }
  return drafts;
}

export function SurfaceOverridesModal({
  open,
  initialSurfaceId,
  onClose,
  onSaved,
}: SurfaceOverridesModalProps) {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = useId();
  const loadEpochRef = useRef(0);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [snapshotValid, setSnapshotValid] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [surfaces, setSurfaces] = useState<AgentSurfaceSpec[]>([]);
  const [existingOverrides, setExistingOverrides] =
    useState<SurfaceOverridesMap>({});
  const [loadedRawOverridesJson, setLoadedRawOverridesJson] = useState<
    string | null
  >(null);
  const [saveConflict, setSaveConflict] = useState(false);
  const [drafts, setDrafts] = useState<Record<string, EditableSurfaceDraft>>({});
  const [activeSurfaceId, setActiveSurfaceId] = useState<string | null>(null);
  const [newRootLabel, setNewRootLabel] = useState("");
  const [newRootPath, setNewRootPath] = useState("");
  const [newRootRecursive, setNewRootRecursive] = useState(false);
  const [validationError, setValidationError] = useState<string | null>(null);

  const resetDraftRootInputs = useCallback(() => {
    setNewRootLabel("");
    setNewRootPath("");
    setNewRootRecursive(false);
    setValidationError(null);
  }, []);

  const loadSnapshot = useCallback(async () => {
    const epoch = ++loadEpochRef.current;
    setLoading(true);
    setSnapshotValid(false);
    setLoadError(null);
    setSaveConflict(false);
    resetDraftRootInputs();
    try {
      const [allSurfaces, storedSnapshot] = await Promise.all([
        listEffectiveLoadSurfaces(true),
        loadSurfaceReadsetOverridesSnapshot(),
      ]);
      if (epoch !== loadEpochRef.current) return;
      setSurfaces(allSurfaces);
      setExistingOverrides(storedSnapshot.overrides);
      setLoadedRawOverridesJson(storedSnapshot.rawJson);
      setDrafts(buildInitialDrafts(allSurfaces, storedSnapshot.overrides));
      const preferred =
        initialSurfaceId &&
        allSurfaces.some((s) => s.surface_id === initialSurfaceId)
          ? initialSurfaceId
          : (allSurfaces[0]?.surface_id ?? null);
      setActiveSurfaceId(preferred);
      setSnapshotValid(true);
      setLoadError(null);
    } catch (error) {
      if (epoch !== loadEpochRef.current) return;
      const msg = getErrorMessage(
        error,
        t("effectiveLoad.overrides.loadFailed", {
          defaultValue: "Failed to load surface configuration.",
        })
      );
      setSnapshotValid(false);
      setLoadError(msg);
      toast.error(msg);
    } finally {
      if (epoch === loadEpochRef.current) {
        setLoading(false);
      }
    }
  }, [initialSurfaceId, resetDraftRootInputs, t]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) return;
    if (open) {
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
  }, [open]);

  useEffect(() => {
    if (!open) {
      loadEpochRef.current += 1;
      setSnapshotValid(false);
      setLoadError(null);
      setLoadedRawOverridesJson(null);
      setSaveConflict(false);
      resetDraftRootInputs();
      return;
    }
    void loadSnapshot();
  }, [open, loadSnapshot, resetDraftRootInputs]);

  if (!open) return null;

  const activeSurface =
    surfaces.find((s) => s.surface_id === activeSurfaceId) ?? null;
  const activeDraft = activeSurfaceId ? drafts[activeSurfaceId] : undefined;

  const updateDraft = (
    surfaceId: string,
    updater: (draft: EditableSurfaceDraft) => EditableSurfaceDraft
  ) => {
    const surface = surfaces.find((s) => s.surface_id === surfaceId);
    setDrafts((prev) => {
      const current = prev[surfaceId] ?? {
        hidden: surface ? getBaseHidden(surface) : false,
        ceilingInput: "",
        extraRoots: [],
      };
      return { ...prev, [surfaceId]: updater(current) };
    });
    setValidationError(null);
  };

  const handleAddExtraRoot = () => {
    if (!activeSurfaceId) return;
    const label = newRootLabel.trim();
    const path = newRootPath.trim();
    if (!label || !path) {
      setValidationError(
        t("effectiveLoad.overrides.extraRootRequired", {
          defaultValue: "Provide both a label and a folder path.",
        })
      );
      return;
    }
    updateDraft(activeSurfaceId, (draft) => ({
      ...draft,
      extraRoots: [
        ...draft.extraRoots,
        { label, path, recursive: newRootRecursive },
      ],
    }));
    setNewRootLabel("");
    setNewRootPath("");
    setNewRootRecursive(false);
  };

  const handleRemoveExtraRoot = (index: number) => {
    if (!activeSurfaceId) return;
    updateDraft(activeSurfaceId, (draft) => ({
      ...draft,
      extraRoots: draft.extraRoots.filter((_, i) => i !== index),
    }));
  };

  const handleSave = async () => {
    if (!snapshotValid || loadError || loading) return;
    const nextOverrides: SurfaceOverridesMap = { ...existingOverrides };

    for (const surface of surfaces) {
      const draft = drafts[surface.surface_id];
      if (!draft) continue;

      let ceilingOverride: number | null = null;
      const trimmedCeiling = draft.ceilingInput.trim();
      if (trimmedCeiling !== "") {
        const parsed = Number(trimmedCeiling);
        if (!Number.isInteger(parsed) || parsed <= 0) {
          setValidationError(
            t("effectiveLoad.overrides.invalidCeiling", {
              surface: surface.display_name,
              defaultValue:
                "Token ceiling for {{surface}} must be a positive whole number.",
            })
          );
          setActiveSurfaceId(surface.surface_id);
          return;
        }
        ceilingOverride = parsed;
      }

      const baseHidden = getBaseHidden(surface);
      const cfg: SurfaceOverrideConfig = {};
      if (draft.hidden !== baseHidden) {
        cfg.hidden = draft.hidden;
      }
      if (ceilingOverride !== null) {
        cfg.ceiling_tokens_override = ceilingOverride;
      }
      if (draft.extraRoots.length > 0) {
        cfg.extra_read_roots = draft.extraRoots;
      }

      const hasOverrideFields =
        cfg.hidden !== undefined ||
        cfg.ceiling_tokens_override !== undefined ||
        (cfg.extra_read_roots?.length ?? 0) > 0;
      if (hasOverrideFields) {
        nextOverrides[surface.surface_id] = cfg;
      } else {
        delete nextOverrides[surface.surface_id];
      }
    }

    setSaving(true);
    setSaveConflict(false);
    try {
      await saveSurfaceReadsetOverrides(nextOverrides, {
        checkExpectedRaw: true,
        expectedRawJson: loadedRawOverridesJson,
      });
      toast.success(
        t("effectiveLoad.overrides.saved", {
          defaultValue: "Surface read-set configuration saved.",
        })
      );
      await onSaved();
      onClose();
    } catch (error) {
      setSaveConflict(true);
      setValidationError(
        getErrorMessage(
          error,
          t("effectiveLoad.overrides.saveFailed", {
            defaultValue: "Failed to save surface overrides.",
          })
        )
      );
    } finally {
      setSaving(false);
    }
  };

  const handleResetSurface = async (surfaceId: string | null) => {
    const epoch = ++loadEpochRef.current;
    setSaving(true);
    setValidationError(null);
    setSaveConflict(false);
    resetDraftRootInputs();
    try {
      const updatedSurfaces = await resetSurfaceReadsetOverride(surfaceId);
      if (epoch !== loadEpochRef.current) return;
      try {
        const refreshedSnapshot = await loadSurfaceReadsetOverridesSnapshot();
        if (epoch !== loadEpochRef.current) return;
        setSurfaces(updatedSurfaces);
        setExistingOverrides(refreshedSnapshot.overrides);
        setLoadedRawOverridesJson(refreshedSnapshot.rawJson);
        setDrafts(
          buildInitialDrafts(updatedSurfaces, refreshedSnapshot.overrides)
        );
        setSnapshotValid(true);
        setLoadError(null);
      } catch (reloadError) {
        if (epoch !== loadEpochRef.current) return;
        const msg = getErrorMessage(
          reloadError,
          t("effectiveLoad.overrides.loadFailed", {
            defaultValue: "Failed to load surface configuration.",
          })
        );
        setSurfaces(updatedSurfaces);
        setSnapshotValid(false);
        setLoadError(msg);
        toast.error(msg);
        await onSaved();
        return;
      }
      toast.success(
        surfaceId
          ? t("effectiveLoad.overrides.resetOne", {
              defaultValue: "Surface overrides reset to defaults.",
            })
          : t("effectiveLoad.overrides.resetAll", {
              defaultValue: "All surface overrides reset to defaults.",
            })
      );
      await onSaved();
    } catch (error) {
      toast.error(
        getErrorMessage(
          error,
          t("effectiveLoad.overrides.resetFailed", {
            defaultValue: "Failed to reset surface overrides.",
          })
        )
      );
    } finally {
      if (epoch === loadEpochRef.current) {
        setSaving(false);
      }
    }
  };

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      data-testid="surface-overrides-modal"
      onCancel={(e) => {
        e.preventDefault();
        if (!saving) onClose();
      }}
      onClick={(e) => {
        if (e.target === dialogRef.current && !saving) onClose();
      }}
      className="w-full max-w-3xl rounded-xl border border-border bg-surface p-0 text-primary shadow-2xl backdrop:bg-black/60 overscroll-contain"
    >
      <div className="flex max-h-[82vh] flex-col">
        {/* Header */}
        <div className="flex items-center justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="flex items-center gap-2">
            <SlidersHorizontal className="h-4 w-4 text-accent" />
            <h1 id={titleId} className="text-[14px] font-semibold text-primary">
              {t("effectiveLoad.overrides.title", {
                defaultValue: "Configure Surfaces & Budget Overrides",
              })}
            </h1>
          </div>
          <button
            type="button"
            disabled={saving}
            onClick={onClose}
            aria-label={t("common.close", { defaultValue: "Close" })}
            className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-primary outline-none disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 overflow-y-auto p-5">
          {loading ? (
            <div className="flex items-center gap-2 py-8 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading", { defaultValue: "Loading..." })}
            </div>
          ) : loadError || !snapshotValid ? (
            <div
              role="alert"
              data-testid="surface-overrides-load-error"
              className="rounded-xl border border-red-500/40 bg-red-500/10 p-4 space-y-3"
            >
              <div className="flex items-start gap-2.5">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-red-600 dark:text-red-400" />
                <div className="space-y-1">
                  <p className="text-[13px] font-semibold text-primary">
                    {t("effectiveLoad.overrides.loadErrorTitle", {
                      defaultValue: "Could not load current surface overrides",
                    })}
                  </p>
                  {loadError && (
                    <p className="font-mono text-[12px] text-secondary">
                      {loadError}
                    </p>
                  )}
                  <p className="text-[12px] text-muted">
                    {t("effectiveLoad.overrides.loadErrorSaveBlocked", {
                      defaultValue:
                        "Saving is disabled until configuration loads successfully so existing overrides are never overwritten.",
                    })}
                  </p>
                </div>
              </div>
              <div className="flex justify-end">
                <button
                  type="button"
                  data-testid="retry-load-overrides-btn"
                  onClick={() => void loadSnapshot()}
                  className="app-button-secondary px-3 py-1.5 text-[12px]"
                >
                  {t("common.retry", { defaultValue: "Retry" })}
                </button>
              </div>
            </div>
          ) : (
            <div className="grid gap-4 md:grid-cols-[220px_minmax(0,1fr)]">
              {/* Surface selector list */}
              <div className="space-y-1">
                <div className="mb-2 text-[11px] font-semibold uppercase tracking-[0.06em] text-muted">
                  {t("effectiveLoad.overrides.surfacesList", {
                    defaultValue: "Surfaces",
                  })}
                </div>
                {surfaces.map((surface) => {
                  const draft = drafts[surface.surface_id];
                  const isSelected = surface.surface_id === activeSurfaceId;
                  return (
                    <button
                      key={surface.surface_id}
                      type="button"
                      onClick={() => {
                        if (surface.surface_id !== activeSurfaceId) {
                          setActiveSurfaceId(surface.surface_id);
                          resetDraftRootInputs();
                        }
                      }}
                      data-testid={`override-select-${surface.surface_id}`}
                      className={cn(
                        "flex w-full items-center justify-between gap-2 rounded-lg border px-2.5 py-2 text-left text-[12px] transition-colors outline-none",
                        isSelected
                          ? "border-accent-border bg-accent-bg font-medium text-primary"
                          : "border-transparent bg-bg-secondary text-secondary hover:border-border-subtle hover:bg-surface-hover"
                      )}
                    >
                      <span className="truncate">{surface.display_name}</span>
                      {draft?.hidden && (
                        <span className="shrink-0 rounded-full border border-border-subtle bg-surface px-1.5 py-0.5 text-[11px] text-faint">
                          {t("effectiveLoad.overrides.hiddenBadge", {
                            defaultValue: "Hidden",
                          })}
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>

              {/* Active surface editor */}
              {activeSurface && activeDraft ? (
                <div className="space-y-4 rounded-xl border border-border-subtle bg-bg-secondary p-4">
                  <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-faint pb-3">
                    <div>
                      <h2 className="text-[14px] font-semibold text-primary">
                        {activeSurface.display_name}
                      </h2>
                      <p className="font-mono text-[11px] text-faint">
                        {activeSurface.surface_id}
                      </p>
                    </div>
                    <button
                      type="button"
                      disabled={saving}
                      data-testid="reset-single-surface-btn"
                      onClick={() =>
                        void handleResetSurface(activeSurface.surface_id)
                      }
                      className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary hover:bg-surface-hover disabled:opacity-50"
                    >
                      <RotateCcw className="h-3 w-3" />
                      {t("effectiveLoad.overrides.resetSurface", {
                        defaultValue: "Reset Surface",
                      })}
                    </button>
                  </div>

                  {/* Visibility toggle */}
                  <div className="flex items-center justify-between gap-3">
                    <div>
                      <div className="text-[13px] font-medium text-primary">
                        {t("effectiveLoad.overrides.hideSurface", {
                          defaultValue: "Hide surface from tab bar",
                        })}
                      </div>
                      <p className="text-[12px] text-muted">
                        {t("effectiveLoad.overrides.hideSurfaceHint", {
                          defaultValue:
                            "Hide unused runtimes (such as Antigravity IDE) without changing deployments.",
                        })}
                      </p>
                    </div>
                    <ToggleSwitch
                      checked={activeDraft.hidden}
                      onChange={() =>
                        updateDraft(activeSurface.surface_id, (draft) => ({
                          ...draft,
                          hidden: !draft.hidden,
                        }))
                      }
                      title={t("effectiveLoad.overrides.hideSurface", {
                        defaultValue: "Hide surface from tab bar",
                      })}
                    />
                  </div>

                  {/* Custom token ceiling */}
                  <div className="space-y-1.5">
                    <label
                      htmlFor="ceiling-tokens-input"
                      className="block text-[13px] font-medium text-primary"
                    >
                      {t("effectiveLoad.overrides.ceilingLabel", {
                        defaultValue: "Custom token ceiling override",
                      })}
                    </label>
                    <input
                      id="ceiling-tokens-input"
                      type="number"
                      min={1}
                      step={500}
                      data-testid="override-ceiling-input"
                      value={activeDraft.ceilingInput}
                      onChange={(e) =>
                        updateDraft(activeSurface.surface_id, (draft) => ({
                          ...draft,
                          ceilingInput: e.target.value,
                        }))
                      }
                      placeholder={
                        activeSurface.token_budget
                          ? String(activeSurface.token_budget.ceiling_tokens)
                          : t("effectiveLoad.overrides.ceilingPlaceholder", {
                              defaultValue: "No default ceiling",
                            })
                      }
                      className="app-input h-9 w-full bg-surface text-[13px] tabular-nums"
                    />
                    <p className="text-[11px] text-faint">
                      {t("effectiveLoad.overrides.ceilingHint", {
                        defaultValue:
                          "Leave blank to keep the surface's built-in ceiling.",
                      })}
                    </p>
                  </div>

                  {/* Extra read roots */}
                  <div className="space-y-2">
                    <div className="text-[13px] font-medium text-primary">
                      {t("effectiveLoad.overrides.extraRootsTitle", {
                        defaultValue: "Extra Custom Read Roots",
                      })}
                    </div>
                    {activeDraft.extraRoots.length > 0 && (
                      <ul className="space-y-1.5">
                        {activeDraft.extraRoots.map((extra, index) => (
                          <li
                            key={`${extra.label}-${extra.path}-${index}`}
                            className="flex items-center justify-between gap-2 rounded-lg border border-border-subtle bg-surface px-3 py-2"
                          >
                            <div className="min-w-0 flex-1">
                              <div className="flex items-center gap-1.5">
                                <span className="text-[12px] font-medium text-primary">
                                  {extra.label}
                                </span>
                                {extra.recursive && (
                                  <span className="rounded-full border border-border-subtle bg-bg-secondary px-1.5 py-0.5 text-[11px] text-muted">
                                    {t("effectiveLoad.overrides.recursive", {
                                      defaultValue: "Recursive",
                                    })}
                                  </span>
                                )}
                              </div>
                              <p className="truncate font-mono text-[11px] text-muted">
                                {extra.path}
                              </p>
                            </div>
                            <button
                              type="button"
                              onClick={() => handleRemoveExtraRoot(index)}
                              aria-label={t(
                                "effectiveLoad.overrides.removeExtraRoot",
                                { defaultValue: "Remove custom root" }
                              )}
                              className="rounded-md p-1 text-muted hover:bg-surface-hover hover:text-red-600 dark:hover:text-red-400"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </button>
                          </li>
                        ))}
                      </ul>
                    )}

                    <div className="grid gap-2 sm:grid-cols-[140px_minmax(0,1fr)_auto]">
                      <input
                        type="text"
                        value={newRootLabel}
                        onChange={(e) => setNewRootLabel(e.target.value)}
                        placeholder={t("effectiveLoad.overrides.rootLabelPlaceholder", {
                          defaultValue: "Label",
                        })}
                        className="app-input h-8 bg-surface text-[12px]"
                      />
                      <input
                        type="text"
                        value={newRootPath}
                        onChange={(e) => setNewRootPath(e.target.value)}
                        placeholder={t("effectiveLoad.overrides.rootPathPlaceholder", {
                          defaultValue: "~/custom/skills",
                        })}
                        className="app-input h-8 bg-surface font-mono text-[12px]"
                      />
                      <button
                        type="button"
                        onClick={handleAddExtraRoot}
                        className="inline-flex h-8 items-center justify-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 text-[12px] font-medium text-secondary hover:bg-surface-hover"
                      >
                        <Plus className="h-3.5 w-3.5" />
                        {t("common.add", { defaultValue: "Add" })}
                      </button>
                    </div>
                    <label className="inline-flex items-center gap-2 text-[12px] text-muted">
                      <input
                        type="checkbox"
                        checked={newRootRecursive}
                        onChange={(e) => setNewRootRecursive(e.target.checked)}
                        className="accent-emerald-600"
                      />
                      <span>
                        {t("effectiveLoad.overrides.scanRecursive", {
                          defaultValue: "Scan nested subdirectories recursively",
                        })}
                      </span>
                    </label>
                  </div>
                </div>
              ) : null}
            </div>
          )}

          {validationError && (
            <div
              role="alert"
              data-testid="surface-overrides-validation-error"
              className="mt-4 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-[12px] text-red-700 dark:text-red-300"
            >
              <span className="min-w-0 flex-1 break-words">{validationError}</span>
              {saveConflict && (
                <button
                  type="button"
                  disabled={loading || saving}
                  data-testid="reload-latest-overrides-btn"
                  onClick={() => void loadSnapshot()}
                  className="app-button-secondary shrink-0 px-2.5 py-1 text-[12px]"
                >
                  {t("effectiveLoad.overrides.reloadLatest", {
                    defaultValue: "Reload Latest",
                  })}
                </button>
              )}
            </div>
          )}
        </div>

        {/* Footer */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border-subtle px-5 py-3.5">
          <button
            type="button"
            disabled={saving || loading}
            data-testid="reset-all-surfaces-btn"
            onClick={() => void handleResetSurface(null)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-3 py-1.5 text-[12px] font-medium text-muted hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <RotateCcw className="h-3.5 w-3.5" />
            {t("effectiveLoad.overrides.resetAllBtn", {
              defaultValue: "Reset All to Defaults",
            })}
          </button>

          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={saving}
              onClick={onClose}
              className="app-button-secondary px-3 py-1.5 text-[13px]"
            >
              {t("common.cancel", { defaultValue: "Cancel" })}
            </button>
            <button
              type="button"
              disabled={saving || loading || !snapshotValid || Boolean(loadError)}
              data-testid="save-surface-overrides-btn"
              onClick={() => void handleSave()}
              className="app-button-primary px-3.5 py-1.5 text-[13px]"
            >
              {saving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              {t("common.save", { defaultValue: "Save" })}
            </button>
          </div>
        </div>
      </div>
    </dialog>
  );
}
