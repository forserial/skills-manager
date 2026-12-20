import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Gauge,
  Loader2,
  MinusCircle,
  PlusCircle,
  ShieldAlert,
  Trash2,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn, compactHomePath } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import { notifyPresetBindingsChanged } from "../../lib/presetStatus";
import {
  previewTargetPresetReconcile,
  reconcileTargetPresets,
  type SurfaceImpactPreviewItem,
  type TargetReconcileActionItem,
  type TargetReconcileImpactPreview,
  type TargetReconcileResult,
} from "../../lib/presetBindingsApi";

export interface ReconcileImpactModalProps {
  open: boolean;
  targetId: string;
  targetDisplayName?: string;
  initialPruneExtras?: boolean;
  onClose: () => void;
  onReconciled?: (result: TargetReconcileResult) => void | Promise<void>;
}

function formatTokenDelta(delta: number): string {
  if (delta > 0) return `+${delta.toLocaleString()}`;
  if (delta < 0) return delta.toLocaleString();
  return "0";
}

function SurfaceDeltaCard({ item }: { item: SurfaceImpactPreviewItem }) {
  const { t } = useTranslation();
  const { delta } = item;
  const tokenTone =
    delta.token_delta > 0
      ? "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300"
      : delta.token_delta < 0
        ? "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
        : "border-border-subtle bg-bg-secondary text-muted";

  const hasChanges =
    delta.newly_active.length > 0 ||
    delta.newly_shadowed.length > 0 ||
    delta.newly_unshadowed.length > 0 ||
    delta.new_duplicates.length > 0 ||
    delta.new_name_collisions.length > 0;

  return (
    <div
      data-testid={`surface-impact-${item.surface_id}`}
      className="rounded-lg border border-border-subtle bg-bg-secondary p-3 space-y-2"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5 min-w-0">
          <Gauge className="h-3.5 w-3.5 shrink-0 text-accent" />
          <span className="truncate text-[13px] font-semibold text-primary">
            {item.display_name}
          </span>
        </div>
        <div className="flex items-center gap-2">
          <span className="font-mono text-[11px] text-muted tabular-nums">
            {delta.before_tokens.toLocaleString()} → {delta.after_tokens.toLocaleString()}
          </span>
          <span
            className={cn(
              "rounded-full border px-2 py-0.5 font-mono text-[11px] font-semibold tabular-nums",
              tokenTone
            )}
          >
            {t("presetBindings.impactModal.tokenDelta", {
              defaultValue: "{{delta}} tok",
              delta: formatTokenDelta(delta.token_delta),
            })}
          </span>
        </div>
      </div>

      {hasChanges ? (
        <div className="flex flex-wrap gap-1.5 text-[11px]">
          {delta.newly_active.length > 0 && (
            <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 font-medium text-emerald-700 dark:text-emerald-300">
              {t("presetBindings.impactModal.newlyActive", {
                defaultValue: "+{{count}} newly active",
                count: delta.newly_active.length,
              })}
            </span>
          )}
          {delta.newly_shadowed.length > 0 && (
            <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-300">
              {t("presetBindings.impactModal.newlyShadowed", {
                defaultValue: "{{count}} newly shadowed",
                count: delta.newly_shadowed.length,
              })}
            </span>
          )}
          {delta.newly_unshadowed.length > 0 && (
            <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 font-medium text-sky-700 dark:text-sky-300">
              {t("presetBindings.impactModal.newlyUnshadowed", {
                defaultValue: "{{count}} newly unshadowed",
                count: delta.newly_unshadowed.length,
              })}
            </span>
          )}
          {delta.new_duplicates.length > 0 && (
            <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-medium text-amber-700 dark:text-amber-300">
              {t("presetBindings.impactModal.newDuplicates", {
                defaultValue: "{{count}} new duplicate(s)",
                count: delta.new_duplicates.length,
              })}
            </span>
          )}
          {delta.new_name_collisions.length > 0 && (
            <span className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 font-medium text-red-700 dark:text-red-300">
              {t("presetBindings.impactModal.newNameCollisions", {
                defaultValue: "{{count}} name collision(s)",
                count: delta.new_name_collisions.length,
              })}
            </span>
          )}
        </div>
      ) : (
        <p className="text-[11px] text-muted">
          {t("presetBindings.impactModal.noSurfaceChanges", {
            defaultValue: "No active/shadowed skill changes on this surface.",
          })}
        </p>
      )}
    </div>
  );
}

