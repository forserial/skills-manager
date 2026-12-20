import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, Info, Loader2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useNavigate, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { compactHomePath } from "../utils";
import { getErrorMessage } from "../lib/error";
import {
  evaluateEffectiveLoadSurface,
  forgetDeploymentDbOnlyForEffectiveLoad,
  listEffectiveLoadSurfaces,
  reconcileGlobalPointersForEffectiveLoad,
  relinkTrackedDeploymentForEffectiveLoad,
  removeBrokenLinkForEffectiveLoad,
  resolveInitialSurfaceId,
  scanTargetForEffectiveLoad,
  undeploySkillFromTargetForEffectiveLoad,
  type AgentSurfaceSpec,
  type EffectiveLoadActionHint,
  type EffectiveLoadReportDto,
  type EffectiveSkillEntryDto,
} from "../lib/effectiveLoadApi";
import { notifySyncInboxChanged } from "../components/sync-inbox/inboxEvents";
import { EffectiveLoadSurfaceBar } from "../components/effective-load/EffectiveLoadSurfaceBar";
import { EffectiveLoadBudgetStrip } from "../components/effective-load/EffectiveLoadBudgetStrip";
import { EffectiveLoadPrecedenceStack } from "../components/effective-load/EffectiveLoadPrecedenceStack";
import { EffectiveLoadEntriesTable } from "../components/effective-load/EffectiveLoadEntriesTable";
import {
  ShadowDiffModal,
  type ShadowDiffInspectTarget,
} from "../components/effective-load/ShadowDiffModal";
import { SurfaceOverridesModal } from "../components/effective-load/SurfaceOverridesModal";
import {
  getRemediationActionKey,
  getRemediationResourceKeys,
  matchesFilter,
  matchesSearch,
  type EffectiveLoadFilterKey,
} from "../components/effective-load/labels";

interface ActiveLoadQuery {
  surfaceId: string | null;
  projectId: string;
  includeVendorTiers: boolean;
}

function makeQueryKey(
  surfaceId: string | null,
  projectId: string,
  includeVendorTiers: boolean
): string {
  if (!surfaceId) return "";
  return `${surfaceId}::${projectId}::${includeVendorTiers ? "1" : "0"}`;
}

