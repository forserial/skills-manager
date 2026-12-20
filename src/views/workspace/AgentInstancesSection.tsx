import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import {
  Compass,
  Gauge,
  Inbox,
  Link2,
  Loader2,
  Plus,
  RefreshCw,
  Server,
  Terminal,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn, compactHomePath } from "../../utils";
import { getErrorMessage } from "../../lib/error";
import { useOptionalApp } from "../../context/AppContext";
import { ToggleSwitch } from "../../components/ToggleSwitch";
import {
  describeIncompleteScans,
  discoverHermesProfiles,
  discoverWslTargets,
  isWslUncPath,
  linkIdenticalForTarget,
  listDeploymentTargets,
  scanAllDeploymentTargets,
  scanDeploymentTarget,
  setDeploymentTargetEnabled,
  setTargetAutoLinkIdentical,
  summarizeScanBatch,
  type DeploymentTargetRecord,
  type WslDiscoveryReportDto,
} from "../../lib/targetSyncApi";
import { notifySyncInboxChanged, openSyncInbox } from "../../components/sync-inbox/inboxEvents";
import {
  getAllTargetPresetDrifts,
  type TargetPresetDriftReport,
} from "../../lib/presetBindingsApi";
import {
  notifyPresetBindingsChanged,
  onPresetBindingsChanged,
} from "../../lib/presetStatus";
import { TargetPresetBindingsBar } from "../../components/presets/TargetPresetBindingsBar";
import { AddInstanceDialog } from "./AddInstanceDialog";

interface AgentInstancesSectionProps {
  /** Optional agent key filter (e.g. `"hermes"` on the Hermes detail view). */
  agentKeyFilter?: string | null;
}

