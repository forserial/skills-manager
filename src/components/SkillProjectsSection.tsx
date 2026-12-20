import { useEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  FolderSync,
  Globe,
  Layers,
  Link2,
  Loader2,
  Plus,
  RefreshCw,
  Trash2,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import * as api from "../lib/tauri";
import type { ManagedSkill, Project, ProjectAgentTarget } from "../lib/tauri";
import { useOptionalApp } from "../context/AppContext";
import { cn, compactHomePath } from "../utils";
import { getErrorMessage } from "../lib/error";
import {
  checkTargetDeployIdentity,
  deploySkillToTarget,
  ensureSharedUserAgentsTarget,
  forgetDeploymentDbOnly,
  isWslUncPath,
  listDeploymentTargets,
  listTargetDeployDescriptors,
  relinkTrackedDeployment,
  SHARED_USER_AGENTS_TARGET_ID,
  undeploySkillFromTarget,
  type DeploymentTargetRecord,
  type IdentityCollisionWarningDto,
  type TargetDeployDescriptorDto,
} from "../lib/targetSyncApi";
import {
  deriveProjectAgentTargets,
  formatGlobalLabel,
  formatInstanceLabel,
  formatProjectName,
  formatSharedLabel,
  getSkillDeployments,
  groupDeploymentsByScope,
  hasDeploymentWarning,
  isDeploymentActive,
  isNestedRelativePath,
  type SkillDeployment,
} from "../lib/skillDeployments";
import { AgentIcon } from "./AgentIcon";
import { ConfirmDialog } from "./ConfirmDialog";
import { IdentityCollisionBanner } from "./skill-targets/IdentityCollisionBanner";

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
    case "inherited":
      return t("deployments.mode.inherited", { defaultValue: "inherited" });
    default:
      return mode;
  }
}

function ReachabilityBadge({
  descriptor,
  t,
}: {
  descriptor?: TargetDeployDescriptorDto;
  t: ReturnType<typeof useTranslation>["t"];
}) {
  if (!descriptor || descriptor.reachability === "online") return null;
  const isOffline = descriptor.reachability === "offline";
  return (
    <span
      data-testid="target-reachability-badge"
      data-reachability={descriptor.reachability}
      title={descriptor.reachability_reason ?? undefined}
      className={cn(
        "rounded-full px-1.5 py-0.5 text-[11px] font-medium",
        isOffline
          ? "border border-amber-500/35 bg-amber-500/12 text-amber-700 dark:text-amber-300"
          : "border border-border-subtle bg-surface text-muted",
      )}
    >
      {isOffline
        ? t("deployments.reachability.offline", { defaultValue: "Offline" })
        : t("deployments.reachability.unknown", { defaultValue: "Unknown" })}
    </span>
  );
}

interface TargetActionSpec {
  id: string;
  display_name: string;
  kind: DeploymentTargetRecord["kind"];
  agent_key: string;
  instance_key: string | null;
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

/** Unified Global, Shared, Profile/Instance, and Project deployment visibility &
 *  multi-target deploy picker for Skill Detail (F7, B-6, B-11). Reads deployment
 *  rows directly from `skill.deployments` and loads target registry metadata
 *  without triggering O(projects) disk scans. */
export function SkillProjectsSection({ skill, projects, onChanged }: Props) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const tools = app?.tools ?? [];

