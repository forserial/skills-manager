import { useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  ExternalLink,
  Fingerprint,
  Link2,
  Link2Off,
  Loader2,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  Trash2,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { getErrorMessage } from "../../lib/error";
import type {
  BrokenLinkIntegrityItem,
  DeploymentIntegrityItem,
  DeploymentIntegrityReport,
} from "../../lib/healthApi";
import {
  deploySkillToTarget,
  forgetDeploymentDbOnly,
  formatOwnerHintLabel,
  reconcileGlobalDeploymentPointers,
  relinkTrackedDeployment,
  removeBrokenLinkEntry,
} from "../../lib/targetSyncApi";
import { notifySyncInboxChanged } from "../sync-inbox/inboxEvents";
import { compactHomePath } from "../../utils";
import { BUTTON_CLASS } from "./format";

interface DeploymentIntegrityCardProps {
  integrity: DeploymentIntegrityReport;
  locked: boolean;
  onActing: (acting: boolean) => void;
  onChanged: () => Promise<void>;
  onOpenSkill: (skillId: string) => void;
}

/** Health panel card surfacing read-only deployment pointer integrity
 *  (`foreign_replaced`, `missing_deployments`, `broken_links`), Hindsight copy
 *  divergence, and library frontmatter identity collisions (`B-11`). */
export function DeploymentIntegrityCard({
  integrity,
  locked,
  onActing,
  onChanged,
  onOpenSkill,
}: DeploymentIntegrityCardProps) {
  const { t } = useTranslation();
  const [busyKey, setBusyKey] = useState<string | null>(null);

  const foreignReplaced = integrity.foreign_replaced ?? [];
  const missingDeployments = integrity.missing_deployments ?? [];
  const brokenLinks = integrity.broken_links ?? [];
  const collisionGroups = integrity.identity_report?.duplicate_frontmatter_groups ?? [];
  const slugMismatches = integrity.identity_report?.slug_name_mismatches ?? [];
  const inspectionWarnings = integrity.inspection_warnings ?? [];

  const totalFindings =
    foreignReplaced.length +
    missingDeployments.length +
    brokenLinks.length +
    collisionGroups.length +
    slugMismatches.length +
    (integrity.hindsight_diverged_count ?? 0);

  const runAction = async (
    key: string,
    fn: () => Promise<void>,
    options?: { refreshOnError?: boolean; errorToastKind?: "error" | "warning" }
  ) => {
    setBusyKey(key);
    onActing(true);
    try {
      await fn();
      await onChanged();
    } catch (error) {
      const message = getErrorMessage(error, t("common.error"));
      if (options?.errorToastKind === "warning") {
        toast.warning(message);
      } else {
        toast.error(message);
      }
      if (options?.refreshOnError) {
        try {
          await onChanged();
        } catch {
          // Keep the primary action error visible if refresh also fails.
        }
      }
    } finally {
      setBusyKey(null);
      onActing(false);
    }
  };

  const handleReconcilePointers = () =>
    runAction("reconcile", async () => {
      const report = await reconcileGlobalDeploymentPointers({ dryRun: false });
      const skipped = report.skipped_targets ?? [];
      const warnings = report.unverified_warnings ?? [];

      if (skipped.length > 0 || warnings.length > 0) {
        const skippedSummary = skipped
          .map((entry) => `${entry.display_name} (${entry.reason})`)
          .join(", ");
        const detailParts = [
          skipped.length > 0
            ? t("health.deploymentIntegrity.reconciledSkippedDetail", {
                defaultValue: "Skipped {{count}} target(s): {{targets}}",
                count: skipped.length,
                targets: skippedSummary,
              })
            : null,
          warnings.length > 0 ? warnings.join("; ") : null,
        ].filter(Boolean);

        toast.warning(
          t("health.deploymentIntegrity.reconciledPartialToast", {
            defaultValue:
              "Reconciled {{checked}} deployment(s) with warnings ({{updated}} updated, {{foreign}} replaced externally, {{missing}} missing): {{details}}",
            checked: report.deployments_checked,
            updated: report.updated_count,
            foreign: report.foreign_replaced_count,
            missing: report.missing_count,
            details: detailParts.join(" · "),
          })
        );
        return;
      }

      toast.success(
        t("health.deploymentIntegrity.reconciledToast", {
          defaultValue:
            "Reconciled {{checked}} deployment(s): {{updated}} updated, {{foreign}} replaced externally, {{missing}} missing",
          checked: report.deployments_checked,
          updated: report.updated_count,
          foreign: report.foreign_replaced_count,
          missing: report.missing_count,
        })
      );
    });

  const handleForgetForeign = (item: DeploymentIntegrityItem) =>
    runAction(`forget:${item.deployment_id}`, async () => {
      await forgetDeploymentDbOnly(item.deployment_id, true);
      toast.success(
        t("health.deploymentIntegrity.forgottenToast", {
          defaultValue: "Forgot DB record for {{skill}} on {{target}} (disk untouched)",
          skill: item.skill_name,
          target: item.target_label,
        })
      );
    });

  const handleRelinkForeign = (item: DeploymentIntegrityItem) => {
    if (item.can_relink !== true) return Promise.resolve();
    return runAction(
      `relink:${item.deployment_id}`,
      async () => {
        const outcome = await relinkTrackedDeployment({
          deploymentId: item.deployment_id,
          expectedLinkTarget: item.actual_link_target ?? null,
          expectBrokenLink: false,
        });
        toast.success(
          t("health.deploymentIntegrity.relinkedToast", {
            defaultValue: "Re-linked {{skill}} on {{target}} to library",
            skill: item.skill_name,
            target: item.target_label,
          })
        );
        if ((outcome.identity_warnings?.length ?? 0) > 0) {
          toast.warning(
            t("deployments.picker.collisionHeading", {
              defaultValue: "Frontmatter name collision warning ({{count}})",
              count: outcome.identity_warnings!.length,
            })
          );
        }
      },
      { refreshOnError: true, errorToastKind: "warning" }
    );
  };

  const handleRelinkBroken = (item: BrokenLinkIntegrityItem) => {
    if (item.can_relink !== true || !item.deployment_id) return Promise.resolve();
    const deploymentId = item.deployment_id;
    return runAction(
      `relink-broken:${deploymentId}`,
      async () => {
        const outcome = await relinkTrackedDeployment({
          deploymentId,
          expectedLinkTarget: item.link_target ?? null,
          expectBrokenLink: true,
        });
        toast.success(
          t("health.deploymentIntegrity.relinkedToast", {
            defaultValue: "Re-linked {{skill}} on {{target}} to library",
            skill: item.skill_name || item.relative_path,
            target: item.target_label,
          })
        );
        if ((outcome.identity_warnings?.length ?? 0) > 0) {
          toast.warning(
            t("deployments.picker.collisionHeading", {
              defaultValue: "Frontmatter name collision warning ({{count}})",
              count: outcome.identity_warnings!.length,
            })
          );
        }
      },
      { refreshOnError: true, errorToastKind: "warning" }
    );
  };

  const handleRemoveBrokenEntry = (item: BrokenLinkIntegrityItem) => {
    if (!item.entry_id || item.can_remove === false) return Promise.resolve();
    const entryId = item.entry_id;
    return runAction(
      `broken:${entryId}`,
      async () => {
        await removeBrokenLinkEntry(entryId, { dryRun: false });
        notifySyncInboxChanged();
        toast.success(
          t("health.deploymentIntegrity.removedBrokenToast", {
            defaultValue: "Removed broken link {{path}}",
            path: item.relative_path,
          })
        );
      },
      { refreshOnError: true }
    );
  };

  const handleForgetBrokenDeployment = (item: BrokenLinkIntegrityItem) => {
    if (!item.deployment_id) return Promise.resolve();
    const deploymentId = item.deployment_id;
    return runAction(`broken-dep:${deploymentId}`, async () => {
      await forgetDeploymentDbOnly(deploymentId, true);
      toast.success(
        t("health.deploymentIntegrity.forgottenToast", {
          defaultValue: "Forgot DB record for {{skill}} on {{target}} (disk untouched)",
          skill: item.skill_name || item.relative_path,
          target: item.target_label,
        })
      );
    });
  };

  const handleRedeployMissing = (item: DeploymentIntegrityItem) =>
    runAction(`redeploy:${item.deployment_id}`, async () => {
      const outcome = await deploySkillToTarget(item.skill_id, item.target_id);
      toast.success(
        t("health.deploymentIntegrity.redeployedToast", {
          defaultValue: "Re-deployed {{skill}} to {{target}}",
          skill: item.skill_name,
          target: item.target_label,
        })
      );
      if ((outcome.identity_warnings?.length ?? 0) > 0) {
        toast.warning(
          t("deployments.picker.collisionHeading", {
            defaultValue: "Frontmatter name collision warning ({{count}})",
            count: outcome.identity_warnings!.length,
          })
        );
      }
    });

  const handleRemoveMissingRecord = (item: DeploymentIntegrityItem) =>
    runAction(
      `remove-missing:${item.deployment_id}`,
      async () => {
        await forgetDeploymentDbOnly(item.deployment_id, false, {
          requireMissingOnDisk: true,
        });
        toast.success(
          t("health.deploymentIntegrity.removedMissingToast", {
            defaultValue: "Removed missing deployment record for {{skill}} on {{target}}",
            skill: item.skill_name,
            target: item.target_label,
          })
        );
      },
      { refreshOnError: true, errorToastKind: "warning" }
    );

  const isDisabled = locked || busyKey !== null;

  return (
    <section
      data-testid="health-deployment-integrity-card"
      className="app-panel space-y-3 border border-border p-4"
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="flex items-start gap-2.5">
          {totalFindings > 0 || integrity.inspection_incomplete ? (
            <ShieldAlert className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
          ) : (
            <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
          )}
          <div>
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="text-[14px] font-semibold text-primary">
                {t("health.deploymentIntegrity.title", {
                  defaultValue: "Deployment Integrity & Identity",
                })}
              </h2>
              {totalFindings === 0 && !integrity.inspection_incomplete && (
                <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                  {t("health.deploymentIntegrity.cleanBadge", { defaultValue: "Verified" })}
                </span>
              )}
            </div>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("health.deploymentIntegrity.subtitle", {
                defaultValue:
                  "Pointer checks for external replacements, dangling links, missing target slots, and duplicate frontmatter names.",
              })}
            </p>
          </div>
        </div>

        <button
          type="button"
          data-testid="health-reconcile-pointers-btn"
          disabled={isDisabled}
          onClick={() => void handleReconcilePointers()}
          className={BUTTON_CLASS}
        >
          {busyKey === "reconcile" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <RefreshCw className="h-3.5 w-3.5" />
          )}
          {t("health.deploymentIntegrity.reconcilePointers", {
            defaultValue: "Reconcile Pointers",
          })}
        </button>
      </div>

      {integrity.inspection_incomplete && (
        <div
          data-testid="integrity-incomplete-banner"
          className="rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-[12px]"
        >
          <p className="flex items-center gap-1.5 font-medium text-primary">
            <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
            {t("health.deploymentIntegrity.incompleteTitle", {
              defaultValue: "Some targets could not be inspected",
            })}
          </p>
          {inspectionWarnings.length > 0 && (
            <ul className="mt-1 space-y-0.5 text-secondary">
              {inspectionWarnings.map((warning, idx) => (
                <li key={idx} className="break-words font-mono text-[11px]">
                  {warning}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {(integrity.hindsight_diverged_count ?? 0) > 0 && (
        <div
          data-testid="integrity-hindsight-diverged"
          className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[12px] text-secondary"
        >
          {t("health.deploymentIntegrity.hindsightDiverged", {
            defaultValue:
              "{{count}} Hindsight skill copy(ies) differ from ~/.agents/skills. Inspect Effective Load or Sync Inbox to compare copies.",
            count: integrity.hindsight_diverged_count,
          })}
        </div>
      )}

      {foreignReplaced.length > 0 && (
        <div data-testid="integrity-foreign-section" className="space-y-2">
          <h3 className="text-[12px] font-semibold text-secondary">
            {t("health.deploymentIntegrity.foreignTitle", {
              defaultValue: "Externally Replaced Deployments ({{count}})",
              count: foreignReplaced.length,
            })}
          </h3>
          <div className="space-y-2">
            {foreignReplaced.map((item) => {
              const ownerLabel = formatOwnerHintLabel(item.owner_hint, t);
              const busyForget = busyKey === `forget:${item.deployment_id}`;
              const busyRelink = busyKey === `relink:${item.deployment_id}`;
              const canRelink = item.can_relink === true;
              const showRelinkBlocked =
                !canRelink &&
                (item.can_relink === false || Boolean(item.relink_blocked_reason?.trim()));
              const relinkBlockedText =
                item.relink_blocked_reason?.trim() ||
                t("health.deploymentIntegrity.relinkBlockedFallback", {
                  defaultValue:
                    "Re-link is unavailable because this slot is occupied by a real folder or protected entry. Move it aside manually on disk, or use Forget Record (DB-only).",
                });
              return (
                <div
                  key={item.deployment_id}
                  data-testid={`integrity-foreign-${item.deployment_id}`}
                  className="flex flex-wrap items-start justify-between gap-2 rounded-lg border border-amber-500/30 bg-bg-secondary px-3 py-2.5 text-[12px]"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-semibold text-primary">{item.skill_name}</span>
                      <span className="text-muted">·</span>
                      <span className="text-secondary">{item.target_label}</span>
                      {ownerLabel && (
                        <span
                          data-testid="integrity-owner-hint"
                          className="rounded-full border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300"
                        >
                          {ownerLabel}
                        </span>
                      )}
                    </div>
                    <p
                      className="truncate font-mono text-[11px] text-muted"
                      title={item.target_path}
                    >
                      {compactHomePath(item.target_path)}
                    </p>
                    {item.actual_link_target && (
                      <p
                        className="truncate font-mono text-[11px] text-secondary"
                        title={item.actual_link_target}
                      >
                        {t("health.deploymentIntegrity.pointsTo", {
                          defaultValue: "Points to: {{target}}",
                          target: compactHomePath(item.actual_link_target),
                        })}
                      </p>
                    )}
                    {showRelinkBlocked && (
                      <p
                        data-testid="integrity-relink-blocked-reason"
                        className="text-[11px] text-amber-700 dark:text-amber-300"
                      >
                        {relinkBlockedText}
                      </p>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    {canRelink && (
                      <button
                        type="button"
                        data-testid={`relink-foreign-${item.deployment_id}`}
                        disabled={isDisabled}
                        onClick={() => void handleRelinkForeign(item)}
                        className="inline-flex items-center gap-1 rounded-lg border border-accent-border bg-accent-dark px-2.5 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                      >
                        {busyRelink ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Link2 className="h-3.5 w-3.5" />
                        )}
                        {t("health.deploymentIntegrity.relinkToLibrary", {
                          defaultValue: "Re-link to Library",
                        })}
                      </button>
                    )}
                    <button
                      type="button"
                      disabled={isDisabled}
                      onClick={() => void handleForgetForeign(item)}
                      className="inline-flex items-center gap-1 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-[12px] font-medium text-amber-700 transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-300"
                    >
                      {busyForget ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <Trash2 className="h-3.5 w-3.5" />
                      )}
                      {t("health.deploymentIntegrity.forgetRecord", {
                        defaultValue: "Forget Record (DB-only)",
                      })}
                    </button>
                    <button
                      type="button"
                      onClick={() => onOpenSkill(item.skill_id)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover"
                    >
                      <ExternalLink className="h-3 w-3" />
                      {t("health.deploymentIntegrity.inspectSkill", {
                        defaultValue: "Inspect",
                      })}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {brokenLinks.length > 0 && (
        <div data-testid="integrity-broken-section" className="space-y-2">
          <h3 className="text-[12px] font-semibold text-secondary">
            {t("health.deploymentIntegrity.brokenLinksTitle", {
              defaultValue: "Broken Links ({{count}})",
              count: brokenLinks.length,
            })}
          </h3>
          <div className="space-y-2">
            {brokenLinks.map((item, idx) => {
              const rowKey = item.entry_id || item.deployment_id || `${item.target_id}:${idx}`;
              const isTracked = item.source_kind === "tracked_deployment";
              const busyRemove = Boolean(item.entry_id) && busyKey === `broken:${item.entry_id}`;
              const busyForget =
                Boolean(item.deployment_id) && busyKey === `broken-dep:${item.deployment_id}`;
              const busyRelink =
                Boolean(item.deployment_id) && busyKey === `relink-broken:${item.deployment_id}`;

              const canRelinkTracked =
                isTracked && item.can_relink === true && Boolean(item.deployment_id);
              const canRemoveEntry = isTracked
                ? item.can_remove === true && Boolean(item.entry_id)
                : Boolean(item.entry_id) && item.can_remove !== false;
              const showBlockedReason = isTracked
                ? !canRelinkTracked &&
                  !canRemoveEntry &&
                  (item.can_relink === false ||
                    item.can_remove === false ||
                    Boolean(item.blocked_reason?.trim()))
                : item.can_remove === false || Boolean(item.blocked_reason?.trim());
              const blockedText =
                item.blocked_reason?.trim() ||
                t("health.deploymentIntegrity.brokenLinkBlockedFallback", {
                  defaultValue: "Protected broken link cannot be removed or re-linked automatically.",
                });

              return (
                <div
                  key={rowKey}
                  data-testid={`integrity-broken-${rowKey}`}
                  className="flex flex-wrap items-start justify-between gap-2 rounded-lg border border-red-500/30 bg-bg-secondary px-3 py-2.5 text-[12px]"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Link2Off className="h-3.5 w-3.5 shrink-0 text-red-500" />
                      <span className="font-semibold text-primary">
                        {item.skill_name || item.relative_path}
                      </span>
                      <span className="text-muted">·</span>
                      <span className="text-secondary">{item.target_label}</span>
                      <span
                        data-testid="broken-link-source-kind"
                        className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] font-medium text-muted"
                      >
                        {isTracked
                          ? t("health.deploymentIntegrity.trackedDeploymentBadge", {
                              defaultValue: "Tracked Deployment",
                            })
                          : t("health.deploymentIntegrity.unmanagedEntryBadge", {
                              defaultValue: "Unmanaged Entry",
                            })}
                      </span>
                    </div>
                    <p className="truncate font-mono text-[11px] text-muted" title={item.path}>
                      {compactHomePath(item.path)}
                    </p>
                    {item.link_target && (
                      <p
                        className="truncate font-mono text-[11px] text-red-600 dark:text-red-400"
                        title={item.link_target}
                      >
                        {t("health.deploymentIntegrity.danglingTarget", {
                          defaultValue: "Dangling target: {{target}}",
                          target: compactHomePath(item.link_target),
                        })}
                      </p>
                    )}
                    {showBlockedReason && (
                      <p
                        data-testid="broken-link-blocked-reason"
                        className="text-[11px] text-amber-700 dark:text-amber-300"
                      >
                        {blockedText}
                      </p>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    {canRelinkTracked && (
                      <button
                        type="button"
                        data-testid={`relink-broken-${item.deployment_id}`}
                        disabled={isDisabled}
                        onClick={() => void handleRelinkBroken(item)}
                        className="inline-flex items-center gap-1 rounded-lg border border-accent-border bg-accent-dark px-2.5 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                      >
                        {busyRelink ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Link2 className="h-3.5 w-3.5" />
                        )}
                        {t("health.deploymentIntegrity.relinkToLibrary", {
                          defaultValue: "Re-link to Library",
                        })}
                      </button>
                    )}
                    {canRemoveEntry && (
                      <button
                        type="button"
                        data-testid={`remove-broken-${item.entry_id}`}
                        disabled={isDisabled}
                        onClick={() => void handleRemoveBrokenEntry(item)}
                        className="inline-flex items-center gap-1 rounded-lg border border-red-500/35 bg-red-500/10 px-2.5 py-1.5 text-[12px] font-medium text-red-700 transition-colors hover:bg-red-500/20 disabled:opacity-50 dark:text-red-300"
                      >
                        {busyRemove ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Trash2 className="h-3.5 w-3.5" />
                        )}
                        {t("health.deploymentIntegrity.removeBrokenLink", {
                          defaultValue: "Remove Broken Link",
                        })}
                      </button>
                    )}
                    {isTracked && item.deployment_id && (
                      <button
                        type="button"
                        disabled={isDisabled}
                        onClick={() => void handleForgetBrokenDeployment(item)}
                        className="inline-flex items-center gap-1 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2.5 py-1.5 text-[12px] font-medium text-amber-700 transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-300"
                      >
                        {busyForget ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Trash2 className="h-3.5 w-3.5" />
                        )}
                        {t("health.deploymentIntegrity.forgetRecord", {
                          defaultValue: "Forget Record (DB-only)",
                        })}
                      </button>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {missingDeployments.length > 0 && (
        <div data-testid="integrity-missing-section" className="space-y-2">
          <h3 className="text-[12px] font-semibold text-secondary">
            {t("health.deploymentIntegrity.missingTitle", {
              defaultValue: "Missing Deployments ({{count}})",
              count: missingDeployments.length,
            })}
          </h3>
          <div className="space-y-2">
            {missingDeployments.map((item) => {
              const busyRedeploy = busyKey === `redeploy:${item.deployment_id}`;
              const busyRemove = busyKey === `remove-missing:${item.deployment_id}`;
              return (
                <div
                  key={item.deployment_id}
                  data-testid={`integrity-missing-${item.deployment_id}`}
                  className="flex flex-wrap items-start justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2.5 text-[12px]"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-semibold text-primary">{item.skill_name}</span>
                      <span className="text-muted">·</span>
                      <span className="text-secondary">{item.target_label}</span>
                    </div>
                    <p
                      className="truncate font-mono text-[11px] text-muted"
                      title={item.target_path}
                    >
                      {compactHomePath(item.target_path)}
                    </p>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    <button
                      type="button"
                      disabled={isDisabled}
                      onClick={() => void handleRedeployMissing(item)}
                      className="inline-flex items-center gap-1 rounded-lg border border-accent-border bg-accent-dark px-2.5 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                    >
                      {busyRedeploy ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <RotateCcw className="h-3.5 w-3.5" />
                      )}
                      {t("health.deploymentIntegrity.redeploy", {
                        defaultValue: "Re-deploy",
                      })}
                    </button>
                    <button
                      type="button"
                      disabled={isDisabled}
                      onClick={() => void handleRemoveMissingRecord(item)}
                      className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      {busyRemove ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <Trash2 className="h-3.5 w-3.5" />
                      )}
                      {t("health.deploymentIntegrity.removeRecord", {
                        defaultValue: "Remove Record",
                      })}
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {(collisionGroups.length > 0 || slugMismatches.length > 0) && (
        <div data-testid="integrity-identity-section" className="space-y-2.5">
          <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-secondary">
            <Fingerprint className="h-3.5 w-3.5 text-muted" />
            {t("health.identity.title", {
              defaultValue: "Skill Identity Collisions & Slug Mismatches",
            })}
          </h3>

          {collisionGroups.length > 0 && (
            <div className="space-y-1.5">
              {collisionGroups.map((group) => (
                <div
                  key={group.normalized_key}
                  data-testid={`identity-collision-group-${group.normalized_key}`}
                  className="rounded-lg border border-amber-500/30 bg-bg-secondary px-3 py-2 text-[12px]"
                >
                  <p className="font-medium text-primary">
                    {t("health.identity.duplicateFrontmatter", {
                      defaultValue: "Duplicate frontmatter name: {{name}} ({{count}} skills)",
                      name: group.frontmatter_name,
                      count: group.members.length,
                    })}
                  </p>
                  <div className="mt-1.5 flex flex-wrap gap-1.5">
                    {group.members.map((member) => (
                      <button
                        key={member.skill_id}
                        type="button"
                        onClick={() => onOpenSkill(member.skill_id)}
                        className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-surface px-2.5 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover hover:text-primary"
                      >
                        <span className="font-mono">{member.folder_slug}</span>
                        <span className="text-muted">
                          ({member.active_deployment_count})
                        </span>
                        <ExternalLink className="h-3 w-3 text-muted" />
                      </button>
                    ))}
                  </div>
                </div>
              ))}
            </div>
          )}

          {slugMismatches.length > 0 && (
            <div className="space-y-1">
              <p className="text-[12px] text-muted">
                {t("health.identity.slugMismatchTitle", {
                  defaultValue: "Folder slug differs from frontmatter name ({{count}})",
                  count: slugMismatches.length,
                })}
              </p>
              <div className="flex flex-wrap gap-1.5">
                {slugMismatches.map((mismatch) => (
                  <button
                    key={mismatch.skill_id}
                    type="button"
                    data-testid={`identity-slug-mismatch-${mismatch.skill_id}`}
                    onClick={() => onOpenSkill(mismatch.skill_id)}
                    className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-bg-secondary px-2.5 py-0.5 text-[11px] text-secondary transition-colors hover:bg-surface-hover hover:text-primary"
                  >
                    <span className="font-mono font-medium">{mismatch.folder_slug}</span>
                    <span className="text-muted">→</span>
                    <span className="font-mono">{mismatch.frontmatter_name}</span>
                    <ExternalLink className="h-3 w-3 text-muted" />
                  </button>
                ))}
              </div>
            </div>
          )}
        </div>
      )}
    </section>
  );
}
