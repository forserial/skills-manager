import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useNavigate } from "react-router-dom";
import {
  AlertTriangle,
  CheckCircle2,
  Inbox,
  Loader2,
  RefreshCw,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../utils";
import { IS_MACOS } from "../lib/platform";
import { getErrorMessage } from "../lib/error";
import { useOptionalApp } from "../context/AppContext";
import {
  adoptTargetEntry,
  bindDivergedInboxEntryAsCopy,
  classifyTargetDeployments,
  describeIncompleteScans,
  getTargetEntryOrDeploymentDiff,
  listDeploymentTargets,
  listInboxItems,
  mergeWithTarget,
  pullFromTarget,
  pushToTarget,
  removeBrokenLinkEntry,
  scanAllDeploymentTargets,
  scanDeploymentTarget,
  setInboxEntryDisposition,
  summarizeScanBatch,
  type DeploymentSyncStatus,
  type DeploymentTargetRecord,
  type InboxItemDto,
  type InboxListDto,
  type TargetFileResolution,
  type TargetSyncState,
  type UserDisposition,
} from "../lib/targetSyncApi";
import { ConfirmDialog } from "./ConfirmDialog";
import { InboxItemCard } from "./sync-inbox/InboxItemCard";
import { TrackedDeploymentCard } from "./sync-inbox/TrackedDeploymentCard";
import { TargetDiffModal, type TargetDiffModalState } from "./sync-inbox/TargetDiffModal";
import { notifySyncInboxChanged, onOpenSyncInbox } from "./sync-inbox/inboxEvents";
import {
  MergeConflictDialog,
  type MergeConflictState,
} from "../views/project-detail/MergeConflictDialog";

type InboxFilterTab =
  | "all"
  | "agent_authored"
  | "vendor_bundled_edited"
  | "library_diverged"
  | "broken_link";

const ACTIONABLE_TRACKED_STATES = new Set<TargetSyncState>([
  "target_edited",
  "library_ahead",
  "diverged",
  "diverged_no_base",
]);

type ReconcileConfirmState =
  | {
      kind: "tracked";
      direction: "pull" | "push";
      deployment: DeploymentSyncStatus;
    }
  | {
      kind: "unmanaged_diverged";
      direction: "pull" | "push";
      item: InboxItemDto;
    };

interface LoadedInboxPayload {
  filterKey: string;
  inbox: InboxListDto;
  trackedDeployments: DeploymentSyncStatus[];
  classificationFailures: number;
}

interface FilterLoadError {
  filterKey: string;
  message: string;
}

interface FilterOrigin {
  filterKey: string;
  epoch: number;
}

export interface SyncInboxSheetProps {
  open: boolean;
  initialTargetId?: string | null;
  onClose: () => void;
  onChanged?: () => void;
}

export function SyncInboxSheet({
  open,
  initialTargetId = null,
  onClose,
  onChanged,
}: SyncInboxSheetProps) {
  if (!open) return null;
  // Keying by `initialTargetId` ensures opening the sheet pre-filtered for a
  // profile or project initializes synchronously with zero redundant unfiltered fetches.
  return (
    <SyncInboxSheetBody
      key={initialTargetId ?? "__all__"}
      initialTargetId={initialTargetId}
      onClose={onClose}
      onChanged={onChanged}
    />
  );
}

function formatScanSkipReason(
  reason: string | null | undefined,
  t: ReturnType<typeof useTranslation>["t"]
): string {
  if (reason === "stale_scan_epoch") {
    return t("syncInbox.scanReasonStale", {
      defaultValue: "superseded by a newer scan",
    });
  }
  return reason || t("syncInbox.scanReasonPartial", { defaultValue: "partial walk" });
}

function SyncInboxSheetBody({
  initialTargetId = null,
  onClose,
  onChanged,
}: {
  initialTargetId?: string | null;
  onClose: () => void;
  onChanged?: () => void;
}) {
  const { t } = useTranslation();
  const titleId = useId();
  const app = useOptionalApp();
  const navigate = useNavigate();

  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const [selectedTargetId, setSelectedTargetId] = useState<string>(initialTargetId ?? "");
  const [activeTab, setActiveTab] = useState<InboxFilterTab>("all");
  const [includeBundled, setIncludeBundled] = useState(false);
  const [includeIgnored, setIncludeIgnored] = useState(false);

  const filterKey = JSON.stringify({
    targetId: selectedTargetId || "",
    includeBundled,
    includeIgnored,
  });
  const filterEpochRef = useRef(0);
  const prevFilterKeyRef = useRef(filterKey);
  if (prevFilterKeyRef.current !== filterKey) {
    prevFilterKeyRef.current = filterKey;
    filterEpochRef.current += 1;
  }
  const activeFilterRef = useRef({
    targetId: selectedTargetId,
    includeBundled,
    includeIgnored,
    key: filterKey,
  });
  activeFilterRef.current = {
    targetId: selectedTargetId,
    includeBundled,
    includeIgnored,
    key: filterKey,
  };

  // Bind the last successful payload strictly to its own `filterKey` so a failed
  // reload on Target B can never render or expose actionable controls from Target A (`M2`).
  const [payload, setPayload] = useState<LoadedInboxPayload | null>(null);
  const [loadError, setLoadError] = useState<FilterLoadError | null>(null);
  const [targets, setTargets] = useState<DeploymentTargetRecord[]>([]);
  const [loading, setLoading] = useState(true);
  const [scanning, setScanning] = useState(false);
  const [busyEntryId, setBusyEntryId] = useState<string | null>(null);
  const [busyDeploymentId, setBusyDeploymentId] = useState<string | null>(null);

  const [diffModalState, setDiffModalState] = useState<TargetDiffModalState | null>(null);
  const [mergeConflictState, setMergeConflictState] = useState<MergeConflictState | null>(null);
  const [submittingMerge, setSubmittingMerge] = useState(false);
  const [reconcileConfirm, setReconcileConfirm] = useState<ReconcileConfirmState | null>(null);

  const loadReqSeqRef = useRef(0);
  const diffReqSeqRef = useRef(0);
  const mergeRevisionRef = useRef(0);
  const mergeConflictOriginRef = useRef<FilterOrigin | null>(null);
  const tRef = useRef(t);
  tRef.current = t;

  const reloadActiveFilter = useCallback(async () => {
    const filter = activeFilterRef.current;
    const seq = ++loadReqSeqRef.current;
    setLoading(true);
    try {
      let targetsLoadFailed = false;
      const [nextInbox, nextTargets] = await Promise.all([
        listInboxItems({
          targetId: filter.targetId || null,
          includeBundled: filter.includeBundled,
          includeIgnored: filter.includeIgnored,
        }),
        listDeploymentTargets({ includeHidden: true }).catch(() => {
          targetsLoadFailed = true;
          return [] as DeploymentTargetRecord[];
        }),
      ]);

      // In All Targets view, classify all enabled non-offline targets across every
      // target kind (including ordinary projects & linked workspaces with null
      // sync_mode_override that still carry copy deployments, `M3`).
      const targetsToClassify = filter.targetId
        ? [filter.targetId]
        : nextTargets
            .filter(
              (target) =>
                target.enabled &&
                (target as DeploymentTargetRecord & { last_scan_status?: string })
                  .last_scan_status !== "offline"
            )
            .map((target) => target.id);

      const settled = await Promise.allSettled(
        targetsToClassify.map((targetId) => classifyTargetDeployments(targetId))
      );
      const nextTracked: DeploymentSyncStatus[] = [];
      let classificationFailures = targetsLoadFailed && !filter.targetId ? 1 : 0;
      for (const result of settled) {
        if (result.status === "fulfilled") {
          if (Array.isArray(result.value)) {
            for (const dep of result.value) {
              if (ACTIONABLE_TRACKED_STATES.has(dep.state)) {
                nextTracked.push(dep);
              }
            }
          }
        } else {
          classificationFailures += 1;
        }
      }
      nextTracked.sort((a, b) => a.skill_name.localeCompare(b.skill_name));

      if (
        !aliveRef.current ||
        loadReqSeqRef.current !== seq ||
        activeFilterRef.current.key !== filter.key
      ) {
        return;
      }

      setPayload({
        filterKey: filter.key,
        inbox: nextInbox,
        trackedDeployments: nextTracked,
        classificationFailures,
      });
      setTargets(nextTargets);
      setLoadError(null);
    } catch (error) {
      if (
        !aliveRef.current ||
        loadReqSeqRef.current !== seq ||
        activeFilterRef.current.key !== filter.key
      ) {
        return;
      }
      setLoadError({
        filterKey: filter.key,
        message: getErrorMessage(error, tRef.current("common.error")),
      });
    } finally {
      if (
        aliveRef.current &&
        loadReqSeqRef.current === seq &&
        activeFilterRef.current.key === filter.key
      ) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    // Switching filters invalidates any open filter-scoped modal/dialog (`M2`).
    diffReqSeqRef.current += 1;
    setDiffModalState(null);
    setMergeConflictState(null);
    mergeConflictOriginRef.current = null;
    setReconcileConfirm(null);
    void reloadActiveFilter();
  }, [filterKey, reloadActiveFilter]);

  const anyModalOpen = Boolean(diffModalState || mergeConflictState || reconcileConfirm);
  const anyBusy = scanning || Boolean(busyEntryId) || Boolean(busyDeploymentId) || submittingMerge;

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !anyBusy && !anyModalOpen) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [anyBusy, anyModalOpen, onClose]);

  const targetsById = useMemo(() => {
    const map = new Map<string, DeploymentTargetRecord>();
    for (const target of targets) {
      map.set(target.id, target);
    }
    return map;
  }, [targets]);

  const activePayload = payload && payload.filterKey === filterKey ? payload : null;
  const activeLoadError =
    loadError && loadError.filterKey === filterKey ? loadError.message : null;
  const isFilterReady = activePayload !== null;

  const targetFilterOptions = useMemo(() => {
    const map = new Map<string, { id: string; label: string }>();
    for (const target of targets) {
      map.set(target.id, { id: target.id, label: target.display_name });
    }
    for (const summary of payload?.inbox.targets ?? []) {
      if (!map.has(summary.target_id)) {
        map.set(summary.target_id, {
          id: summary.target_id,
          label: summary.display_name,
        });
      }
    }
    return Array.from(map.values()).sort((a, b) => a.label.localeCompare(b.label));
  }, [targets, payload]);

  const tabCounts = useMemo(() => {
    if (!activePayload) {
      return {
        all: 0,
        agent_authored: 0,
        vendor_bundled_edited: 0,
        library_diverged: 0,
        broken_link: 0,
      };
    }
    const items = activePayload.inbox.items;
    const actionable = items.filter((item) => item.user_disposition === "inbox");
    const agentAuthored = actionable.filter(
      (item) => item.ownership_class === "agent_authored"
    ).length;
    const editedBundled = actionable.filter(
      (item) => item.ownership_class === "vendor_bundled_edited"
    ).length;
    const divergedInbox = actionable.filter(
      (item) => item.ownership_class === "library_diverged"
    ).length;
    const brokenLinks = actionable.filter(
      (item) => item.ownership_class === "broken_link"
    ).length;
    const trackedCount = activePayload.trackedDeployments.length;

    return {
      all: agentAuthored + editedBundled + divergedInbox + brokenLinks + trackedCount,
      agent_authored: agentAuthored,
      vendor_bundled_edited: editedBundled,
      library_diverged: divergedInbox + trackedCount,
      broken_link: brokenLinks,
    };
  }, [activePayload]);

  const filteredItems = useMemo(() => {
    if (!activePayload) return [];
    const items = activePayload.inbox.items;
    if (activeTab === "all") return items;
    return items.filter((item) => item.ownership_class === activeTab);
  }, [activePayload, activeTab]);

  const visibleTrackedDeployments = useMemo(() => {
    if (!activePayload) return [];
    if (activeTab === "all" || activeTab === "library_diverged") {
      return activePayload.trackedDeployments;
    }
    return [];
  }, [activePayload, activeTab]);

  const handleScan = async () => {
    const targetIdAtClick = activeFilterRef.current.targetId;
    setScanning(true);
    try {
      if (targetIdAtClick) {
        const summary = await scanDeploymentTarget(targetIdAtClick);
        notifySyncInboxChanged();
        onChanged?.();
        if (!aliveRef.current) return;
        if (summary.skipped_offline) {
          toast.warning(
            t("syncInbox.scanSkippedOffline", {
              defaultValue: "Skipped offline target: {{name}}",
              name: summary.display_name,
            })
          );
        } else if (!summary.complete) {
          toast.warning(
            t("syncInbox.scanIncompleteTarget", {
              defaultValue: "Scan incomplete for {{name}} ({{reason}})",
              name: summary.display_name,
              reason: formatScanSkipReason(summary.skip_reason, t),
            })
          );
        } else {
          toast.success(
            t("syncInbox.scanTargetDone", {
              defaultValue: "Scanned {{name}}",
              name: summary.display_name,
            })
          );
        }
      } else {
        const summaries = await scanAllDeploymentTargets({ includeHidden: false });
        notifySyncInboxChanged();
        onChanged?.();
        if (!aliveRef.current) return;
        const { completed, incomplete, offline } = summarizeScanBatch(summaries);
        if (incomplete > 0) {
          const details = describeIncompleteScans(summaries);
          const reasonParts: string[] = [];
          if (details.staleCount > 0) {
            reasonParts.push(
              t("syncInbox.scanReasonStaleCount", {
                defaultValue: "{{count}} superseded",
                count: details.staleCount,
              })
            );
          }
          if (details.partialCount + details.otherCount > 0) {
            reasonParts.push(
              t("syncInbox.scanReasonPartialCount", {
                defaultValue: "{{count}} partial walk",
                count: details.partialCount + details.otherCount,
              })
            );
          }
          const affected = details.targets.map((item) => item.displayName).join(", ");
          const detailSuffix =
            reasonParts.length > 0
              ? ` (${reasonParts.join(", ")}${affected ? `: ${affected}` : ""})`
              : "";

          toast.warning(
            (offline > 0
              ? t("syncInbox.scanAllPartialWithOffline", {
                  defaultValue:
                    "Scanned {{completed}} target(s); {{incomplete}} incomplete, {{offline}} offline skipped",
                  completed,
                  incomplete,
                  offline,
                })
              : t("syncInbox.scanAllPartial", {
                  defaultValue: "Scanned {{completed}} target(s); {{incomplete}} incomplete",
                  completed,
                  incomplete,
                })) + detailSuffix
          );
        } else if (offline > 0) {
          toast.info(
            t("syncInbox.scanAllWithOffline", {
              defaultValue: "Scanned {{completed}} target(s) ({{offline}} offline skipped)",
              completed,
              offline,
            })
          );
        } else {
          toast.success(
            t("syncInbox.scanAllDone", {
              defaultValue: "Scanned {{count}} target(s)",
              count: completed,
            })
          );
        }
      }
      if (!aliveRef.current) return;
      await reloadActiveFilter();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setScanning(false);
    }
  };

  const handleAdopt = async (
    item: InboxItemDto,
    options: { nameOverride?: string; preferLink: boolean }
  ) => {
    setBusyEntryId(item.id);
    try {
      const result = await adoptTargetEntry(item.id, {
        nameOverride: options.nameOverride ?? null,
        preferLink: options.preferLink,
        dryRun: false,
      });
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      toast.success(
        t("syncInbox.adoptedToast", {
          defaultValue: "Adopted {{name}} ({{mode}})",
          name: result.skill_name,
          mode: result.binding_mode,
        })
      );
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyEntryId(null);
    }
  };

  const handleSetDisposition = async (
    item: InboxItemDto,
    disposition: UserDisposition
  ) => {
    setBusyEntryId(item.id);
    try {
      await setInboxEntryDisposition(item.id, disposition);
      notifySyncInboxChanged();
      onChanged?.();
      if (!aliveRef.current) return;
      if (disposition === "external_owned") {
        toast.success(
          t("syncInbox.markedExternalToast", {
            defaultValue: "Marked as external-owned",
          })
        );
      } else if (disposition === "ignored") {
        toast.success(
          t("syncInbox.ignoredToast", {
            defaultValue: "Ignored inbox item",
          })
        );
      } else {
        toast.success(
          t("syncInbox.restoredToast", {
            defaultValue: "Restored to Sync Inbox",
          })
        );
      }
      await reloadActiveFilter();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyEntryId(null);
    }
  };

  const openDiffViewer = async (
    title: string,
    params: { deploymentId?: string; inboxEntryId?: string }
  ) => {
    const seq = ++diffReqSeqRef.current;
    const originFilterKey = activeFilterRef.current.key;
    const originEpoch = filterEpochRef.current;
    setDiffModalState({
      title,
      loading: true,
      error: null,
      diff: null,
    });
    try {
      const diff = await getTargetEntryOrDeploymentDiff(params);
      if (
        !aliveRef.current ||
        diffReqSeqRef.current !== seq ||
        activeFilterRef.current.key !== originFilterKey ||
        filterEpochRef.current !== originEpoch
      ) {
        return;
      }
      setDiffModalState({
        title: diff.skill_name || title,
        loading: false,
        error: null,
        diff,
      });
    } catch (error) {
      if (
        !aliveRef.current ||
        diffReqSeqRef.current !== seq ||
        activeFilterRef.current.key !== originFilterKey ||
        filterEpochRef.current !== originEpoch
      ) {
        return;
      }
      setDiffModalState({
        title,
        loading: false,
        error: getErrorMessage(error, t("common.error")),
        diff: null,
      });
    }
  };

  const handlePullTracked = async (deployment: DeploymentSyncStatus, force = false) => {
    setBusyDeploymentId(deployment.deployment_id);
    try {
      await pullFromTarget(deployment.deployment_id, { force });
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      toast.success(
        t("project.exactSync.pulledToast", {
          defaultValue: "Pulled {{name}} into library",
          name: deployment.skill_name,
        })
      );
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyDeploymentId(null);
    }
  };

  const handlePushTracked = async (deployment: DeploymentSyncStatus, force = false) => {
    setBusyDeploymentId(deployment.deployment_id);
    try {
      await pushToTarget(deployment.deployment_id, { force });
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      toast.success(
        t("syncInbox.pushedToTargetToast", {
          defaultValue: "Pushed {{name}} to {{target}}",
          name: deployment.skill_name,
          target: deployment.target_display_name,
        })
      );
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyDeploymentId(null);
    }
  };

  const handleMergeTracked = async (deployment: DeploymentSyncStatus) => {
    const originFilterKey = activeFilterRef.current.key;
    const originEpoch = filterEpochRef.current;
    setBusyDeploymentId(deployment.deployment_id);
    try {
      const outcome = await mergeWithTarget(deployment.deployment_id);
      if (outcome.status === "conflicts") {
        if (!aliveRef.current) return;
        const filterChanged =
          activeFilterRef.current.key !== originFilterKey ||
          filterEpochRef.current !== originEpoch;
        // Fence late merge conflict dialogs by the filter generation that opened them (`M2`).
        if (filterChanged) return;
        mergeConflictOriginRef.current = {
          filterKey: originFilterKey,
          epoch: originEpoch,
        };
        setMergeConflictState({
          deploymentId: outcome.deployment_id,
          skillName: outcome.skill_name || deployment.skill_name,
          targetLabel: deployment.target_display_name,
          mergeWitness: outcome.merge_witness ?? null,
          witnessStale: Boolean(outcome.witness_stale),
          revisionKey: ++mergeRevisionRef.current,
          autoMergedFiles: outcome.auto_merged_files,
          conflicts: outcome.conflicts,
        });
        return;
      }
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      toast.success(
        t("syncInbox.mergedToast", {
          defaultValue: "Merged {{name}} cleanly between library and {{target}}",
          name: outcome.skill_name || deployment.skill_name,
          target: deployment.target_display_name,
        })
      );
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyDeploymentId(null);
    }
  };

  const handleSubmitMergeResolutions = async (
    resolutions: TargetFileResolution[],
    expectedWitness: string | null
  ) => {
    if (!mergeConflictState || !aliveRef.current) return;
    const origin = mergeConflictOriginRef.current;
    if (
      !origin ||
      origin.filterKey !== activeFilterRef.current.key ||
      origin.epoch !== filterEpochRef.current
    ) {
      setMergeConflictState(null);
      mergeConflictOriginRef.current = null;
      return;
    }
    const currentState = mergeConflictState;
    setSubmittingMerge(true);
    try {
      const outcome = await mergeWithTarget(currentState.deploymentId, {
        resolutions,
        expectedWitness,
      });
      if (outcome.status === "conflicts") {
        if (!aliveRef.current) return;
        const filterChanged =
          activeFilterRef.current.key !== origin.filterKey ||
          filterEpochRef.current !== origin.epoch;
        if (filterChanged) {
          setMergeConflictState(null);
          mergeConflictOriginRef.current = null;
          return;
        }
        setMergeConflictState({
          deploymentId: outcome.deployment_id,
          skillName: outcome.skill_name || currentState.skillName,
          targetLabel: currentState.targetLabel,
          mergeWitness: outcome.merge_witness ?? null,
          witnessStale: Boolean(outcome.witness_stale),
          revisionKey: ++mergeRevisionRef.current,
          autoMergedFiles: outcome.auto_merged_files,
          conflicts: outcome.conflicts,
        });
        toast.warning(
          outcome.witness_stale
            ? t("project.mergeDialog.witnessStaleToast", {
                defaultValue:
                  "Files changed on disk while resolving conflicts. Review the updated conflicts and apply again.",
              })
            : t("project.mergeDialog.remainingConflicts", {
                defaultValue: "{{count}} conflict(s) still require resolution",
                count: outcome.conflicts.length,
              })
        );
        return;
      }
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      const mergedName = outcome.skill_name || currentState.skillName;
      setMergeConflictState(null);
      mergeConflictOriginRef.current = null;
      toast.success(
        t("syncInbox.mergedToast", {
          defaultValue: "Merged {{name}} cleanly between library and {{target}}",
          name: mergedName,
          target: currentState.targetLabel || "",
        })
      );
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setSubmittingMerge(false);
    }
  };

  const handleConfirmReconcile = async () => {
    if (!reconcileConfirm || !aliveRef.current) return;
    if (reconcileConfirm.kind === "tracked") {
      if (reconcileConfirm.direction === "pull") {
        await handlePullTracked(reconcileConfirm.deployment, true);
      } else {
        await handlePushTracked(reconcileConfirm.deployment, true);
      }
      return;
    }

    const { item, direction } = reconcileConfirm;
    setBusyEntryId(item.id);
    try {
      const bound = await bindDivergedInboxEntryAsCopy(item.id);
      if (direction === "pull") {
        await pullFromTarget(bound.deployment_id, { force: true });
      } else {
        await pushToTarget(bound.deployment_id, { force: true });
      }
      notifySyncInboxChanged();
      onChanged?.();
      const refreshSkills = app?.refreshManagedSkills?.() ?? Promise.resolve();
      if (!aliveRef.current) {
        await refreshSkills;
        return;
      }
      if (direction === "pull") {
        toast.success(
          t("project.exactSync.pulledToast", {
            defaultValue: "Pulled {{name}} into library",
            name: bound.skill_name || item.matched_skill_name || item.relative_path,
          })
        );
      } else {
        toast.success(
          t("syncInbox.pushedToTargetToast", {
            defaultValue: "Pushed {{name}} to {{target}}",
            name: bound.skill_name || item.matched_skill_name || item.relative_path,
            target: item.target_display_name,
          })
        );
      }
      await Promise.all([reloadActiveFilter(), refreshSkills]);
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyEntryId(null);
    }
  };

  const handleRemoveBrokenLink = async (item: InboxItemDto) => {
    if (item.can_remove_broken_link === false) return;
    setBusyEntryId(item.id);
    try {
      await removeBrokenLinkEntry(item.id, { dryRun: false });
      notifySyncInboxChanged();
      onChanged?.();
      if (!aliveRef.current) return;
      toast.success(
        t("syncInbox.removedBrokenLinkToast", {
          defaultValue: "Removed broken link {{path}}",
          path: item.relative_path,
        })
      );
      await reloadActiveFilter();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyEntryId(null);
    }
  };

  const handleOpenMatchedSkill = (skillId: string) => {
    app?.openSkillDetailById?.(skillId);
    navigate("/my-skills");
    onClose();
  };

  const tabs: { id: InboxFilterTab; label: string; count: number }[] = [
    {
      id: "all",
      label: t("syncInbox.tabs.allActionable", { defaultValue: "All Actionable" }),
      count: tabCounts.all,
    },
    {
      id: "agent_authored",
      label: t("syncInbox.tabs.newSkills", { defaultValue: "New Skills" }),
      count: tabCounts.agent_authored,
    },
    {
      id: "vendor_bundled_edited",
      label: t("syncInbox.tabs.editedBundled", { defaultValue: "Edited Bundled" }),
      count: tabCounts.vendor_bundled_edited,
    },
    {
      id: "library_diverged",
      label: t("syncInbox.tabs.divergedCopies", { defaultValue: "Diverged Copies" }),
      count: tabCounts.library_diverged,
    },
    ...(tabCounts.broken_link > 0 || activeTab === "broken_link"
      ? [
          {
            id: "broken_link" as const,
            label: t("syncInbox.tabs.brokenLinks", { defaultValue: "Broken Links" }),
            count: tabCounts.broken_link,
          },
        ]
      : []),
  ];

  const reconcileDialogTitle =
    reconcileConfirm?.direction === "pull"
      ? t("syncInbox.reconcile.pullTitle", {
          defaultValue: "Pull Target -> Library",
        })
      : t("syncInbox.reconcile.pushTitle", {
          defaultValue: "Push Library -> Target",
        });
  const reconcileDialogName =
    reconcileConfirm?.kind === "tracked"
      ? reconcileConfirm.deployment.skill_name
      : reconcileConfirm?.item.matched_skill_name ||
        reconcileConfirm?.item.frontmatter_name ||
        reconcileConfirm?.item.relative_path ||
        "";
  const reconcileDialogTarget =
    reconcileConfirm?.kind === "tracked"
      ? reconcileConfirm.deployment.target_display_name
      : reconcileConfirm?.item.target_display_name || "";
  const reconcileDialogMessage =
    reconcileConfirm?.direction === "pull"
      ? t("syncInbox.reconcile.pullMessage", {
          defaultValue:
            "Overwrite the library skill {{name}} with the copy from {{target}} and record a shared sync base?",
          name: reconcileDialogName,
          target: reconcileDialogTarget,
        })
      : t("syncInbox.reconcile.pushMessage", {
          defaultValue:
            "Overwrite the copy of {{name}} in {{target}} with the library version and record a shared sync base?",
          name: reconcileDialogName,
          target: reconcileDialogTarget,
        });

  const classificationFailures = activePayload?.classificationFailures ?? 0;
  const isEmptyView =
    isFilterReady &&
    !activeLoadError &&
    classificationFailures === 0 &&
    filteredItems.length === 0 &&
    visibleTrackedDeployments.length === 0;

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      className={cn(
        "fixed right-0 bottom-0 left-[220px] z-40 isolate",
        IS_MACOS ? "top-[28px]" : "top-0"
      )}
    >
      <div
        className={
          IS_MACOS
            ? "absolute inset-0 z-0 bg-black/65"
            : "absolute inset-0 z-0 bg-black/60 backdrop-blur-sm"
        }
        onClick={() => {
          if (!anyBusy && !anyModalOpen) onClose();
        }}
      />

      <div className="absolute inset-0 z-10 flex min-h-0 flex-col overflow-hidden border-l border-border-subtle bg-bg-secondary">
        {/* Header */}
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle px-6 py-4">
          <div className="min-w-0 flex-1">
            <h2
              id={titleId}
              className="flex items-center gap-2 text-[17px] font-semibold tracking-tight text-primary"
            >
              <Inbox className="h-5 w-5 text-accent" />
              {t("syncInbox.title", { defaultValue: "Sync Inbox" })}
              {isFilterReady && (
                <span className="app-badge tabular-nums">{tabCounts.all}</span>
              )}
            </h2>
            <p className="mt-1 text-[12px] text-muted">
              {t("syncInbox.subtitle", {
                defaultValue:
                  "Review new agent-authored skills, edited bundled skills, and diverged target copies.",
              })}
            </p>
          </div>

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void handleScan()}
              disabled={scanning || loading}
              className="app-toolbar-button app-toolbar-button-secondary px-3"
            >
              {scanning ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <RefreshCw className="h-3.5 w-3.5" />
              )}
              {selectedTargetId
                ? t("syncInbox.actions.scanTarget", { defaultValue: "Scan Target" })
                : t("syncInbox.actions.scanAll", { defaultValue: "Scan All Targets" })}
            </button>

            <button
              type="button"
              onClick={onClose}
              disabled={anyBusy}
              aria-label={t("common.close")}
              className="rounded-md p-1.5 text-muted transition-colors outline-none hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>

        {/* Filter bar */}
        <div className="flex flex-col gap-3 border-b border-border-subtle bg-surface px-6 py-3">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div role="tablist" className="app-segmented flex-wrap">
              {tabs.map((tab) => (
                <button
                  key={tab.id}
                  type="button"
                  role="tab"
                  aria-selected={activeTab === tab.id}
                  onClick={() => setActiveTab(tab.id)}
                  className={cn(
                    "app-segmented-button inline-flex items-center gap-1.5 py-1.5 text-[12px]",
                    activeTab === tab.id && "app-segmented-button-active"
                  )}
                >
                  <span>{tab.label}</span>
                  <span className="rounded-full bg-surface-hover px-1.5 py-0.5 text-[11px] tabular-nums text-muted">
                    {tab.count}
                  </span>
                </button>
              ))}
            </div>

            <div className="flex items-center gap-2">
              <label
                htmlFor="sync-inbox-target-filter"
                className="text-[12px] font-medium text-muted"
              >
                {t("syncInbox.targetFilterLabel", { defaultValue: "Target" })}
              </label>
              <select
                id="sync-inbox-target-filter"
                value={selectedTargetId}
                disabled={Boolean(mergeConflictState)}
                onChange={(e) => setSelectedTargetId(e.target.value)}
                className="app-input h-8 min-w-[180px] py-0 text-[12px] disabled:opacity-50"
              >
                <option value="">
                  {t("syncInbox.allTargets", { defaultValue: "All targets" })}
                </option>
                {targetFilterOptions.map((option) => (
                  <option key={option.id} value={option.id}>
                    {option.label}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-4 text-[12px] text-secondary">
            <label className="inline-flex cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                checked={includeBundled}
                onChange={(e) => setIncludeBundled(e.target.checked)}
                className="h-3.5 w-3.5 accent-emerald-600"
              />
              <span>
                {t("syncInbox.toggles.includeBundled", {
                  defaultValue: "Show untouched stock bundled ({{count}})",
                  count: activePayload?.inbox.vendor_bundled_count ?? 0,
                })}
              </span>
            </label>

            <label className="inline-flex cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                checked={includeIgnored}
                onChange={(e) => setIncludeIgnored(e.target.checked)}
                className="h-3.5 w-3.5 accent-emerald-600"
              />
              <span>
                {t("syncInbox.toggles.includeIgnored", {
                  defaultValue: "Show ignored / external-owned ({{count}})",
                  count: activePayload
                    ? activePayload.inbox.ignored_count + activePayload.inbox.external_owned_count
                    : 0,
                })}
              </span>
            </label>
          </div>
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 overflow-y-auto px-6 py-4">
          {activeLoadError ? (
            <div
              data-testid="sync-inbox-load-error"
              className="mb-4 flex items-center justify-between gap-3 rounded-xl border border-red-500/40 bg-red-500/10 p-3 text-[13px] text-primary"
            >
              <span>{activeLoadError}</span>
              <button
                type="button"
                onClick={() => void reloadActiveFilter()}
                className="app-toolbar-button app-toolbar-button-secondary shrink-0 px-2.5 py-1 text-[12px]"
              >
                {t("common.retry", { defaultValue: "Retry" })}
              </button>
            </div>
          ) : !isFilterReady || (loading && !activePayload) ? (
            <div className="flex items-center justify-center gap-2 py-16 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : isEmptyView ? (
            <div className="app-panel flex flex-col items-center justify-center py-14 text-center">
              <CheckCircle2 className="mb-3 h-8 w-8 text-emerald-600 dark:text-emerald-400" />
              <p className="text-[14px] font-semibold text-primary">
                {t("syncInbox.emptyTitle", { defaultValue: "Nothing waiting in this view" })}
              </p>
              <p className="mt-1 max-w-md text-[13px] text-muted">
                {t("syncInbox.emptyHint", {
                  defaultValue:
                    "Run a target scan to check for newly authored skills, edited bundled skills, or diverged copies.",
                })}
              </p>
            </div>
          ) : (
            <div className="space-y-3 pb-6">
              {classificationFailures > 0 && (
                <div
                  data-testid="sync-inbox-classification-warning"
                  className="flex items-center justify-between gap-3 rounded-xl border border-amber-500/40 bg-amber-500/10 p-3 text-[13px] text-primary"
                >
                  <div className="flex items-center gap-2">
                    <AlertTriangle className="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
                    <span>
                      {t("syncInbox.classificationIncompleteWarning", {
                        defaultValue:
                          "Could not check tracked copies for {{count}} target(s). Inventory may be incomplete.",
                        count: classificationFailures,
                      })}
                    </span>
                  </div>
                  <button
                    type="button"
                    onClick={() => void reloadActiveFilter()}
                    className="app-toolbar-button app-toolbar-button-secondary shrink-0 px-2.5 py-1 text-[12px]"
                  >
                    {t("common.retry", { defaultValue: "Retry" })}
                  </button>
                </div>
              )}

              {visibleTrackedDeployments.map((deployment) => (
                <TrackedDeploymentCard
                  key={deployment.deployment_id}
                  deployment={deployment}
                  busy={busyDeploymentId === deployment.deployment_id}
                  onViewDiff={(dep) =>
                    void openDiffViewer(dep.skill_name, {
                      deploymentId: dep.deployment_id,
                    })
                  }
                  onPull={(dep) => handlePullTracked(dep, false)}
                  onPush={(dep) => handlePushTracked(dep, false)}
                  onMerge={(dep) => handleMergeTracked(dep)}
                  onRequestForce={(dep, direction) =>
                    setReconcileConfirm({
                      kind: "tracked",
                      direction,
                      deployment: dep,
                    })
                  }
                />
              ))}

              {filteredItems.map((item) => (
                <InboxItemCard
                  key={item.id}
                  item={item}
                  target={targetsById.get(item.target_id) ?? null}
                  busy={busyEntryId === item.id}
                  onAdopt={handleAdopt}
                  onSetDisposition={handleSetDisposition}
                  onRemoveBrokenLink={handleRemoveBrokenLink}
                  onOpenMatchedSkill={handleOpenMatchedSkill}
                  onViewDiff={(entry) =>
                    void openDiffViewer(
                      entry.matched_skill_name ||
                        entry.frontmatter_name ||
                        entry.relative_path,
                      { inboxEntryId: entry.id }
                    )
                  }
                  onReconcileDiverged={(entry, direction) =>
                    setReconcileConfirm({
                      kind: "unmanaged_diverged",
                      direction,
                      item: entry,
                    })
                  }
                />
              ))}
            </div>
          )}
        </div>
      </div>

      <TargetDiffModal
        state={diffModalState}
        onClose={() => {
          diffReqSeqRef.current += 1;
          setDiffModalState(null);
        }}
      />

      <MergeConflictDialog
        state={mergeConflictState}
        submitting={submittingMerge}
        onClose={() => {
          setMergeConflictState(null);
          mergeConflictOriginRef.current = null;
        }}
        onSubmitResolutions={handleSubmitMergeResolutions}
      />

      <ConfirmDialog
        open={!!reconcileConfirm}
        title={reconcileDialogTitle}
        message={reconcileDialogMessage}
        tone="warning"
        confirmLabel={
          reconcileConfirm?.direction === "pull"
            ? t("project.exactSync.forcePull", { defaultValue: "Pull Target -> Library" })
            : t("syncInbox.actions.forcePushTarget", {
                defaultValue: "Push Library -> Target",
              })
        }
        onClose={() => setReconcileConfirm(null)}
        onConfirm={handleConfirmReconcile}
      />
    </div>,
    document.body
  );
}

/** Global host mounted once in App.tsx so Sidebar, WorkspaceView, ProjectDetail,
 *  and Health can all open SyncInboxSheet (optionally pre-filtered by target). */
export function SyncInboxHost() {
  const [open, setOpen] = useState(false);
  const [targetId, setTargetId] = useState<string | null>(null);

  useEffect(() => {
    return onOpenSyncInbox((detail) => {
      setTargetId(detail.targetId ?? null);
      setOpen(true);
    });
  }, []);

  return (
    <SyncInboxSheet
      open={open}
      initialTargetId={targetId}
      onClose={() => setOpen(false)}
    />
  );
}