  const [pendingResourceKeys, setPendingResourceKeys] = useState<Set<string>>(() => new Set());
  const pendingResourceKeysRef = useRef<Set<string>>(new Set());
  const [expanded, setExpanded] = useState(false);
  const [loadedTargetsByProject, setLoadedTargetsByProject] = useState<
    Record<string, ProjectAgentTarget[]>
  >({});
  const [loadingTargetsFor, setLoadingTargetsFor] = useState<string | null>(null);
  const [registeredTargets, setRegisteredTargets] = useState<DeploymentTargetRecord[]>([]);
  const [descriptorsById, setDescriptorsById] = useState<Record<string, TargetDeployDescriptorDto>>(
    {},
  );
  const [enablingShared, setEnablingShared] = useState(false);
  const [collisionPreview, setCollisionPreview] = useState<{
    targetId: string;
    targetLabel: string;
    warnings: IdentityCollisionWarningDto[];
    pendingDeploy: boolean;
  } | null>(null);
  const [preflightError, setPreflightError] = useState<{
    target: TargetActionSpec;
    message: string;
  } | null>(null);
  // Track optimistic adds/removes until `refreshManagedSkills()` updates `skill.deployments`.
  const [optimisticAdded, setOptimisticAdded] = useState<SkillDeployment[]>([]);
  const [optimisticRemovedIds, setOptimisticRemovedIds] = useState<Set<string>>(new Set());
  // Clicking an installed project deployment deletes its folder in the workspace (#542).
  const [removeTarget, setRemoveTarget] = useState<{
    project: Project;
    deployment: SkillDeployment;
    agentLabel: string;
  } | null>(null);

  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const tryAcquireResource = (resourceKey: string): boolean => {
    if (pendingResourceKeysRef.current.has(resourceKey)) return false;
    const next = new Set(pendingResourceKeysRef.current);
    next.add(resourceKey);
    pendingResourceKeysRef.current = next;
    setPendingResourceKeys(next);
    return true;
  };

  const releaseResource = (resourceKey: string) => {
    if (!pendingResourceKeysRef.current.has(resourceKey)) return;
    const next = new Set(pendingResourceKeysRef.current);
    next.delete(resourceKey);
    pendingResourceKeysRef.current = next;
    if (aliveRef.current) {
      setPendingResourceKeys(next);
    }
  };