export function AgentInstancesSection({ agentKeyFilter = null }: AgentInstancesSectionProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const app = useOptionalApp();
  const [targets, setTargets] = useState<DeploymentTargetRecord[]>([]);
  const [loading, setLoading] = useState(true);
  const [showHidden, setShowHidden] = useState(false);
  const [discovering, setDiscovering] = useState(false);
  const [discoveringWsl, setDiscoveringWsl] = useState(false);
  const [wslReport, setWslReport] = useState<WslDiscoveryReportDto | null>(null);
  const [addOpen, setAddOpen] = useState(false);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [driftByTargetId, setDriftByTargetId] = useState<
    Map<string, TargetPresetDriftReport>
  >(() => new Map());
  const [driftsLoading, setDriftsLoading] = useState(true);
  const [driftsError, setDriftsError] = useState<string | null>(null);

  const aliveRef = useRef(true);
  const tRef = useRef(t);
  tRef.current = t;
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const loadReqSeqRef = useRef(0);
  const driftReqSeqRef = useRef(0);
  const hasLoadedRef = useRef(false);
  const showHiddenRef = useRef(showHidden);
  showHiddenRef.current = showHidden;
  const agentKeyFilterRef = useRef(agentKeyFilter);
  agentKeyFilterRef.current = agentKeyFilter;

  const displayedTargetIds = useMemo(() => targets.map((item) => item.id), [targets]);
  const displayedTargetIdsKey = useMemo(
    () => displayedTargetIds.join("\0"),
    [displayedTargetIds]
  );
  const displayedTargetIdsRef = useRef<string[]>(displayedTargetIds);
  displayedTargetIdsRef.current = displayedTargetIds;

  // Fetch authoritative batched drift for ALL displayed instance targets (bound
  // AND unbound) in one shared backend snapshot so offline WSL reachability and
  // ad-hoc inventory are never fabricated (`CODEX-W9-W3-18`).
  const loadAllDrifts = useCallback(async (ids: string[] = displayedTargetIdsRef.current) => {
    const seq = ++driftReqSeqRef.current;
    if (ids.length === 0) {
      setDriftByTargetId(new Map());
      setDriftsError(null);
      setDriftsLoading(false);
      return;
    }
    setDriftsLoading(true);
    setDriftsError(null);
    try {
      const list = await getAllTargetPresetDrifts(ids);
      if (!aliveRef.current || driftReqSeqRef.current !== seq) return;
      const next = new Map<string, TargetPresetDriftReport>();
      if (Array.isArray(list)) {
        for (const report of list) {
          if (report && typeof report.target_id === "string") {
            next.set(report.target_id, report);
          }
        }
      }
      setDriftByTargetId(next);
      setDriftsError(null);
    } catch (err) {
      if (!aliveRef.current || driftReqSeqRef.current !== seq) return;
      setDriftByTargetId(new Map());
      setDriftsError(
        getErrorMessage(
          err,
          tRef.current("presetBindings.bar.loadFailed", {
            defaultValue: "Could not load preset bindings for this target.",
          })
        )
      );
    } finally {
      if (aliveRef.current && driftReqSeqRef.current === seq) {
        setDriftsLoading(false);
      }
    }
  }, []);

  const loadTargets = useCallback(async () => {
    const reqIncludeHidden = showHiddenRef.current;
    const reqAgentFilter = agentKeyFilterRef.current;
    const seq = ++loadReqSeqRef.current;
    setLoading(true);
    try {
      const list = await listDeploymentTargets({
        kind: "agent_instance",
        includeHidden: reqIncludeHidden,
      });
      if (
        !aliveRef.current ||
        loadReqSeqRef.current !== seq ||
        showHiddenRef.current !== reqIncludeHidden ||
        agentKeyFilterRef.current !== reqAgentFilter
      ) {
        return;
      }
      const filtered = reqAgentFilter
        ? list.filter((item) => item.agent_key === reqAgentFilter)
        : list;
      hasLoadedRef.current = true;
      setTargets(filtered);
    } catch {
      if (!aliveRef.current || loadReqSeqRef.current !== seq) return;
      // Preserve an already-loaded target list only after filtering it against
      // the live query so hidden profiles never linger when Show Hidden is unchecked (`sm-3lz`).
      if (!hasLoadedRef.current) {
        setTargets([]);
      } else {
        setTargets((prev) =>
          prev.filter(
            (item) =>
              (reqIncludeHidden || !item.hidden) &&
              (!reqAgentFilter || item.agent_key === reqAgentFilter)
          )
        );
      }
    } finally {
      if (aliveRef.current && loadReqSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    void loadTargets();
  }, [agentKeyFilter, showHidden, loadTargets]);

  useEffect(() => {
    if (!displayedTargetIdsKey) {
      setDriftByTargetId(new Map());
      setDriftsError(null);
      setDriftsLoading(false);
      return;
    }
    void loadAllDrifts(displayedTargetIdsRef.current);
  }, [displayedTargetIdsKey, loadAllDrifts]);

  useEffect(() => {
    return onPresetBindingsChanged(() => {
      if (aliveRef.current && displayedTargetIdsRef.current.length > 0) {
        void loadAllDrifts(displayedTargetIdsRef.current);
      }
    });
  }, [loadAllDrifts]);

  const handleDiscoverAndScan = async () => {
    setDiscovering(true);
    try {
      const discovered = await discoverHermesProfiles();
      const summaries = await scanAllDeploymentTargets({
        includeHidden: showHiddenRef.current,
      });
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
            ? t("workspaceInstances.discoverScanPartialWithOffline", {
                defaultValue:
                  "Discovered {{profiles}} Hermes profile(s); scanned {{scanned}} target(s), {{incomplete}} incomplete, {{offline}} offline skipped",
                profiles: discovered.length,
                scanned: completed,
                incomplete,
                offline,
              })
            : t("workspaceInstances.discoverScanPartial", {
                defaultValue:
                  "Discovered {{profiles}} Hermes profile(s); scanned {{scanned}} target(s), {{incomplete}} incomplete",
                profiles: discovered.length,
                scanned: completed,
                incomplete,
              })) + detailSuffix
        );
      } else {
        toast.success(
          offline > 0
            ? t("workspaceInstances.discoverScanSummaryWithOffline", {
                defaultValue:
                  "Discovered {{profiles}} Hermes profile(s), scanned {{scanned}} target(s) ({{offline}} offline skipped)",
                profiles: discovered.length,
                scanned: completed,
                offline,
              })
            : t("workspaceInstances.discoverScanSummary", {
                defaultValue:
                  "Discovered {{profiles}} Hermes profile(s) and scanned {{scanned}} target(s)",
                profiles: discovered.length,
                scanned: completed,
              })
        );
      }
      await loadTargets();
      notifySyncInboxChanged();
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setDiscovering(false);
    }
  };

  const handleDiscoverWsl = async () => {
    setDiscoveringWsl(true);
    try {
      const report = await discoverWslTargets({ dryRun: false });
      if (report.discovered.length > 0) {
        void app?.refreshManagedSkills?.();
        notifySyncInboxChanged();
        notifyPresetBindingsChanged();
      }
      if (!aliveRef.current) return;
      setWslReport(report);
      if (report.discovered.length > 0) {
        toast.success(
          t("workspaceInstances.wslDiscoveredToast", {
            defaultValue:
              "Found {{count}} WSL target(s) across {{distros}} running distro(s)",
            count: report.discovered.length,
            distros: report.running_distros.length,
          })
        );
        await loadTargets();
      } else if (report.running_distros.length === 0) {
        toast.info(
          t("workspaceInstances.wslNoneRunningToast", {
            defaultValue:
              "No running WSL distros detected. Stopped distros were not woken.",
          })
        );
      } else {
        toast.info(
          t("workspaceInstances.wslNoNewToast", {
            defaultValue:
              "Checked {{distros}} running WSL distro(s); {{existing}} target(s) already registered",
            distros: report.running_distros.length,
            existing: report.skipped_existing.length,
          })
        );
      }
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setDiscoveringWsl(false);
    }
  };

  const handleToggleEnabled = async (target: DeploymentTargetRecord) => {
    setBusyKey(`enable:${target.id}`);
    try {
      const updated = await setDeploymentTargetEnabled(target.id, !target.enabled);
      // Always refresh shared managed skills even if the user navigated away mid-flight (`sm-3lz`).
      void app?.refreshManagedSkills?.();
      if (!aliveRef.current) return;
      setTargets((prev) => prev.map((item) => (item.id === target.id ? updated : item)));
      notifyPresetBindingsChanged();
      toast.success(
        updated.enabled
          ? t("workspaceInstances.enabledToast", {
              defaultValue: "Enabled {{name}}",
              name: updated.display_name,
            })
          : t("workspaceInstances.pausedToast", {
              defaultValue: "Paused {{name}}",
              name: updated.display_name,
            })
      );
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleToggleAutoLink = async (target: DeploymentTargetRecord) => {
    setBusyKey(`autolink:${target.id}`);
    try {
      const updated = await setTargetAutoLinkIdentical(target.id, !target.auto_link_identical);
      setTargets((prev) => prev.map((item) => (item.id === target.id ? updated : item)));
      notifyPresetBindingsChanged();
      toast.success(
        updated.auto_link_identical
          ? t("workspaceInstances.autoLinkOnToast", {
              defaultValue: "Auto-link identical enabled for {{name}}",
              name: updated.display_name,
            })
          : t("workspaceInstances.autoLinkOffToast", {
              defaultValue: "Auto-link identical disabled for {{name}}",
              name: updated.display_name,
            })
      );
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setBusyKey(null);
    }
  };

  const handleLinkIdentical = async (target: DeploymentTargetRecord) => {
    setBusyKey(`link:${target.id}`);
    try {
      const report = await linkIdenticalForTarget(target.id);
      const linked = report.linked.length;
      const skippedProtected = report.skipped_bundled_or_hub.length;
      const skippedDiverged = report.skipped_diverged.length;
      const skippedUnsupported = report.skipped_unsupported_target.length;
      const skippedTotal = skippedProtected + skippedDiverged + skippedUnsupported;
      const failed = report.failed.length;

      if (failed > 0) {
        toast.warning(
          t("workspaceInstances.linkIdenticalPartial", {
            defaultValue:
              "Linked {{linked}} identical copy(ies); skipped {{skipped}}, failed {{failed}}",
            linked,
            skipped: skippedTotal,
            failed,
          })
        );
      } else if (linked > 0) {
        toast.success(
          t("workspaceInstances.linkIdenticalDone", {
            defaultValue: "Linked {{linked}} identical copy(ies) ({{skipped}} skipped/protected)",
            linked,
            skipped: skippedTotal,
          })
        );
      } else {
        toast.info(
          t("workspaceInstances.linkIdenticalNone", {
            defaultValue: "No identical copies to link ({{skipped}} skipped/protected)",
            skipped: skippedTotal,
          })
        );
      }
      if (linked > 0) {
        void app?.refreshManagedSkills?.();
      }
      notifySyncInboxChanged();
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  const handleScanTarget = async (target: DeploymentTargetRecord) => {
    setBusyKey(`scan:${target.id}`);
    try {
      const summary = await scanDeploymentTarget(target.id);
      if (!aliveRef.current) return;
      if (summary.skipped_offline) {
        toast.warning(
          t("workspaceInstances.scanOfflineToast", {
            defaultValue: "{{name}} is offline and was skipped",
            name: summary.display_name,
          })
        );
      } else if (!summary.complete) {
        const reason =
          summary.skip_reason === "stale_scan_epoch"
            ? t("syncInbox.scanReasonStale", {
                defaultValue: "superseded by a newer scan",
              })
            : summary.skip_reason ||
              t("syncInbox.scanReasonPartial", { defaultValue: "partial walk" });
        toast.warning(
          t("workspaceInstances.scanIncompleteToast", {
            defaultValue: "Scan incomplete for {{name}} ({{reason}})",
            name: summary.display_name,
            reason,
          })
        );
      } else {
        const inboxNew =
          summary.agent_authored_count +
          summary.vendor_bundled_edited_count +
          summary.library_diverged_count;
        toast.success(
          t("workspaceInstances.scanDoneToast", {
            defaultValue: "Scanned {{name}}: {{tracked}} tracked, {{inbox}} in inbox",
            name: summary.display_name,
            tracked: summary.tracked_deployments,
            inbox: inboxNew,
          })
        );
      }
      notifySyncInboxChanged();
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setBusyKey(null);
    }
  };

  return (
    <section
      data-testid="agent-instances-section"
      className="space-y-3 pt-2"
    >
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <div className="min-w-0">
          <h2 className="flex items-center gap-2 text-[14px] font-semibold text-primary">
            <Server className="h-4 w-4 text-accent" />
            {t("workspaceInstances.title", {
              defaultValue: "Hermes Profiles & Agent Instances",
            })}
            <span className="app-badge tabular-nums">{targets.length}</span>
          </h2>
          <p className="mt-0.5 text-[12px] text-muted">
            {t("workspaceInstances.subtitle", {
              defaultValue:
                "Observe-first copy-safe profiles and WSL instances. Stopped WSL distros are never woken during scans.",
            })}
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <label className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] text-secondary">
            <input
              type="checkbox"
              checked={showHidden}
              onChange={(e) => setShowHidden(e.target.checked)}
              className="h-3.5 w-3.5 accent-emerald-600"
            />
            <span>
              {t("workspaceInstances.showHidden", { defaultValue: "Show hidden profiles" })}
            </span>
          </label>

          <button
            type="button"
            onClick={() => void handleDiscoverAndScan()}
            disabled={discovering}
            className="app-toolbar-button app-toolbar-button-secondary h-8 px-2.5 text-[12px]"
          >
            {discovering ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Compass className="h-3.5 w-3.5" />
            )}
            {t("workspaceInstances.discoverAndScan", {
              defaultValue: "Discover Hermes Profiles & Scan",
            })}
          </button>

          <button
            type="button"
            data-testid="scan-running-wsl-btn"
            onClick={() => void handleDiscoverWsl()}
            disabled={discoveringWsl}
            className="app-toolbar-button app-toolbar-button-secondary h-8 px-2.5 text-[12px]"
          >
            {discoveringWsl ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Terminal className="h-3.5 w-3.5" />
            )}
            {t("workspaceInstances.wslScanButton", {
              defaultValue: "Scan Running WSL Distros",
            })}
          </button>

          <button
            type="button"
            onClick={() => setAddOpen(true)}
            className="app-toolbar-button app-toolbar-button-primary h-8 px-2.5 text-[12px]"
          >
            <Plus className="h-3.5 w-3.5" />
            {t("workspaceInstances.addInstance", { defaultValue: "Add Instance / WSL Path" })}
          </button>
        </div>
      </div>

      {wslReport && (
        <div
          data-testid="wsl-discovery-feedback"
          className="app-panel space-y-2 border border-sky-500/30 bg-sky-500/5 p-3 text-[12px]"
        >
          <div className="flex items-start justify-between gap-2">
            <div className="min-w-0 space-y-1">
              <p className="font-semibold text-primary">
                {t("workspaceInstances.wslFeedbackTitle", {
                  defaultValue: "Running WSL Discovery Complete",
                })}
              </p>
              <p className="text-muted">
                {t("workspaceInstances.wslNonWakingNote", {
                  defaultValue:
                    "Only currently running WSL distributions were inspected; stopped distributions were never woken.",
                })}
              </p>
            </div>
            <button
              type="button"
              onClick={() => setWslReport(null)}
              aria-label={t("common.close")}
              className="rounded-md p-1 text-muted hover:bg-surface-hover hover:text-secondary"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>

          <div className="flex flex-wrap gap-2 text-[11px]">
            <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-secondary">
              {t("workspaceInstances.wslRunningCount", {
                defaultValue: "Running distros: {{count}}",
                count: wslReport.running_distros.length,
              })}
              {wslReport.running_distros.length > 0 &&
                ` (${wslReport.running_distros.join(", ")})`}
            </span>
            <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 font-medium text-emerald-700 dark:text-emerald-300">
              {t("workspaceInstances.wslDiscoveredCount", {
                defaultValue: "Discovered: {{count}}",
                count: wslReport.discovered.length,
              })}
            </span>
            <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-muted">
              {t("workspaceInstances.wslExistingCount", {
                defaultValue: "Already registered: {{count}}",
                count: wslReport.skipped_existing.length,
              })}
            </span>
            {wslReport.skipped_infra_distros.length > 0 && (
              <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-muted">
                {t("workspaceInstances.wslInfraSkipped", {
                  defaultValue: "Skipped infra distros: {{distros}}",
                  distros: wslReport.skipped_infra_distros.join(", "),
                })}
              </span>
            )}
          </div>

          {wslReport.discovered.length > 0 && (
            <ul className="space-y-1 text-secondary">
              {wslReport.discovered.map((item) => (
                <li key={item.target.id} className="flex flex-wrap items-center gap-1.5">
                  <span className="font-medium text-primary">{item.target.display_name}</span>
                  <span className="rounded-full bg-surface px-1.5 py-0.5 font-mono text-[11px] text-muted">
                    {item.distro} · {item.linux_user}
                  </span>
                  <span className="rounded-full bg-emerald-500/10 px-1.5 py-0.5 text-[11px] text-emerald-700 dark:text-emerald-300">
                    {item.status}
                  </span>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      {loading ? (
        <div className="flex items-center gap-2 py-4 text-[13px] text-muted">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          {t("common.loading")}
        </div>
      ) : targets.length === 0 ? (
        <div className="app-panel flex flex-col items-center justify-center px-4 py-8 text-center">
          <p className="text-[13px] font-medium text-secondary">
            {t("workspaceInstances.emptyTitle", {
              defaultValue: "No agent instances or Hermes profiles discovered yet",
            })}
          </p>
          <p className="mt-1 max-w-md text-[12px] text-muted">
            {t("workspaceInstances.emptyHint", {
              defaultValue:
                "Click Discover Hermes Profiles & Scan to detect local Hermes profiles, or add a WSL/custom instance path manually.",
            })}
          </p>
        </div>
      ) : (
        <div className="space-y-2">
          {targets.map((target) => {
            const isWsl = isWslUncPath(target.skills_dir);
            const enabling = busyKey === `enable:${target.id}`;
            const togglingAutoLink = busyKey === `autolink:${target.id}`;
            const linking = busyKey === `link:${target.id}`;
            const scanning = busyKey === `scan:${target.id}`;

            return (
              <div
                key={target.id}
                data-instance-target={target.id}
                className={cn(
                  "app-panel flex flex-col gap-3 p-3.5 transition-colors",
                  !target.enabled && "opacity-75"
                )}
              >
                <div className="flex flex-wrap items-start justify-between gap-3">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="truncate text-[14px] font-semibold text-primary">
                        {target.display_name}
                      </h3>
                      {target.instance_key && (
                        <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 font-mono text-[11px] text-muted">
                          {target.instance_key}
                        </span>
                      )}
                      {isWsl && (
                        <span className="rounded-full border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300">
                          WSL
                        </span>
                      )}
                      {target.hidden && (
                        <span className="rounded-full border border-border-subtle bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-muted">
                          {t("workspaceInstances.badgeHidden", { defaultValue: "Hidden" })}
                        </span>
                      )}
                      {!target.enabled && (
                        <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          {t("workspaceInstances.badgePaused", { defaultValue: "Paused" })}
                        </span>
                      )}
                    </div>
                    <p
                      className="mt-1 truncate font-mono text-[12px] text-muted"
                      title={target.skills_dir}
                    >
                      {compactHomePath(target.skills_dir)}
                    </p>
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      disabled={linking || !target.enabled || isWsl}
                      onClick={() => void handleLinkIdentical(target)}
                      title={
                        isWsl
                          ? t("workspaceInstances.wslCannotSymlink", {
                              defaultValue: "WSL UNC targets stay in copy mode",
                            })
                          : undefined
                      }
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50"
                    >
                      {linking ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <Link2 className="h-3.5 w-3.5" />
                      )}
                      {t("workspaceInstances.linkIdentical", {
                        defaultValue: "Link Identical Copies",
                      })}
                    </button>

                    <button
                      type="button"
                      disabled={scanning || !target.enabled}
                      onClick={() => void handleScanTarget(target)}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-50"
                    >
                      <RefreshCw className={cn("h-3.5 w-3.5", scanning && "animate-spin")} />
                      {t("workspaceInstances.scan", { defaultValue: "Scan" })}
                    </button>

                    <button
                      type="button"
                      data-testid={`instance-effective-load-${target.id}`}
                      onClick={() =>
                        navigate(`/effective-load?target=${encodeURIComponent(target.id)}`)
                      }
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover"
                    >
                      <Gauge className="h-3.5 w-3.5" />
                      {t("workspaceInstances.effectiveLoad", {
                        defaultValue: "Effective Load",
                      })}
                    </button>

                    <button
                      type="button"
                      onClick={() => openSyncInbox({ targetId: target.id })}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-2.5 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent"
                    >
                      <Inbox className="h-3.5 w-3.5" />
                      {t("workspaceInstances.openInbox", { defaultValue: "Open Inbox" })}
                    </button>
                  </div>
                </div>

                {(() => {
                  const batchedReport = driftByTargetId.get(target.id);
                  const resolvedReport = batchedReport
                    ? { ...batchedReport, target_enabled: target.enabled }
                    : null;
                  return (
                    <TargetPresetBindingsBar
                      targetId={target.id}
                      targetDisplayName={target.display_name}
                      externalReport={resolvedReport}
                      externalLoading={driftsLoading || (!resolvedReport && !driftsError)}
                      externalError={driftsError}
                      onRequestRefresh={() => loadAllDrifts(displayedTargetIdsRef.current)}
                      compact
                    />
                  );
                })()}

                <div className="flex flex-wrap items-center justify-between gap-4 border-t border-border-faint pt-2.5 text-[12px]">
                  <div className="flex items-center gap-2 text-secondary">
                    <ToggleSwitch
                      checked={target.enabled}
                      loading={enabling}
                      onChange={() => void handleToggleEnabled(target)}
                      title={
                        target.enabled
                          ? t("workspaceInstances.pauseTarget", { defaultValue: "Pause target" })
                          : t("workspaceInstances.enableTarget", { defaultValue: "Enable target" })
                      }
                    />
                    <span>
                      {target.enabled
                        ? t("workspaceInstances.targetEnabled", { defaultValue: "Active" })
                        : t("workspaceInstances.targetPaused", { defaultValue: "Paused" })}
                    </span>
                  </div>

                  <div className="flex items-center gap-2 text-secondary">
                    <ToggleSwitch
                      checked={target.auto_link_identical}
                      loading={togglingAutoLink}
                      disabled={isWsl || !target.enabled}
                      onChange={() => void handleToggleAutoLink(target)}
                      title={t("workspaceInstances.autoLinkToggle", {
                        defaultValue: "Auto-link identical skills",
                      })}
                    />
                    <span className={cn((isWsl || !target.enabled) && "text-muted")}>
                      {t("workspaceInstances.autoLinkToggle", {
                        defaultValue: "Auto-link identical skills",
                      })}
                    </span>
                  </div>
                </div>
              </div>
            );
          })}
        </div>
      )}

      <AddInstanceDialog
        open={addOpen}
        defaultAgentKey={agentKeyFilter || "hermes"}
        onClose={() => setAddOpen(false)}
        onRegistered={async () => {
          await loadTargets();
          notifySyncInboxChanged();
          notifyPresetBindingsChanged();
        }}
      />
    </section>
  );
}
