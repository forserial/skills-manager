import { useRef, type KeyboardEvent } from "react";
import {
  FolderOpen,
  Link2,
  Loader2,
  RefreshCw,
  ShieldCheck,
  SlidersHorizontal,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { AgentSurfaceSpec } from "../../lib/effectiveLoadApi";
import type { Project } from "../../lib/tauri";
import { AgentIcon } from "../AgentIcon";
import { ToggleSwitch } from "../ToggleSwitch";
import { getCollisionPolicyMeta, getPromptFormatLabel } from "./labels";

interface EffectiveLoadSurfaceBarProps {
  surfaces: AgentSurfaceSpec[];
  selectedSurfaceId: string | null;
  onSelectSurface: (surfaceId: string) => void;
  projects: Project[];
  selectedProjectId: string;
  onSelectProject: (projectId: string) => void;
  includeVendorTiers: boolean;
  onToggleVendorTiers: () => void;
  onRefresh: () => void;
  onReconcilePointers: () => void;
  onOpenConfigure: () => void;
  loading: boolean;
  reconciling: boolean;
}

export function EffectiveLoadSurfaceBar({
  surfaces,
  selectedSurfaceId,
  onSelectSurface,
  projects,
  selectedProjectId,
  onSelectProject,
  includeVendorTiers,
  onToggleVendorTiers,
  onRefresh,
  onReconcilePointers,
  onOpenConfigure,
  loading,
  reconciling,
}: EffectiveLoadSurfaceBarProps) {
  const { t } = useTranslation();
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const activeSurface =
    surfaces.find((s) => s.surface_id === selectedSurfaceId) ?? null;

  const handleTabKeyDown = (
    event: KeyboardEvent<HTMLButtonElement>,
    index: number
  ) => {
    if (surfaces.length === 0) return;
    let nextIndex: number | null = null;
    if (event.key === "ArrowRight") {
      nextIndex = (index + 1) % surfaces.length;
    } else if (event.key === "ArrowLeft") {
      nextIndex = (index - 1 + surfaces.length) % surfaces.length;
    } else if (event.key === "Home") {
      nextIndex = 0;
    } else if (event.key === "End") {
      nextIndex = surfaces.length - 1;
    }
    if (nextIndex === null) return;
    event.preventDefault();
    const target = tabRefs.current[nextIndex];
    target?.focus();
    target?.scrollIntoView({ block: "nearest", inline: "nearest" });
  };

  const policyMeta = activeSurface
    ? getCollisionPolicyMeta(t, activeSurface.collision_policy)
    : null;

  return (
    <section className="app-panel p-4 space-y-3.5">
      {/* Surface selector: single-row scrollable tablist */}
      <div className="flex items-center justify-between gap-3">
        <div
          role="tablist"
          aria-label={t("effectiveLoad.surfaces.tablistLabel", {
            defaultValue: "Agent surfaces",
          })}
          className="flex min-w-0 flex-1 items-center gap-1.5 overflow-x-auto pb-1 scrollbar-hide"
        >
          {surfaces.map((surface, index) => {
            const isSelected = surface.surface_id === selectedSurfaceId;
            return (
              <button
                key={surface.surface_id}
                ref={(el) => {
                  tabRefs.current[index] = el;
                }}
                type="button"
                role="tab"
                id={`surface-tab-${surface.surface_id}`}
                aria-selected={isSelected}
                tabIndex={isSelected ? 0 : -1}
                onClick={() => onSelectSurface(surface.surface_id)}
                onKeyDown={(e) => handleTabKeyDown(e, index)}
                data-testid={`surface-tab-${surface.surface_id}`}
                className={cn(
                  "relative inline-flex shrink-0 items-center gap-2 rounded-lg border px-3 py-1.5 text-[13px] font-medium transition-colors outline-none",
                  "focus-visible:ring-2 focus-visible:ring-accent",
                  isSelected
                    ? "border-accent-border bg-accent-bg text-primary"
                    : "border-border-subtle bg-bg-secondary text-tertiary hover:border-border hover:bg-surface-hover hover:text-secondary"
                )}
              >
                <AgentIcon
                  agentKey={surface.primary_agent_key}
                  displayName={surface.display_name}
                  className="h-4 w-4 border-0 bg-transparent"
                />
                <span className="whitespace-nowrap">{surface.display_name}</span>
                {surface.instance_target_id && (
                  <span className="rounded-full border border-teal-500/30 bg-teal-500/10 px-1.5 py-0.5 text-[11px] font-medium text-teal-700 dark:text-teal-300">
                    {t("effectiveLoad.surfaces.instanceBadge", {
                      defaultValue: "Instance",
                    })}
                  </span>
                )}
                {isSelected && (
                  <span
                    aria-hidden="true"
                    className="pointer-events-none absolute inset-x-2.5 bottom-0 border-b-2 border-accent"
                  />
                )}
              </button>
            );
          })}
        </div>

        <button
          type="button"
          onClick={onOpenConfigure}
          data-testid="configure-surfaces-btn"
          className="app-toolbar-button app-toolbar-button-secondary h-9 shrink-0 px-2.5"
        >
          <SlidersHorizontal className="h-3.5 w-3.5" />
          <span>
            {t("effectiveLoad.actions.configureSurfaces", {
              defaultValue: "Configure Surfaces",
            })}
          </span>
        </button>
      </div>

      {/* Controls row: + Project switcher, vendor tiers toggle, badges, actions */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border-faint pt-3">
        <div className="flex flex-wrap items-center gap-3">
          {/* + Project context switcher */}
          <label className="inline-flex items-center gap-2 text-[12px] font-medium text-muted">
            <FolderOpen className="h-3.5 w-3.5 shrink-0 text-faint" />
            <span>
              {t("effectiveLoad.controls.projectContext", {
                defaultValue: "+ Project",
              })}
            </span>
            <select
              aria-label={t("effectiveLoad.controls.projectContextLabel", {
                defaultValue: "Project context",
              })}
              data-testid="project-context-select"
              value={selectedProjectId}
              onChange={(e) => onSelectProject(e.target.value)}
              className="h-8 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 text-[12px] font-medium text-primary outline-none transition-colors focus:border-accent"
            >
              <option value="">
                {t("effectiveLoad.controls.globalOnly", {
                  defaultValue: "Global only",
                })}
              </option>
              {projects.map((project) => (
                <option key={project.id} value={project.id}>
                  {project.name}
                </option>
              ))}
            </select>
          </label>

          {/* Vendor tiers toggle (default ON per Decision 2) */}
          <div className="inline-flex items-center gap-2">
            <ToggleSwitch
              checked={includeVendorTiers}
              onChange={onToggleVendorTiers}
              title={t("effectiveLoad.controls.includeVendorTiers", {
                defaultValue: "Include vendor plugins / synced / system",
              })}
            />
            <span className="text-[12px] text-secondary">
              {t("effectiveLoad.controls.includeVendorTiers", {
                defaultValue: "Include vendor plugins / synced / system",
              })}
            </span>
          </div>
        </div>

        {/* Active surface policy badges & utility buttons */}
        <div className="flex flex-wrap items-center gap-2">
          {policyMeta && activeSurface && (
            <>
              <span
                title={policyMeta.title}
                data-testid="surface-policy-badge"
                className={cn(
                  "inline-flex items-center rounded-full border px-2.5 py-0.5 text-[11px] font-medium",
                  policyMeta.className
                )}
              >
                {policyMeta.label}
              </span>
              {activeSurface.honors_disable_model_invocation && (
                <span
                  data-testid="surface-dmi-badge"
                  title={t("effectiveLoad.policy.honorsDmiDesc", {
                    defaultValue:
                      "Excludes skills with disable-model-invocation: true from the model-visible listing.",
                  })}
                  className="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300"
                >
                  <ShieldCheck className="h-3 w-3" />
                  {t("effectiveLoad.policy.honorsDmi", {
                    defaultValue: "Honors DMI",
                  })}
                </span>
              )}
              <span className="inline-flex items-center rounded-full border border-border-subtle bg-bg-secondary px-2.5 py-0.5 text-[11px] font-medium text-muted">
                {getPromptFormatLabel(t, activeSurface.prompt_format)}
              </span>
            </>
          )}

          <button
            type="button"
            onClick={onReconcilePointers}
            disabled={loading || reconciling}
            data-testid="reconcile-pointers-btn"
            className="inline-flex h-8 items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 text-[12px] font-medium text-secondary transition-colors outline-none hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50"
          >
            {reconciling ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Link2 className="h-3.5 w-3.5" />
            )}
            <span>
              {t("effectiveLoad.actions.reconcilePointers", {
                defaultValue: "Reconcile Pointers",
              })}
            </span>
          </button>

          <button
            type="button"
            onClick={onRefresh}
            disabled={loading || reconciling}
            data-testid="refresh-effective-load-btn"
            className="inline-flex h-8 items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 text-[12px] font-medium text-secondary transition-colors outline-none hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50"
          >
            <RefreshCw
              className={cn("h-3.5 w-3.5", loading && "animate-spin")}
            />
            <span>
              {t("effectiveLoad.actions.refresh", { defaultValue: "Refresh" })}
            </span>
          </button>
        </div>
      </div>
    </section>
  );
}