  useEffect(() => {
    let cancelled = false;
    Promise.all([
      listDeploymentTargets({ includeHidden: false }).catch(() => null),
      listTargetDeployDescriptors().catch(() => null),
    ]).then(([list, descriptors]) => {
      if (cancelled) return;
      if (Array.isArray(list)) {
        setRegisteredTargets(list);
      }
      if (Array.isArray(descriptors)) {
        const mapped: Record<string, TargetDeployDescriptorDto> = {};
        for (const descriptor of descriptors) {
          if (descriptor && typeof descriptor.target_id === "string") {
            mapped[descriptor.target_id] = descriptor;
          }
        }
        setDescriptorsById(mapped);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [skill.id]);

  // Keep post-deploy collision banners & preflight errors across `skill.deployments`
  // refreshes; clear them only when switching to a different skill (`AGY-W8-W3-1`).
  useEffect(() => {
    setCollisionPreview(null);
    setPreflightError(null);
  }, [skill.id]);

  useEffect(() => {
    setOptimisticAdded([]);
    setOptimisticRemovedIds(new Set());
    setLoadedTargetsByProject({});
    setLoadingTargetsFor(null);
  }, [skill.id, skill.deployments]);

  const deployments = useMemo(() => {
    const base = getSkillDeployments(skill).filter((dep) => !optimisticRemovedIds.has(dep.id));
    const existingKeys = new Set(
      base.map((dep) => `${dep.target_id}:${dep.project_id ?? ""}:${dep.agent_key}:${dep.relative_path}`),
    );
    const extras = optimisticAdded.filter(
      (dep) =>
        !existingKeys.has(
          `${dep.target_id}:${dep.project_id ?? ""}:${dep.agent_key}:${dep.relative_path}`,
        ),
    );
    return [...base, ...extras];
  }, [skill, optimisticAdded, optimisticRemovedIds]);

  const grouped = useMemo(() => groupDeploymentsByScope(deployments), [deployments]);
  const activeCount = useMemo(
    () => deployments.filter(isDeploymentActive).length,
    [deployments],
  );

  const sharedRegisteredTarget = useMemo(
    () =>
      registeredTargets.find(
        (target) =>
          target.id === SHARED_USER_AGENTS_TARGET_ID || target.kind === "shared_dir",
      ) ?? null,
    [registeredTargets],
  );

  const instanceRegisteredTargets = useMemo(
    () => registeredTargets.filter((target) => target.kind === "agent_instance"),
    [registeredTargets],
  );

  const deploymentByTargetId = useMemo(() => {
    const map = new Map<string, SkillDeployment>();
    for (const dep of deployments) {
      map.set(dep.target_id, dep);
    }
    return map;
  }, [deployments]);

  const orphanInstanceDeployments = useMemo(() => {
    const knownIds = new Set(instanceRegisteredTargets.map((target) => target.id));
    return grouped.instance.filter((dep) => !knownIds.has(dep.target_id));
  }, [grouped.instance, instanceRegisteredTargets]);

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

  const handleEnableSharedTarget = async () => {
    setEnablingShared(true);
    try {
      const created = await ensureSharedUserAgentsTarget();
      if (!aliveRef.current) return;
      setRegisteredTargets((prev) => {
        const without = prev.filter((item) => item.id !== created.id);
        return [created, ...without];
      });
      listTargetDeployDescriptors()
        .then((descriptors) => {
          if (!aliveRef.current || !Array.isArray(descriptors)) return;
          const mapped: Record<string, TargetDeployDescriptorDto> = {};
          for (const descriptor of descriptors) {
            if (descriptor && typeof descriptor.target_id === "string") {
              mapped[descriptor.target_id] = descriptor;
            }
          }
          setDescriptorsById(mapped);
        })
        .catch(() => {});
      toast.success(
        t("deployments.picker.sharedEnabledToast", {
          defaultValue: "Enabled Shared (~/.agents/skills) target",
        }),
      );
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setEnablingShared(false);
    }
  };

  const runDeployToTargetLocked = async (target: TargetActionSpec) => {
    const outcome = await deploySkillToTarget(skill.id, target.id);
    onChanged?.();
    void app?.refreshManagedSkills();
    if (!aliveRef.current) return;

    const addedRow: SkillDeployment = {
      id: outcome.deployment_id || `opt:${target.id}:${skill.id}`,
      target_id: outcome.target_id,
      target_kind: outcome.target_kind,
      agent_key: target.agent_key,
      instance_key: target.instance_key,
      display_name: outcome.target_display_name || target.display_name,
      project_id: null,
      project_name: null,
      relative_path: outcome.relative_path,
      target_path: outcome.target_path,
      mode: outcome.mode,
      enabled: true,
      target_enabled: true,
      effectively_enabled: true,
      status: "ok",
      synced_at: Date.now(),
    };
    setOptimisticAdded((prev) => [
      ...prev.filter((item) => item.target_id !== target.id),
      addedRow,
    ]);

    const warnings = outcome.identity_warnings ?? [];
    if (warnings.length > 0) {
      setCollisionPreview({
        targetId: target.id,
        targetLabel: outcome.target_display_name || target.display_name,
        warnings,
        pendingDeploy: false,
      });
    } else {
      setCollisionPreview(null);
    }

    toast.success(
      t("deployments.picker.deployedToast", {
        defaultValue: "Deployed {{skill}} to {{target}}",
        skill: skill.name,
        target: outcome.target_display_name || target.display_name,
      }),
    );
  };

  const handleDeployToTarget = async (
    target: TargetActionSpec,
    skipCollisionCheck = false,
  ) => {
    const resourceKey = `target:${target.id}`;
    if (!tryAcquireResource(resourceKey)) return;
    setPreflightError((prev) => (prev?.target.id === target.id ? null : prev));

    try {
      if (!skipCollisionCheck) {
        try {
          const warnings = await checkTargetDeployIdentity(skill.id, target.id);
          if (!aliveRef.current) return;
          if (Array.isArray(warnings) && warnings.length > 0) {
            setCollisionPreview({
              targetId: target.id,
              targetLabel: target.display_name,
              warnings,
              pendingDeploy: true,
            });
            return;
          }
        } catch (error) {
          // Never silently bypass a failed collision preflight (`CODEX-W8-W3-6`):
          // disclose the error inline and require explicit Retry or Deploy Anyway.
          if (aliveRef.current) {
            setPreflightError({
              target,
              message: getErrorMessage(
                error,
                t("deployments.picker.preflightErrorFallback", {
                  defaultValue: "Could not check target for frontmatter name collisions.",
                }),
              ),
            });
          }
          return;
        }
      }

      await runDeployToTargetLocked(target);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      releaseResource(resourceKey);
    }
  };

  const handleUndeployFromTarget = async (deployment: SkillDeployment, targetLabel: string) => {
    const resourceKey = `target:${deployment.target_id}`;
    if (!tryAcquireResource(resourceKey)) return;
    try {
      await undeploySkillFromTarget(skill.id, deployment.target_id);
      onChanged?.();
      void app?.refreshManagedSkills();
      if (!aliveRef.current) return;
      setOptimisticRemovedIds((prev) => {
        const next = new Set(prev);
        next.add(deployment.id);
        return next;
      });
      setOptimisticAdded((prev) => prev.filter((item) => item.target_id !== deployment.target_id));
      toast.success(
        t("deployments.picker.undeployedToast", {
          defaultValue: "Removed {{skill}} from {{target}}",
          skill: skill.name,
          target: targetLabel,
        }),
      );
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      releaseResource(resourceKey);
    }
  };

  const handleRemoveMissingRecord = async (deployment: SkillDeployment, targetLabel: string) => {
    const resourceKey = `target:${deployment.target_id}`;
    if (!tryAcquireResource(resourceKey)) return;
    try {
      await forgetDeploymentDbOnly(deployment.id, false, { requireMissingOnDisk: true });
      onChanged?.();
      void app?.refreshManagedSkills();
      if (!aliveRef.current) return;
      setOptimisticRemovedIds((prev) => {
        const next = new Set(prev);
        next.add(deployment.id);
        return next;
      });
      setOptimisticAdded((prev) => prev.filter((item) => item.id !== deployment.id));
      toast.success(
        t("deployments.picker.removedMissingToast", {
          defaultValue: "Removed missing deployment record for {{skill}} on {{target}}",
          skill: skill.name,
          target: targetLabel,
        }),
      );
    } catch (error) {
      // Placement may have been restored on disk since inspection (`CODEX-W8-W3-1`):
      // warn the operator and immediately refresh live state without touching disk.
      onChanged?.();
      void app?.refreshManagedSkills();
      if (aliveRef.current) {
        toast.warning(getErrorMessage(error, t("common.error")));
      }
    } finally {
      releaseResource(resourceKey);
    }
  };

  const handleForgetTargetDeployment = async (deployment: SkillDeployment, targetLabel: string) => {
    const resourceKey = `target:${deployment.target_id}`;
    if (!tryAcquireResource(resourceKey)) return;
    try {
      await forgetDeploymentDbOnly(deployment.id, true);
      onChanged?.();
      void app?.refreshManagedSkills();
      if (!aliveRef.current) return;
      setOptimisticRemovedIds((prev) => {
        const next = new Set(prev);
        next.add(deployment.id);
        return next;
      });
      setOptimisticAdded((prev) => prev.filter((item) => item.id !== deployment.id));
      toast.success(
        t("deployments.picker.forgottenToast", {
          defaultValue: "Forgot stale record for {{skill}} on {{target}}",
          skill: skill.name,
          target: targetLabel,
        }),
      );
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      releaseResource(resourceKey);
    }
  };

  const handleRelinkTargetDeployment = async (deployment: SkillDeployment, targetLabel: string) => {
    const resourceKey = `target:${deployment.target_id}`;
    if (!tryAcquireResource(resourceKey)) return;
    try {
      const outcome = await relinkTrackedDeployment({ deploymentId: deployment.id });
      onChanged?.();
      void app?.refreshManagedSkills();
      if (!aliveRef.current) return;

      const relinkedRow: SkillDeployment = {
        ...deployment,
        id: outcome.deployment_id || deployment.id,
        relative_path: outcome.relative_path || deployment.relative_path,
        target_path: outcome.target_path || deployment.target_path,
        mode: outcome.mode || deployment.mode,
        status: "ok",
        synced_at: Date.now(),
      };
      setOptimisticRemovedIds((prev) => {
        const next = new Set(prev);
        next.add(deployment.id);
        return next;
      });
      setOptimisticAdded((prev) => [
        ...prev.filter((item) => item.target_id !== deployment.target_id),
        relinkedRow,
      ]);

      const warnings = outcome.identity_warnings ?? [];
      if (warnings.length > 0) {
        setCollisionPreview({
          targetId: deployment.target_id,
          targetLabel: outcome.target_display_name || targetLabel,
          warnings,
          pendingDeploy: false,
        });
      }

      toast.success(
        t("deployments.picker.relinkedToast", {
          defaultValue: "Re-linked {{skill}} on {{target}} to library",
          skill: skill.name,
          target: outcome.target_display_name || targetLabel,
        }),
      );
    } catch (error) {
      onChanged?.();
      void app?.refreshManagedSkills();
      if (aliveRef.current) {
        toast.warning(getErrorMessage(error, t("common.error")));
      }
    } finally {
      releaseResource(resourceKey);
    }
  };

  const handleAdd = async (project: Project, target: ProjectAgentTarget) => {
    if (!target.installed || !target.enabled) {
      toast.error(t("addFromLibrary.errors.noTarget"));
      return;
    }
    const resourceKey = `project:${project.id}`;
    if (!tryAcquireResource(resourceKey)) return;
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
      releaseResource(resourceKey);
    }
  };

  const handleRemove = async (project: Project, deployment: SkillDeployment) => {
    const resourceKey = `project:${project.id}`;
    if (!tryAcquireResource(resourceKey)) return;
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
      releaseResource(resourceKey);
    }
  };

  const visibleProjects = expanded ? projects : projects.slice(0, 4);
  const sharedDeployment =
    grouped.shared[0] ??
    (sharedRegisteredTarget ? deploymentByTargetId.get(sharedRegisteredTarget.id) : undefined) ??
    null;

  const renderTargetRowActions = (
    target: TargetActionSpec & { enabled: boolean },
    deployment: SkillDeployment | undefined,
  ) => {
    const rowBusy = pendingResourceKeys.has(`target:${target.id}`);
    const isForeignReplaced = deployment?.status === "foreign_replaced";

    if (isForeignReplaced && deployment) {
      const canOfferRelink = deployment.mode !== "copy";
      return (
        <div className="flex items-center gap-1.5">
          {canOfferRelink && (
            <button
              type="button"
              disabled={rowBusy}
              onClick={() => void handleRelinkTargetDeployment(deployment, target.display_name)}
              className="inline-flex h-7 items-center gap-1 rounded-md border border-accent-border bg-accent-dark px-2 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
            >
              {rowBusy ? (
                <Loader2 className="h-3 w-3 animate-spin" />
              ) : (
                <Link2 className="h-3 w-3" />
              )}
              <span>{t("deployments.picker.relink", { defaultValue: "Re-link" })}</span>
            </button>
          )}
          <button
            type="button"
            disabled={rowBusy}
            onClick={() => void handleForgetTargetDeployment(deployment, target.display_name)}
            className="inline-flex h-7 items-center gap-1 rounded-md border border-amber-500/35 bg-amber-500/10 px-2 text-[12px] font-medium text-amber-700 transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-300"
          >
            {rowBusy ? (
              <Loader2 className="h-3 w-3 animate-spin" />
            ) : (
              <Trash2 className="h-3 w-3" />
            )}
            <span>
              {t("deployments.picker.forgetRecord", { defaultValue: "Forget Record" })}
            </span>
          </button>
        </div>
      );
    }

    if (deployment) {
      const isMissing = deployment.status === "missing";
      return (
        <div className="flex items-center gap-1.5">
          {isMissing && target.enabled && (
            <button
              type="button"
              disabled={rowBusy}
              onClick={() => void handleDeployToTarget(target)}
              className="inline-flex h-7 items-center gap-1 rounded-md border border-accent-border bg-accent-dark px-2 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
            >
              {rowBusy ? (
                <Loader2 className="h-3 w-3 animate-spin" />
              ) : (
                <Plus className="h-3 w-3" />
              )}
              <span>{t("deployments.picker.redeploy", { defaultValue: "Re-deploy" })}</span>
            </button>
          )}
          <button
            type="button"
            disabled={rowBusy}
            onClick={() =>
              void (isMissing
                ? handleRemoveMissingRecord(deployment, target.display_name)
                : handleUndeployFromTarget(deployment, target.display_name))
            }
            className="inline-flex h-7 items-center gap-1 rounded-md border border-border-subtle bg-surface px-2 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            {rowBusy ? (
              <Loader2 className="h-3 w-3 animate-spin" />
            ) : (
              <Trash2 className="h-3 w-3" />
            )}
            <span>
              {isMissing
                ? t("deployments.picker.removeRecord", { defaultValue: "Remove Record" })
                : t("deployments.picker.undeploy", { defaultValue: "Undeploy" })}
            </span>
          </button>
        </div>
      );
    }

    return (
      <button
        type="button"
        disabled={!target.enabled || rowBusy}
        onClick={() => void handleDeployToTarget(target)}
        className="inline-flex h-7 items-center gap-1 rounded-md border border-accent-border bg-accent-bg px-2 text-[12px] font-semibold text-accent-light transition-colors hover:bg-accent-bg/80 disabled:cursor-not-allowed disabled:opacity-50"
      >
        {rowBusy ? (
          <Loader2 className="h-3 w-3 animate-spin" />
        ) : (
          <Plus className="h-3 w-3" />
        )}
        <span>{t("deployments.picker.deploy", { defaultValue: "Deploy" })}</span>
      </button>
    );
  };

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

