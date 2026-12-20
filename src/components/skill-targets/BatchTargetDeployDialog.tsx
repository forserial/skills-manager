import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  CheckCircle2,
  FolderSync,
  Layers,
  Loader2,
  Plus,
  RefreshCw,
  Trash2,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn, compactHomePath } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import {
  batchDeployToTarget,
  batchUndeployFromTarget,
  ensureSharedUserAgentsTarget,
  isWslUncPath,
  listDeploymentTargets,
  listTargetDeployDescriptors,
  SHARED_USER_AGENTS_TARGET_ID,
  type BatchTargetDeployOutcome,
  type BatchTargetUndeployOutcome,
  type DeploymentTargetRecord,
  type IdentityCollisionWarningDto,
  type TargetDeployDescriptorDto,
} from "../../lib/targetSyncApi";
import type { ManagedSkill } from "../../lib/tauri";
import { AgentIcon } from "../AgentIcon";
import { IdentityCollisionBanner } from "./IdentityCollisionBanner";

export type BatchTargetMode = "deploy" | "undeploy";

interface BatchTargetDeployDialogProps {
  open: boolean;
  skills: ManagedSkill[];
  initialMode?: BatchTargetMode;
  onClose: () => void;
  onDeployed: () => void;
}

interface BoundPreflightPreview {
  skillIdsKey: string;
  targetId: string;
  targetLabel: string;
  warnings: IdentityCollisionWarningDto[];
}

interface BoundPreflightError {
  skillIdsKey: string;
  targetId: string;
  targetLabel: string;
  message: string;
}

interface BoundPreflightFailure {
  skillIdsKey: string;
  targetId: string;
  targetLabel: string;
  failed: BatchTargetDeployOutcome["failed"];
  validSkillIds: string[];
  warnings: IdentityCollisionWarningDto[];
}

interface BoundDeployOutcome {
  skillIdsKey: string;
  targetId: string;
  targetLabel: string;
  result: BatchTargetDeployOutcome;
}

interface BoundUndeployOutcome {
  skillIdsKey: string;
  targetId: string;
  targetLabel: string;
  result: BatchTargetUndeployOutcome;
}

function mapDescriptorsById(
  descriptors: unknown
): Record<string, TargetDeployDescriptorDto> {
  if (!Array.isArray(descriptors)) return {};
  const mapped: Record<string, TargetDeployDescriptorDto> = {};
  for (const descriptor of descriptors) {
    if (
      descriptor &&
      typeof descriptor === "object" &&
      typeof (descriptor as TargetDeployDescriptorDto).target_id === "string"
    ) {
      const typed = descriptor as TargetDeployDescriptorDto;
      mapped[typed.target_id] = typed;
    }
  }
  return mapped;
}

function formatModeBadge(
  mode: string,
  t: ReturnType<typeof useTranslation>["t"]
): string {
  switch (mode) {
    case "copy":
      return t("deployments.mode.copy", { defaultValue: "copy" });
    case "symlink":
      return t("deployments.mode.symlink", { defaultValue: "symlink" });
    case "inherited":
      return t("deployments.mode.inherited", { defaultValue: "inherited" });
    default:
      return mode;
  }
}