export function EffectiveLoadView() {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const { projects, openSkillDetailById, refreshManagedSkills } = useApp();

  const [surfaces, setSurfaces] = useState<AgentSurfaceSpec[]>([]);
  const [surfacesLoaded, setSurfacesLoaded] = useState(false);
  const [selectedSurfaceId, setSelectedSurfaceId] = useState<string | null>(
    null
  );
  const [selectedProjectId, setSelectedProjectId] = useState<string>(
    () => searchParams.get("project")?.trim() ?? ""
  );
  // Decision 2: include read-only vendor tiers by default.
  const [includeVendorTiers, setIncludeVendorTiers] = useState(true);

  const [report, setReport] = useState<EffectiveLoadReportDto | null>(null);
  const [reportQueryKey, setReportQueryKey] = useState<string | null>(null);
  const [loadingSurfaces, setLoadingSurfaces] = useState(true);
  const [loadingReport, setLoadingReport] = useState(false);
  const [reconciling, setReconciling] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  const [activeFilter, setActiveFilter] =
    useState<EffectiveLoadFilterKey>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const [shadowDiffTarget, setShadowDiffTarget] =
    useState<ShadowDiffInspectTarget | null>(null);
  const [configureOpen, setConfigureOpen] = useState(false);

  const [busyActionKeys, setBusyActionKeys] = useState<ReadonlySet<string>>(
    () => new Set()
  );
  const busyActionKeysRef = useRef<Set<string>>(new Set());
  const [busyResourceKeys, setBusyResourceKeys] = useState<ReadonlySet<string>>(
    () => new Set()
  );
  const busyResourceCountsRef = useRef<Map<string, number>>(new Map());

  const mountedRef = useRef(true);
  const surfaceListEpochRef = useRef(0);
  const evalEpochRef = useRef(0);
  const searchParamsKey = searchParams.toString();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Always track the latest active selection so async post-mutation refreshes
  // never overwrite a newer surface/project/vendor selection (`CODEX-W8-W3-2`).
  const latestQueryRef = useRef<ActiveLoadQuery>({
    surfaceId: selectedSurfaceId,
    projectId: selectedProjectId,
    includeVendorTiers,
  });
  latestQueryRef.current = {
    surfaceId: selectedSurfaceId,
    projectId: selectedProjectId,
    includeVendorTiers,
  };

  const activeQueryKey = makeQueryKey(
    selectedSurfaceId,
    selectedProjectId,
    includeVendorTiers
  );

  // Only present a report whose query key strictly matches the active selection
  // and is neither loading a replacement nor in an error state (`CODEX-W8-W3-2`).
  const visibleReport =
    report &&
    Boolean(activeQueryKey) &&
    reportQueryKey === activeQueryKey &&
    !loadingReport &&
    !loadError
      ? report
      : null;

  const loadSurfaces = useCallback(async (): Promise<AgentSurfaceSpec[]> => {
    const epoch = ++surfaceListEpochRef.current;
    setLoadingSurfaces(true);
    try {
      const list = await listEffectiveLoadSurfaces(false);
      if (!mountedRef.current || epoch !== surfaceListEpochRef.current) return [];
      setSurfaces(list);
      setSurfacesLoaded(true);
      setLoadError(null);
      return list;
    } catch (error) {
      if (!mountedRef.current || epoch !== surfaceListEpochRef.current) return [];
      setSurfacesLoaded(true);
      setReport(null);
      setReportQueryKey(null);
      setLoadError(
        getErrorMessage(
          error,
          t("effectiveLoad.errors.loadSurfacesFailed", {
            defaultValue: "Failed to load agent surfaces.",
          })
        )
      );
      return [];
    } finally {
      if (mountedRef.current && epoch === surfaceListEpochRef.current) {
        setLoadingSurfaces(false);
      }
    }
  }, [t]);

  useEffect(() => {
    void loadSurfaces();
  }, [loadSurfaces]);

  // Synchronize surface and project selection from URL query parameters
  // (?surface, ?target, ?agent, ?project) once surfaces are available.
  useEffect(() => {
    if (!surfacesLoaded) return;
    const params = new URLSearchParams(searchParamsKey);
    const urlProject = params.get("project")?.trim() ?? "";
    setSelectedProjectId((prev) => (prev === urlProject ? prev : urlProject));

    const hasExplicitSurfaceQuery = Boolean(
      params.get("surface")?.trim() ||
        params.get("target")?.trim() ||
        params.get("agent")?.trim()
    );

    setSelectedSurfaceId((prev) => {
      if (
        !hasExplicitSurfaceQuery &&
        prev &&
        surfaces.some((s) => s.surface_id === prev)
      ) {
        return prev;
      }
      return resolveInitialSurfaceId(surfaces, {
        surface: params.get("surface"),
        target: params.get("target"),
        agent: params.get("agent"),
      });
    });
  }, [surfacesLoaded, surfaces, searchParamsKey]);

  const evaluateActiveSurface = useCallback(
    async (
      surfaceId: string | null,
      projectId: string,
      withVendorTiers: boolean
    ) => {
      const epoch = ++evalEpochRef.current;
      if (!surfaceId) {
        setReport(null);
        setReportQueryKey(null);
        setLoadingReport(false);
        return;
      }
      const queryKey = makeQueryKey(surfaceId, projectId, withVendorTiers);
      setReport(null);
      setReportQueryKey(null);
      setLoadError(null);
      setLoadingReport(true);
      try {
        const nextReport = await evaluateEffectiveLoadSurface({
          surfaceId,
          projectId: projectId || null,
          includeVendorTiers: withVendorTiers,
        });
        if (!mountedRef.current || epoch !== evalEpochRef.current) return;
        setReport(nextReport);
        setReportQueryKey(queryKey);
        setLoadError(null);
      } catch (error) {
        if (!mountedRef.current || epoch !== evalEpochRef.current) return;
        setReport(null);
        setReportQueryKey(null);
        setLoadError(
          getErrorMessage(
            error,
            t("effectiveLoad.errors.evaluateFailed", {
              defaultValue: "Failed to evaluate effective load.",
            })
          )
        );
      } finally {
        if (mountedRef.current && epoch === evalEpochRef.current) {
          setLoadingReport(false);
        }
      }
    },
    [t]
  );

  useEffect(() => {
    void evaluateActiveSurface(
      selectedSurfaceId,
      selectedProjectId,
      includeVendorTiers
    );
  }, [
    selectedSurfaceId,
    selectedProjectId,
    includeVendorTiers,
    evaluateActiveSurface,
  ]);

  const handleSelectSurface = useCallback(
    (surfaceId: string) => {
      setSelectedSurfaceId(surfaceId);
      setActiveFilter("all");
      const next = new URLSearchParams(searchParams);
      next.set("surface", surfaceId);
      next.delete("target");
      next.delete("agent");
      setSearchParams(next, { replace: true });
    },
    [searchParams, setSearchParams]
  );

  const handleSelectProject = useCallback(
    (projectId: string) => {
      setSelectedProjectId(projectId);
      const next = new URLSearchParams(searchParams);
      if (projectId) {
        next.set("project", projectId);
      } else {
        next.delete("project");
      }
      setSearchParams(next, { replace: true });
    },
    [searchParams, setSearchParams]
  );

  const handleRefresh = useCallback(() => {
    const current = latestQueryRef.current;
    void evaluateActiveSurface(
      current.surfaceId,
      current.projectId,
      current.includeVendorTiers
    );
  }, [evaluateActiveSurface]);

  const handleReconcilePointers = useCallback(async () => {
    if (reconciling) return;
    setReconciling(true);
    try {
      const result = await reconcileGlobalPointersForEffectiveLoad();
      // Shared cross-app invalidation survives unmount (`CODEX-W8-W3-20`).
      notifySyncInboxChanged();
      if (!mountedRef.current) return;

      const skippedTargets = result.skipped_targets ?? [];
      const warnings = result.unverified_warnings ?? [];
      if (skippedTargets.length > 0 || warnings.length > 0) {
        const detailParts = [
          ...skippedTargets.map((s) => `${s.display_name}: ${s.reason}`),
          ...warnings,
        ];
        toast.warning(
          t("effectiveLoad.toasts.reconciledWithWarnings", {
            checked: result.deployments_checked,
            updated: result.updated_count,
            skipped: skippedTargets.length,
            warnings: warnings.length,
            details: detailParts.join("; "),
            defaultValue:
              "Reconciled {{checked}} deployment pointers ({{updated}} updated), with {{skipped}} skipped target(s) and {{warnings}} warning(s): {{details}}",
          })
        );
      } else {
        toast.success(
          t("effectiveLoad.toasts.reconciled", {
            checked: result.deployments_checked,
            updated: result.updated_count,
            defaultValue:
              "Reconciled {{checked}} deployment pointers ({{updated}} updated).",
          })
        );
      }

      const current = latestQueryRef.current;
      if (current.surfaceId) {
        await evaluateActiveSurface(
          current.surfaceId,
          current.projectId,
          current.includeVendorTiers
        );
      }
    } catch (error) {
      if (mountedRef.current) {
        toast.error(
          getErrorMessage(
            error,
            t("effectiveLoad.errors.reconcileFailed", {
              defaultValue: "Failed to reconcile deployment pointers.",
            })
          )
        );
      }
    } finally {
      if (mountedRef.current) {
        setReconciling(false);
      }
    }
  }, [reconciling, t, evaluateActiveSurface]);

  const handleRunRemediation = useCallback(
    async (hint: EffectiveLoadActionHint, entry: EffectiveSkillEntryDto) => {
      if (hint.action === "open_skill_detail") {
        openSkillDetailById?.(hint.skill_id);
        navigate("/my-skills");
        return;
      }

      if (hint.action === "inspect_shadow_diff") {
        const currentReport = visibleReport;
        const winnerEntry = currentReport?.entries.find(
          (candidate) => candidate.path === hint.winner_path
        );
        setShadowDiffTarget({
          skillName: entry.frontmatter_name,
          winnerPath: hint.winner_path,
          shadowedPath: hint.shadowed_path,
          sourceRootLabel: entry.source_root_label,
          entryStatus: entry.status,
          collisionPolicy:
            currentReport?.collision_policy ?? "first_wins_by_name",
          winnerStatus: winnerEntry?.status ?? null,
          isVendorTier: entry.is_vendor_tier,
        });
        return;
      }

      const actionKey = getRemediationActionKey(hint);
      const resourceKeys = getRemediationResourceKeys(hint, entry);
      if (
        busyActionKeysRef.current.has(actionKey) ||
        resourceKeys.some((k) => (busyResourceCountsRef.current.get(k) ?? 0) > 0)
      ) {
        return;
      }

      busyActionKeysRef.current.add(actionKey);
      setBusyActionKeys(new Set(busyActionKeysRef.current));
      for (const k of resourceKeys) {
        busyResourceCountsRef.current.set(
          k,
          (busyResourceCountsRef.current.get(k) ?? 0) + 1
        );
      }
      setBusyResourceKeys(new Set(busyResourceCountsRef.current.keys()));

      try {
        let shouldRefreshLibrary = false;
        let showCompletionToast: (() => void) | null = null;

        switch (hint.action) {
          case "undeploy_from_target": {
            await undeploySkillFromTargetForEffectiveLoad(
              hint.skill_id,
              hint.target_id
            );
            notifySyncInboxChanged();
            shouldRefreshLibrary = true;
            showCompletionToast = () =>
              toast.success(
                t("effectiveLoad.toasts.undeployed", {
                  skill: entry.frontmatter_name,
                  target: hint.target_label,
                  defaultValue: "Undeployed {{skill}} from {{target}}.",
                })
              );
            break;
          }
          case "forget_deployment_db_only": {
            await forgetDeploymentDbOnlyForEffectiveLoad(hint.deployment_id);
            notifySyncInboxChanged();
            shouldRefreshLibrary = true;
            showCompletionToast = () =>
              toast.success(
                t("effectiveLoad.toasts.forgotten", {
                  skill: entry.frontmatter_name,
                  defaultValue:
                    "Forgot deployment record for {{skill}} (disk untouched).",
                })
              );
            break;
          }
          case "relink_deployment": {
            await relinkTrackedDeploymentForEffectiveLoad(hint.deployment_id, {
              expectedLinkTarget:
                hint.expected_link_target ?? entry.link_target ?? null,
              expectBrokenLink:
                hint.expect_broken_link ?? entry.status === "broken_link",
            });
            notifySyncInboxChanged();
            shouldRefreshLibrary = true;
            showCompletionToast = () =>
              toast.success(
                t("effectiveLoad.toasts.relinked", {
                  skill: entry.frontmatter_name,
                  defaultValue: "Re-linked {{skill}} to target.",
                })
              );
            break;
          }
          case "remove_broken_link": {
            await removeBrokenLinkForEffectiveLoad(hint.entry_id);
            notifySyncInboxChanged();
            showCompletionToast = () =>
              toast.success(
                t("effectiveLoad.toasts.brokenLinkRemoved", {
                  skill: entry.frontmatter_name,
                  defaultValue: "Removed broken link for {{skill}}.",
                })
              );
            break;
          }
          case "scan_target": {
            const summary = await scanTargetForEffectiveLoad(hint.target_id);
            notifySyncInboxChanged();
            const targetLabel = summary?.display_name || hint.target_label;
            if (summary?.skipped_offline) {
              showCompletionToast = () =>
                toast.warning(
                  t("effectiveLoad.toasts.targetScanOffline", {
                    target: targetLabel,
                    reason: summary.skip_reason ?? "offline",
                    defaultValue:
                      "Skipped {{target}}: target is offline ({{reason}}).",
                  })
                );
            } else if (summary && summary.complete === false) {
              showCompletionToast = () =>
                toast.warning(
                  t("effectiveLoad.toasts.targetScanPartial", {
                    target: targetLabel,
                    reason: summary.skip_reason ?? "incomplete walk",
                    defaultValue: "Partially scanned {{target}} ({{reason}}).",
                  })
                );
            } else {
              showCompletionToast = () =>
                toast.success(
                  t("effectiveLoad.toasts.targetScanned", {
                    target: targetLabel,
                    defaultValue: "Scanned {{target}}.",
                  })
                );
            }
            break;
          }
        }

        // Cross-app library refresh survives unmount (`CODEX-W8-W3-20`);
        // view-local toasts and surface re-evaluation run ONLY while mounted.
        const libraryRefreshPromise = shouldRefreshLibrary
          ? Promise.resolve(refreshManagedSkills?.()).catch(() => {})
          : null;

        if (!mountedRef.current) return;

        showCompletionToast?.();

        const current = latestQueryRef.current;
        if (current.surfaceId) {
          await evaluateActiveSurface(
            current.surfaceId,
            current.projectId,
            current.includeVendorTiers
          );
        }
        if (libraryRefreshPromise) {
          await libraryRefreshPromise;
        }
      } catch (error) {
        if (mountedRef.current) {
          toast.error(
            getErrorMessage(
              error,
              t("effectiveLoad.errors.remediationFailed", {
                defaultValue: "Remediation action failed.",
              })
            )
          );
        }
      } finally {
        busyActionKeysRef.current.delete(actionKey);
        for (const k of resourceKeys) {
          const next = (busyResourceCountsRef.current.get(k) ?? 1) - 1;
          if (next <= 0) {
            busyResourceCountsRef.current.delete(k);
          } else {
            busyResourceCountsRef.current.set(k, next);
          }
        }
        if (mountedRef.current) {
          setBusyActionKeys(new Set(busyActionKeysRef.current));
          setBusyResourceKeys(new Set(busyResourceCountsRef.current.keys()));
        }
      }
    },
    [
      openSkillDetailById,
      navigate,
      visibleReport,
      t,
      evaluateActiveSurface,
      refreshManagedSkills,
    ]
  );

  const filteredEntries = useMemo(() => {
    if (!visibleReport) return [];
    return visibleReport.entries.filter(
      (entry) =>
        matchesFilter(entry, activeFilter) && matchesSearch(entry, searchQuery)
    );
  }, [visibleReport, activeFilter, searchQuery]);

  const hasActiveFilters =
    activeFilter !== "all" || searchQuery.trim().length > 0;

  return (
    <div className="app-page">
      <div className="app-page-header flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="app-page-title">
            {t("effectiveLoad.title", { defaultValue: "Effective Load" })}
          </h1>
          <p className="app-page-subtitle">
            {t("effectiveLoad.subtitle", {
              defaultValue:
                "Inspect the exact skills, precedence shadows, vendor tiers, and estimated prompt listing budget each agent surface loads.",
            })}
          </p>
        </div>
        {visibleReport?.project_name && (
          <span
            data-testid="active-project-badge"
            className="app-badge border-blue-500/30 bg-blue-500/10 text-blue-700 dark:text-blue-300"
          >
            {t("effectiveLoad.controls.projectOverlayBadge", {
              project: visibleReport.project_name,
              defaultValue: "Project overlay: {{project}}",
            })}
          </span>
        )}
      </div>

      <EffectiveLoadSurfaceBar
        surfaces={surfaces}
        selectedSurfaceId={selectedSurfaceId}
        onSelectSurface={handleSelectSurface}
        projects={projects}
        selectedProjectId={selectedProjectId}
        onSelectProject={handleSelectProject}
        includeVendorTiers={includeVendorTiers}
        onToggleVendorTiers={() => setIncludeVendorTiers((prev) => !prev)}
        onRefresh={handleRefresh}
        onReconcilePointers={() => void handleReconcilePointers()}
        onOpenConfigure={() => setConfigureOpen(true)}
        loading={loadingSurfaces || loadingReport}
        reconciling={reconciling}
      />

      {loadError && (
        <section
          role="alert"
          data-testid="effective-load-error"
          className="app-panel flex flex-wrap items-center justify-between gap-3 border-red-500/40 bg-red-500/10 p-4 text-[13px] text-primary"
        >
          <div className="flex items-start gap-2.5">
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-red-600 dark:text-red-400" />
            <div>
              <p className="font-medium">
                {t("effectiveLoad.errors.bannerTitle", {
                  defaultValue: "Could not load effective-load report",
                })}
              </p>
              <p className="mt-0.5 font-mono text-[12px] text-secondary">
                {loadError}
              </p>
            </div>
          </div>
          <button
            type="button"
            onClick={() => {
              if (surfaces.length === 0) {
                void loadSurfaces();
              } else {
                handleRefresh();
              }
            }}
            className="app-toolbar-button app-toolbar-button-secondary h-8 px-3 text-[12px]"
          >
            {t("common.retry", { defaultValue: "Retry" })}
          </button>
        </section>
      )}

      {(loadingSurfaces || loadingReport) && !visibleReport && !loadError ? (
        <div
          data-testid="effective-load-loading"
          className="flex items-center gap-2 py-8 text-[13px] text-muted"
        >
          <Loader2 className="h-4 w-4 animate-spin" />
          {t("common.loading", { defaultValue: "Loading..." })}
        </div>
      ) : !loadingSurfaces && surfaces.length === 0 && !loadError ? (
        <section className="app-panel p-6 text-center text-[13px] text-muted">
          {t("effectiveLoad.emptySurfaces", {
            defaultValue:
              "No visible agent surfaces found. Open Configure Surfaces to unhide hidden runtimes.",
          })}
        </section>
      ) : null}

      {visibleReport && (
        <div
          role="tabpanel"
          aria-labelledby={
            selectedSurfaceId ? `surface-tab-${selectedSurfaceId}` : undefined
          }
          className="space-y-4"
        >
          {/* Non-alarming Incomplete / Non-Waking Roots Banner */}
          {visibleReport.incomplete_roots.length > 0 && (
            <section
              data-testid="incomplete-roots-banner"
              className="app-panel border-amber-500/30 bg-amber-500/10 p-4"
            >
              <div className="flex items-start gap-2.5">
                <Info className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
                <div className="min-w-0 flex-1 space-y-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <h2 className="text-[13px] font-semibold text-primary">
                      {t("effectiveLoad.incompleteRoots.title", {
                        count: visibleReport.incomplete_roots.length,
                        defaultValue:
                          "{{count}} root(s) skipped or partially evaluated",
                      })}
                    </h2>
                    <span className="text-[12px] text-muted">
                      {t("effectiveLoad.incompleteRoots.subtitle", {
                        defaultValue:
                          "Stopped WSL distros and unreadable configs are never woken or mutated automatically.",
                      })}
                    </span>
                  </div>
                  <ul className="space-y-1.5">
                    {visibleReport.incomplete_roots.map((reason, idx) => (
                      <li
                        key={`${reason.root_label}-${reason.kind}-${idx}`}
                        className="rounded-lg border border-amber-500/20 bg-surface/80 px-3 py-2 text-[12px]"
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-medium text-primary">
                            {reason.root_label}
                          </span>
                          <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 font-mono text-[11px] text-amber-700 dark:text-amber-300">
                            {reason.kind}
                          </span>
                          {reason.path && (
                            <span
                              className="truncate font-mono text-[11px] text-muted"
                              title={reason.path}
                            >
                              {compactHomePath(reason.path)}
                            </span>
                          )}
                        </div>
                        <p className="mt-1 text-secondary">{reason.message}</p>
                      </li>
                    ))}
                  </ul>
                </div>
              </div>
            </section>
          )}

          <EffectiveLoadBudgetStrip
            report={visibleReport}
            activeFilter={activeFilter}
            onSelectFilter={setActiveFilter}
            searchQuery={searchQuery}
            onSearchChange={setSearchQuery}
            filteredCount={filteredEntries.length}
          />

          <EffectiveLoadPrecedenceStack roots={visibleReport.roots} />

          <EffectiveLoadEntriesTable
            entries={filteredEntries}
            collisionPolicy={visibleReport.collision_policy}
            busyActionKeys={busyActionKeys}
            busyResourceKeys={busyResourceKeys}
            onRunRemediation={(hint, entry) =>
              void handleRunRemediation(hint, entry)
            }
            hasActiveFilters={hasActiveFilters}
            onClearFilters={() => {
              setActiveFilter("all");
              setSearchQuery("");
            }}
          />
        </div>
      )}

      <ShadowDiffModal
        target={shadowDiffTarget}
        onClose={() => setShadowDiffTarget(null)}
      />

      <SurfaceOverridesModal
        open={configureOpen}
        initialSurfaceId={selectedSurfaceId}
        onClose={() => setConfigureOpen(false)}
        onSaved={async () => {
          const freshSurfaces = await loadSurfaces();
          const current = latestQueryRef.current;
          const stillVisible =
            current.surfaceId !== null &&
            freshSurfaces.some((s) => s.surface_id === current.surfaceId);
          if (stillVisible) {
            await evaluateActiveSurface(
              current.surfaceId,
              current.projectId,
              current.includeVendorTiers
            );
          } else {
            const fallbackId = freshSurfaces[0]?.surface_id ?? null;
            if (fallbackId) {
              handleSelectSurface(fallbackId);
            } else {
              // Invalidate any in-flight evaluation and clear stale report
              // immediately when hiding the last visible surface (`CODEX-W8-W3-2`).
              evalEpochRef.current += 1;
              setSelectedSurfaceId(null);
              setReport(null);
              setReportQueryKey(null);
              setLoadingReport(false);
            }
          }
        }}
      />
    </div>
  );
}