      {preflightError && (
        <div className="border-b border-border-subtle px-4 py-2.5">
          <div
            role="alert"
            data-testid="deploy-preflight-error"
            className="rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]"
          >
            <div className="flex items-start gap-2">
              <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-red-500" />
              <div className="min-w-0 flex-1">
                <p className="font-semibold text-primary">
                  {t("deployments.picker.preflightErrorTitle", {
                    defaultValue: "Collision preflight check failed for {{target}}",
                    target: preflightError.target.display_name,
                  })}
                </p>
                <p className="mt-0.5 break-words text-secondary">{preflightError.message}</p>
              </div>
            </div>
            <div className="mt-2 flex flex-wrap items-center gap-2 pl-5">
              <button
                type="button"
                disabled={pendingResourceKeys.has(`target:${preflightError.target.id}`)}
                onClick={() => void handleDeployToTarget(preflightError.target, false)}
                className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
              >
                <RefreshCw className="h-3 w-3" />
                {t("common.retry", { defaultValue: "Retry" })}
              </button>
              <button
                type="button"
                disabled={pendingResourceKeys.has(`target:${preflightError.target.id}`)}
                onClick={() => void handleDeployToTarget(preflightError.target, true)}
                className="inline-flex items-center gap-1 rounded-lg border border-amber-500/40 bg-amber-500/15 px-2.5 py-1 text-[12px] font-medium text-amber-700 transition-colors hover:bg-amber-500/25 disabled:opacity-50 dark:text-amber-300"
              >
                {t("deployments.picker.deployAnyway", { defaultValue: "Deploy Anyway" })}
              </button>
              <button
                type="button"
                disabled={pendingResourceKeys.has(`target:${preflightError.target.id}`)}
                onClick={() => setPreflightError(null)}
                className="rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
              >
                {t("common.cancel")}
              </button>
            </div>
          </div>
        </div>
      )}

