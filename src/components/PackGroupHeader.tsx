import { useMemo } from "react";
import {
  Activity,
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Eye,
  Github,
  Globe,
  HardDrive,
  Layers,
  Package,
  SquareCheck,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../utils";
import type { ManagedSkill } from "../lib/tauri";
import type {
  HermesUsageSummary,
  PackKind,
  PackSummaryDto,
} from "../lib/curationApi";
import type { WatchedMarker } from "../lib/watchedUpstreamsApi";
import {
  countSkillsByDeployment,
  isSkillDormant,
} from "../lib/skillDeployments";
import { CurationNoteEditor } from "./CurationNoteEditor";

export interface PackGroupHeaderProps {
  packKey: string;
  packLabel: string;
  packKind: PackKind | string;
  /** Backend summary from `listSkillPacks()`, used as fallback/metadata enrichment. */
  summary?: PackSummaryDto | null;
  /** Visible skills in this pack group. */
  skills: ManagedSkill[];
  hermesUsageSignals?: Record<string, HermesUsageSummary>;
  watchedMarkers?: Record<string, WatchedMarker>;
  packNote: string | null;
  expanded: boolean;
  collapsible: boolean;
  onToggleExpand: () => void;
  onSelectPack: (skillIds: string[]) => void;
  onSelectDormant: (dormantSkillIds: string[]) => void;
  onDeployPack: (skillIds: string[]) => void;
  onNoteSaved?: (packKey: string, note: string | null) => void;
  className?: string;
}

function packKindIcon(kind: string) {
  switch (kind) {
    case "repo":
      return <Github className="h-3 w-3 shrink-0" aria-hidden="true" />;
    case "site":
      return <Globe className="h-3 w-3 shrink-0" aria-hidden="true" />;
    case "local_import":
    case "local_folder":
    case "path":
      return <HardDrive className="h-3 w-3 shrink-0" aria-hidden="true" />;
    default:
      return <Package className="h-3 w-3 shrink-0" aria-hidden="true" />;
  }
}

function packKindLabelKey(kind: string): string {
  switch (kind) {
    case "repo":
      return "packs.kind.repo";
    case "site":
      return "packs.kind.site";
    case "local_import":
      return "packs.kind.localImport";
    case "local_folder":
    case "path":
      return "packs.kind.localFolder";
    default:
      return "packs.kind.unknown";
  }
}

export function PackGroupHeader({
  packKey,
  packLabel,
  packKind,
  summary,
  skills,
  hermesUsageSignals,
  watchedMarkers,
  packNote,
  expanded,
  collapsible,
  onToggleExpand,
  onSelectPack,
  onSelectDormant,
  onDeployPack,
  onNoteSaved,
  className,
}: PackGroupHeaderProps) {
  const { t } = useTranslation();

  const visibleSkillIds = useMemo(() => skills.map((s) => s.id), [skills]);
  const dormantSkillIds = useMemo(
    () => skills.filter(isSkillDormant).map((s) => s.id),
    [skills],
  );

  const metrics = useMemo(() => {
    if (skills.length === 0 && summary) {
      return {
        total: summary.total_count,
        deployed: summary.deployed_count,
        inPreset: summary.in_preset_count,
        dormant: summary.dormant_count,
        errors: summary.error_count,
        watchedMoved: summary.watched_moved_count,
        hermesUses: summary.hermes_used_count,
        hermesUsesIsSkillCount: true,
      };
    }

    const deploymentCounts = countSkillsByDeployment(skills);
    let errors = 0;
    let watchedMoved = 0;
    let hermesUses = 0;

    for (const skill of skills) {
      if (skill.update_status === "error" || Boolean(skill.last_check_error?.trim())) {
        errors += 1;
      }
      if ((watchedMarkers?.[skill.id]?.moved_count ?? 0) > 0) {
        watchedMoved += 1;
      }
      hermesUses += hermesUsageSignals?.[skill.id]?.use_count ?? 0;
    }

    return {
      total: skills.length,
      deployed: deploymentCounts.deployed,
      inPreset: deploymentCounts.undeployedInPreset,
      dormant: deploymentCounts.dormant,
      errors,
      watchedMoved,
      hermesUses,
      hermesUsesIsSkillCount: false,
    };
  }, [skills, summary, hermesUsageSignals, watchedMarkers]);

  const resolvedLabel = packLabel || t("mySkills.sourcePicker.unknownSource");
  const resolvedKindLabel = t(packKindLabelKey(packKind), { defaultValue: packKind });

  const titleInner = (
    <>
      {expanded ? (
        <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted" />
      ) : (
        <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted" />
      )}
      <span className="truncate text-[13px] font-semibold text-primary">
        {resolvedLabel}
      </span>
      <span
        data-testid="pack-kind-badge"
        className="inline-flex shrink-0 items-center gap-1 rounded-full bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-muted"
      >
        {packKindIcon(packKind)}
        {resolvedKindLabel}
      </span>
    </>
  );

  return (
    <div
      data-testid={`pack-group-header-${packKey}`}
      className={cn(
        "app-panel flex flex-col gap-2 border border-border-subtle px-3 py-2.5",
        className,
      )}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          {collapsible ? (
            <button
              type="button"
              data-testid="pack-toggle-expand-btn"
              aria-expanded={expanded}
              onClick={onToggleExpand}
              className="flex min-w-0 items-center gap-1.5 rounded-md px-1 py-0.5 text-left transition-colors hover:bg-surface-hover"
            >
              {titleInner}
            </button>
          ) : (
            <div className="flex min-w-0 items-center gap-1.5 px-1 py-0.5">
              {titleInner}
            </div>
          )}

          <div
            data-testid="pack-summary-pills"
            className="flex flex-wrap items-center gap-1 text-[11px] font-medium tabular-nums"
          >
            <span
              data-testid="pack-deployed-pill"
              className="rounded-full bg-emerald-500/10 px-2 py-0.5 text-emerald-700 dark:text-emerald-300"
            >
              {t("packs.counts.deployed", {
                count: metrics.deployed,
                defaultValue: "{{count}} deployed",
              })}
            </span>
            {metrics.inPreset > 0 && (
              <span
                data-testid="pack-in-preset-pill"
                className="rounded-full bg-sky-500/10 px-2 py-0.5 text-sky-700 dark:text-sky-300"
              >
                {t("packs.counts.inPreset", {
                  count: metrics.inPreset,
                  defaultValue: "{{count}} in preset",
                })}
              </span>
            )}
            <span
              data-testid="pack-dormant-pill"
              className="rounded-full bg-surface-hover px-2 py-0.5 text-muted"
            >
              {t("packs.counts.dormant", {
                count: metrics.dormant,
                defaultValue: "{{count}} dormant",
              })}
            </span>
            <span
              data-testid="pack-total-pill"
              className="rounded-full border border-border-subtle px-2 py-0.5 text-secondary"
            >
              {t("packs.counts.total", {
                count: metrics.total,
                defaultValue: "{{count}} total",
              })}
            </span>

            {metrics.hermesUses > 0 && (
              <span
                data-testid="pack-hermes-usage-pill"
                className="inline-flex items-center gap-1 rounded-full bg-violet-500/10 px-2 py-0.5 text-violet-700 dark:text-violet-300"
              >
                <Activity className="h-3 w-3" aria-hidden="true" />
                {metrics.hermesUsesIsSkillCount
                  ? t("packs.counts.hermesUsedSkills", {
                      count: metrics.hermesUses,
                      defaultValue: "Hermes: {{count}} used",
                    })
                  : t("packs.counts.hermesUses", {
                      count: metrics.hermesUses,
                      defaultValue: "Hermes: {{count}} uses",
                    })}
              </span>
            )}

            {metrics.errors > 0 && (
              <span
                data-testid="pack-error-pill"
                className="inline-flex items-center gap-1 rounded-full bg-red-500/10 px-2 py-0.5 text-red-700 dark:text-red-300"
              >
                <AlertTriangle className="h-3 w-3" aria-hidden="true" />
                {t("packs.counts.errors", {
                  count: metrics.errors,
                  defaultValue: "{{count}} errors",
                })}
              </span>
            )}

            {metrics.watchedMoved > 0 && (
              <span
                data-testid="pack-watched-moved-pill"
                className="inline-flex items-center gap-1 rounded-full bg-amber-500/12 px-2 py-0.5 text-amber-700 dark:text-amber-300"
              >
                <Eye className="h-3 w-3" aria-hidden="true" />
                {t("packs.counts.watchedMoved", {
                  count: metrics.watchedMoved,
                  defaultValue: "{{count}} upstream moved",
                })}
              </span>
            )}
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            data-testid="pack-select-all-btn"
            disabled={visibleSkillIds.length === 0}
            onClick={(event) => {
              event.stopPropagation();
              onSelectPack(visibleSkillIds);
            }}
            className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover hover:text-primary disabled:cursor-not-allowed disabled:opacity-50"
          >
            <SquareCheck className="h-3 w-3" aria-hidden="true" />
            {t("packs.actions.selectPack", { defaultValue: "Select Pack" })}
          </button>

          <button
            type="button"
            data-testid="pack-select-dormant-btn"
            disabled={dormantSkillIds.length === 0}
            onClick={(event) => {
              event.stopPropagation();
              onSelectDormant(dormantSkillIds);
            }}
            className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover hover:text-primary disabled:cursor-not-allowed disabled:opacity-50"
          >
            {t("packs.actions.selectDormant", { defaultValue: "Select Dormant" })}
          </button>

          <button
            type="button"
            data-testid="pack-deploy-btn"
            disabled={visibleSkillIds.length === 0}
            onClick={(event) => {
              event.stopPropagation();
              onDeployPack(visibleSkillIds);
            }}
            className="inline-flex items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover hover:text-primary disabled:cursor-not-allowed disabled:opacity-50"
          >
            <Layers className="h-3 w-3" aria-hidden="true" />
            {t("packs.actions.deployPack", { defaultValue: "Deploy Pack…" })}
          </button>
        </div>
      </div>

      <div
        className="border-t border-border-faint pt-1.5"
        onClick={(event) => event.stopPropagation()}
      >
        <CurationNoteEditor
          scope="pack"
          targetKey={packKey}
          note={packNote}
          variant="inline"
          onSaved={(saved) => onNoteSaved?.(packKey, saved)}
        />
      </div>
    </div>
  );
}
