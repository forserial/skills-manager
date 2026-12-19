import { useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  CheckCircle2,
  FolderSync,
  Layers,
  Loader2,
  Plus,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn, compactHomePath } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import {
  batchDeployToTarget,
  ensureSharedUserAgentsTarget,
  isWslUncPath,
  listDeploymentTargets,
  SHARED_USER_AGENTS_TARGET_ID,
  type BatchTargetDeployOutcome,
  type DeploymentTargetRecord,
  type IdentityCollisionWarningDto,
} from "../../lib/targetSyncApi";
import type { ManagedSkill } from "../../lib/tauri";
import { AgentIcon } from "../AgentIcon";
import { IdentityCollisionBanner } from "./IdentityCollisionBanner";

interface BatchTargetDeployDialogProps {
  open: boolean;
  skills: ManagedSkill[];
  onClose: () => void;
  onDeployed: () => void;
}

export function BatchTargetDeployDialog({
  open,
  skills,
  onClose,
  onDeployed,
}: BatchTargetDeployDialogProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const [targets, setTargets] = useState<DeploymentTargetRecord[]>([]);
  const [loading, setLoading] = useState(false);
  const [enablingShared, setEnablingShared] = useState(false);
  const [selectedTargetId, setSelectedTargetId] = useState<string>("");
  const [deploying, setDeploying] = useState(false);
  const [outcome, setOutcome] = useState<BatchTargetDeployOutcome | null>(null);
  const [dismissedWarnings, setDismissedWarnings] = useState(false);
  const tRef = useRef(t);
  tRef.current = t;

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setLoading(true);
    setOutcome(null);
    setDismissedWarnings(false);
    listDeploymentTargets({ includeHidden: false })
      .then((all) => {
        if (cancelled) return;
        const deployable = all.filter(
          (target) => target.kind === "shared_dir" || target.kind === "agent_instance"
        );
        setTargets(deployable);
        setSelectedTargetId((prev) => {
          if (prev && deployable.some((item) => item.id === prev && item.enabled)) {
            return prev;
          }
          return deployable.find((item) => item.enabled)?.id ?? "";
        });
      })
      .catch((error) => {
        if (!cancelled) {
          toast.error(getErrorMessage(error, tRef.current("common.error")));
        }
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !deploying && !enablingShared) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, deploying, enablingShared, onClose]);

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

  const selectedTarget = useMemo(
    () => targets.find((target) => target.id === selectedTargetId) ?? null,
    [targets, selectedTargetId]
  );

  const outcomeWarnings = useMemo<IdentityCollisionWarningDto[]>(() => {
    if (!outcome) return [];
    return outcome.deployed.flatMap((item) => item.identity_warnings ?? []);
  }, [outcome]);

  if (!open) return null;

  const handleEnableShared = async () => {
    setEnablingShared(true);
    try {
      const created = await ensureSharedUserAgentsTarget();
      setTargets((prev) => {
        const without = prev.filter((item) => item.id !== created.id);
        return [created, ...without];
      });
      setSelectedTargetId(created.id);
      toast.success(
        t("deployments.picker.sharedEnabledToast", {
          defaultValue: "Enabled Shared (~/.agents/skills) target",
        })
      );
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setEnablingShared(false);
    }
  };

  const handleDeploy = async () => {
    if (!selectedTarget || skills.length === 0) return;
    setDeploying(true);
    setOutcome(null);
    setDismissedWarnings(false);
    try {
      const result = await batchDeployToTarget(
        skills.map((skill) => skill.id),
        selectedTarget.id
      );
      setOutcome(result);
      if (result.deployed.length > 0) {
        onDeployed();
      }
      if (result.failed.length > 0) {
        toast.warning(
          t("deployments.picker.batchDeployPartial", {
            defaultValue: "Deployed {{deployed}} skill(s) to {{target}}; {{failed}} failed",
            deployed: result.deployed.length,
            failed: result.failed.length,
            target: selectedTarget.display_name,
          })
        );
      } else {
        toast.success(
          t("deployments.picker.batchDeploySuccess", {
            defaultValue: "Deployed {{count}} skill(s) to {{target}}",
            count: result.deployed.length,
            target: selectedTarget.display_name,
          })
        );
      }
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setDeploying(false);
    }
  };

  const renderTargetOption = (target: DeploymentTargetRecord) => {
    const isWsl = isWslUncPath(target.skills_dir);
    const mode = isWsl ? "copy" : target.sync_mode_override || (target.kind === "agent_instance" ? "copy" : "symlink");
    const selected = selectedTargetId === target.id;
    return (
      <button
        key={target.id}
        type="button"
        disabled={!target.enabled || deploying}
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
              <span className="rounded-full border border-border-subtle bg-bg-secondary px-1.5 py-0.5 text-[11px] text-muted">
                {mode}
              </span>
              {isWsl && (
                <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-1.5 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300">
                  WSL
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
            <h2 id={titleId} className="flex items-center gap-2 text-[14px] font-semibold text-primary">
              <Layers className="h-4 w-4 text-accent" />
              {t("deployments.picker.batchTitle", {
                defaultValue: "Deploy {{count}} Skill(s) to Target",
                count: skills.length,
              })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("deployments.picker.batchSubtitle", {
                defaultValue:
                  "Deploy selected library skills to Shared (~/.agents/skills) or a discovered agent instance.",
              })}
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            disabled={deploying || enablingShared}
            aria-label={t("common.close")}
            className="rounded-md p-1.5 text-muted hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto px-5 py-4">
          {loading ? (
            <div className="flex items-center gap-2 py-6 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : (
            <>
              <div className="space-y-1.5">
                <p className="text-[12px] font-medium text-muted">
                  {t("deployments.scope.shared", { defaultValue: "Shared (~/.agents/skills)" })}
                </p>
                {sharedTarget ? (
                  renderTargetOption(sharedTarget)
                ) : (
                  <button
                    type="button"
                    disabled={enablingShared}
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

              {!dismissedWarnings && outcomeWarnings.length > 0 && (
                <IdentityCollisionBanner
                  warnings={outcomeWarnings}
                  targetLabel={selectedTarget?.display_name}
                  onDismiss={() => setDismissedWarnings(true)}
                />
              )}

              {outcome && outcome.failed.length > 0 && (
                <div className="rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-2.5 text-[12px]">
                  <p className="flex items-center gap-1.5 font-semibold text-primary">
                    <AlertTriangle className="h-3.5 w-3.5 text-red-500" />
                    {t("deployments.picker.batchFailuresTitle", {
                      defaultValue: "{{count}} skill(s) could not be deployed",
                      count: outcome.failed.length,
                    })}
                  </p>
                  <ul className="mt-1 space-y-1 text-secondary">
                    {outcome.failed.map((failure) => (
                      <li key={failure.skill_id} className="break-words">
                        <span className="font-mono">{failure.skill_id}</span>: {failure.message}
                      </li>
                    ))}
                  </ul>
                </div>
              )}
            </>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-border-subtle px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            disabled={deploying}
            className="app-toolbar-button app-toolbar-button-secondary px-3 text-[12px]"
          >
            {t("common.close")}
          </button>
          <button
            type="button"
            onClick={() => void handleDeploy()}
            disabled={!selectedTarget || !selectedTarget.enabled || deploying || skills.length === 0}
            className="app-toolbar-button app-toolbar-button-primary px-3 text-[12px]"
          >
            {deploying && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            {t("deployments.picker.deploySelected", {
              defaultValue: "Deploy ({{count}})",
              count: skills.length,
            })}
          </button>
        </div>
      </div>
    </div>,
    document.body
  );
}
