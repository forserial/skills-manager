import { useEffect, useMemo, useState } from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  Globe,
  Layers,
  Loader2,
  Plus,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import * as api from "../lib/tauri";
import type { ManagedSkill, Project, ProjectAgentTarget } from "../lib/tauri";
import { useOptionalApp } from "../context/AppContext";
import { cn } from "../utils";
import { getErrorMessage } from "../lib/error";
import {
  deriveProjectAgentTargets,
  formatGlobalLabel,
  formatInstanceLabel,
  formatProjectName,
  getSkillDeployments,
  groupDeploymentsByScope,
  hasDeploymentWarning,
  isDeploymentActive,
  isNestedRelativePath,
  type SkillDeployment,
} from "../lib/skillDeployments";
import { AgentIcon } from "./AgentIcon";
import { ConfirmDialog } from "./ConfirmDialog";

interface Props {
  skill: ManagedSkill;
  projects: Project[];
  onChanged?: () => void;
}

function modeLabel(t: ReturnType<typeof useTranslation>["t"], mode: string): string {
  switch (mode) {
    case "copy":
      return t("deployments.mode.copy", { defaultValue: "copy" });
    case "junction":
      return t("deployments.mode.junction", { defaultValue: "junction" });
    case "symlink":
      return t("deployments.mode.symlink", { defaultValue: "symlink" });
    default:
      return mode;
  }
}

function statusWarningLabel(t: ReturnType<typeof useTranslation>["t"], status: string): string {
  switch (status) {
    case "missing":
      return t("deployments.status.missing", { defaultValue: "Missing" });
    case "foreign_replaced":
      return t("deployments.status.foreignReplaced", { defaultValue: "Replaced externally" });
    case "error":
      return t("deployments.status.error", { defaultValue: "Error" });
    default:
      return status;
  }
}

function DeploymentBadges({
  deployment,
  t,
}: {
  deployment: SkillDeployment;
  t: ReturnType<typeof useTranslation>["t"];
}) {
  const nested = isNestedRelativePath(deployment.relative_path);
  const warning = hasDeploymentWarning(deployment);

  return (
    <>
      <span className="rounded-full border border-border-subtle bg-surface px-1.5 py-0.5 text-[11px] font-normal text-muted">
        {modeLabel(t, deployment.mode)}
      </span>
      {nested && (
        <span
          data-testid="deployment-nested-path"
          title={deployment.relative_path}
          className="max-w-[160px] truncate rounded-full bg-surface-hover px-1.5 py-0.5 font-mono text-[11px] font-normal text-muted"
        >
          {deployment.relative_path}
        </span>
      )}
      {!deployment.enabled && (
        <span
          data-testid="deployment-disabled-badge"
          className="rounded-full bg-surface-active px-1.5 py-0.5 text-[11px] font-medium text-muted"
        >
          {t("project.disabled")}
        </span>
      )}
      {deployment.target_enabled === false && (
        <span
          data-testid="deployment-paused-badge"
          className="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
        >
          {t("workspaceInstances.badgePaused", { defaultValue: "Paused" })}
        </span>
      )}
      {warning && (
        <span
          data-testid="deployment-warning-badge"
          data-status={deployment.status}
          className="inline-flex items-center gap-1 rounded-full bg-amber-500/12 px-1.5 py-0.5 text-[11px] font-medium text-amber-600 dark:text-amber-400"
        >
          <AlertTriangle className="h-3 w-3 shrink-0" />
          {statusWarningLabel(t, deployment.status)}
        </span>
      )}
    </>
  );
}

/** Unified Global, Profile/Instance, and Project deployment visibility for
 *  Skill Detail (F7, sm-w5y.7). Reads directly from `skill.deployments` so
 *  opening a skill never triggers O(projects) disk scans. */