      {collisionPreview && (
        <div className="border-b border-border-subtle px-4 py-2.5">
          <IdentityCollisionBanner
            warnings={collisionPreview.warnings}
            targetLabel={collisionPreview.targetLabel}
            busy={pendingResourceKeys.has(`target:${collisionPreview.targetId}`)}
            onDismiss={() => setCollisionPreview(null)}
            onProceedAnyway={
              collisionPreview.pendingDeploy
                ? () => {
                    const matched =
                      registeredTargets.find((item) => item.id === collisionPreview.targetId) ??
                      (collisionPreview.targetId === SHARED_USER_AGENTS_TARGET_ID
                        ? {
                            id: SHARED_USER_AGENTS_TARGET_ID,
                            display_name: collisionPreview.targetLabel,
                            kind: "shared_dir" as const,
                            agent_key: "agents_shared",
                            instance_key: null,
                          }
                        : null);
                    if (matched) {
                      void handleDeployToTarget(matched, true);
                    }
                  }
                : undefined
            }
          />
        </div>
      )}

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

      <div
        data-testid="deployments-scope-shared"
        className="border-b border-border-subtle px-4 py-2.5"
      >
        <div className="mb-2 flex items-center gap-1.5 text-[12px] font-medium text-muted">
          <FolderSync className="h-3.5 w-3.5 shrink-0" />
          <span>{t("deployments.scope.shared", { defaultValue: "Shared (~/.agents/skills)" })}</span>
          {sharedDeployment && <span className="text-[11px] text-faint">1</span>}
        </div>
        {sharedRegisteredTarget || sharedDeployment ? (
          <div
            data-testid="shared-target-row"
            className={cn(
              "flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2 text-[12px]",
              sharedDeployment && !hasDeploymentWarning(sharedDeployment)
                ? "border-emerald-500/30 bg-emerald-500/5"
                : sharedDeployment && hasDeploymentWarning(sharedDeployment)
                  ? "border-amber-500/30 bg-amber-500/5"
                  : "border-border-subtle bg-background",
            )}
          >
            <div className="flex min-w-0 flex-wrap items-center gap-1.5">
              <span className="font-medium text-secondary">
                {sharedRegisteredTarget?.display_name ||
                  (sharedDeployment
                    ? formatSharedLabel(sharedDeployment)
                    : t("deployments.scope.shared", {
                        defaultValue: "Shared (~/.agents/skills)",
                      }))}
              </span>
              {sharedDeployment ? (
                <DeploymentBadges deployment={sharedDeployment} t={t} />
              ) : (
                <span
                  data-testid="target-mode-badge"
                  className="rounded-full border border-border-subtle bg-surface px-1.5 py-0.5 text-[11px] font-normal text-muted"
                >
                  {modeLabel(
                    t,
                    descriptorsById[
                      sharedRegisteredTarget?.id || SHARED_USER_AGENTS_TARGET_ID
                    ]?.effective_sync_mode ||
                      sharedRegisteredTarget?.sync_mode_override ||
                      "inherited",
                  )}
                </span>
              )}
              <ReachabilityBadge
                descriptor={
                  descriptorsById[
                    sharedRegisteredTarget?.id ||
                      sharedDeployment?.target_id ||
                      SHARED_USER_AGENTS_TARGET_ID
                  ]
                }
                t={t}
              />
              {sharedRegisteredTarget && !sharedRegisteredTarget.enabled && (
                <span className="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                  {t("workspaceInstances.badgePaused", { defaultValue: "Paused" })}
                </span>
              )}
            </div>
            {renderTargetRowActions(
              sharedRegisteredTarget ?? {
                id: sharedDeployment?.target_id || SHARED_USER_AGENTS_TARGET_ID,
                display_name: sharedDeployment
                  ? formatSharedLabel(sharedDeployment)
                  : "Shared (~/.agents/skills)",
                kind: "shared_dir",
                agent_key: "agents_shared",
                instance_key: null,
                enabled: sharedDeployment?.target_enabled ?? true,
              },
              sharedDeployment ?? undefined,
            )}
          </div>
        ) : (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-dashed border-border-subtle bg-background px-3 py-2 text-[12px]">
            <span className="text-muted">
              {t("deployments.picker.sharedOptInHint", {
                defaultValue:
                  "Opt in to deploy cross-agent skills once into ~/.agents/skills.",
              })}
            </span>
            <button
              type="button"
              data-testid="enable-shared-target-btn"
              disabled={enablingShared}
              onClick={() => void handleEnableSharedTarget()}
              className="inline-flex h-7 items-center gap-1.5 rounded-md border border-border-subtle bg-surface px-2.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
            >
              {enablingShared ? (
                <Loader2 className="h-3 w-3 animate-spin" />
              ) : (
                <Plus className="h-3 w-3" />
              )}
              <span>
                {t("deployments.picker.enableShared", {
                  defaultValue: "Enable Shared (~/.agents/skills) Target",
                })}
              </span>
            </button>
          </div>
        )}
      </div>

