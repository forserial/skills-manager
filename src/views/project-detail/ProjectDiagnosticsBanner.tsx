import { AlertTriangle, Layers, Loader2, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import type {
  DeploymentOverlapDto,
  NameCollisionDto,
} from "../../lib/targetSyncApi";

interface ProjectDiagnosticsBannerProps {
  overlaps: DeploymentOverlapDto[];
  nameCollisions: NameCollisionDto[];
  removingKey: string | null;
  onRemoveOverlap: (overlap: DeploymentOverlapDto) => Promise<void>;
}

export function ProjectDiagnosticsBanner({
  overlaps,
  nameCollisions,
  removingKey,
  onRemoveOverlap,
}: ProjectDiagnosticsBannerProps) {
  const { t } = useTranslation();

  if (overlaps.length === 0 && nameCollisions.length === 0) {
    return null;
  }

  return (
    <section
      data-testid="project-diagnostics-banner"
      className="app-panel space-y-3 border border-amber-500/35 bg-amber-500/10 p-4"
    >
      <div className="flex items-start gap-2.5">
        <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
        <div className="min-w-0 flex-1">
          <h2 className="text-[13px] font-semibold text-primary">
            {t("project.diagnostics.title", {
              defaultValue: "Project Skill Overlaps & Name Collisions",
            })}
          </h2>
          <p className="mt-0.5 text-[12px] text-secondary">
            {t("project.diagnostics.subtitle", {
              defaultValue:
                "These warnings are informational and do not block project usage, but duplicate loads or identical frontmatter names can make agent selection unpredictable.",
            })}
          </p>
        </div>
      </div>

      {overlaps.length > 0 && (
        <div className="space-y-1.5">
          <p className="text-[12px] font-medium text-primary">
            {t("project.diagnostics.overlapsHeading", {
              defaultValue: "Global + Project Overlaps ({{count}})",
              count: overlaps.length,
            })}
          </p>
          <ul className="space-y-1.5">
            {overlaps.map((overlap) => {
              const key = `${overlap.agent_key}:${overlap.project_agent_group}:${overlap.project_relative_path}`;
              const removing = removingKey === key;
              return (
                <li
                  key={key}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-surface px-3 py-2 text-[12px]"
                >
                  <div className="min-w-0 flex-1">
                    <span className="font-semibold text-primary">
                      {overlap.frontmatter_name}
                    </span>
                    <span className="mx-1.5 text-faint">·</span>
                    <span className="font-mono text-tertiary">
                      {overlap.project_relative_dir}/{overlap.project_relative_path}
                    </span>
                    <span className="ml-2 text-muted">
                      {overlap.match_reason === "same_skill"
                        ? t("project.diagnostics.overlapSameSkill", {
                            defaultValue: "Also deployed globally for {{agent}}",
                            agent: overlap.agent_key,
                          })
                        : t("project.diagnostics.overlapSameName", {
                            defaultValue: "Matches global skill name for {{agent}}",
                            agent: overlap.agent_key,
                          })}
                    </span>
                  </div>
                  <button
                    type="button"
                    disabled={removing}
                    onClick={() => void onRemoveOverlap(overlap)}
                    className="inline-flex shrink-0 items-center gap-1 rounded-md border border-border-subtle bg-bg-secondary px-2 py-1 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    {removing ? (
                      <Loader2 className="h-3 w-3 animate-spin" />
                    ) : (
                      <Trash2 className="h-3 w-3" />
                    )}
                    {t("project.diagnostics.removeRedundantCopy", {
                      defaultValue: "Remove Redundant Copy",
                    })}
                  </button>
                </li>
              );
            })}
          </ul>
        </div>
      )}

      {nameCollisions.length > 0 && (
        <div className="space-y-1.5">
          <p className="text-[12px] font-medium text-primary">
            {t("project.diagnostics.collisionsHeading", {
              defaultValue: "Frontmatter Name Collisions ({{count}})",
              count: nameCollisions.length,
            })}
          </p>
          <ul className="space-y-1.5">
            {nameCollisions.map((collision, idx) => (
              <li
                key={`${collision.frontmatter_name}:${collision.scope}:${idx}`}
                className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-surface px-3 py-2 text-[12px]"
              >
                <div className="min-w-0 flex-1">
                  <span className="inline-flex items-center gap-1.5 font-semibold text-primary">
                    <Layers className="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
                    {collision.frontmatter_name}
                  </span>
                  <span className="ml-2 text-muted">
                    {t("project.diagnostics.collisionEntries", {
                      defaultValue: "Declared by {{paths}}",
                      paths: collision.entries
                        .map((e) => `${e.relative_dir}/${e.relative_path}`)
                        .join(", "),
                    })}
                  </span>
                </div>
                {collision.affected_agents.length > 0 && (
                  <span className="rounded-full bg-surface-hover px-2 py-0.5 text-[11px] text-muted">
                    {collision.affected_agents.join(", ")}
                  </span>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}
