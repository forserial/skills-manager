import { useCallback, useMemo, useRef, useState } from "react";
import { Check, Loader2, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../utils";
import {
  computePresetStatus,
  getEffectiveSkillsForPreset,
  type PresetStatusMode,
} from "../lib/presetStatus";
import { getPresetIconOption } from "../lib/presetIcons";
import type { ManagedSkill, Preset } from "../lib/tauri";
import { getErrorMessage } from "../lib/error";

export interface PresetBarProps {
  presets: Preset[];
  managedSkills: ManagedSkill[];
  agentKeys: string[];
  existsInWorkspace: (skill: ManagedSkill, agentKey: string) => boolean;
  onAddSkill: (skill: ManagedSkill, agentKey: string) => Promise<void>;
  onRemoveSkill: (skill: ManagedSkill, agentKey: string) => Promise<void>;
  onComplete: () => Promise<void>;
  /** Asked before a preset's copies are removed; resolving false cancels. */
  confirmRemove?: (pairs: { skill: ManagedSkill; agentKey: string }[]) => Promise<boolean>;
  /**
   * Optional predicate that protects `(skill, agentKey)` copies currently
   * required by a bound preset policy on that target from legacy deactivation.
   */
  isSkillProtectedOnAgent?: (skill: ManagedSkill, agentKey: string) => boolean;
  /**
   * Optional async preflight resolver called before deactivation removes any
   * workspace copies. Returning a predicate supersedes `isSkillProtectedOnAgent`;
   * returning `false` cancels deactivation fail-closed (`CODEX-W9-W3-9`).
   */
  resolveProtectedOnAgentBeforeDeactivate?: () => Promise<
    ((skill: ManagedSkill, agentKey: string) => boolean) | false
  >;
  /** Whether the status badge counts agent copies or logical skills. */
  statusMode?: PresetStatusMode;
}

export function PresetBar({
  presets,
  managedSkills,
  agentKeys,
  existsInWorkspace,
  onAddSkill,
  onRemoveSkill,
  onComplete,
  confirmRemove,
  isSkillProtectedOnAgent,
  resolveProtectedOnAgentBeforeDeactivate,
  statusMode = "agent-pair",
}: PresetBarProps) {
  const { t } = useTranslation();
  const [loadingKey, setLoadingKey] = useState<string | null>(null);
  const busyRef = useRef(false);

  const statuses = useMemo(() => {
    const map = new Map<string, ReturnType<typeof computePresetStatus>>();
    for (const preset of presets) {
      map.set(
        preset.id,
        computePresetStatus(
          preset,
          managedSkills,
          agentKeys,
          existsInWorkspace,
          statusMode,
          presets
        )
      );
    }
    return map;
  }, [presets, managedSkills, agentKeys, existsInWorkspace, statusMode]);

  const visiblePresets = useMemo(
    () => presets.filter((p) => statuses.get(p.id)?.status !== "empty"),
    [presets, statuses]
  );

  const handleActivate = useCallback(async (preset: Preset) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setLoadingKey(`${preset.id}-add`);
    try {
      const presetSkills = getEffectiveSkillsForPreset(preset, managedSkills, presets);
      let added = 0, skipped = 0, failed = 0;
      const failures: string[] = [];
      for (const skill of presetSkills) {
        for (const agentKey of agentKeys) {
          if (existsInWorkspace(skill, agentKey)) { skipped++; continue; }
          try { await onAddSkill(skill, agentKey); added++; }
          catch (e) { failed++; failures.push(getErrorMessage(e, t("common.error"))); }
        }
      }
      if (added > 0) {
        toast.success(t("presetActions.addedToast", { added, skipped }));
      } else if (failed === 0) {
        toast.info(t("presetActions.nothingToAdd"));
      }
      if (failed > 0) {
        toast.error(
          [t("presetActions.partialFailedToast", { count: failed }), failures[0]]
            .filter(Boolean)
            .join(" — "),
        );
      }
      await onComplete();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      busyRef.current = false;
      setLoadingKey(null);
    }
  }, [agentKeys, existsInWorkspace, managedSkills, onAddSkill, onComplete, presets, t]);

  const handleDeactivate = useCallback(async (preset: Preset) => {
    if (busyRef.current) return;
    // Busy before resolving policy or asking, so a second click cannot start another removal.
    busyRef.current = true;
    setLoadingKey(`${preset.id}-remove`);
    try {
      let protectCheck = isSkillProtectedOnAgent;
      if (resolveProtectedOnAgentBeforeDeactivate) {
        const resolved = await resolveProtectedOnAgentBeforeDeactivate();
        if (resolved === false) return;
        protectCheck = resolved;
      }

      const allPairs = getEffectiveSkillsForPreset(preset, managedSkills, presets)
        .flatMap((skill) =>
          agentKeys
            .filter((agentKey) => existsInWorkspace(skill, agentKey))
            .map((agentKey) => ({ skill, agentKey }))
        );
      const protectedPairs: { skill: ManagedSkill; agentKey: string }[] = [];
      const pairs: { skill: ManagedSkill; agentKey: string }[] = [];
      for (const pair of allPairs) {
        if (protectCheck?.(pair.skill, pair.agentKey)) {
          protectedPairs.push(pair);
        } else {
          pairs.push(pair);
        }
      }
      if (pairs.length === 0 && protectedPairs.length > 0) {
        toast.info(
          t("presetActions.protectedByBindingsToast", {
            defaultValue:
              "Kept {{count}} skill(s) managed by bound target presets.",
            count: protectedPairs.length,
          })
        );
        return;
      }

      if (confirmRemove && !(await confirmRemove(pairs))) return;
      let removed = 0, failed = 0;
      const failures: string[] = [];
      for (const { skill, agentKey } of pairs) {
        try { await onRemoveSkill(skill, agentKey); removed++; }
        catch (e) { failed++; failures.push(getErrorMessage(e, t("common.error"))); }
      }
      if (removed > 0) {
        toast.success(t("presetActions.removedToast", { removed }));
      } else if (failed === 0 && protectedPairs.length === 0) {
        toast.info(t("presetActions.nothingToRemove"));
      }
      if (protectedPairs.length > 0) {
        toast.info(
          t("presetActions.protectedByBindingsToast", {
            defaultValue:
              "Kept {{count}} skill(s) managed by bound target presets.",
            count: protectedPairs.length,
          })
        );
      }
      if (failed > 0) {
        toast.error(
          [t("presetActions.partialFailedToast", { count: failed }), failures[0]]
            .filter(Boolean)
            .join(" — "),
        );
      }
      await onComplete();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      busyRef.current = false;
      setLoadingKey(null);
    }
  }, [agentKeys, confirmRemove, existsInWorkspace, isSkillProtectedOnAgent, managedSkills, onComplete, onRemoveSkill, presets, resolveProtectedOnAgentBeforeDeactivate, t]);

  if (visiblePresets.length === 0) return null;

  const busy = loadingKey !== null;

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
      <span className="shrink-0 text-[12px] text-muted">{t("sidebar.presets")}</span>
      <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
        {visiblePresets.map((preset) => {
          const s = statuses.get(preset.id)!;
          const presetIcon = getPresetIconOption(preset);
          const Icon = presetIcon.icon;
          const isLoading = loadingKey?.startsWith(preset.id) ?? false;

          return (
            <div key={preset.id} className="inline-flex shrink-0 items-center gap-0.5">
              <button
                type="button"
                onClick={() => {
                  if (busy) return;
                  if (s.status === "active") handleDeactivate(preset);
                  else handleActivate(preset);
                }}
                disabled={busy}
                title={preset.description ? `${preset.name} — ${preset.description}` : preset.name}
                className={cn(
                  "inline-flex shrink-0 items-center gap-1 rounded-full border px-2.5 py-0.5 text-[12px] font-medium transition-colors disabled:opacity-50",
                  s.status === "active"
                    ? `${presetIcon.activeClass} ${presetIcon.colorClass}`
                    : s.status === "partial"
                    ? "border-amber-400/50 bg-amber-500/8 text-amber-600 dark:text-amber-400 hover:bg-amber-500/12"
                    : "border-border-subtle text-faint hover:border-border hover:text-muted"
                )}
              >
                {isLoading
                  ? <Loader2 className="h-3 w-3 animate-spin" />
                  : <Icon className="h-3 w-3" />}
                <span className="max-w-[140px] truncate">{preset.name}</span>
                {s.status === "active" && <Check className="h-3 w-3 shrink-0" />}
                {s.status === "partial" && (
                  <span className="rounded-full bg-amber-500/20 px-1.5 py-px text-[11px] font-semibold">
                    {s.installed}/{s.total}
                  </span>
                )}
              </button>
              {s.status === "partial" && (
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => { if (!busy) void handleDeactivate(preset); }}
                  title={t("presetActions.removePreset", { name: preset.name })}
                  aria-label={t("presetActions.removePreset", { name: preset.name })}
                  className="rounded-md p-1 text-amber-600 transition-colors hover:bg-amber-500/12 disabled:opacity-50 dark:text-amber-400"
                >
                  <X className="h-3 w-3" />
                </button>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}