export function ReconcileImpactModal({
  open,
  targetId,
  targetDisplayName,
  initialPruneExtras = false,
  onClose,
  onReconciled,
}: ReconcileImpactModalProps) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const [pruneExtras, setPruneExtras] = useState(initialPruneExtras);
  const [allowDiscardCopyEdits, setAllowDiscardCopyEdits] = useState(false);
  const [preview, setPreview] = useState<TargetReconcileImpactPreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [reconciling, setReconciling] = useState(false);
  const [lastBlockedResult, setLastBlockedResult] = useState<TargetReconcileActionItem[]>([]);
  const [lastStatusReason, setLastStatusReason] = useState<string | null>(null);

  const aliveRef = useRef(true);
  const reqSeqRef = useRef(0);
  const reconcilingRef = useRef(false);
  const tRef = useRef(t);
  tRef.current = t;

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const loadPreview = useCallback(
    async (nextPruneExtras: boolean) => {
      const seq = ++reqSeqRef.current;
      setLoading(true);
      setPreviewError(null);
      try {
        const res = await previewTargetPresetReconcile({
          targetId,
          pruneExtras: nextPruneExtras,
          includeSurfaceImpact: true,
        });
        if (!aliveRef.current || reqSeqRef.current !== seq) return;
        setPreview(res);
      } catch (err) {
        if (!aliveRef.current || reqSeqRef.current !== seq) return;
        setPreview(null);
        setPreviewError(
          getErrorMessage(err, tRef.current("presetBindings.impactModal.previewFailed"))
        );
      } finally {
        if (aliveRef.current && reqSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [targetId]
  );

  // Fetch exactly ONE preview when opening (including closed -> Prune transitions
  // where `open` and `initialPruneExtras` flip together, `AGY-W9-W3-5`). Mode switches
  // after opening trigger `loadPreview` directly inside `handleSelectMode`.
  useEffect(() => {
    if (!open) {
      reqSeqRef.current += 1;
      return;
    }
    setPruneExtras(initialPruneExtras);
    setAllowDiscardCopyEdits(false);
    setLastBlockedResult([]);
    setLastStatusReason(null);
    void loadPreview(initialPruneExtras);
  }, [open, targetId, initialPruneExtras, loadPreview]);

  // Clear copy-edit discard consent whenever the previewed removal/conflict set
  // OR physical slot identity changes so consent granted for one slot never
  // carries over to another (`CODEX-W9-W3-17`).
  const removalScopeSignature = useMemo(() => {
    if (!preview) return "";
    const removals = [...preview.planned_removals].sort().join(",");
    const removalPaths = [...(preview.planned_removal_paths ?? [])].sort().join(",");
    const blockedRem = (preview.blocked_removals ?? [])
      .map(
        (item) =>
          `${item.skill_id}:${item.deployment_id ?? ""}:${item.target_path ?? ""}:${item.action}:${item.discardable_copy_edits ? "1" : "0"}`
      )
      .sort()
      .join(",");
    return `${preview.target_id}|${removals}|${removalPaths}|${blockedRem}`;
  }, [preview]);

  useEffect(() => {
    setAllowDiscardCopyEdits(false);
  }, [removalScopeSignature]);

  useEffect(() => {
    if (!open || reconciling) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, reconciling, onClose]);

  const skillNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const item of preview?.drift.items ?? []) {
      map.set(item.skill_id, item.skill_name);
    }
    for (const skill of app?.managedSkills ?? []) {
      if (!map.has(skill.id)) map.set(skill.id, skill.name);
    }
    return map;
  }, [preview, app?.managedSkills]);

  if (!open) return null;

  const displayName =
    targetDisplayName || preview?.drift.target_display_name || targetId;
  const blockedAdditions = preview?.blocked_additions ?? [];
  const blockedRemovals = preview?.blocked_removals ?? [];
  // Deduplicate post-reconcile blocked/failed items against reloaded preview items (`AGY-W9-W3-5`).
  const allBlocked = (() => {
    const seen = new Set<string>();
    const out: TargetReconcileActionItem[] = [];
    for (const item of [...blockedAdditions, ...blockedRemovals, ...lastBlockedResult]) {
      const key = `${item.skill_id}::${item.action}::${item.message ?? ""}`;
      if (seen.has(key)) continue;
      seen.add(key);
      out.push(item);
    }
    return out;
  })();
  const removalPaths = preview?.planned_removal_paths ?? [];
  const dbOnlyRemovalCount = Math.max(
    0,
    (preview?.planned_removals.length ?? 0) - removalPaths.length
  );
  const hasRemovalsOrCopyEditBlock =
    (preview?.planned_removals.length ?? 0) > 0 ||
    blockedRemovals.some(
      (b) => b.action === "blocked_conflict" && b.discardable_copy_edits === true
    ) ||
    lastBlockedResult.some(
      (b) => b.action === "blocked_conflict" && b.discardable_copy_edits === true
    );
  const isReady = preview?.target_status === "ready";
  const hasPlannedChanges =
    (preview?.planned_additions.length ?? 0) > 0 ||
    (preview?.planned_removals.length ?? 0) > 0;

  const handleSelectMode = (nextPrune: boolean) => {
    if (reconciling || nextPrune === pruneExtras) return;
    setAllowDiscardCopyEdits(false);
    setLastBlockedResult([]);
    setLastStatusReason(null);
    setPruneExtras(nextPrune);
    void loadPreview(nextPrune);
  };

  const handleConfirm = async () => {
    if (reconcilingRef.current || loading || !isReady) return;
    reconcilingRef.current = true;
    setReconciling(true);
    setLastBlockedResult([]);
    setLastStatusReason(null);
    try {
      const result = await reconcileTargetPresets({
        targetId,
        pruneExtras,
        allowDiscardCopyEdits,
      });
      await Promise.all([
        app?.refreshPresets?.(),
        app?.refreshManagedSkills?.(),
      ]);
      notifyPresetBindingsChanged();
      await onReconciled?.(result);

      if (!aliveRef.current) return;

      const blockedCount = result.blocked.length;
      const failedCount = result.failed.length;
      const isCleanSuccess =
        result.ok && (result.status === "reconciled" || result.status === "in_sync");

      if (!isCleanSuccess) {
        // Immediately revoke destructive copy-edit consent before refreshing
        // preview so retry requires explicit re-confirmation (`CODEX-W9-W3-17`).
        setAllowDiscardCopyEdits(false);
        setLastBlockedResult([...result.blocked, ...result.failed]);
        setLastStatusReason(result.status_reason ?? null);
        if (blockedCount > 0 || failedCount > 0) {
          toast.warning(
            t("presetBindings.toasts.reconcilePartial", {
              defaultValue:
                "Reconciled {{target}}: {{deployed}} deployed, {{removed}} removed, {{blocked}} blocked/failed.",
              target: displayName,
              deployed: result.deployed.length,
              removed: result.undeployed.length + result.pruned.length,
              blocked: blockedCount + failedCount,
            })
          );
        } else {
          toast.warning(
            t("presetBindings.toasts.reconcileNotApplied", {
              defaultValue: "Sync did not run for {{target}}: {{reason}}",
              target: displayName,
              reason: result.status_reason || result.status,
            })
          );
        }
        void loadPreview(pruneExtras);
        return;
      }

      toast.success(
        t("presetBindings.toasts.reconciled", {
          defaultValue:
            "Synced {{target}}: {{deployed}} deployed, {{removed}} removed.",
          target: displayName,
          deployed: result.deployed.length,
          removed: result.undeployed.length + result.pruned.length,
        })
      );
      onClose();
    } catch (err) {
      if (aliveRef.current) {
        setAllowDiscardCopyEdits(false);
        toast.error(getErrorMessage(err, t("presetBindings.toasts.reconcileFailed")));
      }
    } finally {
      reconcilingRef.current = false;
      if (aliveRef.current) setReconciling(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="reconcile-impact-title"
      data-testid="reconcile-impact-modal"
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={() => {
          if (!reconciling) onClose();
        }}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-2xl flex-col overflow-hidden rounded-xl border border-border bg-surface shadow-2xl">
        {/* Header */}
        <div className="flex items-start justify-between gap-3 border-b border-border-subtle px-5 py-4">
          <div className="min-w-0">
            <h2
              id="reconcile-impact-title"
              className="text-[14px] font-semibold text-primary"
            >
              {t("presetBindings.impactModal.title", {
                defaultValue: "Preview Reconcile Impact · {{target}}",
                target: displayName,
              })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("presetBindings.impactModal.subtitle", {
                defaultValue:
                  "Review planned file changes, removal paths, collisions, and effective-load impact before applying.",
              })}
            </p>
          </div>
          <button
            type="button"
            disabled={reconciling}
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Mode toggle */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-faint bg-bg-secondary px-5 py-2.5">
          <div className="inline-flex rounded-lg border border-border-subtle bg-surface p-0.5">
            <button
              type="button"
              data-testid="impact-mode-additive"
              disabled={reconciling}
              onClick={() => handleSelectMode(false)}
              className={cn(
                "rounded-md px-2.5 py-1 text-[12px] font-medium transition-colors",
                !pruneExtras
                  ? "bg-accent text-white"
                  : "text-muted hover:text-secondary"
              )}
            >
              {t("presetBindings.impactModal.modeAdditive", {
                defaultValue: "Additive Sync (Keep Ad-Hoc Extras)",
              })}
            </button>
            <button
              type="button"
              data-testid="impact-mode-prune"
              disabled={reconciling}
              onClick={() => handleSelectMode(true)}
              className={cn(
                "rounded-md px-2.5 py-1 text-[12px] font-medium transition-colors",
                pruneExtras
                  ? "bg-red-600/90 text-white"
                  : "text-muted hover:text-secondary"
              )}
            >
              {t("presetBindings.impactModal.modePrune", {
                defaultValue: "Prune Ad-Hoc Extras",
              })}
            </button>
          </div>

          {preview && (
            <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
              <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 font-medium text-emerald-700 dark:text-emerald-300 tabular-nums">
                {t("presetBindings.impactModal.additionsCount", {
                  defaultValue: "+{{count}} deploy",
                  count: preview.planned_additions.length,
                })}
              </span>
              <span className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 font-medium text-red-700 dark:text-red-300 tabular-nums">
                {t("presetBindings.impactModal.removalsCount", {
                  defaultValue: "-{{count}} remove",
                  count: preview.planned_removals.length,
                })}
              </span>
            </div>
          )}
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto px-5 py-4">
          {loading ? (
            <div className="flex items-center justify-center gap-2 py-10 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : previewError ? (
            <div className="rounded-lg border border-red-500/30 bg-red-500/10 p-3 text-[12px] text-red-700 dark:text-red-300">
              {previewError}
            </div>
          ) : preview ? (
            <>
              {lastStatusReason && (
                <div
                  data-testid="impact-reconcile-status-reason"
                  className="flex items-start gap-2 rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 text-[12px] text-amber-800 dark:text-amber-300"
                >
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{lastStatusReason}</span>
                </div>
              )}

              {preview.target_status !== "ready" && (
                <div
                  data-testid="impact-target-not-ready"
                  className="flex items-start gap-2 rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 text-[12px] text-amber-800 dark:text-amber-300"
                >
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                  <div>
                    <p className="font-semibold">
                      {preview.target_status === "target_offline"
                        ? t("presetBindings.status.offline", { defaultValue: "Offline" })
                        : t("presetBindings.status.disabled", { defaultValue: "Disabled" })}
                    </p>
                    {preview.target_status_reason && (
                      <p className="mt-0.5">{preview.target_status_reason}</p>
                    )}
                  </div>
                </div>
              )}

              {/* Planned Additions */}
              <section className="space-y-1.5">
                <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-secondary">
                  <PlusCircle className="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                  {t("presetBindings.impactModal.plannedAdditionsTitle", {
                    defaultValue: "Planned Deployments ({{count}})",
                    count: preview.planned_additions.length,
                  })}
                </h3>
                {preview.planned_additions.length === 0 ? (
                  <p className="text-[12px] text-muted">
                    {t("presetBindings.impactModal.noPlannedAdditions", {
                      defaultValue: "No new skills to deploy.",
                    })}
                  </p>
                ) : (
                  <div className="flex flex-wrap gap-1.5">
                    {preview.planned_additions.map((skillId) => (
                      <span
                        key={skillId}
                        className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-0.5 text-[12px] font-medium text-emerald-700 dark:text-emerald-300"
                      >
                        {skillNameById.get(skillId) ?? skillId}
                      </span>
                    ))}
                  </div>
                )}
              </section>

              {/* Planned Removals & Exact Paths */}
              <section className="space-y-1.5">
                <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-secondary">
                  <MinusCircle className="h-3.5 w-3.5 text-red-500" />
                  {t("presetBindings.impactModal.plannedRemovalsTitle", {
                    defaultValue: "Planned Removals ({{count}})",
                    count: preview.planned_removals.length,
                  })}
                </h3>
                {preview.planned_removals.length === 0 ? (
                  <p className="text-[12px] text-muted">
                    {t("presetBindings.impactModal.noPlannedRemovals", {
                      defaultValue: "No skills will be removed.",
                    })}
                  </p>
                ) : (
                  <div className="space-y-2">
                    <div className="flex flex-wrap gap-1.5">
                      {preview.planned_removals.map((skillId) => (
                        <span
                          key={skillId}
                          className="rounded-full border border-red-500/30 bg-red-500/10 px-2.5 py-0.5 text-[12px] font-medium text-red-700 dark:text-red-300"
                        >
                          {skillNameById.get(skillId) ?? skillId}
                        </span>
                      ))}
                    </div>

                    {removalPaths.length > 0 && (
                      <div className="rounded-lg border border-red-500/30 bg-red-500/5 p-2.5 space-y-1">
                        <p className="text-[11px] font-semibold text-red-700 dark:text-red-300">
                          {t("presetBindings.impactModal.diskRemovalPaths", {
                            defaultValue: "Physical disk paths to remove ({{count}})",
                            count: removalPaths.length,
                          })}
                        </p>
                        <ul className="space-y-0.5">
                          {removalPaths.map((p) => (
                            <li
                              key={p}
                              className="break-all font-mono text-[11px] text-secondary"
                              title={p}
                            >
                              {compactHomePath(p)}
                            </li>
                          ))}
                        </ul>
                      </div>
                    )}

                    {dbOnlyRemovalCount > 0 && (
                      <p className="text-[11px] text-muted">
                        {t("presetBindings.impactModal.dbOnlyCleanupCount", {
                          defaultValue:
                            "{{count}} removal(s) are database-only cleanups (already absent on disk).",
                          count: dbOnlyRemovalCount,
                        })}
                      </p>
                    )}
                  </div>
                )}
              </section>

              {/* Blocked items */}
              {allBlocked.length > 0 && (
                <section
                  data-testid="impact-blocked-section"
                  className="rounded-lg border border-amber-500/40 bg-amber-500/10 p-3 space-y-1.5"
                >
                  <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-amber-800 dark:text-amber-300">
                    <ShieldAlert className="h-3.5 w-3.5" />
                    {t("presetBindings.impactModal.blockedTitle", {
                      defaultValue: "Blocked Items ({{count}})",
                      count: allBlocked.length,
                    })}
                  </h3>
                  <ul className="space-y-1">
                    {allBlocked.map((item, idx) => (
                      <li
                        key={`${item.skill_id}-${item.action}-${idx}`}
                        className="text-[12px] text-secondary"
                      >
                        <span className="font-medium text-primary">{item.skill_name}</span>
                        {" · "}
                        <span className="font-mono text-[11px] text-muted">{item.action}</span>
                        {item.message ? ` — ${item.message}` : ""}
                      </li>
                    ))}
                  </ul>
                </section>
              )}

              {/* Identity Collision Warnings */}
              {(preview.identity_warnings?.length ?? 0) > 0 && (
                <section
                  data-testid="impact-identity-warnings"
                  className="rounded-lg border border-red-500/40 bg-red-500/10 p-3 space-y-1.5"
                >
                  <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-red-700 dark:text-red-300">
                    <AlertTriangle className="h-3.5 w-3.5" />
                    {t("presetBindings.impactModal.identityCollisionsTitle", {
                      defaultValue: "Frontmatter Name Collisions ({{count}})",
                      count: preview.identity_warnings!.length,
                    })}
                  </h3>
                  <ul className="space-y-1 text-[12px] text-secondary">
                    {preview.identity_warnings!.map((warning, idx) => (
                      <li key={`${warning.normalized_key}-${idx}`} className="break-words">
                        <span className="font-semibold text-primary">
                          {warning.frontmatter_name}
                        </span>
                        {": "}
                        <span className="font-mono text-[11px]">
                          {warning.candidate_relative_path}
                        </span>
                        {" ↔ "}
                        <span className="font-mono text-[11px]">
                          {warning.colliding_relative_path}
                        </span>
                        {warning.message ? ` — ${warning.message}` : ""}
                      </li>
                    ))}
                  </ul>
                </section>
              )}

              {/* Multi-Surface Effective Load Impact */}
              <section className="space-y-2">
                <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-secondary">
                  <Gauge className="h-3.5 w-3.5 text-accent" />
                  {t("presetBindings.impactModal.surfaceImpactTitle", {
                    defaultValue: "Effective Load Impact Across Surfaces ({{count}})",
                    count: preview.surface_impacts.length,
                  })}
                </h3>
                {preview.surface_impacts.length === 0 ? (
                  <p className="text-[12px] text-muted">
                    {t("presetBindings.impactModal.noAffectedSurfaces", {
                      defaultValue: "No evaluated agent surfaces are affected by this target.",
                    })}
                  </p>
                ) : (
                  <div className="space-y-2">
                    {preview.surface_impacts.map((item) => (
                      <SurfaceDeltaCard key={item.surface_id} item={item} />
                    ))}
                  </div>
                )}

                {(preview.surface_errors?.length ?? 0) > 0 && (
                  <div className="rounded-lg border border-amber-500/30 bg-amber-500/5 p-2.5 text-[11px] text-amber-700 dark:text-amber-300">
                    {preview.surface_errors!.map((err) => (
                      <p key={err.surface_id}>
                        {err.display_name}: {err.reason}
                      </p>
                    ))}
                  </div>
                )}
              </section>

              {/* Copy-edit discard opt-in */}
              {hasRemovalsOrCopyEditBlock && (
                <label className="flex cursor-pointer items-start gap-2 rounded-lg border border-border-subtle bg-bg-secondary p-3 text-[12px] text-secondary">
                  <input
                    type="checkbox"
                    data-testid="impact-discard-copy-edits"
                    checked={allowDiscardCopyEdits}
                    disabled={reconciling}
                    onChange={(e) => setAllowDiscardCopyEdits(e.target.checked)}
                    className="mt-0.5 h-3.5 w-3.5 accent-red-600"
                  />
                  <span>
                    {t("presetBindings.impactModal.allowDiscardCopyEdits", {
                      defaultValue:
                        "Discard unpushed copy edits on skills being removed from this target",
                    })}
                  </span>
                </label>
              )}
            </>
          ) : null}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between gap-3 border-t border-border-subtle px-5 py-3.5">
          <span className="text-[11px] text-muted">
            {pruneExtras
              ? t("presetBindings.impactModal.pruneFooterNote", {
                  defaultValue: "Ad-hoc extras listed above will be removed from this target.",
                })
              : t("presetBindings.impactModal.additiveFooterNote", {
                  defaultValue: "Ad-hoc extra skills on this target are preserved.",
                })}
          </span>
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={reconciling}
              onClick={onClose}
              className="rounded-lg px-3 py-1.5 text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              data-testid="impact-confirm-btn"
              disabled={reconciling || loading || !isReady}
              onClick={() => void handleConfirm()}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-[13px] font-medium text-white transition-colors disabled:cursor-not-allowed disabled:opacity-50",
                pruneExtras
                  ? "border-red-500/50 bg-red-600/90 hover:bg-red-500"
                  : "border-accent-border bg-accent-dark hover:bg-accent"
              )}
            >
              {reconciling ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : pruneExtras ? (
                <Trash2 className="h-3.5 w-3.5" />
              ) : (
                <CheckCircle2 className="h-3.5 w-3.5" />
              )}
              {reconciling
                ? t("common.loading")
                : pruneExtras
                  ? t("presetBindings.impactModal.confirmPrune", {
                      defaultValue: "Sync & Prune Extras",
                    })
                  : hasPlannedChanges
                    ? t("presetBindings.impactModal.confirmSync", {
                        defaultValue: "Apply Sync",
                      })
                    : t("presetBindings.impactModal.confirmSyncAnyway", {
                        defaultValue: "Sync Target",
                      })}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
