import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CheckCircle2, Loader2, Sparkles, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import { notifyPresetBindingsChanged } from "../../lib/presetStatus";
import {
  bindPresetToTarget,
  setTargetSkillExclusion,
  suggestTargetPresetBindings,
  type SuggestedTargetPresetBinding,
} from "../../lib/presetBindingsApi";

export interface SuggestBindingsDialogProps {
  open: boolean;
  targetId?: string | null;
  targetDisplayName?: string;
  onClose: () => void;
  onApplied?: () => void | Promise<void>;
}

function suggestionKey(item: SuggestedTargetPresetBinding): string {
  return `${item.target_id}::${item.preset_id}`;
}

export function SuggestBindingsDialog({
  open,
  targetId = null,
  targetDisplayName,
  onClose,
  onApplied,
}: SuggestBindingsDialogProps) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const [suggestions, setSuggestions] = useState<SuggestedTargetPresetBinding[]>([]);
  const [selectedKeys, setSelectedKeys] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(false);
  const [applying, setApplying] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  const aliveRef = useRef(true);
  const reqSeqRef = useRef(0);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const loadSuggestions = useCallback(async () => {
    const seq = ++reqSeqRef.current;
    setLoading(true);
    setLoadError(null);
    try {
      const res = await suggestTargetPresetBindings({
        targetId: targetId ?? null,
        apply: false,
      });
      if (!aliveRef.current || reqSeqRef.current !== seq) return;
      const list = Array.isArray(res?.suggestions) ? res.suggestions : [];
      setSuggestions(list);
      setSelectedKeys(new Set(list.map(suggestionKey)));
    } catch (err) {
      if (!aliveRef.current || reqSeqRef.current !== seq) return;
      setSuggestions([]);
      setSelectedKeys(new Set());
      setLoadError(
        getErrorMessage(err, t("presetBindings.suggestDialog.loadFailed"))
      );
    } finally {
      if (aliveRef.current && reqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, [targetId, t]);

  useEffect(() => {
    if (!open) return;
    void loadSuggestions();
  }, [open, loadSuggestions]);

  useEffect(() => {
    if (!open || applying) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, applying, onClose]);

  const skillNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const skill of app?.managedSkills ?? []) {
      map.set(skill.id, skill.name);
    }
    return map;
  }, [app?.managedSkills]);

  if (!open) return null;

  const selectedItems = suggestions.filter((s) =>
    selectedKeys.has(suggestionKey(s))
  );
  const allSelected =
    suggestions.length > 0 && selectedItems.length === suggestions.length;

  const toggleKey = (key: string) => {
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const toggleAll = () => {
    if (allSelected) {
      setSelectedKeys(new Set());
    } else {
      setSelectedKeys(new Set(suggestions.map(suggestionKey)));
    }
  };

  const handleApply = async () => {
    if (applying || selectedItems.length === 0) return;
    setApplying(true);
    try {
      let appliedBindings = 0;
      let appliedExclusions = 0;

      if (allSelected) {
        const res = await suggestTargetPresetBindings({
          targetId: targetId ?? null,
          apply: true,
        });
        appliedBindings = res.applied_bindings;
        appliedExclusions = res.applied_exclusions;
      } else {
        for (const item of selectedItems) {
          await bindPresetToTarget({
            targetId: item.target_id,
            presetId: item.preset_id,
            reconcileNow: false,
          });
          appliedBindings += 1;
          for (const skillId of item.suggested_exclusions) {
            await setTargetSkillExclusion({
              targetId: item.target_id,
              skillId,
              excluded: true,
              reconcileNow: false,
            });
            appliedExclusions += 1;
          }
        }
      }

      await Promise.all([
        app?.refreshPresets?.(),
        app?.refreshManagedSkills?.(),
      ]);
      notifyPresetBindingsChanged();
      await onApplied?.();

      if (!aliveRef.current) return;
      toast.success(
        t("presetBindings.suggestDialog.appliedToast", {
          defaultValue:
            "Applied {{bindings}} preset binding(s) and {{exclusions}} exclusion(s). Existing files were not modified.",
          bindings: appliedBindings,
          exclusions: appliedExclusions,
        })
      );
      onClose();
    } catch (err) {
      if (aliveRef.current) {
        toast.error(
          getErrorMessage(err, t("presetBindings.suggestDialog.applyFailed"))
        );
      }
    } finally {
      if (aliveRef.current) setApplying(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="suggest-bindings-title"
      data-testid="suggest-bindings-dialog"
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={() => {
          if (!applying) onClose();
        }}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-2xl flex-col overflow-hidden rounded-xl border border-border bg-surface shadow-2xl">
        {/* Header */}
        <div className="flex items-start justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="min-w-0">
            <h2
              id="suggest-bindings-title"
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <Sparkles className="h-4 w-4 text-accent" />
              {targetDisplayName
                ? t("presetBindings.suggestDialog.titleTarget", {
                    defaultValue: "Suggest Preset Bindings · {{target}}",
                    target: targetDisplayName,
                  })
                : t("presetBindings.suggestDialog.titleAll", {
                    defaultValue: "Suggest Target Preset Bindings",
                  })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("presetBindings.suggestDialog.subtitle", {
                defaultValue:
                  "Matches existing deployments against your presets. Applying saves bindings and exclusions only — ad-hoc extra files on disk are preserved.",
              })}
            </p>
          </div>
          <button
            type="button"
            disabled={applying}
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto px-5 py-4">
          {loading ? (
            <div className="flex items-center justify-center gap-2 py-10 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : loadError ? (
            <div className="rounded-lg border border-red-500/30 bg-red-500/10 p-3 text-[12px] text-red-700 dark:text-red-300">
              {loadError}
            </div>
          ) : suggestions.length === 0 ? (
            <div className="rounded-lg border border-border-subtle bg-bg-secondary px-4 py-8 text-center">
              <p className="text-[13px] font-medium text-secondary">
                {t("presetBindings.suggestDialog.emptyTitle", {
                  defaultValue: "No new preset bindings suggested",
                })}
              </p>
              <p className="mt-1 text-[12px] text-muted">
                {t("presetBindings.suggestDialog.emptyHint", {
                  defaultValue:
                    "Targets are either already bound or do not strongly overlap with an existing preset yet.",
                })}
              </p>
            </div>
          ) : (
            <>
              {suggestions.length > 1 && (
                <div className="flex items-center justify-between text-[12px] text-muted">
                  <span>
                    {t("presetBindings.suggestDialog.selectedCount", {
                      defaultValue: "{{selected}} of {{total}} selected",
                      selected: selectedItems.length,
                      total: suggestions.length,
                    })}
                  </span>
                  <button
                    type="button"
                    onClick={toggleAll}
                    className="font-medium text-accent hover:underline"
                  >
                    {allSelected
                      ? t("presetBindings.suggestDialog.deselectAll", {
                          defaultValue: "Deselect all",
                        })
                      : t("presetBindings.suggestDialog.selectAll", {
                          defaultValue: "Select all",
                        })}
                  </button>
                </div>
              )}

              <div className="space-y-2">
                {suggestions.map((item) => {
                  const key = suggestionKey(item);
                  const checked = selectedKeys.has(key);
                  const pct = Math.round(item.coverage_ratio * 100);
                  return (
                    <label
                      key={key}
                      data-testid={`suggestion-row-${item.target_id}-${item.preset_id}`}
                      className={cn(
                        "flex cursor-pointer items-start gap-3 rounded-lg border p-3 transition-colors",
                        checked
                          ? "border-accent/40 bg-accent/5"
                          : "border-border-subtle bg-bg-secondary hover:border-border"
                      )}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        disabled={applying}
                        onChange={() => toggleKey(key)}
                        className="mt-0.5 h-3.5 w-3.5 accent-emerald-600"
                      />
                      <div className="min-w-0 flex-1 space-y-1.5">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="text-[13px] font-semibold text-primary">
                              {item.target_display_name}
                            </span>
                            <span className="text-[12px] text-muted">→</span>
                            <span className="rounded-full border border-accent/30 bg-accent/10 px-2 py-0.5 text-[12px] font-medium text-accent">
                              {item.preset_name}
                            </span>
                          </div>
                          <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-semibold text-emerald-700 dark:text-emerald-300 tabular-nums">
                            {t("presetBindings.suggestDialog.coverageBadge", {
                              defaultValue: "{{pct}}% ({{matched}}/{{total}})",
                              pct,
                              matched: item.matched_count,
                              total: item.effective_count,
                            })}
                          </span>
                        </div>

                        {item.suggested_exclusions.length > 0 && (
                          <div className="flex flex-wrap items-center gap-1 text-[11px]">
                            <span className="text-muted">
                              {t("presetBindings.suggestDialog.suggestedExclusions", {
                                defaultValue: "Suggested exclusions:",
                              })}
                            </span>
                            {item.suggested_exclusions.map((skillId) => (
                              <span
                                key={skillId}
                                className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-300"
                              >
                                {skillNameById.get(skillId) ?? skillId}
                              </span>
                            ))}
                          </div>
                        )}

                        {item.missing_skill_ids.length > 0 && (
                          <p className="text-[11px] text-muted">
                            {t("presetBindings.suggestDialog.missingCount", {
                              defaultValue:
                                "{{count}} preset skill(s) not currently deployed on this target",
                              count: item.missing_skill_ids.length,
                            })}
                          </p>
                        )}
                      </div>
                    </label>
                  );
                })}
              </div>
            </>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between gap-3 border-t border-border-subtle px-5 py-3.5">
          <span className="text-[11px] text-muted">
            {t("presetBindings.suggestDialog.nonDestructiveNote", {
              defaultValue: "Ad-hoc extra skills on each target remain untouched.",
            })}
          </span>
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={applying}
              onClick={onClose}
              className="rounded-lg px-3 py-1.5 text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              data-testid="suggest-apply-btn"
              disabled={applying || loading || selectedItems.length === 0}
              onClick={() => void handleApply()}
              className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[13px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              {applying ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <CheckCircle2 className="h-3.5 w-3.5" />
              )}
              {applying
                ? t("common.loading")
                : t("presetBindings.suggestDialog.applyBtn", {
                    defaultValue: "Apply Selected ({{count}})",
                    count: selectedItems.length,
                  })}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
