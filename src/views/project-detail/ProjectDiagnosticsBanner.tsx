import { AlertTriangle, Layers, Loader2, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type {
  DeploymentOverlapDto,
  NameCollisionDto,
  ProjectSkillWithSync,
} from "../../lib/targetSyncApi";
import { findVariantForOverlap, isVariantEditedOrDiverged } from "./projectSyncHelpers";

interface ProjectDiagnosticsBannerProps {
  overlaps: DeploymentOverlapDto[];
  nameCollisions: NameCollisionDto[];
  skills: ProjectSkillWithSync[];
  removingKey: string | null;
  onRequestRemoveOverlap: (overlap: DeploymentOverlapDto, discardEdits: boolean) => void;
}

export function ProjectDiagnosticsBanner({
  overlaps,
  nameCollisions,
  skills,
  removingKey,
  onRequestRemoveOverlap,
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
              const isSameSkill = overlap.match_reason === "same_skill";
              const matchedVariant = isSameSkill
                ? findVariantForOverlap(overlap, skills)
                : null;
              const hasLocalEdits = isSameSkill && isVariantEditedOrDiverged(matchedVariant);

              return (
                <li
                  key={key}
                  data-overlap-reason={overlap.match_reason}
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
                      {isSameSkill
                        ? t("project.diagnostics.overlapSameSkill", {
                            defaultValue: "Also deployed globally for {{agent}}",
                            agent: overlap.agent_key,
                          })
                        : t("project.diagnostics.overlapSameNameInfo", {
                            defaultValue:
                              "Distinct skill shares frontmatter name with global {{agent}} skill (informational only)",
                            agent: overlap.agent_key,
                          })}
                    </span>
                  </div>
                  {isSameSkill ? (
                    <button
                      type="button"
                      disabled={removing}
                      onClick={() => onRequestRemoveOverlap(overlap, hasLocalEdits)}
                      className={cn(
                        "inline-flex shrink-0 items-center gap-1 rounded-md border px-2 py-1 text-[11px] font-medium transition-colors disabled:opacity-50",
                        hasLocalEdits
                          ? "border-amber-500/40 bg-amber-500/10 text-amber-700 hover:bg-amber-500/20 dark:text-amber-300"
                          : "border-border-subtle bg-bg-secondary text-secondary hover:bg-surface-hover"
                      )}
                    >
                      {removing ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                      ) : (
                        <Trash2 className="h-3 w-3" />
                      )}
                      {hasLocalEdits
                        ? t("project.diagnostics.discardEditedCopy", {
                            defaultValue: "Discard Edited Project Copy...",
                          })
                        : t("project.diagnostics.removeRedundantCopy", {
                            defaultValue: "Remove Redundant Copy",
                          })}
                    </button>
                  ) : (
                    <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] text-muted">
                      {t("project.diagnostics.informationalOnly", {
                        defaultValue: "Informational",
                      })}
                    </span>
                  )}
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