export function BatchTargetDeployDialog({
  open,
  skills,
  initialMode = "deploy",
  onClose,
  onDeployed,
}: BatchTargetDeployDialogProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const [mode, setMode] = useState<BatchTargetMode>(initialMode);
  const [targets, setTargets] = useState<DeploymentTargetRecord[]>([]);
  const [descriptorsById, setDescriptorsById] = useState<
    Record<string, TargetDeployDescriptorDto>
  >({});
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [enablingShared, setEnablingShared] = useState(false);
  const [selectedTargetId, setSelectedTargetId] = useState<string>("");
  const [working, setWorking] = useState(false);
  const [preflightPreview, setPreflightPreview] = useState<BoundPreflightPreview | null>(null);
  const [preflightError, setPreflightError] = useState<BoundPreflightError | null>(null);
  const [preflightFailure, setPreflightFailure] = useState<BoundPreflightFailure | null>(null);
  const [deployOutcome, setDeployOutcome] = useState<BoundDeployOutcome | null>(null);
  const [undeployOutcome, setUndeployOutcome] = useState<BoundUndeployOutcome | null>(null);
  const [dismissedWarnings, setDismissedWarnings] = useState(false);

  const loadEpochRef = useRef(0);
  const actionEpochRef = useRef(0);
  const activeSubmitIdRef = useRef(0);
  const tRef = useRef(t);
  tRef.current = t;
  const skillsRef = useRef(skills);
  skillsRef.current = skills;
  const modeRef = useRef(mode);
  modeRef.current = mode;

  const skillIdsKey = useMemo(() => skills.map((skill) => skill.id).join(","), [skills]);
  const skillNamesById = useMemo(() => {
    const map = new Map<string, string>();
    for (const skill of skills) {
      map.set(skill.id, skill.name);
    }
    return map;
  }, [skills]);

  const deployedCountByTargetId = useMemo(() => {
    const hasDeploymentMetadata =
      skills.length > 0 && skills.every((skill) => Array.isArray(skill.deployments));
    if (!hasDeploymentMetadata) return null;

    const counts = new Map<string, number>();
    for (const skill of skills) {
      const seenTargets = new Set<string>();
      for (const dep of skill.deployments ?? []) {
        if (!seenTargets.has(dep.target_id)) {
          seenTargets.add(dep.target_id);
          counts.set(dep.target_id, (counts.get(dep.target_id) ?? 0) + 1);
        }
      }
    }
    return counts;
  }, [skills]);

  const clearActionFeedback = useCallback(() => {
    actionEpochRef.current += 1;
    setPreflightPreview(null);
    setPreflightError(null);
    setPreflightFailure(null);
    setDeployOutcome(null);
    setUndeployOutcome(null);
    setDismissedWarnings(false);
  }, []);

  const loadTargets = useCallback((effectiveMode: BatchTargetMode) => {
    const epoch = ++loadEpochRef.current;
    actionEpochRef.current += 1;
    activeSubmitIdRef.current += 1;
    setTargets([]);
    setDescriptorsById({});
    setSelectedTargetId("");
    setLoadError(null);
    setLoading(true);
    setWorking(false);
    setPreflightPreview(null);
    setPreflightError(null);
    setPreflightFailure(null);
    setDeployOutcome(null);
    setUndeployOutcome(null);
    setDismissedWarnings(false);

    Promise.all([
      listDeploymentTargets({ includeHidden: false }),
      listTargetDeployDescriptors().catch(() => null),
    ])
      .then(([all, descriptors]) => {
        if (epoch !== loadEpochRef.current) return;
        const deployable = Array.isArray(all)
          ? all.filter(
              (target) => target.kind === "shared_dir" || target.kind === "agent_instance"
            )
          : [];
        setTargets(deployable);
        setDescriptorsById(mapDescriptorsById(descriptors));
        setLoadError(null);

        const defaultTarget =
          effectiveMode === "undeploy"
            ? deployable.find((target) =>
                skillsRef.current.some((skill) =>
                  (skill.deployments ?? []).some((dep) => dep.target_id === target.id)
                )
              ) ??
              deployable.find((target) => target.enabled) ??
              deployable[0]
            : deployable.find((target) => target.enabled);
        setSelectedTargetId(defaultTarget?.id ?? "");
      })
      .catch((error) => {
        if (epoch !== loadEpochRef.current) return;
        const message = getErrorMessage(error, tRef.current("common.error"));
        setTargets([]);
        setDescriptorsById({});
        setSelectedTargetId("");
        setLoadError(message);
        toast.error(message);
      })
      .finally(() => {
        if (epoch === loadEpochRef.current) {
          setLoading(false);
        }
      });
  }, []);

  useEffect(() => {
    if (!open) {
      loadEpochRef.current += 1;
      actionEpochRef.current += 1;
      activeSubmitIdRef.current += 1;
      setWorking(false);
      setEnablingShared(false);
      return;
    }
    setMode(initialMode);
    loadTargets(initialMode);
  }, [open, initialMode, loadTargets]);

  useEffect(() => {
    if (!open) return;
    clearActionFeedback();
  }, [open, selectedTargetId, mode, skillIdsKey, clearActionFeedback]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !working && !enablingShared) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, working, enablingShared, onClose]);

  const sharedTarget = useMemo(
    () =>
      targets.find(
        (target) =>
          target.id === SHARED_USER_AGENTS_TARGET_ID || target.kind === "shared_dir"
      ) ?? null,
    [targets]
  );

  const instanceTargets = useMemo(
    () => targets.filter((target) => target.kind === "agent_instance"),
    [targets]
  );

  const activeLoadedTarget = useMemo(() => {
    if (loading || loadError) return null;
    const found = targets.find((target) => target.id === selectedTargetId) ?? null;
    if (!found) return null;
    if (mode === "deploy" && !found.enabled) return null;
    return found;
  }, [loading, loadError, targets, selectedTargetId, mode]);

  const activePreflightPreview =
    preflightPreview &&
    preflightPreview.skillIdsKey === skillIdsKey &&
    preflightPreview.targetId === selectedTargetId
      ? preflightPreview
      : null;

  const activePreflightError =
    preflightError &&
    preflightError.skillIdsKey === skillIdsKey &&
    preflightError.targetId === selectedTargetId
      ? preflightError
      : null;

  const activePreflightFailure =
    preflightFailure &&
    preflightFailure.skillIdsKey === skillIdsKey &&
    preflightFailure.targetId === selectedTargetId
      ? preflightFailure
      : null;

  const activeDeployOutcome =
    deployOutcome &&
    deployOutcome.skillIdsKey === skillIdsKey &&
    deployOutcome.targetId === selectedTargetId
      ? deployOutcome
      : null;

  const activeUndeployOutcome =
    undeployOutcome &&
    undeployOutcome.skillIdsKey === skillIdsKey &&
    undeployOutcome.targetId === selectedTargetId
      ? undeployOutcome
      : null;

  const outcomeWarnings = useMemo<IdentityCollisionWarningDto[]>(() => {
    if (!activeDeployOutcome) return [];
    return activeDeployOutcome.result.deployed.flatMap((item) => item.identity_warnings ?? []);
  }, [activeDeployOutcome]);

  if (!open) return null;

  const busy = working || enablingShared;

  const handleModeChange = (nextMode: BatchTargetMode) => {
    if (nextMode === mode || busy) return;
    setMode(nextMode);
    if (nextMode === "deploy") {
      const current = targets.find((item) => item.id === selectedTargetId);
      if (!current || !current.enabled) {
        setSelectedTargetId(targets.find((item) => item.enabled)?.id ?? "");
      }
    }
  };

  const handleEnableShared = async () => {
    if (busy) return;
    const epoch = loadEpochRef.current;
    setEnablingShared(true);
    try {
      const created = await ensureSharedUserAgentsTarget();
      if (epoch !== loadEpochRef.current) return;
      setTargets((prev) => {
        const without = prev.filter((item) => item.id !== created.id);
        return [created, ...without];
      });
      setSelectedTargetId(created.id);
      listTargetDeployDescriptors()
        .then((descriptors) => {
          if (epoch !== loadEpochRef.current) return;
          setDescriptorsById(mapDescriptorsById(descriptors));
        })
        .catch(() => {});
      toast.success(
        t("deployments.picker.sharedEnabledToast", {
          defaultValue: "Enabled Shared (~/.agents/skills) target",
        })
      );
    } catch (error) {
      if (epoch === loadEpochRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (epoch === loadEpochRef.current) {
        setEnablingShared(false);
      }
    }
  };

  const executeLiveBatchDeploy = async (
    target: DeploymentTargetRecord,
    epoch: number,
    ids: string[],
    idsKey: string
  ) => {
    const result = await batchDeployToTarget(ids, target.id, { dry_run: false });
    if (epoch !== actionEpochRef.current) return;

    setPreflightPreview(null);
    setPreflightError(null);
    setPreflightFailure(null);
    setDeployOutcome({
      skillIdsKey: idsKey,
      targetId: target.id,
      targetLabel: target.display_name,
      result,
    });
    if (result.deployed.length > 0) {
      onDeployed();
    }
    if (result.failed.length > 0) {
      toast.warning(
        t("deployments.picker.batchDeployPartial", {
          defaultValue: "Deployed {{deployed}} skill(s) to {{target}}; {{failed}} failed",
          deployed: result.deployed.length,
          failed: result.failed.length,
          target: target.display_name,
        })
      );
    } else {
      toast.success(
        t("deployments.picker.batchDeploySuccess", {
          defaultValue: "Deployed {{count}} skill(s) to {{target}}",
          count: result.deployed.length,
          target: target.display_name,
        })
      );
    }
  };

  const handleDeployPreflightAndSubmit = async (
    skipPreflight = false,
    overrideSkillIds?: string[]
  ) => {
    if (!activeLoadedTarget || skills.length === 0 || busy) return;
    const target = activeLoadedTarget;
    const ids = overrideSkillIds ?? skills.map((skill) => skill.id);
    if (ids.length === 0) return;
    const idsKey = skillIdsKey;
    const submitId = ++activeSubmitIdRef.current;
    const epoch = ++actionEpochRef.current;

    setWorking(true);
    setPreflightError(null);
    setPreflightFailure(null);
    setDeployOutcome(null);
    setDismissedWarnings(false);
    if (!skipPreflight) {
      setPreflightPreview(null);
    }

    try {
      if (!skipPreflight) {
        let preview: BatchTargetDeployOutcome;
        try {
          preview = await batchDeployToTarget(ids, target.id, { dry_run: true });
        } catch (error) {
          if (epoch !== actionEpochRef.current) return;
          setPreflightError({
            skillIdsKey: idsKey,
            targetId: target.id,
            targetLabel: target.display_name,
            message: getErrorMessage(
              error,
              t("deployments.picker.batchPreflightErrorFallback", {
                defaultValue: "Dry-run collision preflight failed; no skills were written.",
              })
            ),
          });
          return;
        }
        if (epoch !== actionEpochRef.current) return;

        const warnings = preview.deployed.flatMap((item) => item.identity_warnings ?? []);
        if (!preview.ok || preview.failed.length > 0) {
          setPreflightFailure({
            skillIdsKey: idsKey,
            targetId: target.id,
            targetLabel: target.display_name,
            failed: preview.failed,
            validSkillIds: preview.deployed.map((item) => item.skill_id),
            warnings,
          });
          return;
        }

        if (warnings.length > 0) {
          setPreflightPreview({
            skillIdsKey: idsKey,
            targetId: target.id,
            targetLabel: target.display_name,
            warnings,
          });
          return;
        }
      }

      await executeLiveBatchDeploy(target, epoch, ids, idsKey);
    } catch (error) {
      if (epoch === actionEpochRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      // Release busy lock independently of `actionEpochRef` so clearing feedback
      // mid-flight can never leave the dialog deadlocked (`MAJOR regression`).
      if (activeSubmitIdRef.current === submitId) {
        setWorking(false);
      }
    }
  };

  const handleBatchUndeploy = async () => {
    if (!activeLoadedTarget || skills.length === 0 || busy) return;
    const target = activeLoadedTarget;
    const ids = skills.map((skill) => skill.id);
    const idsKey = skillIdsKey;
    const submitId = ++activeSubmitIdRef.current;
    const epoch = ++actionEpochRef.current;

    const deployedSkillIds =
      skills.every((skill) => Array.isArray(skill.deployments))
        ? new Set(
            skills
              .filter((skill) =>
                (skill.deployments ?? []).some((dep) => dep.target_id === target.id)
              )
              .map((skill) => skill.id)
          )
        : null;

    setWorking(true);
    setUndeployOutcome(null);

    try {
      const result = await batchUndeployFromTarget(ids, target.id, {
        discardUnpushedCopyEdits: false,
        dryRun: false,
        deployedSkillIds,
      });
      if (epoch !== actionEpochRef.current) return;

      setUndeployOutcome({
        skillIdsKey: idsKey,
        targetId: target.id,
        targetLabel: target.display_name,
        result,
      });
      if (result.undeployed.length > 0) {
        onDeployed();
      }
      if (result.failed.length > 0) {
        toast.warning(
          t("deployments.picker.batchUndeployPartial", {
            defaultValue:
              "Removed {{removed}} skill(s) from {{target}}; {{failed}} failed, {{skipped}} not deployed",
            removed: result.undeployed.length,
            failed: result.failed.length,
            skipped: result.skipped.length,
            target: target.display_name,
          })
        );
      } else if (result.undeployed.length === 0 && result.skipped.length > 0) {
        toast.info(
          t("deployments.picker.batchUndeployNoneDeployed", {
            defaultValue: "None of the selected skills are deployed to {{target}}",
            target: target.display_name,
          })
        );
      } else {
        toast.success(
          t("deployments.picker.batchUndeploySuccess", {
            defaultValue: "Removed {{count}} skill(s) from {{target}}",
            count: result.undeployed.length,
            target: target.display_name,
          })
        );
      }
    } catch (error) {
      if (epoch === actionEpochRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (activeSubmitIdRef.current === submitId) {
        setWorking(false);
      }
    }
  };

  const renderTargetOption = (target: DeploymentTargetRecord) => {
    const descriptor = descriptorsById[target.id];
    const isWsl = descriptor?.is_wsl ?? isWslUncPath(target.skills_dir);
    const effectiveMode =
      descriptor?.effective_sync_mode || target.sync_mode_override || "inherited";
    const selected = selectedTargetId === target.id;
    const optionDisabled = busy || (mode === "deploy" && !target.enabled);
    const deployedCount = deployedCountByTargetId?.get(target.id) ?? null;

    return (
      <button
        key={target.id}
        type="button"
        data-testid={`batch-target-option-${target.id}`}
        disabled={optionDisabled}
        onClick={() => setSelectedTargetId(target.id)}
        className={cn(
          "flex w-full items-center justify-between gap-3 rounded-lg border px-3 py-2 text-left transition-colors disabled:cursor-not-allowed disabled:opacity-50",
          selected
            ? "border-accent-border bg-accent-bg"
            : "border-border-subtle bg-surface hover:bg-surface-hover"
        )}
      >
        <div className="flex min-w-0 items-center gap-2.5">
          {target.kind === "shared_dir" ? (
            <FolderSync className="h-4 w-4 shrink-0 text-accent" />
          ) : (
            <AgentIcon
              agentKey={target.agent_key}
              displayName={target.display_name}
              className="h-4 w-4 shrink-0 rounded-md"
            />
          )}
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="truncate text-[13px] font-medium text-primary">
                {target.display_name}
              </span>
              <span
                data-testid="target-mode-badge"
                className="rounded-full border border-border-subtle bg-bg-secondary px-1.5 py-0.5 text-[11px] text-muted"
              >
                {formatModeBadge(effectiveMode, t)}
              </span>
              {isWsl && (
                <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-1.5 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300">
                  WSL
                </span>
              )}
              {descriptor && descriptor.reachability !== "online" && (
                <span
                  data-testid="target-reachability-badge"
                  data-reachability={descriptor.reachability}
                  title={descriptor.reachability_reason ?? undefined}
                  className={cn(
                    "rounded-full px-1.5 py-0.5 text-[11px] font-medium",
                    descriptor.reachability === "offline"
                      ? "border border-amber-500/35 bg-amber-500/12 text-amber-700 dark:text-amber-300"
                      : "border border-border-subtle bg-bg-secondary text-muted"
                  )}
                >
                  {descriptor.reachability === "offline"
                    ? t("deployments.reachability.offline", { defaultValue: "Offline" })
                    : t("deployments.reachability.unknown", { defaultValue: "Unknown" })}
                </span>
              )}
              {mode === "undeploy" && deployedCount !== null && (
                <span
                  data-testid={`batch-target-deployed-count-${target.id}`}
                  className="rounded-full border border-border-subtle bg-bg-secondary px-1.5 py-0.5 text-[11px] text-secondary"
                >
                  {t("deployments.picker.deployedCountRatio", {
                    defaultValue: "{{deployed}}/{{total}} deployed",
                    deployed: deployedCount,
                    total: skills.length,
                  })}
                </span>
              )}
              {!target.enabled && (
                <span className="rounded-full bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                  {t("workspaceInstances.badgePaused", { defaultValue: "Paused" })}
                </span>
              )}
            </div>
            <p
              className="truncate font-mono text-[11px] text-muted"
              title={target.skills_dir}
            >
              {compactHomePath(target.skills_dir)}
            </p>
          </div>
        </div>
        {selected && <CheckCircle2 className="h-4 w-4 shrink-0 text-accent" />}
      </button>
    );
  };

  const canSubmit =
    !loading && !loadError && Boolean(activeLoadedTarget) && !busy && skills.length > 0;

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-4 backdrop-blur-sm"
    >
      <div className="app-panel flex max-h-[85vh] w-full max-w-lg flex-col overflow-hidden border border-border bg-bg-secondary shadow-xl">
        <div className="flex items-center justify-between gap-2 border-b border-border-subtle px-5 py-3.5">
          <div>
            <h2
              id={titleId}
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <Layers className="h-4 w-4 text-accent" />
              {mode === "deploy"
                ? t("deployments.picker.batchTitle", {
                    defaultValue: "Deploy {{count}} Skill(s) to Target",
                    count: skills.length,
                  })
                : t("deployments.picker.batchUndeployTitle", {
                    defaultValue: "Undeploy {{count}} Skill(s) from Target",
                    count: skills.length,
                  })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {mode === "deploy"
                ? t("deployments.picker.batchSubtitle", {
                    defaultValue:
                      "Deploy selected library skills to Shared (~/.agents/skills) or a discovered agent instance.",
                  })
                : t("deployments.picker.batchUndeploySubtitle", {
                    defaultValue:
                      "Remove selected skills from one Shared or agent instance target while preserving copy-edit and foreign-ownership guards.",
                  })}
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            disabled={working || enablingShared}
            aria-label={t("common.close")}
            className="rounded-md p-1.5 text-muted hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="border-b border-border-subtle bg-surface px-5 py-2.5">
          <div
            role="tablist"
            aria-label={t("deployments.picker.modeTabsLabel", { defaultValue: "Batch target action" })}
            className="app-segmented inline-flex"
          >
            <button
              type="button"
              role="tab"
              data-testid="batch-mode-deploy"
              aria-selected={mode === "deploy"}
              disabled={busy}
              onClick={() => handleModeChange("deploy")}
              className={cn(
                "app-segmented-button px-3 py-1 text-[12px]",
                mode === "deploy" && "app-segmented-button-active"
              )}
            >
              {t("deployments.picker.deploy", { defaultValue: "Deploy" })}
            </button>
            <button
              type="button"
              role="tab"
              data-testid="batch-mode-undeploy"
              aria-selected={mode === "undeploy"}
              disabled={busy}
              onClick={() => handleModeChange("undeploy")}
              className={cn(
                "app-segmented-button px-3 py-1 text-[12px]",
                mode === "undeploy" && "app-segmented-button-active"
              )}
            >
              {t("deployments.picker.undeploy", { defaultValue: "Undeploy" })}
            </button>
          </div>
        </div>

        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto px-5 py-4">
          {loading ? (
            <div className="flex items-center gap-2 py-6 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : loadError ? (
            <div
              role="alert"
              data-testid="batch-targets-load-error"
              className="flex items-center justify-between gap-3 rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]"
            >
              <div className="flex min-w-0 items-start gap-2">
                <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-red-500" />
                <span className="break-words text-primary">{loadError}</span>
              </div>
              <button
                type="button"
                onClick={() => loadTargets(modeRef.current)}
                className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover"
              >
                <RefreshCw className="h-3 w-3" />
                {t("common.retry", { defaultValue: "Retry" })}
              </button>
            </div>
          ) : (
            <>
              <div className="space-y-1.5">
                <p className="text-[12px] font-medium text-muted">
                  {t("deployments.scope.shared", { defaultValue: "Shared (~/.agents/skills)" })}
                </p>
                {sharedTarget ? (
                  renderTargetOption(sharedTarget)
                ) : mode === "deploy" ? (
                  <button
                    type="button"
                    disabled={enablingShared || working}
                    onClick={() => void handleEnableShared()}
                    className="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-border bg-surface px-3 py-2.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    {enablingShared ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Plus className="h-3.5 w-3.5" />
                    )}
                    {t("deployments.picker.enableShared", {
                      defaultValue: "Enable Shared (~/.agents/skills) Target",
                    })}
                  </button>
                ) : (
                  <p className="rounded-lg border border-border-subtle bg-surface px-3 py-2 text-[12px] text-muted">
                    {t("deployments.picker.sharedNotEnabled", {
                      defaultValue: "Shared (~/.agents/skills) target is not enabled.",
                    })}
                  </p>
                )}
              </div>

              {instanceTargets.length > 0 && (
                <div className="space-y-1.5">
                  <p className="text-[12px] font-medium text-muted">
                    {t("deployments.scope.instance", { defaultValue: "Profiles" })}
                  </p>
                  <div className="space-y-1.5">
                    {instanceTargets.map(renderTargetOption)}
                  </div>
                </div>
              )}

              {activePreflightError && (
                <div
                  role="alert"
                  data-testid="batch-preflight-error"
                  className="rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]"
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="flex min-w-0 items-start gap-2">
                      <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-red-500" />
                      <div className="min-w-0">
                        <p className="font-semibold text-primary">
                          {t("deployments.picker.batchPreflightErrorTitle", {
                            defaultValue: "Preflight check failed for {{target}}",
                            target: activePreflightError.targetLabel,
                          })}
                        </p>
                        <p className="mt-0.5 break-words text-secondary">
                          {activePreflightError.message}
                        </p>
                      </div>
                    </div>
                  </div>
                  <div className="mt-2 flex flex-wrap items-center gap-2 pl-5">
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => void handleDeployPreflightAndSubmit(false)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      <RefreshCw className="h-3 w-3" />
                      {t("common.retry", { defaultValue: "Retry" })}
                    </button>
                  </div>
                </div>
              )}

              {activePreflightFailure && (
                <div
                  role="alert"
                  data-testid="batch-preflight-failure"
                  className="space-y-2 rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]"
                >
                  <p className="flex items-center gap-1.5 font-semibold text-primary">
                    <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-red-500" />
                    {t("deployments.picker.batchPreflightFailuresTitle", {
                      defaultValue:
                        "{{count}} skill(s) failed preflight for {{target}}; no skills were written",
                      count: activePreflightFailure.failed.length,
                      target: activePreflightFailure.targetLabel,
                    })}
                  </p>
                  {activePreflightFailure.failed.length > 0 && (
                    <ul className="space-y-1 pl-5 text-secondary">
                      {activePreflightFailure.failed.map((failure) => (
                        <li key={failure.skill_id} className="break-words">
                          <span className="font-mono">
                            {skillNamesById.get(failure.skill_id) ?? failure.skill_id}
                          </span>
                          : {failure.message}
                        </li>
                      ))}
                    </ul>
                  )}
                  {activePreflightFailure.warnings.length > 0 && (
                    <div
                      data-testid="batch-preflight-failure-warnings"
                      className="rounded-md border border-amber-500/30 bg-amber-500/10 px-2.5 py-1.5 text-[11px] text-amber-800 dark:text-amber-200"
                    >
                      <p className="font-medium">
                        {t("deployments.picker.batchPreflightSubsetWarnings", {
                          defaultValue:
                            "{{count}} name collision warning(s) also detected in the valid subset:",
                          count: activePreflightFailure.warnings.length,
                        })}
                      </p>
                      <ul className="mt-1 space-y-0.5">
                        {activePreflightFailure.warnings.map((w, idx) => (
                          <li
                            key={`${w.candidate_skill_id}-${w.colliding_relative_path}-${idx}`}
                            className="break-words"
                          >
                            {w.message}
                          </li>
                        ))}
                      </ul>
                    </div>
                  )}
                  <div className="flex flex-wrap items-center gap-2 pt-0.5">
                    {activePreflightFailure.validSkillIds.length > 0 && (
                      <button
                        type="button"
                        disabled={busy}
                        data-testid="batch-preflight-deploy-subset-btn"
                        onClick={() =>
                          void handleDeployPreflightAndSubmit(
                            true,
                            activePreflightFailure.validSkillIds
                          )
                        }
                        className="app-toolbar-button app-toolbar-button-primary px-2.5 py-1 text-[12px]"
                      >
                        {t("deployments.picker.deployValidSubset", {
                          defaultValue: "Deploy Valid Subset ({{count}})",
                          count: activePreflightFailure.validSkillIds.length,
                        })}
                      </button>
                    )}
                    <button
                      type="button"
                      disabled={busy}
                      data-testid="batch-preflight-retry-btn"
                      onClick={() => void handleDeployPreflightAndSubmit(false)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      <RefreshCw className="h-3 w-3" />
                      {t("common.retry", { defaultValue: "Retry" })}
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      data-testid="batch-preflight-cancel-btn"
                      onClick={() => setPreflightFailure(null)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
                    >
                      {t("common.cancel", { defaultValue: "Cancel" })}
                    </button>
                  </div>
                </div>
              )}

              {activePreflightPreview && (
                <IdentityCollisionBanner
                  warnings={activePreflightPreview.warnings}
                  targetLabel={activePreflightPreview.targetLabel}
                  busy={busy}
                  onProceedAnyway={() => void handleDeployPreflightAndSubmit(true)}
                  onDismiss={() => setPreflightPreview(null)}
                />
              )}

              {!activePreflightPreview && !dismissedWarnings && outcomeWarnings.length > 0 && (
                <IdentityCollisionBanner
                  warnings={outcomeWarnings}
                  targetLabel={activeDeployOutcome?.targetLabel}
                  onDismiss={() => setDismissedWarnings(true)}
                />
              )}

              {activeDeployOutcome && activeDeployOutcome.result.failed.length > 0 && (
                <div className="rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]">
                  <p className="flex items-center gap-1.5 font-semibold text-primary">
                    <AlertTriangle className="h-3.5 w-3.5 text-red-500" />
                    {t("deployments.picker.batchFailuresTitle", {
                      defaultValue: "{{count}} skill(s) could not be deployed",
                      count: activeDeployOutcome.result.failed.length,
                    })}
                  </p>
                  <ul className="mt-1 space-y-1 text-secondary">
                    {activeDeployOutcome.result.failed.map((failure) => (
                      <li key={failure.skill_id} className="break-words">
                        <span className="font-mono">
                          {skillNamesById.get(failure.skill_id) ?? failure.skill_id}
                        </span>
                        : {failure.message}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              {activeUndeployOutcome && (
                <div
                  data-testid="batch-undeploy-outcome"
                  className="space-y-2 rounded-lg border border-border-subtle bg-surface px-3 py-2.5 text-[12px]"
                >
                  <p className="font-semibold text-primary">
                    {t("deployments.picker.batchUndeploySummary", {
                      defaultValue:
                        "Undeploy summary for {{target}}: {{removed}} removed, {{skipped}} not deployed, {{failed}} protected/failed",
                      target: activeUndeployOutcome.targetLabel,
                      removed: activeUndeployOutcome.result.undeployed.length,
                      skipped: activeUndeployOutcome.result.skipped.length,
                      failed: activeUndeployOutcome.result.failed.length,
                    })}
                  </p>

                  {activeUndeployOutcome.result.undeployed.length > 0 && (
                    <ul className="space-y-0.5 text-emerald-700 dark:text-emerald-300">
                      {activeUndeployOutcome.result.undeployed.map((item) => (
                        <li key={item.skill_id}>
                          <span className="font-mono">
                            {item.skill_name ||
                              skillNamesById.get(item.skill_id) ||
                              item.skill_id}
                          </span>
                          {" · "}
                          {t("deployments.picker.outcomeRemoved", { defaultValue: "Removed" })}
                        </li>
                      ))}
                    </ul>
                  )}

                  {activeUndeployOutcome.result.skipped.length > 0 && (
                    <ul className="space-y-0.5 text-muted">
                      {activeUndeployOutcome.result.skipped.map((item) => (
                        <li key={item.skill_id}>
                          <span className="font-mono">
                            {skillNamesById.get(item.skill_id) ?? item.skill_id}
                          </span>
                          {" · "}
                          {t("deployments.picker.outcomeNotDeployed", {
                            defaultValue: "Not deployed to this target",
                          })}
                        </li>
                      ))}
                    </ul>
                  )}

                  {activeUndeployOutcome.result.failed.length > 0 && (
                    <ul className="space-y-0.5 text-red-700 dark:text-red-300">
                      {activeUndeployOutcome.result.failed.map((failure) => (
                        <li key={failure.skill_id} className="break-words">
                          <span className="font-mono">
                            {skillNamesById.get(failure.skill_id) ?? failure.skill_id}
                          </span>
                          : {failure.message}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
            </>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-border-subtle px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            disabled={busy}
            className="app-toolbar-button app-toolbar-button-secondary px-3 text-[12px]"
          >
            {t("common.close")}
          </button>
          {mode === "deploy" ? (
            <button
              type="button"
              data-testid="batch-target-submit-btn"
              onClick={() => void handleDeployPreflightAndSubmit(false)}
              disabled={!canSubmit}
              className="app-toolbar-button app-toolbar-button-primary px-3 text-[12px]"
            >
              {working && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              {t("deployments.picker.deploySelected", {
                defaultValue: "Deploy ({{count}})",
                count: skills.length,
              })}
            </button>
          ) : (
            <button
              type="button"
              data-testid="batch-target-submit-btn"
              onClick={() => void handleBatchUndeploy()}
              disabled={!canSubmit}
              className="app-toolbar-button inline-flex items-center gap-1.5 rounded-lg border border-red-500/35 bg-red-500/15 px-3 text-[12px] font-medium text-red-700 transition-colors hover:bg-red-500/25 disabled:cursor-not-allowed disabled:opacity-50 dark:text-red-300"
            >
              {working ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Trash2 className="h-3.5 w-3.5" />
              )}
              {t("deployments.picker.undeploySelected", {
                defaultValue: "Undeploy ({{count}})",
                count: skills.length,
              })}
            </button>
          )}
        </div>
      </div>
    </div>,
    document.body
  );
}