      {(instanceRegisteredTargets.length > 0 || orphanInstanceDeployments.length > 0) && (
        <div
          data-testid="deployments-scope-instance"
          className="border-b border-border-subtle px-4 py-2.5"
        >
          <div className="mb-2 flex items-center gap-1.5 text-[12px] font-medium text-muted">
            <Layers className="h-3.5 w-3.5 shrink-0" />
            <span>{t("deployments.scope.instance", { defaultValue: "Profiles" })}</span>
            <span className="text-[11px] text-faint">
              {grouped.instance.length}
            </span>
          </div>
          <div className="space-y-1.5">
            {instanceRegisteredTargets.map((target) => {
              const deployment = deploymentByTargetId.get(target.id);
              const descriptor = descriptorsById[target.id];
              const isWsl = descriptor?.is_wsl ?? isWslUncPath(target.skills_dir);
              const warning = deployment ? hasDeploymentWarning(deployment) : false;
              const effectiveMode =
                descriptor?.effective_sync_mode || target.sync_mode_override || "inherited";

              return (
                <div
                  key={target.id}
                  data-testid={`instance-target-row-${target.id}`}
                  className={cn(
                    "flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2 text-[12px]",
                    deployment && !warning && isDeploymentActive(deployment)
                      ? "border-emerald-500/30 bg-emerald-500/5"
                      : warning
                        ? "border-amber-500/30 bg-amber-500/5"
                        : "border-border-subtle bg-background",
                  )}
                >
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <AgentIcon
                        agentKey={target.agent_key}
                        displayName={target.display_name}
                        className="h-3.5 w-3.5 rounded-[4px]"
                      />
                      <span className="font-medium text-secondary">
                        {deployment ? formatInstanceLabel(deployment) : target.display_name}
                      </span>
                      {deployment ? (
                        <DeploymentBadges deployment={deployment} t={t} />
                      ) : (
                        <span
                          data-testid="target-mode-badge"
                          className="rounded-full border border-border-subtle bg-surface px-1.5 py-0.5 text-[11px] font-normal text-muted"
                        >
                          {modeLabel(t, effectiveMode)}
                        </span>
                      )}
                      {isWsl && (
                        <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-1.5 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300">
                          WSL
                        </span>
                      )}
                      <ReachabilityBadge descriptor={descriptor} t={t} />
                      {!target.enabled && !deployment && (
                        <span className="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          {t("workspaceInstances.badgePaused", { defaultValue: "Paused" })}
                        </span>
                      )}
                    </div>
                    <p
                      className="mt-0.5 truncate font-mono text-[11px] text-muted"
                      title={deployment?.target_path || target.skills_dir}
                    >
                      {compactHomePath(deployment?.target_path || target.skills_dir)}
                    </p>
                  </div>
                  {renderTargetRowActions(target, deployment)}
                </div>
              );
            })}

            {orphanInstanceDeployments.length > 0 && (
              <div className="flex flex-wrap gap-1.5">
                {orphanInstanceDeployments.map((deployment) => {
                  const label = formatInstanceLabel(deployment);
                  const warning = hasDeploymentWarning(deployment);
                  const isForeignReplaced = deployment.status === "foreign_replaced";
                  const rowBusy = pendingResourceKeys.has(`target:${deployment.target_id}`);
                  return (
                    <span
                      key={deployment.id}
                      title={deployment.target_path || label}
                      className={cn(
                        "inline-flex flex-wrap items-center gap-1.5 rounded-lg border px-2 py-1 text-[12px] font-medium",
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
                      {isForeignReplaced && (
                        <button
                          type="button"
                          disabled={rowBusy}
                          onClick={() => void handleForgetTargetDeployment(deployment, label)}
                          className="ml-1 inline-flex items-center gap-1 rounded-md border border-amber-500/35 bg-amber-500/10 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-300"
                        >
                          {rowBusy ? (
                            <Loader2 className="h-3 w-3 animate-spin" />
                          ) : (
                            <Trash2 className="h-3 w-3" />
                          )}
                          {t("deployments.picker.forgetRecord", { defaultValue: "Forget Record" })}
                        </button>
                      )}
                    </span>
                  );
                })}
              </div>
            )}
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
              const projectBusy = pendingResourceKeys.has(`project:${project.id}`);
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
                        const warning = hasDeploymentWarning(deployment);
                        const isActive = isDeploymentActive(deployment);

                        return (
                          <button
                            key={deployment.id}
                            type="button"
                            title={t("addFromLibrary.tooltip.remove")}
                            disabled={projectBusy}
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
                            {projectBusy ? (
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
                        return (
                          <button
                            key={target.key}
                            type="button"
                            title={target.display_name}
                            disabled={projectBusy}
                            onClick={() => void handleAdd(project, target)}
                            className="inline-flex h-7 items-center gap-1 rounded-md px-1.5 text-[12px] font-semibold text-accent-light transition-colors hover:bg-accent-bg disabled:opacity-50"
                          >
                            <AgentIcon
                              agentKey={target.key}
                              displayName={target.display_name}
                              className="h-3.5 w-3.5 rounded-[4px]"
                            />
                            {projectBusy ? (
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
