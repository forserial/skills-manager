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
  relinkSkillToTargetForEffectiveLoad,
  removeBrokenLinkForEffectiveLoad,
  resolveInitialSurfaceId,
  scanTargetForEffectiveLoad,
  undeploySkillFromTargetForEffectiveLoad,
  type AgentSurfaceSpec,
  type EffectiveLoadActionHint,
  type EffectiveLoadReportDto,
  type EffectiveSkillEntryDto,
} from "../lib/effectiveLoadApi";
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
  matchesFilter,
  matchesSearch,
  type EffectiveLoadFilterKey,
} from "../components/effective-load/labels";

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

  const surfaceListEpochRef = useRef(0);
  const evalEpochRef = useRef(0);
  const searchParamsKey = searchParams.toString();

  const loadSurfaces = useCallback(async (): Promise<AgentSurfaceSpec[]> => {
    const epoch = ++surfaceListEpochRef.current;
    setLoadingSurfaces(true);
    try {
      const list = await listEffectiveLoadSurfaces(false);
      if (epoch !== surfaceListEpochRef.current) return [];
      setSurfaces(list);
      setSurfacesLoaded(true);
      setLoadError(null);
      return list;
    } catch (error) {
      if (epoch !== surfaceListEpochRef.current) return [];
      setSurfacesLoaded(true);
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
      if (epoch === surfaceListEpochRef.current) {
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
      if (!surfaceId) {
        setReport(null);
        return;
      }
      const epoch = ++evalEpochRef.current;
      setLoadingReport(true);
      try {
        const nextReport = await evaluateEffectiveLoadSurface({
          surfaceId,
          projectId: projectId || null,
          includeVendorTiers: withVendorTiers,
        });
        if (epoch !== evalEpochRef.current) return;
        setReport(nextReport);
        setLoadError(null);
      } catch (error) {
        if (epoch !== evalEpochRef.current) return;
        setLoadError(
          getErrorMessage(
            error,
            t("effectiveLoad.errors.evaluateFailed", {
              defaultValue: "Failed to evaluate effective load.",
            })
          )
        );
      } finally {
        if (epoch === evalEpochRef.current) {
          setLoadingReport(false);
        }
      }
    },
    [t]
  );

  useEffect(() => {
    if (!selectedSurfaceId) return;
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
    void evaluateActiveSurface(
      selectedSurfaceId,
      selectedProjectId,
      includeVendorTiers
    );
  }, [
    evaluateActiveSurface,
    selectedSurfaceId,
    selectedProjectId,
    includeVendorTiers,
  ]);

  const handleReconcilePointers = useCallback(async () => {
    if (reconciling) return;
    setReconciling(true);
    try {
      const result = await reconcileGlobalPointersForEffectiveLoad();
      toast.success(
        t("effectiveLoad.toasts.reconciled", {
          checked: result.deployments_checked,
          updated: result.updated_count,
          defaultValue:
            "Reconciled {{checked}} deployment pointers ({{updated}} updated).",
        })
      );
      await evaluateActiveSurface(
        selectedSurfaceId,
        selectedProjectId,
        includeVendorTiers
      );
    } catch (error) {
      toast.error(
        getErrorMessage(
          error,
          t("effectiveLoad.errors.reconcileFailed", {
            defaultValue: "Failed to reconcile deployment pointers.",
          })
        )
      );
    } finally {
      setReconciling(false);
    }
  }, [
    reconciling,
    t,
    evaluateActiveSurface,
    selectedSurfaceId,
    selectedProjectId,
    includeVendorTiers,
  ]);

  const handleRunRemediation = useCallback(
    async (hint: EffectiveLoadActionHint, entry: EffectiveSkillEntryDto) => {
      if (hint.action === "open_skill_detail") {
        openSkillDetailById?.(hint.skill_id);
        navigate("/my-skills");
        return;
      }

      if (hint.action === "inspect_shadow_diff") {
        setShadowDiffTarget({
          skillName: entry.frontmatter_name,
          winnerPath: hint.winner_path,
          shadowedPath: hint.shadowed_path,
          sourceRootLabel: entry.source_root_label,
        });
        return;
      }

      const actionKey = getRemediationActionKey(hint);
      if (busyActionKeysRef.current.has(actionKey)) return;

      busyActionKeysRef.current.add(actionKey);
      setBusyActionKeys(new Set(busyActionKeysRef.current));

      try {
        let shouldRefreshLibrary = false;

        switch (hint.action) {
          case "undeploy_from_target": {
            await undeploySkillFromTargetForEffectiveLoad(
              hint.skill_id,
              hint.target_id
            );
            shouldRefreshLibrary = true;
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
            shouldRefreshLibrary = true;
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
            await relinkSkillToTargetForEffectiveLoad(
              hint.skill_id,
              hint.target_id
            );
            shouldRefreshLibrary = true;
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
            toast.success(
              t("effectiveLoad.toasts.brokenLinkRemoved", {
                skill: entry.frontmatter_name,
                defaultValue: "Removed broken link for {{skill}}.",
              })
            );
            break;
          }
          case "scan_target": {
            await scanTargetForEffectiveLoad(hint.target_id);
            toast.success(
              t("effectiveLoad.toasts.targetScanned", {
                target: hint.target_label,
                defaultValue: "Scanned {{target}}.",
              })
            );
            break;
          }
        }

        await evaluateActiveSurface(
          selectedSurfaceId,
          selectedProjectId,
          includeVendorTiers
        );
        if (shouldRefreshLibrary) {
          await refreshManagedSkills?.();
        }
      } catch (error) {
        toast.error(
          getErrorMessage(
            error,
            t("effectiveLoad.errors.remediationFailed", {
              defaultValue: "Remediation action failed.",
            })
          )
        );
      } finally {
        busyActionKeysRef.current.delete(actionKey);
        setBusyActionKeys(new Set(busyActionKeysRef.current));
      }
    },
    [
      openSkillDetailById,
      navigate,
      t,
      evaluateActiveSurface,
      selectedSurfaceId,
      selectedProjectId,
      includeVendorTiers,
      refreshManagedSkills,
    ]
  );

  const filteredEntries = useMemo(() => {
    if (!report) return [];
    return report.entries.filter(
      (entry) =>
        matchesFilter(entry, activeFilter) && matchesSearch(entry, searchQuery)
    );
  }, [report, activeFilter, searchQuery]);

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
        {report?.project_name && (
          <span
            data-testid="active-project-badge"
            className="app-badge border-blue-500/30 bg-blue-500/10 text-blue-700 dark:text-blue-300"
          >
            {t("effectiveLoad.controls.projectOverlayBadge", {
              project: report.project_name,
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

      {loadingSurfaces && !report ? (
        <div className="flex items-center gap-2 py-8 text-[13px] text-muted">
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

      {report && (
        <div
          role="tabpanel"
          aria-labelledby={
            selectedSurfaceId ? `surface-tab-${selectedSurfaceId}` : undefined
          }
          className="space-y-4"
        >
          {/* Non-alarming Incomplete / Non-Waking Roots Banner */}
          {report.incomplete_roots.length > 0 && (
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
                        count: report.incomplete_roots.length,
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
                    {report.incomplete_roots.map((reason, idx) => (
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
            report={report}
            activeFilter={activeFilter}
            onSelectFilter={setActiveFilter}
            searchQuery={searchQuery}
            onSearchChange={setSearchQuery}
            filteredCount={filteredEntries.length}
          />

          <EffectiveLoadPrecedenceStack roots={report.roots} />

          <EffectiveLoadEntriesTable
            entries={filteredEntries}
            busyActionKeys={busyActionKeys}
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
          const stillVisible =
            selectedSurfaceId !== null &&
            freshSurfaces.some((s) => s.surface_id === selectedSurfaceId);
          if (stillVisible) {
            await evaluateActiveSurface(
              selectedSurfaceId,
              selectedProjectId,
              includeVendorTiers
            );
          } else {
            const fallbackId = freshSurfaces[0]?.surface_id ?? null;
            if (fallbackId) {
              handleSelectSurface(fallbackId);
            } else {
              setSelectedSurfaceId(null);
              setReport(null);
            }
          }
        }}
      />
    </div>
  );
}
