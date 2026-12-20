import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, Check, Layers, Loader2, RefreshCw, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { ManagedSkill, Preset } from "../../lib/tauri";
import {
  extractCorePreset,
  getPresetDirectSkillCount,
  getPresetEffectiveSkillCount,
  previewExtractCorePreset,
  type ExtractCorePresetResult,
} from "../../lib/presetBindingsApi";
import { getErrorMessage } from "../../lib/error";
import { notifyPresetBindingsChanged } from "../../lib/presetStatus";
import { useOptionalApp } from "../../context/AppContext";

export interface ExtractCoreDialogProps {
  open: boolean;
  initialPresetId?: string | null;
  presets: Preset[];
  managedSkills: ManagedSkill[];
  onClose: () => void;
  onExtracted?: (result: ExtractCorePresetResult) => Promise<void> | void;
}

export function ExtractCoreDialog({
  open,
  initialPresetId = null,
  presets,
  managedSkills,
  onClose,
  onExtracted,
}: ExtractCoreDialogProps) {
  const { t } = useTranslation();
  const app = useOptionalApp();

  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [newName, setNewName] = useState("");
  const [description, setDescription] = useState("");
  const [minOverlapInput, setMinOverlapInput] = useState("");
  const [preview, setPreview] = useState<ExtractCorePresetResult | null>(null);
  const [previewKey, setPreviewKey] = useState<string | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);

  const previewSeqRef = useRef(0);
  const submittingRef = useRef(false);
  const wasOpenRef = useRef(false);
  const presetsRef = useRef(presets);
  presetsRef.current = presets;
  const tRef = useRef(t);
  tRef.current = t;

  // Reset draft only on closed -> open transition; preserve user edits across
  // background `presets` refreshes (`CODEX-W9-W3-12`).
  useEffect(() => {
    const opening = open && !wasOpenRef.current;
    wasOpenRef.current = open;
    if (!opening) return;
    previewSeqRef.current += 1;
    const validInitial =
      initialPresetId && presetsRef.current.some((p) => p.id === initialPresetId)
        ? [initialPresetId]
        : [];
    setSelectedIds(validInitial);
    setNewName("");
    setDescription("");
    setMinOverlapInput("");
    setPreview(null);
    setPreviewKey(null);
    setPreviewLoading(false);
    setPreviewError(null);
    setSubmitError(null);
  }, [open, initialPresetId]);

  // While open, prune only deleted preset IDs from `selectedIds` without clearing drafts.
  useEffect(() => {
    if (!open) return;
    const validIds = new Set(presets.map((p) => p.id));
    setSelectedIds((prev) => {
      const next = prev.filter((id) => validIds.has(id));
      return next.length === prev.length ? prev : next;
    });
  }, [open, presets]);

  useEffect(() => {
    if (!open || submitting) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, submitting, onClose]);

  const trimmedName = newName.trim();
  const trimmedDescription = description.trim();

  const minOverlapState = useMemo(() => {
    const trimmed = minOverlapInput.trim();
    if (trimmed === "") {
      return { valid: true, value: null as number | null, error: null as string | null };
    }
    if (!/^\d+$/.test(trimmed)) {
      return {
        valid: false,
        value: null,
        error: tRef.current("extractCore.validation.minOverlapInteger", {
          defaultValue: "Minimum overlap must be a whole number of at least 2.",
        }),
      };
    }
    const parsed = Number.parseInt(trimmed, 10);
    if (parsed < 2) {
      return {
        valid: false,
        value: null,
        error: tRef.current("extractCore.validation.minOverlapMin", {
          defaultValue: "Minimum overlap must be at least 2.",
        }),
      };
    }
    if (selectedIds.length >= 2 && parsed > selectedIds.length) {
      return {
        valid: false,
        value: null,
        error: tRef.current("extractCore.validation.minOverlapMax", {
          max: selectedIds.length,
          defaultValue: "Minimum overlap cannot exceed selected presets ({{max}}).",
        }),
      };
    }
    return { valid: true, value: parsed, error: null };
  }, [minOverlapInput, selectedIds.length]);

  const formKey = useMemo(
    () =>
      JSON.stringify({
        newName: trimmedName,
        description: trimmedDescription || null,
        sourcePresetIds: selectedIds,
        minOverlap: minOverlapState.value,
      }),
    [trimmedName, trimmedDescription, selectedIds, minOverlapState.value],
  );

  const canPreview =
    open &&
    trimmedName.length > 0 &&
    selectedIds.length >= 2 &&
    minOverlapState.valid;

  const runPreview = useCallback(async () => {
    if (!canPreview) {
      previewSeqRef.current += 1;
      setPreview(null);
      setPreviewKey(null);
      setPreviewError(null);
      setPreviewLoading(false);
      return;
    }

    const seq = ++previewSeqRef.current;
    const keySnapshot = formKey;
    setPreviewLoading(true);
    setPreviewError(null);
    setSubmitError(null);
    try {
      const result = await previewExtractCorePreset({
        newName: trimmedName,
        description: trimmedDescription || null,
        sourcePresetIds: selectedIds,
        minOverlap: minOverlapState.value,
      });
      if (previewSeqRef.current !== seq) return;
      setPreview(result);
      setPreviewKey(keySnapshot);
    } catch (error) {
      if (previewSeqRef.current !== seq) return;
      setPreview(null);
      setPreviewKey(null);
      setPreviewError(
        getErrorMessage(
          error,
          tRef.current("extractCore.previewFailed", {
            defaultValue: "Failed to preview shared core extraction.",
          }),
        ),
      );
    } finally {
      if (previewSeqRef.current === seq) {
        setPreviewLoading(false);
      }
    }
  }, [
    canPreview,
    formKey,
    minOverlapState.value,
    selectedIds,
    trimmedDescription,
    trimmedName,
  ]);

  useEffect(() => {
    if (!open) return;
    void runPreview();
  }, [open, runPreview]);

  const skillNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const skill of managedSkills) {
      map.set(skill.id, skill.name);
    }
    return map;
  }, [managedSkills]);

  const presetById = useMemo(() => {
    const map = new Map<string, Preset>();
    for (const preset of presets) {
      map.set(preset.id, preset);
    }
    return map;
  }, [presets]);

  if (!open) return null;

  const isPreviewCurrent = preview !== null && previewKey === formKey;
  const extractedIds = isPreviewCurrent ? preview.extracted_skill_ids : [];
  const extractedIdSet = new Set(extractedIds);
  const canSubmit =
    canPreview &&
    !previewLoading &&
    !submitting &&
    isPreviewCurrent &&
    preview.applicable &&
    preview.extracted_skill_ids.length > 0;

  const toggleSourcePreset = (presetId: string) => {
    setSelectedIds((prev) =>
      prev.includes(presetId)
        ? prev.filter((id) => id !== presetId)
        : [...prev, presetId],
    );
  };

  const handleClose = () => {
    if (!submittingRef.current) onClose();
  };

  const handleSubmit = async () => {
    if (!canSubmit || submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setSubmitError(null);
    try {
      const result = await extractCorePreset({
        newName: trimmedName,
        description: trimmedDescription || null,
        sourcePresetIds: selectedIds,
        minOverlap: minOverlapState.value,
      });
      if (onExtracted) {
        await onExtracted(result);
      } else if (app) {
        await Promise.all([app.refreshPresets(), app.refreshManagedSkills()]);
        if (result.created_preset_id) {
          app.setViewedPresetId(result.created_preset_id);
        }
      }
      notifyPresetBindingsChanged();
      onClose();
    } catch (error) {
      setSubmitError(
        getErrorMessage(
          error,
          t("extractCore.extractFailed", {
            defaultValue: "Failed to extract shared core preset.",
          }),
        ),
      );
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  const inputClass =
    "w-full rounded-lg border border-border-subtle bg-background px-3 py-2 text-[13px] text-secondary placeholder-faint transition-all focus:border-border focus:outline-none";

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="extract-core-dialog-title"
      data-testid="extract-core-dialog"
      className="fixed inset-0 z-50 flex items-center justify-center"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={handleClose}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-[540px] flex-col rounded-xl border border-border bg-surface p-5 shadow-2xl">
        <div className="mb-4 flex items-center justify-between gap-2">
          <div>
            <h2
              id="extract-core-dialog-title"
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <Layers className="h-4 w-4 text-accent" />
              {t("extractCore.title", { defaultValue: "Extract Shared Core Preset" })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("extractCore.subtitle", {
                defaultValue:
                  "Move shared direct skills into a new base preset and include it from the selected presets without changing their effective skills.",
              })}
            </p>
          </div>
          <button
            type="button"
            onClick={handleClose}
            disabled={submitting}
            aria-label={t("common.cancel")}
            className="rounded-md p-1 text-muted transition-colors hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto pr-0.5">
          {presets.length < 2 ? (
            <div
              data-testid="extract-core-not-enough-presets"
              className="rounded-lg border border-border-subtle bg-bg-secondary p-3 text-[13px] text-muted"
            >
              {t("extractCore.needTwoPresets", {
                defaultValue:
                  "Create at least two presets to extract shared skills into a reusable core preset.",
              })}
            </div>
          ) : (
            <>
              <div>
                <div className="mb-1.5 flex items-center justify-between gap-2">
                  <label className="text-[12px] font-semibold text-tertiary">
                    {t("extractCore.sourcePresetsLabel", {
                      count: selectedIds.length,
                      defaultValue: "Source presets ({{count}} selected)",
                    })}
                  </label>
                  <span className="text-[11px] text-faint">
                    {t("extractCore.selectAtLeastTwo", {
                      defaultValue: "Select at least 2",
                    })}
                  </span>
                </div>
                <div
                  data-testid="extract-core-source-list"
                  className="max-h-[150px] space-y-1 overflow-y-auto rounded-lg border border-border-subtle bg-background p-2"
                >
                  {presets.map((preset) => {
                    const checked = selectedIds.includes(preset.id);
                    const directCount = getPresetDirectSkillCount(preset);
                    const effectiveCount = getPresetEffectiveSkillCount(preset);
                    return (
                      <label
                        key={preset.id}
                        className={cn(
                          "flex cursor-pointer items-center justify-between gap-2 rounded-md px-2 py-1.5 text-[13px] transition-colors",
                          checked
                            ? "bg-accent-bg text-primary"
                            : "text-secondary hover:bg-surface-hover",
                        )}
                      >
                        <span className="flex min-w-0 items-center gap-2">
                          <input
                            type="checkbox"
                            data-testid={`extract-core-source-${preset.id}`}
                            checked={checked}
                            disabled={submitting}
                            onChange={() => toggleSourcePreset(preset.id)}
                            className="h-3.5 w-3.5 accent-accent"
                          />
                          <span className="truncate font-medium">{preset.name}</span>
                        </span>
                        <span className="shrink-0 text-[11px] text-muted tabular-nums">
                          {t("extractCore.presetDirectCount", {
                            direct: directCount,
                            effective: effectiveCount,
                            defaultValue: "{{direct}} direct · {{effective}} effective",
                          })}
                        </span>
                      </label>
                    );
                  })}
                </div>
              </div>

              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="sm:col-span-2">
                  <label
                    htmlFor="extract-core-name"
                    className="mb-1 block text-[12px] font-semibold text-tertiary"
                  >
                    {t("extractCore.newNameLabel", {
                      defaultValue: "New core preset name",
                    })}
                  </label>
                  <input
                    id="extract-core-name"
                    data-testid="extract-core-name-input"
                    type="text"
                    value={newName}
                    disabled={submitting}
                    onChange={(event) => setNewName(event.target.value)}
                    placeholder={t("extractCore.newNamePlaceholder", {
                      defaultValue: "e.g. persona-core",
                    })}
                    className={inputClass}
                    autoFocus
                  />
                </div>

                <div>
                  <label
                    htmlFor="extract-core-description"
                    className="mb-1 block text-[12px] font-semibold text-tertiary"
                  >
                    {t("extractCore.descriptionLabel", {
                      defaultValue: "Description (optional)",
                    })}
                  </label>
                  <input
                    id="extract-core-description"
                    data-testid="extract-core-description-input"
                    type="text"
                    value={description}
                    disabled={submitting}
                    onChange={(event) => setDescription(event.target.value)}
                    placeholder={t("extractCore.descriptionPlaceholder", {
                      defaultValue: "Shared baseline skills",
                    })}
                    className={inputClass}
                  />
                </div>

                <div>
                  <label
                    htmlFor="extract-core-min-overlap"
                    className="mb-1 block text-[12px] font-semibold text-tertiary"
                  >
                    {t("extractCore.minOverlapLabel", {
                      defaultValue: "Min overlap (optional)",
                    })}
                  </label>
                  <input
                    id="extract-core-min-overlap"
                    data-testid="extract-core-min-overlap-input"
                    type="number"
                    min={2}
                    max={Math.max(2, selectedIds.length)}
                    step={1}
                    value={minOverlapInput}
                    disabled={submitting}
                    onChange={(event) => setMinOverlapInput(event.target.value)}
                    placeholder={t("extractCore.minOverlapPlaceholder", {
                      count: Math.max(2, selectedIds.length),
                      defaultValue: "All ({{count}})",
                    })}
                    className={inputClass}
                  />
                  {minOverlapState.error && (
                    <p
                      data-testid="extract-core-min-overlap-error"
                      className="mt-1 text-[11px] text-red-700 dark:text-red-300"
                    >
                      {minOverlapState.error}
                    </p>
                  )}
                </div>
              </div>

              {/* Dry-run preview panel */}
              <section
                data-testid="extract-core-preview-panel"
                className="rounded-lg border border-border-subtle bg-bg-secondary p-3"
              >
                <div className="mb-2 flex items-center justify-between gap-2">
                  <h3 className="text-[12px] font-semibold text-primary">
                    {t("extractCore.previewHeading", {
                      defaultValue: "Dry-run preview",
                    })}
                  </h3>
                  <button
                    type="button"
                    data-testid="extract-core-preview-btn"
                    onClick={() => void runPreview()}
                    disabled={!canPreview || previewLoading || submitting}
                    className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    {previewLoading ? (
                      <Loader2 className="h-3 w-3 animate-spin" />
                    ) : (
                      <RefreshCw className="h-3 w-3" />
                    )}
                    {t("extractCore.previewButton", { defaultValue: "Refresh preview" })}
                  </button>
                </div>

                {!canPreview ? (
                  <p className="text-[12px] text-muted">
                    {t("extractCore.previewPrompt", {
                      defaultValue:
                        "Select at least 2 presets and enter a name to preview shared skills.",
                    })}
                  </p>
                ) : previewLoading ? (
                  <div className="flex items-center gap-2 text-[12px] text-muted">
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    <span>
                      {t("extractCore.previewLoading", {
                        defaultValue: "Computing shared skills...",
                      })}
                    </span>
                  </div>
                ) : previewError ? (
                  <div
                    data-testid="extract-core-preview-error"
                    className="flex items-start gap-2 rounded-md border border-red-500/40 bg-red-500/10 p-2 text-[12px] text-red-700 dark:text-red-300"
                  >
                    <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span>{previewError}</span>
                  </div>
                ) : isPreviewCurrent ? (
                  !preview.applicable || preview.extracted_skill_ids.length === 0 ? (
                    <div
                      data-testid="extract-core-inapplicable"
                      className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 p-2 text-[12px] text-amber-700 dark:text-amber-300"
                    >
                      <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                      <span>
                        {preview.inapplicable_reason ||
                          t("extractCore.noSharedSkills", {
                            defaultValue:
                              "No shared direct skills meet the overlap threshold across the selected presets.",
                          })}
                      </span>
                    </div>
                  ) : (
                    <div className="space-y-3">
                      <div>
                        <p className="text-[12px] font-medium text-secondary">
                          {t("extractCore.sharedSkillsCount", {
                            count: preview.extracted_skill_ids.length,
                            name: preview.name,
                            defaultValue:
                              "{{count}} shared skill(s) will move into \"{{name}}\":",
                          })}
                        </p>
                        <div className="mt-1.5 flex flex-wrap gap-1.5">
                          {preview.extracted_skill_ids.map((skillId) => (
                            <span
                              key={skillId}
                              data-testid={`extract-core-skill-${skillId}`}
                              className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-medium text-primary"
                            >
                              {skillNameById.get(skillId) ?? skillId}
                            </span>
                          ))}
                        </div>
                      </div>

                      <div className="space-y-1.5">
                        <p className="flex items-center gap-1 text-[11px] font-semibold text-emerald-700 dark:text-emerald-300">
                          <Check className="h-3 w-3 shrink-0" />
                          {t("extractCore.effectiveUnchangedNote", {
                            defaultValue:
                              "Effective skill membership stays unchanged for every updated source preset.",
                          })}
                        </p>
                        <div className="space-y-1">
                          {selectedIds.map((sourceId) => {
                            const sourcePreset = presetById.get(sourceId);
                            if (!sourcePreset) return null;
                            const skipped =
                              preview.skipped_source_preset_ids.includes(sourceId);
                            const beforeDirect = getPresetDirectSkillCount(sourcePreset);
                            const beforeEffective =
                              getPresetEffectiveSkillCount(sourcePreset);
                            const movedFromSource = skipped
                              ? 0
                              : managedSkills.filter(
                                  (skill) =>
                                    extractedIdSet.has(skill.id) &&
                                    skill.preset_ids.includes(sourceId),
                                ).length;
                            const afterDirect = Math.max(
                              0,
                              beforeDirect - movedFromSource,
                            );

                            return (
                              <div
                                key={sourceId}
                                data-testid={`extract-core-impact-${sourceId}`}
                                className="flex items-center justify-between gap-2 rounded-md border border-border-faint bg-surface px-2.5 py-1.5 text-[12px]"
                              >
                                <span className="truncate font-medium text-primary">
                                  {sourcePreset.name}
                                </span>
                                {skipped ? (
                                  <span className="shrink-0 text-[11px] text-muted">
                                    {t("extractCore.sourceSkipped", {
                                      defaultValue: "Skipped (no matching shared skills)",
                                    })}
                                  </span>
                                ) : (
                                  <span className="shrink-0 text-[11px] text-secondary tabular-nums">
                                    {t("extractCore.sourceBeforeAfter", {
                                      beforeDirect,
                                      afterDirect,
                                      effective: beforeEffective,
                                      defaultValue:
                                        "Direct {{beforeDirect}} -> {{afterDirect}} · Effective {{effective}} (unchanged)",
                                    })}
                                  </span>
                                )}
                              </div>
                            );
                          })}
                        </div>
                      </div>
                    </div>
                  )
                ) : null}
              </section>
            </>
          )}

          {submitError && (
            <div
              data-testid="extract-core-error"
              className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-[12px] text-red-700 dark:text-red-300"
            >
              {submitError}
            </div>
          )}
        </div>

        <div className="mt-5 flex justify-end gap-2">
          <button
            type="button"
            onClick={handleClose}
            disabled={submitting}
            className="rounded-lg px-3 py-1.5 text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            data-testid="extract-core-submit-btn"
            onClick={() => void handleSubmit()}
            disabled={!canSubmit}
            className="rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[13px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
          >
            {submitting
              ? t("common.loading")
              : t("extractCore.submitButton", { defaultValue: "Extract Core" })}
          </button>
        </div>
      </div>
    </div>
  );
}