export function SkillProjectsSection({ skill, projects, onChanged }: Props) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const tools = app?.tools ?? [];

  const [pendingKey, setPendingKey] = useState<string | null>(null);
  const [expanded, setExpanded] = useState(false);
  const [loadedTargetsByProject, setLoadedTargetsByProject] = useState<
    Record<string, ProjectAgentTarget[]>
  >({});
  const [loadingTargetsFor, setLoadingTargetsFor] = useState<string | null>(null);
  // Track optimistic adds/removes until `refreshManagedSkills()` updates `skill.deployments`.
  const [optimisticAdded, setOptimisticAdded] = useState<SkillDeployment[]>([]);
  const [optimisticRemovedIds, setOptimisticRemovedIds] = useState<Set<string>>(new Set());
  // Clicking an installed project deployment deletes its folder in the workspace (#542).
  const [removeTarget, setRemoveTarget] = useState<{
    project: Project;
    deployment: SkillDeployment;
    agentLabel: string;
  } | null>(null);

  useEffect(() => {
    setOptimisticAdded([]);
    setOptimisticRemovedIds(new Set());
    setLoadedTargetsByProject({});
    setLoadingTargetsFor(null);
  }, [skill.id, skill.deployments]);

  const deployments = useMemo(() => {
    const base = getSkillDeployments(skill).filter((dep) => !optimisticRemovedIds.has(dep.id));
    const existingKeys = new Set(base.map((dep) => `${dep.project_id ?? ""}:${dep.agent_key}:${dep.relative_path}`));
    const extras = optimisticAdded.filter(
      (dep) => !existingKeys.has(`${dep.project_id ?? ""}:${dep.agent_key}:${dep.relative_path}`),
    );
    return [...base, ...extras];
  }, [skill, optimisticAdded, optimisticRemovedIds]);

  const grouped = useMemo(() => groupDeploymentsByScope(deployments), [deployments]);
  const activeCount = useMemo(
    () => deployments.filter(isDeploymentActive).length,
    [deployments],
  );

  const projectDeploymentsByProjectId = useMemo(() => {
    const map = new Map<string, SkillDeployment[]>();
    for (const dep of grouped.project) {
      if (!dep.project_id) continue;
      const list = map.get(dep.project_id);
      if (list) list.push(dep);
      else map.set(dep.project_id, [dep]);
    }
    return map;
  }, [grouped.project]);

  const registeredProjectIds = useMemo(
    () => new Set(projects.map((project) => project.id)),
    [projects],
  );
  const orphanProjectDeployments = useMemo(
    () =>
      grouped.project.filter(
        (dep) => !dep.project_id || !registeredProjectIds.has(dep.project_id),
      ),
    [grouped.project, registeredProjectIds],
  );

  const installedProjectCount = useMemo(
    () =>
      projects.filter((project) => (projectDeploymentsByProjectId.get(project.id)?.length ?? 0) > 0)
        .length,
    [projects, projectDeploymentsByProjectId],
  );

  const getAvailableTargetsForProject = (project: Project): ProjectAgentTarget[] => {
    if (loadedTargetsByProject[project.id]) {
      return loadedTargetsByProject[project.id].filter((target) => target.installed && target.enabled);
    }
    return deriveProjectAgentTargets(project, tools).filter(
      (target) => target.installed && target.enabled,
    );
  };

  const handleLoadProjectTargets = async (project: Project) => {
    setLoadingTargetsFor(project.id);
    try {
      const targets = await api.getProjectAgentTargets(project.id);
      setLoadedTargetsByProject((prev) => ({ ...prev, [project.id]: targets }));
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setLoadingTargetsFor(null);
    }
  };

  const handleAdd = async (project: Project, target: ProjectAgentTarget) => {
    if (!target.installed || !target.enabled) {
      toast.error(t("addFromLibrary.errors.noTarget"));
      return;
    }
    const key = `${project.id}:${target.key}`;
    setPendingKey(key);
    try {
      const committed = await api.exportSkillToProject(
        skill.id,
        project.id,
        project.workspace_type === "linked" ? undefined : [target.key],
      );
      toast.success(
        t("addFromLibrary.toastAddedToProject", {
          skill: skill.name,
          project: project.name,
        }),
      );
      // Record only authoritative committed deployments returned by Rust
      // (exact central directory basename, deployment_id, agent_key, and mode).
      if (Array.isArray(committed) && committed.length > 0) {
        const committedRows: SkillDeployment[] = committed.map((item) => ({
          id: item.deployment_id,
          target_id: `project:${project.id}:${item.agent_key}`,
          target_kind: project.workspace_type === "linked" ? "linked_workspace" : "project_dir",
          agent_key: item.agent_key,
          instance_key: null,
          display_name:
            tools.find((tool) => tool.key === item.agent_key)?.display_name ||
            target.display_name,
          project_id: project.id,
          project_name: project.name,
          relative_path: item.relative_path,
          target_path: item.target_path,
          mode: item.mode,
          enabled: true,
          target_enabled: true,
          effectively_enabled: true,
          status: "ok",
          synced_at: Date.now(),
        }));
        setOptimisticAdded((prev) => [...prev, ...committedRows]);
      }
      onChanged?.();
      void app?.refreshManagedSkills();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setPendingKey(null);
    }
  };

  const handleRemove = async (project: Project, deployment: SkillDeployment) => {
    const key = `${project.id}:${deployment.agent_key}:${deployment.relative_path}`;
    setPendingKey(key);
    try {
      await api.deleteProjectSkill(project.id, deployment.relative_path, deployment.agent_key);
      toast.success(
        t("addFromLibrary.toastRemovedFromProject", {
          skill: skill.name,
          project: project.name,
        }),
      );
      setOptimisticRemovedIds((prev) => {
        const next = new Set(prev);
        next.add(deployment.id);
        return next;
      });
      setOptimisticAdded((prev) => prev.filter((item) => item.id !== deployment.id));
      onChanged?.();
      void app?.refreshManagedSkills();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setPendingKey(null);
    }
  };

  if (projects.length === 0 && deployments.length === 0) return null;

  const visibleProjects = expanded ? projects : projects.slice(0, 4);

  return (
    <section
      data-testid="skill-deployments-section"
      className="mb-4 rounded-xl border border-border-subtle"
    >
      <div className="flex items-center justify-between gap-2 border-b border-border-subtle px-4 py-2.5 text-[13px]">
        <div className="flex min-w-0 items-center gap-2">
          <span className="font-medium text-secondary">
            {t("deployments.sectionTitle", { defaultValue: "Deployments" })}
          </span>
          <span
            data-testid="deployments-active-count"
            className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[12px] text-muted"
          >
            {activeCount > 0
              ? t("deployments.activeCount", {
                  defaultValue: "{{count}} active",
                  count: activeCount,
                })
              : t("deployments.dormantBadge", { defaultValue: "Dormant" })}
          </span>
        </div>
      </div>

      {grouped.global.length > 0 && (
        <div
          data-testid="deployments-scope-global"
          className="border-b border-border-subtle px-4 py-2.5"
        >
          <div className="mb-2 flex items-center gap-1.5 text-[12px] font-medium text-muted">
            <Globe className="h-3.5 w-3.5 shrink-0" />
            <span>{t("deployments.scope.global", { defaultValue: "Global" })}</span>
            <span className="text-[11px] text-faint">{grouped.global.length}</span>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {grouped.global.map((deployment) => {
              const label = formatGlobalLabel(deployment, tools);
              const warning = hasDeploymentWarning(deployment);
              return (
                <span
                  key={deployment.id}
                  title={deployment.target_path || label}
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded-lg border px-2 py-1 text-[12px] font-medium",
                    warning
                      ? "border-amber-500/30 bg-amber-500/5 text-secondary"
                      : "border-border-subtle bg-background text-secondary",
                  )}
                >
                  <AgentIcon
                    agentKey={deployment.agent_key}
                    displayName={label}
                    className="h-3.5 w-3.5 rounded-[4px]"
                  />
                  <span>{label}</span>
                  <DeploymentBadges deployment={deployment} t={t} />
                </span>
              );
            })}
          </div>
        </div>
      )}

      {grouped.instance.length > 0 && (
        <div
          data-testid="deployments-scope-instance"
          className="border-b border-border-subtle px-4 py-2.5"
        >
          <div className="mb-2 flex items-center gap-1.5 text-[12px] font-medium text-muted">
            <Layers className="h-3.5 w-3.5 shrink-0" />
            <span>{t("deployments.scope.instance", { defaultValue: "Profiles" })}</span>
            <span className="text-[11px] text-faint">{grouped.instance.length}</span>
          </div>
          <div className="flex flex-wrap gap-1.5">
            {grouped.instance.map((deployment) => {
              const label = formatInstanceLabel(deployment);
              const warning = hasDeploymentWarning(deployment);
              return (
                <span
                  key={deployment.id}
                  title={deployment.target_path || label}
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded-lg border px-2 py-1 text-[12px] font-medium",
                    warning
                      ? "border-amber-500/30 bg-amber-500/5 text-secondary"
                      : "border-border-subtle bg-background text-secondary",
                  )}
                >
                  <AgentIcon
                    agentKey={deployment.agent_key}
                    displayName={label}
                    className="h-3.5 w-3.5 rounded-[4px]"
                  />
                  <span>{label}</span>
                  <DeploymentBadges deployment={deployment} t={t} />
                </span>
              );
            })}
          </div>
        </div>
      )}

      {(projects.length > 0 || orphanProjectDeployments.length > 0) && (
        <div data-testid="deployments-scope-project" className="px-4 py-2.5">
          <div className="mb-2 flex items-center justify-between gap-2">
            <div className="flex min-w-0 items-center gap-1.5 text-[12px] font-medium text-muted">
              <FolderOpen className="h-3.5 w-3.5 shrink-0" />
              <span>{t("addFromLibrary.projectsTitle")}</span>
              {projects.length > 0 && (
                <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-normal text-muted">
                  {t("addFromLibrary.projectsSummary", {
                    installed: installedProjectCount,
                    total: projects.length,
                  })}
                </span>
              )}
            </div>
            {projects.length > 4 && (
              <button
                type="button"
                onClick={() => setExpanded((prev) => !prev)}
                className="text-[12px] text-muted hover:text-secondary"
              >
                {expanded ? t("common.collapse") : t("common.expandAll")}
              </button>
            )}
          </div>

          <div className="grid grid-cols-1 gap-1.5 md:grid-cols-2">
            {visibleProjects.map((project) => {
              const projectDeployments = projectDeploymentsByProjectId.get(project.id) ?? [];
              const installedAgentKeys = new Set(projectDeployments.map((dep) => dep.agent_key));
              const availableTargets =
                project.workspace_type === "linked" && projectDeployments.length > 0
                  ? []
                  : getAvailableTargetsForProject(project).filter(
                      (target) => !installedAgentKeys.has(target.key),
                    );
              const projectExportPending =
                pendingKey !== null && pendingKey.startsWith(`${project.id}:`);
              const hasInstalled = projectDeployments.length > 0;
              const hasWarning = projectDeployments.some(hasDeploymentWarning);
              const canLazyLoadTargets =
                project.workspace_type === "project" &&
                tools.length === 0 &&
                !loadedTargetsByProject[project.id];

              return (
                <div
                  key={project.id}
                  data-testid={`project-deployment-card-${project.id}`}
                  className={cn(
                    "rounded-md border border-border-subtle bg-background px-3 py-2 text-[13px]",
                    hasInstalled && !hasWarning && "border-emerald-500/30 bg-emerald-500/5",
                    hasWarning && "border-amber-500/30 bg-amber-500/5",
                  )}
                >
                  <div className="flex min-w-0 flex-col gap-1.5">
                    <div className="flex min-w-0 items-center gap-2">
                      <FolderOpen className="h-3.5 w-3.5 shrink-0 text-muted" />
                      <span
                        className="min-w-0 flex-1 truncate font-medium text-secondary"
                        title={project.name}
                      >
                        {project.name}
                      </span>
                    </div>

                    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                      {projectDeployments.map((deployment) => {
                        const agentLabel =
                          tools.find((tool) => tool.key === deployment.agent_key)?.display_name ||
                          deployment.display_name ||
                          deployment.agent_key;
                        const removeKey = `${project.id}:${deployment.agent_key}:${deployment.relative_path}`;
                        const isPending = pendingKey === removeKey;
                        const warning = hasDeploymentWarning(deployment);
                        const isActive = isDeploymentActive(deployment);

                        return (
                          <button
                            key={deployment.id}
                            type="button"
                            title={t("addFromLibrary.tooltip.remove")}
                            disabled={isPending || projectExportPending}
                            onClick={() =>
                              setRemoveTarget({ project, deployment, agentLabel })
                            }
                            className={cn(
                              "inline-flex min-h-7 flex-wrap items-center gap-1 rounded-md px-1.5 py-0.5 text-[12px] font-semibold transition-colors disabled:opacity-50",
                              warning
                                ? "bg-amber-500/12 text-amber-600 hover:bg-amber-500/20 dark:text-amber-400"
                                : isActive
                                  ? "bg-emerald-500/10 text-emerald-600 hover:bg-emerald-500/15 dark:text-emerald-400"
                                  : "bg-surface-hover text-muted hover:text-secondary",
                            )}
                          >
                            <AgentIcon
                              agentKey={deployment.agent_key}
                              displayName={agentLabel}
                              className="h-3.5 w-3.5 rounded-[4px]"
                            />
                            {isPending ? (
                              <Loader2 className="h-3 w-3 animate-spin" />
                            ) : warning ? (
                              <AlertTriangle className="h-3 w-3" />
                            ) : (
                              <CheckCircle2 className="h-3 w-3" />
                            )}
                            <span>{agentLabel}</span>
                            <DeploymentBadges deployment={deployment} t={t} />
                          </button>
                        );
                      })}

                      {availableTargets.map((target) => {
                        const addKey = `${project.id}:${target.key}`;
                        const isPending = pendingKey === addKey;
                        return (
                          <button
                            key={target.key}
                            type="button"
                            title={target.display_name}
                            disabled={isPending}
                            onClick={() => void handleAdd(project, target)}
                            className="inline-flex h-7 items-center gap-1 rounded-md px-1.5 text-[12px] font-semibold text-accent-light transition-colors hover:bg-accent-bg disabled:opacity-50"
                          >
                            <AgentIcon
                              agentKey={target.key}
                              displayName={target.display_name}
                              className="h-3.5 w-3.5 rounded-[4px]"
                            />
                            {isPending ? (
                              <Loader2 className="h-3 w-3 animate-spin" />
                            ) : (
                              <Plus className="h-3 w-3" />
                            )}
                            <span>{t("addFromLibrary.add")}</span>
                          </button>
                        );
                      })}

                      {canLazyLoadTargets && (
                        <button
                          type="button"
                          data-testid={`load-project-targets-${project.id}`}
                          disabled={loadingTargetsFor === project.id}
                          onClick={() => void handleLoadProjectTargets(project)}
                          className="inline-flex h-7 items-center gap-1 rounded-md px-1.5 text-[12px] font-medium text-accent-light transition-colors hover:bg-accent-bg disabled:opacity-50"
                        >
                          {loadingTargetsFor === project.id ? (
                            <Loader2 className="h-3 w-3 animate-spin" />
                          ) : (
                            <Plus className="h-3 w-3" />
                          )}
                          <span>{t("addFromLibrary.add")}</span>
                        </button>
                      )}

                      {projectDeployments.length === 0 &&
                        availableTargets.length === 0 &&
                        !canLazyLoadTargets && (
                          <span className="text-[12px] text-muted">
                            {t("addFromLibrary.status.unavailable")}
                          </span>
                        )}
                    </div>
                  </div>
                </div>
              );
            })}

            {orphanProjectDeployments.map((deployment) => {
              const name = formatProjectName(deployment, projects);
              const warning = hasDeploymentWarning(deployment);
              return (
                <div
                  key={deployment.id}
                  className={cn(
                    "rounded-md border border-border-subtle bg-background px-3 py-2 text-[13px]",
                    !warning && deployment.enabled && "border-emerald-500/30 bg-emerald-500/5",
                    warning && "border-amber-500/30 bg-amber-500/5",
                  )}
                >
                  <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                    <FolderOpen className="h-3.5 w-3.5 shrink-0 text-muted" />
                    <span className="truncate font-medium text-secondary" title={name}>
                      {name}
                    </span>
                    <DeploymentBadges deployment={deployment} t={t} />
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {/* Portaled out of the DetailSheet so the sheet's Escape handler sees
          a covering dialog and leaves the key to it. */}
      {createPortal(
        <ConfirmDialog
          open={!!removeTarget}
          title={t("addFromLibrary.removeConfirmTitle")}
          message={t("addFromLibrary.removeConfirm", {
            skill: skill.name,
            project: removeTarget?.project.name,
            agent: removeTarget?.agentLabel,
          })}
          confirmLabel={t("common.delete")}
          tone="danger"
          onClose={() => setRemoveTarget(null)}
          onConfirm={async () => {
            if (removeTarget) {
              await handleRemove(removeTarget.project, removeTarget.deployment);
            }
          }}
        />,
        document.body,
      )}
    </section>
  );
}
