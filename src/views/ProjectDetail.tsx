import { useState, useEffect, useCallback, useMemo, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useParams, useNavigate, useSearchParams } from "react-router-dom";
import {
  FolderOpen,
  Search,
  LayoutGrid,
  List,
  RefreshCw,
  FileText,
  Download,
  Upload,
  RotateCcw,
  Layers,
  X,
  Loader2,
  Trash2,
  SquareCheck,
  Square,
  Plus,
  CircleSlash,
  CheckCircle2,
  Circle,
  GitMerge,
  Inbox,
  Link2,
  Tag,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { useSkillViewMode } from "../hooks/useSkillViewMode";
import { useMultiSelect } from "../hooks/useMultiSelect";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { MultiSelectToolbar } from "../components/MultiSelectToolbar";
import { BatchTagDialog } from "../components/BatchTagDialog";
import { DetailSheet } from "../components/DetailSheet";
import { AgentToggleSection, type AgentToggleItem } from "../components/AgentToggleSection";
import { ToggleSwitch } from "../components/ToggleSwitch";
import { ProjectAgentDots } from "../components/ProjectAgentDots";
import { PresetBar } from "../components/PresetBar";
import { SkillMarkdown } from "../components/SkillMarkdown";
import { DocumentDiffViewer } from "../components/DocumentDiffViewer";
import { getTagActiveColor, getTagColor, pruneStaleTagFilters, UNTAGGED_FILTER } from "../lib/skillTags";
import { enabledInstalledAgentKeys, getDefaultExportAgents } from "../lib/exportAgents";
import { cn } from "../utils";
import * as api from "../lib/tauri";
import type { ProjectSkill, ManagedSkill, ProjectAgentTarget } from "../lib/tauri";
import {
  convertCopyToSymlink,
  getProjectDetail,
  listDeploymentTargets,
  mergeWithTarget,
  pullFromTarget,
  pushToTarget,
  removeRedundantProjectSkill,
  scanDeploymentTarget,
  type DeploymentOverlapDto,
  type DeploymentTargetRecord,
  type NameCollisionDto,
  type ProjectSkillWithSync,
  type TargetFileResolution,
  type TargetSyncState,
} from "../lib/targetSyncApi";
import { TargetPresetBindingsBar } from "../components/presets/TargetPresetBindingsBar";
import { notifyPresetBindingsChanged } from "../lib/presetStatus";
import {
  notifySyncInboxChanged,
  onSyncInboxChanged,
  openSyncInbox,
} from "../components/sync-inbox/inboxEvents";
import { ProjectDiagnosticsBanner } from "./project-detail/ProjectDiagnosticsBanner";
import { MergeConflictDialog, type MergeConflictState } from "./project-detail/MergeConflictDialog";
import {
  canConvertProjectVariantToSymlink,
  formatVariantTargetLabel,
  getExactSyncBadgeMeta,
  getSkillDiagnosticsFlags,
  isTrackedDeploymentVariant,
  pickPrimarySyncVariant,
  resolveGroupExactSyncState,
} from "./project-detail/projectSyncHelpers";
import { getErrorMessage, isAppError } from "../lib/error";
import { normalizeSkillSearch, skillSearchMatches } from "../lib/skillSearch";
import { useRevealProjectFolder } from "../hooks/useRevealProjectFolder";
import { AddSkillsSheet } from "../components/AddSkillsSheet";
const projectLastUsedAgentsKey = (projectId: string) =>
  `project_last_used_export_agents:${projectId}`;

interface ProjectSkillGroup {
  id: string;
  name: string;
  dir_name: string;
  relative_path: string;
  description: string | null;
  files: string[];
  variants: ProjectSkillWithSync[];
  enabledCount: number;
  totalCount: number;
  primaryVariant: ProjectSkillWithSync;
  status: ProjectSkill["sync_status"];
  exactSyncState: TargetSyncState | null;
  primarySyncVariant: ProjectSkillWithSync | null;
  tags: string[];
  centerSkillIds: string[];
}

function getSyncStatusMeta(t: (key: string) => string, status: ProjectSkill["sync_status"]) {
  switch (status) {
    case "in_sync":
      return {
        label: t("project.syncStatus.inSync"),
        className: "bg-emerald-500/10 text-emerald-600 dark:text-emerald-400",
      };
    case "project_newer":
      return {
        label: t("project.syncStatus.projectNewer"),
        className: "bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "center_newer":
      return {
        label: t("project.syncStatus.centerNewer"),
        className: "bg-sky-500/10 text-sky-700 dark:text-sky-300",
      };
    case "diverged":
      return {
        label: t("project.syncStatus.diverged"),
        className: "bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    default:
      return {
        label: t("project.syncStatus.projectOnly"),
        className: "bg-surface-hover text-muted",
      };
  }
}

function getAssignedAgents(variants: ProjectSkill[]) {
  return Array.from(new Set(variants.map((variant) => variant.agent))).sort();
}

function getAgentDotTargets(variants: ProjectSkill[]) {
  const seen = new Set<string>();
  const targets: { key: string; display_name: string }[] = [];
  for (const v of variants) {
    if (!seen.has(v.agent)) {
      seen.add(v.agent);
      targets.push({ key: v.agent, display_name: v.agent_display_name });
    }
  }
  return targets;
}

function getGroupStatus(variants: ProjectSkill[]): ProjectSkill["sync_status"] {
  const priority: ProjectSkill["sync_status"][] = [
    "diverged",
    "project_newer",
    "center_newer",
    "project_only",
    "in_sync",
  ];
  for (const status of priority) {
    if (variants.some((variant) => variant.sync_status === status)) {
      return status;
    }
  }
  return "project_only";
}

export function ProjectDetail() {
  const { id } = useParams<{ id: string }>();
  if (!id) return null;
  // Key by project ID so switching /project/:id routes immediately unmounts the
  // previous project's overlaps, dialogs, confirmations, and in-flight UI state.
  return <ProjectDetailInner key={id} projectId={id} />;
}

function ProjectDetailInner({ projectId }: { projectId: string }) {
  const id = projectId;
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const requestedTargetId = searchParams.get("target");
  const { t } = useTranslation();
  const { label: revealLabel, reveal: revealProjectFolder } = useRevealProjectFolder();
  const { projects, presets, managedSkills, refreshManagedSkills, refreshPresets, refreshProjects } = useApp();
  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  const [loadedProjectId, setLoadedProjectId] = useState<string | null>(null);
  const [skills, setSkills] = useState<ProjectSkillWithSync[]>([]);
  const [overlaps, setOverlaps] = useState<DeploymentOverlapDto[]>([]);
  const [nameCollisions, setNameCollisions] = useState<NameCollisionDto[]>([]);
  const [removingOverlapKey, setRemovingOverlapKey] = useState<string | null>(null);
  const [overlapConfirm, setOverlapConfirm] = useState<{
    overlap: DeploymentOverlapDto;
    discardEdits: boolean;
    conflictDetails?: string[];
  } | null>(null);
  const overlapConfirmKeepOpenRef = useRef(false);
  const [exactSyncBusyKey, setExactSyncBusyKey] = useState<string | null>(null);
  const [mergeConflictState, setMergeConflictState] = useState<MergeConflictState | null>(null);
  const mergeRevisionRef = useRef(0);
  const [submittingMerge, setSubmittingMerge] = useState(false);
  const [forceConfirm, setForceConfirm] = useState<{
    mode: "pull" | "push";
    deploymentId: string;
    skillName: string;
    targetLabel?: string | null;
  } | null>(null);
  const [projectAgentTargets, setProjectAgentTargets] = useState<ProjectAgentTarget[]>([]);
  const [projectDeploymentTargets, setProjectDeploymentTargets] = useState<DeploymentTargetRecord[]>([]);
  const [selectedProjectTargetId, setSelectedProjectTargetId] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [viewMode, setViewMode] = useSkillViewMode();
  const [filterMode, setFilterMode] = useState<"all" | "enabled" | "disabled">("all");
  const [search, setSearch] = useState("");
  const [tagFilters, setTagFilters] = useState<Set<string>>(new Set());
  const [detailSkill, setDetailSkill] = useState<ProjectSkillGroup | null>(null);
  const [docContent, setDocContent] = useState<string | null>(null);
  const [docLoading, setDocLoading] = useState(false);
  const [centerDocContent, setCenterDocContent] = useState<string | null>(null);
  const [centerDocLoading, setCenterDocLoading] = useState(false);
  const [updatingCenterSkill, setUpdatingCenterSkill] = useState<string | null>(null);
  const [updatingProjectSkill, setUpdatingProjectSkill] = useState<string | null>(null);
  const [batchUpdatingCenter, setBatchUpdatingCenter] = useState(false);
  const [batchUpdatingProject, setBatchUpdatingProject] = useState(false);
  const [togglingSkill, setTogglingSkill] = useState<string | null>(null);
  const [togglingAgentTarget, setTogglingAgentTarget] = useState<{ skillKey: string; agent: string } | null>(null);
  const [showExportDialog, setShowExportDialog] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<ProjectSkillGroup | null>(null);
  const [unsyncedRemoval, setUnsyncedRemoval] = useState<{
    details: string[];
    alsoRemoved: number;
  } | null>(null);
  const unsyncedRemovalResolve = useRef<((confirmed: boolean) => void) | null>(null);
  const [batchDeleteConfirm, setBatchDeleteConfirm] = useState(false);
  const [batchTagDialogOpen, setBatchTagDialogOpen] = useState(false);
  const [batchToggling, setBatchToggling] = useState(false);
  const PROJECT_ADD_CALLOUT_KEY = "skills-manager.projectAddCalloutDismissed";
  const [showAddCallout, setShowAddCallout] = useState(() => {
    try {
      return localStorage.getItem(PROJECT_ADD_CALLOUT_KEY) !== "1";
    } catch {
      return false;
    }
  });
  const dismissAddCallout = () => {
    setShowAddCallout(false);
    try {
      localStorage.setItem(PROJECT_ADD_CALLOUT_KEY, "1");
    } catch {
      // ignore
    }
  };

  const project = projects.find((p) => p.id === id);
  const getSkillKey = useCallback((skill: Pick<ProjectSkillGroup, "id">) => {
    return skill.id;
  }, []);

  // Scanning a project is slow enough that overlapping loads can land out of
  // order. Guard commits with both `aliveRef` and a monotonic request sequence.
  const skillsRequestRef = useRef(0);
  const loadSkills = useCallback(async () => {
    const activeProjectId = id;
    const requestId = ++skillsRequestRef.current;
    setLoading(true);
    try {
      const detail = await getProjectDetail(activeProjectId);
      if (!aliveRef.current || skillsRequestRef.current !== requestId) return;
      if (detail && Array.isArray(detail.skills)) {
        setSkills(detail.skills);
        setOverlaps(Array.isArray(detail.overlaps) ? detail.overlaps : []);
        setNameCollisions(Array.isArray(detail.name_collisions) ? detail.name_collisions : []);
        setProjectAgentTargets(Array.isArray(detail.agents) ? detail.agents : []);
        setLoadedProjectId(activeProjectId);
        return;
      }
      const [fallback, fallbackTargets] = await Promise.all([
        api.getProjectSkills(activeProjectId),
        api.getProjectAgentTargets(activeProjectId).catch(() => [] as ProjectAgentTarget[]),
      ]);
      if (aliveRef.current && skillsRequestRef.current === requestId) {
        setSkills(fallback);
        setOverlaps([]);
        setNameCollisions([]);
        setProjectAgentTargets(fallbackTargets);
        setLoadedProjectId(activeProjectId);
      }
    } catch (e) {
      try {
        const [fallback, fallbackTargets] = await Promise.all([
          api.getProjectSkills(activeProjectId),
          api.getProjectAgentTargets(activeProjectId).catch(() => [] as ProjectAgentTarget[]),
        ]);
        if (aliveRef.current && skillsRequestRef.current === requestId) {
          setSkills(fallback);
          setOverlaps([]);
          setNameCollisions([]);
          setProjectAgentTargets(fallbackTargets);
          setLoadedProjectId(activeProjectId);
        }
      } catch {
        console.error("Failed to load project skills:", e);
      }
    } finally {
      if (aliveRef.current && skillsRequestRef.current === requestId) setLoading(false);
    }
  }, [id]);

  useEffect(() => {
    void loadSkills();
  }, [loadSkills]);

  useEffect(() => {
    let active = true;
    listDeploymentTargets()
      .then((targets) => {
        if (!active || !Array.isArray(targets)) return;
        const matching = targets.filter((target) => target.project_id === id);
        setProjectDeploymentTargets(matching);
        setSelectedProjectTargetId((prev) => {
          if (requestedTargetId && matching.some((target) => target.id === requestedTargetId)) {
            return requestedTargetId;
          }
          if (prev && matching.some((target) => target.id === prev)) {
            return prev;
          }
          return matching[0]?.id ?? null;
        });
      })
      .catch(() => {
        if (active) {
          setProjectDeploymentTargets([]);
          setSelectedProjectTargetId(null);
        }
      });
    return () => {
      active = false;
    };
  }, [id, requestedTargetId]);

  useEffect(() => {
    if (!requestedTargetId || projectDeploymentTargets.length === 0) return;
    if (projectDeploymentTargets.some((target) => target.id === requestedTargetId)) {
      setSelectedProjectTargetId(requestedTargetId);
    }
  }, [requestedTargetId, projectDeploymentTargets]);

  useEffect(() => {
    return onSyncInboxChanged(() => {
      if (aliveRef.current) {
        void loadSkills();
      }
    });
  }, [loadSkills]);

  useEffect(() => {
    if (!project && !loading) {
      navigate("/");
    }
  }, [project, loading, navigate]);

  const groupedSkills = useMemo<ProjectSkillGroup[]>(() => {
    const groups = new Map<string, ProjectSkillGroup>();
    for (const skill of skills) {
      const key = skill.relative_path.toLowerCase();
      const existing = groups.get(key);
      if (existing) {
        existing.variants.push(skill);
        existing.enabledCount += skill.enabled ? 1 : 0;
        existing.totalCount += 1;
        existing.files = Array.from(new Set([...existing.files, ...skill.files])).sort();
        existing.tags = Array.from(new Set([...existing.tags, ...skill.tags])).sort((a, b) => a.localeCompare(b));
        if (skill.center_skill_id && !existing.centerSkillIds.includes(skill.center_skill_id)) {
          existing.centerSkillIds.push(skill.center_skill_id);
          existing.centerSkillIds.sort((a, b) => a.localeCompare(b));
        }
        if (!existing.description && skill.description) {
          existing.description = skill.description;
        }
        continue;
      }
      groups.set(key, {
        id: key,
        name: skill.name,
        dir_name: skill.dir_name,
        relative_path: skill.relative_path,
        description: skill.description,
        files: [...skill.files],
        variants: [skill],
        enabledCount: skill.enabled ? 1 : 0,
        totalCount: 1,
        primaryVariant: skill,
        status: skill.sync_status,
        exactSyncState: skill.exact_sync_state ?? null,
        primarySyncVariant: skill.deployment_id ? skill : null,
        tags: [...skill.tags].sort((a, b) => a.localeCompare(b)),
        centerSkillIds: skill.center_skill_id ? [skill.center_skill_id] : [],
      });
    }
    return Array.from(groups.values())
      .map((group) => {
        const sortedVariants = [...group.variants].sort((a, b) =>
          a.agent_display_name.localeCompare(b.agent_display_name)
        );
        return {
          ...group,
          variants: sortedVariants,
          primaryVariant: sortedVariants[0],
          status: getGroupStatus(sortedVariants),
          exactSyncState: resolveGroupExactSyncState(sortedVariants),
          primarySyncVariant: pickPrimarySyncVariant(sortedVariants),
        };
      })
      .sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
  }, [skills]);

  useEffect(() => {
    if (!detailSkill) return;
    const refreshed = groupedSkills.find((skill) => skill.id === detailSkill.id) ?? null;
    if (!refreshed) {
      setDetailSkill(null);
      setDocContent(null);
      return;
    }
    if (refreshed !== detailSkill) {
      setDetailSkill(refreshed);
    }
  }, [detailSkill, groupedSkills]);

  const filtered = useMemo(() => {
    const query = normalizeSkillSearch(search);
    return groupedSkills.filter((skill) => {
      if (!skillSearchMatches(query, [skill.name, skill.description])) return false;
      if (tagFilters.size > 0) {
        const wantUntagged = tagFilters.has(UNTAGGED_FILTER);
        const matchUntagged = wantUntagged && skill.tags.length === 0;
        const matchTag = skill.tags.some((tag) => tagFilters.has(tag));
        if (!matchUntagged && !matchTag) return false;
      }
      if (filterMode === "enabled") return skill.enabledCount > 0;
      if (filterMode === "disabled") return skill.enabledCount === 0;
      return true;
    });
  }, [groupedSkills, search, filterMode, tagFilters]);

  const {
    isMultiSelect, setIsMultiSelect,
    selectedIds,
    toggleSelect,
    isAllSelected,
    anyDisabled,
    handleSelectAll,
    exitMultiSelect,
  } = useMultiSelect({
    items: groupedSkills,
    filtered,
    getKey: getSkillKey,
    isItemActive: (s) => s.enabledCount === s.totalCount,
    filterSignal: JSON.stringify([search, [...tagFilters].sort(), filterMode]),
    scopeSignal: id ?? "",
    escapeEnabled: !batchTagDialogOpen && !batchDeleteConfirm,
  });

  const exportTargets = useMemo(() => {
    if (projectAgentTargets.length > 0) return projectAgentTargets;
    return [{ key: "claude_code", display_name: "Claude Code", enabled: true, installed: true, is_custom: false }];
  }, [projectAgentTargets]);

  const projectSkillDirNamesByAgent = useMemo(() => {
    const map: Record<string, string[]> = {};
    for (const skill of skills) {
      if (!map[skill.agent]) {
        map[skill.agent] = [];
      }
      map[skill.agent].push(skill.relative_path.toLowerCase());
    }
    return map;
  }, [skills]);

  const projectCenterSkillIdsByAgent = useMemo(() => {
    const map: Record<string, string[]> = {};
    for (const skill of skills) {
      if (!skill.center_skill_id) continue;
      if (!map[skill.agent]) {
        map[skill.agent] = [];
      }
      map[skill.agent].push(skill.center_skill_id);
    }
    return map;
  }, [skills]);

  const projectPresetVariants = useMemo(() => {
    const map = new Map<string, ProjectSkill>();
    for (const skill of skills) {
      if (!skill.center_skill_id) continue;
      map.set(`${skill.center_skill_id}::${skill.agent}`, skill);
    }
    return map;
  }, [skills]);

  const findProjectPresetVariant = useCallback(
    (skill: ManagedSkill, agentKey: string) =>
      projectPresetVariants.get(`${skill.id}::${agentKey}`) ?? null,
    [projectPresetVariants]
  );

  const selectedExportAgents = useMemo(() => getDefaultExportAgents(exportTargets), [exportTargets]);

  const [lastUsedExportAgents, setLastUsedExportAgents] = useState<string[] | null>(null);
  useEffect(() => {
    if (!id) return;
    let cancelled = false;
    api.getSettings(projectLastUsedAgentsKey(id))
      .then((raw) => {
        if (cancelled) return;
        if (!raw) {
          setLastUsedExportAgents(null);
          return;
        }
        try {
          const parsed = JSON.parse(raw);
          if (Array.isArray(parsed)) {
            setLastUsedExportAgents(parsed.filter((x): x is string => typeof x === "string"));
            return;
          }
        } catch {
          // fall through
        }
        setLastUsedExportAgents(null);
      })
      .catch(() => {
        if (!cancelled) setLastUsedExportAgents(null);
      });
    return () => {
      cancelled = true;
    };
  }, [id]);

  const handlePersistLastUsedAgents = useCallback(
    (agents: string[]) => {
      setLastUsedExportAgents(agents);
      if (id) {
        void api.setSettings(projectLastUsedAgentsKey(id), JSON.stringify(agents)).catch(() => {});
      }
    },
    [id],
  );

  const initialSheetAgents = useMemo(() => {
    const availableKeys = new Set(enabledInstalledAgentKeys(exportTargets));
    if (lastUsedExportAgents && lastUsedExportAgents.length > 0) {
      const filtered = lastUsedExportAgents.filter((k) => availableKeys.has(k));
      if (filtered.length > 0) return filtered;
    }
    return selectedExportAgents.filter((k) => availableKeys.has(k));
  }, [exportTargets, lastUsedExportAgents, selectedExportAgents]);

  const presetBarAgentKeys = useMemo(() => {
    // The real targets load asynchronously; until they arrive `exportTargets`
    // stands in with a claude_code-only singleton. Applying a preset off that
    // stand-in would deploy to Claude Code alone — the exact failure #400
    // reported — so keep the bar out of the DOM until the targets are real.
    if (projectAgentTargets.length === 0) return [];
    const availableKeys = new Set(enabledInstalledAgentKeys(exportTargets));
    return selectedExportAgents.filter((key) => availableKeys.has(key));
  }, [exportTargets, projectAgentTargets, selectedExportAgents]);

  const enabledCount = groupedSkills.filter((s) => s.enabledCount > 0).length;
  const allTags = useMemo(() => {
    const tags = new Set<string>();
    for (const skill of groupedSkills) {
      for (const tag of skill.tags) {
        if (tag.trim()) tags.add(tag);
      }
    }
    return Array.from(tags).sort((a, b) => a.localeCompare(b));
  }, [groupedSkills]);

  // Prune tag filters whose pill disappeared (e.g. its last skill was deleted),
  // otherwise a stale filter silently hides everything. An empty skill list
  // says nothing about which tags are valid, so wait for one before pruning.
  useEffect(() => {
    if (groupedSkills.length === 0) return;
    const hasUntagged = groupedSkills.some((skill) => skill.tags.length === 0);
    setTagFilters((prev) => pruneStaleTagFilters(prev, allTags, hasUntagged));
  }, [allTags, groupedSkills]);

  const selectedSkills = useMemo(
    () => groupedSkills.filter((skill) => selectedIds.has(getSkillKey(skill))),
    [getSkillKey, groupedSkills, selectedIds]
  );
  /**
   * Tags live on the central skill, and one selected row can map to several of
   * them — so the button counts (and the dialog shows) the central skills that
   * will actually change, not the rows that were clicked.
   */
  const selectedCenterSkills = useMemo(() => {
    const byId = new Map(managedSkills.map((skill) => [skill.id, skill]));
    const ids = new Set(selectedSkills.flatMap((skill) => skill.centerSkillIds));
    return [...ids]
      .map((centerId) => byId.get(centerId))
      .filter((skill): skill is ManagedSkill => !!skill);
  }, [managedSkills, selectedSkills]);
  // Counts, not booleans: tracking is determined strictly by `deployment_id` (`M1`).
  // Tracked deployments require both enablement and an eligible exact sync state
  // and must never fall back to legacy mtime writers when `exact_sync_state` is null.
  const updatableCenterCount = useMemo(
    () =>
      selectedSkills.filter((skill) => {
        const tracked = skill.variants.filter(isTrackedDeploymentVariant);
        if (tracked.length > 0) {
          return tracked.some(
            (v) => v.enabled && v.exact_sync_state === "target_edited"
          );
        }
        return (
          skill.status === "project_only" ||
          skill.status === "project_newer" ||
          skill.status === "diverged"
        );
      }).length,
    [selectedSkills]
  );
  const updatableProjectCount = useMemo(
    () =>
      selectedSkills.filter((skill) => {
        const tracked = skill.variants.filter(isTrackedDeploymentVariant);
        const untracked = skill.variants.filter((v) => !isTrackedDeploymentVariant(v));
        const hasEligibleTracked = tracked.some(
          (v) => v.enabled && v.exact_sync_state === "library_ahead"
        );
        const hasEligibleUntracked = untracked.some(
          (v) =>
            v.sync_status === "project_newer" ||
            v.sync_status === "center_newer" ||
            v.sync_status === "diverged"
        );
        return hasEligibleTracked || hasEligibleUntracked;
      }).length,
    [selectedSkills]
  );
  const togglableSelectedCount = useMemo(
    () => selectedSkills.filter((skill) => (
      anyDisabled
        ? skill.enabledCount !== skill.totalCount
        : skill.enabledCount > 0
    )).length,
    [selectedSkills, anyDisabled]
  );

  const handleOpenDetail = async (skill: ProjectSkillGroup) => {
    setDetailSkill(skill);
    setDocContent(null);
    setDocLoading(true);
    setCenterDocContent(null);
    setCenterDocLoading(false);
    if (!project || !id) return;

    const centerSkillId = skill.centerSkillIds.length > 0 ? skill.centerSkillIds[0] : null;

    if (centerSkillId) {
      setCenterDocLoading(true);
      api.getSkillDocument(centerSkillId)
        .then((doc) => setCenterDocContent(doc.content))
        .catch(() => setCenterDocContent(null))
        .finally(() => setCenterDocLoading(false));
    }

    try {
      const doc = await api.getProjectSkillDocument(
        id,
        skill.primaryVariant.relative_path,
        skill.primaryVariant.agent
      );
      setDocContent(doc.content);
    } catch {
      setDocContent(null);
    } finally {
      setDocLoading(false);
    }
  };

  // Push one variant to the center, then realign the rest from it.
  //
  // in_sync is the only status that proves a variant holds nothing of its own:
  // it is a content-hash match. center_newer does NOT prove it —
  // classify_sync_status reaches that status only after the hashes already
  // differed, then picks a side by mtime — and project_only was never pushed at
  // all. So any variant that is not in_sync may carry unique content.
  //
  // With more than one such variant there is no safe push. Writing the center
  // rebuilds its directory and moves its mtime to now, so every other unproven
  // variant re-reads as center_newer; the card then drops "update to center"
  // (which needs project_only/project_newer/diverged) and offers only "update
  // to project", which overwrites every variant — and the backend refuses only
  // project_newer, so nothing stops it. Refuse and name the conflict instead,
  // the way 1.34.0 answers a write that would destroy something.
  const pushSkillToCenterAndAlign = async (
    skill: ProjectSkillGroup
  ): Promise<{ alignFailed: number; conflicting: number }> => {
    if (!id) return { alignFailed: 0, conflicting: 0 };

    const untrackedVariants = skill.variants.filter(
      (v) => !isTrackedDeploymentVariant(v)
    );
    if (untrackedVariants.length === 0) {
      return { alignFailed: 0, conflicting: 0 };
    }

    const unproven = untrackedVariants.filter((v) => v.sync_status !== "in_sync");
    if (unproven.length > 1) {
      return { alignFailed: 0, conflicting: unproven.length };
    }

    const winner = unproven[0] ?? untrackedVariants[0];
    await api.updateProjectSkillToCenter(id, winner.relative_path, winner.agent);

    // Every remaining variant is in_sync, so pulling the freshly written center
    // over it discards nothing — and it keeps a multi-agent group from flipping
    // to "center_newer" off the stale-but-clean siblings right after the user
    // updated *to* center. Serially: two agents' skills roots can be symlinks
    // onto one real directory, and each realign removes and rebuilds its
    // target, so concurrent calls on one path make a call fail for no reason.
    let alignFailed = 0;
    for (const variant of untrackedVariants.filter((v) => v !== winner)) {
      try {
        await api.updateProjectSkillFromCenter(id, variant.relative_path, variant.agent);
      } catch {
        alignFailed += 1;
      }
    }
    return { alignFailed, conflicting: 0 };
  };

  const handleUpdateCenter = async (skill: ProjectSkillGroup) => {
    if (!id) return;
    setUpdatingCenterSkill(getSkillKey(skill));
    try {
      const { alignFailed, conflicting } = await pushSkillToCenterAndAlign(skill);
      if (conflicting > 0) {
        toast.warning(
          t("project.updateCenterConflict", { name: skill.name, count: conflicting })
        );
      } else if (alignFailed > 0) {
        toast.warning(
          t("project.updateCenterAlignFailed", { name: skill.name, count: alignFailed })
        );
      } else {
        toast.success(t("project.updateCenterSuccess", { name: skill.name }));
      }
      await Promise.all([refreshManagedSkills(), refreshPresets(), loadSkills()]);
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setUpdatingCenterSkill(null);
    }
  };

  const handleUpdateProject = async (skill: ProjectSkillGroup) => {
    if (!id) return;
    const untrackedVariants = skill.variants.filter(
      (v) => !isTrackedDeploymentVariant(v)
    );
    if (untrackedVariants.length === 0) return;
    setUpdatingProjectSkill(getSkillKey(skill));
    try {
      await Promise.all(
        untrackedVariants.map((variant) =>
          api.updateProjectSkillFromCenter(id, variant.relative_path, variant.agent)
        )
      );
      if (skill.status === "project_newer") {
        toast.success(t("project.resetFromCenterSuccess", { name: skill.name }));
      } else {
        toast.success(t("project.updateProjectSuccess", { name: skill.name }));
      }
      await Promise.all([loadSkills(), refreshProjects()]);
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setUpdatingProjectSkill(null);
    }
  };

  const handleToggleSkill = async (skill: ProjectSkillGroup) => {
    if (!id) return;
    setTogglingSkill(getSkillKey(skill));
    try {
      const nextEnabled = skill.enabledCount !== skill.totalCount;
      await Promise.all(
        skill.variants.map((variant) =>
          api.toggleProjectSkill(id, variant.relative_path, variant.agent, nextEnabled)
        )
      );
      if (skill.enabledCount === skill.totalCount) {
        toast.success(t("project.skillDisabled", { name: skill.name }));
      } else {
        toast.success(t("project.skillEnabled", { name: skill.name }));
      }
      await loadSkills();
      notifyPresetBindingsChanged();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setTogglingSkill(null);
    }
  };

  const settleUnsyncedRemoval = useCallback((confirmed: boolean) => {
    unsyncedRemovalResolve.current?.(confirmed);
    unsyncedRemovalResolve.current = null;
    setUnsyncedRemoval(null);
  }, []);

  // Leaving the project or the page answers a pending confirmation "no".
  useEffect(() => () => settleUnsyncedRemoval(false), [id, settleUnsyncedRemoval]);

  // Agent toggles and preset removal delete workspace copies outright. Only
  // in_sync proves the center holds the same bytes (see
  // pushSkillToCenterAndAlign), so ask first when any copy is anything else.
  // The page's scan may predate edits on disk, so re-read the workspace
  // first; a failed re-read, or a copy missing from it, counts as unsynced.
  // Not loadSkills: its loading flag swaps the whole grid for a spinner.
  const confirmUnsyncedRemoval = useCallback(async (variants: ProjectSkill[]) => {
    if (!id || variants.length === 0) return true;
    // Read, don't bump: a bump would strand an in-flight loadSkills' spinner.
    const requestId = skillsRequestRef.current;
    let fresh: ProjectSkill[] | null = null;
    try {
      fresh = await api.getProjectSkills(id);
      if (skillsRequestRef.current === requestId) setSkills(fresh);
    } catch (e) {
      console.error("Failed to re-read project skills before removal:", e);
    }
    const unsynced = variants.filter((variant) => {
      const current = fresh?.find(
        (skill) => skill.relative_path === variant.relative_path && skill.agent === variant.agent
      );
      return current?.sync_status !== "in_sync";
    });
    if (unsynced.length === 0) return true;
    unsyncedRemovalResolve.current?.(false);
    return new Promise<boolean>((resolve) => {
      unsyncedRemovalResolve.current = resolve;
      setUnsyncedRemoval({
        details: unsynced.map((variant) => `${variant.name} · ${variant.agent_display_name}`),
        alsoRemoved: variants.length - unsynced.length,
      });
    });
  }, [id]);

  const handleToggleDetailAgent = async (skill: ProjectSkillGroup, agentKey: string, enabled: boolean) => {
    if (!id) return;
    if (togglingAgentTarget) return;
    const target = exportTargets.find((item) => item.key === agentKey);
    const displayName = target?.display_name ?? agentKey;
    const existingVariant = skill.variants.find((variant) => variant.agent === agentKey);

    setTogglingAgentTarget({ skillKey: getSkillKey(skill), agent: agentKey });
    try {
      if (enabled) {
        const centerSkillId = skill.centerSkillIds[0];
        if (!centerSkillId) {
          toast.error(t("project.agentAddRequiresCenter", { agent: displayName }));
          return;
        }
        await api.exportSkillToProject(centerSkillId, id, [agentKey]);
        toast.success(t("project.agentAdded", { agent: displayName, name: skill.name }));
      } else {
        if (!existingVariant) return;
        // Asked while the toggle is marked pending, so a second click cannot
        // start another removal.
        if (!(await confirmUnsyncedRemoval([existingVariant]))) return;
        await api.deleteProjectSkill(id, existingVariant.relative_path, agentKey);
        toast.success(t("project.agentRemoved", { agent: displayName, name: skill.name }));
      }
      await Promise.all([loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setTogglingAgentTarget(null);
    }
  };

  const handleDeleteSkill = async () => {
    if (!id || !deleteTarget) return;
    try {
      await Promise.all(
        deleteTarget.variants.map((variant) =>
          api.deleteProjectSkill(id, variant.relative_path, variant.agent)
        )
      );
      toast.success(t("project.skillDeleted", { name: deleteTarget.name }));
      await Promise.all([loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    }
  };

  const handleBatchDeleteProject = async () => {
    if (!id) return;
    let deleted = 0;
    let failed = 0;
    for (const skill of selectedSkills) {
      try {
        await Promise.all(
          skill.variants.map((variant) =>
            api.deleteProjectSkill(id, variant.relative_path, variant.agent)
          )
        );
        deleted++;
      } catch {
        failed++;
        // continue deleting remaining
      }
    }
    if (deleted > 0) {
      toast.success(t("project.batchDeleted", { count: deleted }));
    }
    if (failed > 0) {
      toast.error(t("project.batchDeleteFailed", { count: failed }));
    }
    exitMultiSelect();
    setBatchDeleteConfirm(false);
    await Promise.all([loadSkills(), refreshProjects()]);
    notifyPresetBindingsChanged();
  };

  const handleBatchToggleProject = async () => {
    if (!id || batchToggling) return;
    const enabling = anyDisabled;
    let count = 0;
    let failed = 0;
    setBatchToggling(true);
    try {
      for (const skill of selectedSkills) {
        try {
          if (enabling && skill.enabledCount !== skill.totalCount) {
            await Promise.all(
              skill.variants.map((variant) =>
                api.toggleProjectSkill(id, variant.relative_path, variant.agent, true)
              )
            );
            count++;
          } else if (!enabling && skill.enabledCount > 0) {
            await Promise.all(
              skill.variants.map((variant) =>
                api.toggleProjectSkill(id, variant.relative_path, variant.agent, false)
              )
            );
            count++;
          }
        } catch {
          failed++;
          // continue with remaining
        }
      }
      if (count > 0) {
        toast.success(enabling
          ? t("project.batchEnabled", { count })
          : t("project.batchDisabled", { count }));
      }
      if (failed > 0) {
        toast.error(t("project.batchToggleFailed", { count: failed }));
      }
      await loadSkills();
      notifyPresetBindingsChanged();
    } finally {
      setBatchToggling(false);
    }
  };

  const handleBatchUpdateCenter = async () => {
    const activeProjectId = id;
    setBatchUpdatingCenter(true);
    try {
      let updated = 0;
      let failed = 0;
      let conflicting = 0;
      let skippedUnsafe = 0;

      for (const skill of selectedSkills) {
        const tracked = skill.variants.filter(isTrackedDeploymentVariant);
        if (tracked.length > 0) {
          const targetEdited = tracked.filter(
            (v) => v.enabled && v.exact_sync_state === "target_edited"
          );
          const divergedTracked = tracked.filter(
            (v) =>
              v.exact_sync_state === "diverged" ||
              v.exact_sync_state === "diverged_no_base"
          );
          if (divergedTracked.length > 0) {
            skippedUnsafe += divergedTracked.length;
          }
          if (targetEdited.length > 1) {
            conflicting += 1;
            continue;
          }
          if (targetEdited.length === 1) {
            try {
              await pullFromTarget(targetEdited[0].deployment_id, { force: false });
              updated += 1;
            } catch {
              failed += 1;
            }
          }
          continue;
        }

        const canUpdateCenter =
          skill.status === "project_only" ||
          skill.status === "project_newer" ||
          skill.status === "diverged";
        if (!canUpdateCenter) continue;
        try {
          const { alignFailed, conflicting: conflictingForSkill } =
            await pushSkillToCenterAndAlign(skill);
          if (conflictingForSkill > 0) {
            conflicting += 1;
            continue;
          }
          if (alignFailed > 0) failed++;
          else updated++;
        } catch {
          failed++;
        }
      }

      if (!aliveRef.current) return;
      if (updated > 0) {
        toast.success(t("project.batchUpdatedCenter", { count: updated }));
      }
      if (conflicting > 0) {
        toast.warning(t("project.batchUpdateCenterConflict", { count: conflicting }));
      }
      if (skippedUnsafe > 0) {
        toast.warning(
          t("project.exactSync.batchSkippedDiverged", {
            defaultValue:
              "Skipped {{count}} edited or diverged copy(ies) that require individual Merge or Pull",
            count: skippedUnsafe,
          })
        );
      }
      if (failed > 0) {
        toast.error(t("project.batchUpdateCenterFailed", { count: failed }));
      }
      if (activeProjectId === id && aliveRef.current) {
        await Promise.all([refreshManagedSkills(), refreshPresets(), loadSkills()]);
      }
    } finally {
      if (aliveRef.current) setBatchUpdatingCenter(false);
    }
  };

  const handleBatchUpdateProject = async () => {
    const activeProjectId = id;
    setBatchUpdatingProject(true);
    try {
      let updated = 0;
      let failed = 0;
      let skippedUnsafe = 0;

      for (const skill of selectedSkills) {
        const tracked = skill.variants.filter(isTrackedDeploymentVariant);
        const untracked = skill.variants.filter((v) => !isTrackedDeploymentVariant(v));

        const eligibleTracked = tracked.filter(
          (v) => v.enabled && v.exact_sync_state === "library_ahead"
        );
        const unsafeTracked = tracked.filter(
          (v) =>
            v.exact_sync_state === "target_edited" ||
            v.exact_sync_state === "diverged" ||
            v.exact_sync_state === "diverged_no_base"
        );
        const eligibleUntracked = untracked.filter(
          (v) =>
            v.sync_status === "project_newer" ||
            v.sync_status === "center_newer" ||
            v.sync_status === "diverged"
        );

        if (unsafeTracked.length > 0) {
          skippedUnsafe += unsafeTracked.length;
        }
        if (eligibleTracked.length === 0 && eligibleUntracked.length === 0) {
          continue;
        }

        let skillUpdated = false;
        let skillFailed = false;
        for (const variant of eligibleTracked) {
          try {
            await pushToTarget(variant.deployment_id, { force: false });
            skillUpdated = true;
          } catch {
            skillFailed = true;
          }
        }
        for (const variant of eligibleUntracked) {
          try {
            await api.updateProjectSkillFromCenter(
              activeProjectId,
              variant.relative_path,
              variant.agent
            );
            skillUpdated = true;
          } catch {
            skillFailed = true;
          }
        }

        if (skillFailed) failed += 1;
        else if (skillUpdated) updated += 1;
      }

      if (!aliveRef.current) return;
      if (updated > 0) {
        toast.success(t("project.batchUpdatedProject", { count: updated }));
      }
      if (skippedUnsafe > 0) {
        toast.warning(
          t("project.exactSync.batchSkippedDiverged", {
            defaultValue:
              "Skipped {{count}} edited or diverged copy(ies) that require individual Merge or Pull",
            count: skippedUnsafe,
          })
        );
      }
      if (failed > 0) {
        toast.error(t("project.batchUpdateProjectFailed", { count: failed }));
      }
      if (activeProjectId === id && aliveRef.current) {
        await Promise.all([loadSkills(), refreshProjects()]);
      }
    } finally {
      if (aliveRef.current) setBatchUpdatingProject(false);
    }
  };

  const handleBatchEditTags = async (adds: string[], removes: string[]) => {
    let updated = 0;
    let failed = 0;

    for (const centerSkill of selectedCenterSkills) {
      const removeSet = new Set(removes);
      const nextTags = centerSkill.tags.filter((tag) => !removeSet.has(tag));
      for (const tag of adds) {
        if (!nextTags.includes(tag)) nextTags.push(tag);
      }
      const changed =
        nextTags.length !== centerSkill.tags.length ||
        nextTags.some((tag, index) => tag !== centerSkill.tags[index]);
      if (!changed) continue;

      try {
        await api.setSkillTags(centerSkill.id, nextTags);
        updated++;
      } catch {
        failed++;
      }
    }

    if (updated > 0) {
      toast.success(t("project.batchTagsUpdated", { count: updated }));
    }
    if (failed > 0) {
      toast.error(t("project.batchTagsFailed", { count: failed }));
    }
    await Promise.all([refreshManagedSkills(), loadSkills()]);
  };

  const presetSkillExistsInProject = useCallback(
    (skill: ManagedSkill, agentKey: string) => {
      return findProjectPresetVariant(skill, agentKey) !== null;
    },
    [findProjectPresetVariant]
  );

  const handleAddPresetSkillToProject = useCallback(
    async (skill: ManagedSkill, agentKey: string) => {
      if (!id) return;
      await api.exportSkillToProject(skill.id, id, [agentKey]);
    },
    [id]
  );

  const handleRemovePresetSkillFromProject = useCallback(
    async (skill: ManagedSkill, agentKey: string) => {
      if (!id) return;
      const projectVariant = findProjectPresetVariant(skill, agentKey);
      if (!projectVariant) throw new Error(t("project.skillDirectoryNotFound"));
      await api.deleteProjectSkill(id, projectVariant.relative_path, agentKey);
    },
    [findProjectPresetVariant, id, t]
  );

  const confirmPresetRemoval = useCallback(
    (pairs: { skill: ManagedSkill; agentKey: string }[]) =>
      confirmUnsyncedRemoval(
        pairs
          .map(({ skill, agentKey }) => findProjectPresetVariant(skill, agentKey))
          .filter((variant): variant is ProjectSkill => variant !== null)
      ),
    [confirmUnsyncedRemoval, findProjectPresetVariant]
  );

  const handlePresetActionComplete = useCallback(async () => {
    await Promise.all([loadSkills(), refreshProjects()]);
    notifyPresetBindingsChanged();
  }, [loadSkills, refreshProjects]);

  const handleRequestRemoveOverlap = (
    overlap: DeploymentOverlapDto,
    discardEdits: boolean
  ) => {
    if (!aliveRef.current || loadedProjectId !== id) return;
    setOverlapConfirm({ overlap, discardEdits });
  };

  const handleConfirmRemoveOverlap = async () => {
    if (!overlapConfirm || !aliveRef.current) return;
    const activeProjectId = id;
    const { overlap, discardEdits } = overlapConfirm;
    const key = `${overlap.agent_key}:${overlap.project_agent_group}:${overlap.project_relative_path}`;
    setRemovingOverlapKey(key);
    try {
      await removeRedundantProjectSkill(
        activeProjectId,
        overlap.project_relative_path,
        overlap.project_agent_group,
        discardEdits
      );
      // Always refresh shared projections even if the user navigated away mid-flight (`sm-3lz`).
      const sharedRefresh = Promise.all([refreshProjects(), refreshManagedSkills()]);
      if (!aliveRef.current) {
        void sharedRefresh;
        return;
      }
      toast.success(
        discardEdits
          ? t("project.diagnostics.discardedOverlapToast", {
              defaultValue: "Discarded edited project copy of {{name}}",
              name: overlap.frontmatter_name,
            })
          : t("project.diagnostics.removedOverlapToast", {
              defaultValue: "Removed redundant project copy of {{name}}",
              name: overlap.frontmatter_name,
            })
      );
      await Promise.all([loadSkills(), sharedRefresh]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (!aliveRef.current) return;
      if (!discardEdits && isAppError(error) && error.kind === "target_conflict") {
        const conflictDetails =
          error.details?.conflicts && error.details.conflicts.length > 0
            ? error.details.conflicts.map((item) => `${item.path}: ${item.reason}`)
            : [error.message];
        overlapConfirmKeepOpenRef.current = true;
        setOverlapConfirm({
          overlap,
          discardEdits: true,
          conflictDetails,
        });
        return;
      }
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      if (aliveRef.current) setRemovingOverlapKey(null);
    }
  };

  const handlePullDeployment = async (
    deploymentId: string,
    skillName: string,
    force = false
  ) => {
    setExactSyncBusyKey(`pull:${deploymentId}`);
    try {
      await pullFromTarget(deploymentId, { force });
      if (!aliveRef.current) return;
      toast.success(
        t("project.exactSync.pulledToast", {
          defaultValue: "Pulled {{name}} into library",
          name: skillName,
        })
      );
      await Promise.all([refreshManagedSkills(), refreshPresets(), loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setExactSyncBusyKey(null);
    }
  };

  const handlePushDeployment = async (
    deploymentId: string,
    skillName: string,
    force = false
  ) => {
    setExactSyncBusyKey(`push:${deploymentId}`);
    try {
      await pushToTarget(deploymentId, { force });
      if (!aliveRef.current) return;
      toast.success(
        t("project.exactSync.pushedToast", {
          defaultValue: "Pushed {{name}} to project",
          name: skillName,
        })
      );
      await Promise.all([loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setExactSyncBusyKey(null);
    }
  };

  const handleMergeDeployment = async (
    deploymentId: string,
    skillName: string,
    targetLabel?: string | null
  ) => {
    setExactSyncBusyKey(`merge:${deploymentId}`);
    try {
      const outcome = await mergeWithTarget(deploymentId);
      if (!aliveRef.current) return;
      if (outcome.status === "conflicts") {
        setMergeConflictState({
          deploymentId: outcome.deployment_id,
          skillName: outcome.skill_name || skillName,
          targetLabel: targetLabel ?? null,
          mergeWitness: outcome.merge_witness ?? null,
          witnessStale: Boolean(outcome.witness_stale),
          revisionKey: ++mergeRevisionRef.current,
          autoMergedFiles: outcome.auto_merged_files,
          conflicts: outcome.conflicts,
        });
        return;
      }
      toast.success(
        t("project.exactSync.mergedToast", {
          defaultValue: "Merged {{name}} cleanly between library and project",
          name: outcome.skill_name || skillName,
        })
      );
      await Promise.all([refreshManagedSkills(), refreshPresets(), loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setExactSyncBusyKey(null);
    }
  };

  const handleSubmitMergeResolutions = async (
    resolutions: TargetFileResolution[],
    expectedWitness: string | null
  ) => {
    if (!mergeConflictState || !aliveRef.current) return;
    const currentState = mergeConflictState;
    setSubmittingMerge(true);
    try {
      const outcome = await mergeWithTarget(currentState.deploymentId, {
        resolutions,
        expectedWitness,
      });
      if (!aliveRef.current) return;
      if (outcome.status === "conflicts") {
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
      const mergedName = outcome.skill_name || currentState.skillName;
      setMergeConflictState(null);
      toast.success(
        t("project.exactSync.mergedToast", {
          defaultValue: "Merged {{name}} cleanly between library and project",
          name: mergedName,
        })
      );
      await Promise.all([refreshManagedSkills(), refreshPresets(), loadSkills(), refreshProjects()]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setSubmittingMerge(false);
    }
  };

  const handleConvertToSymlink = async (deploymentId: string, skillName: string) => {
    setExactSyncBusyKey(`link:${deploymentId}`);
    try {
      await convertCopyToSymlink(deploymentId);
      // Always refresh shared projections even if the user navigated away mid-flight (`sm-3lz`).
      const sharedRefresh = Promise.all([refreshProjects(), refreshManagedSkills()]);
      if (!aliveRef.current) {
        void sharedRefresh;
        return;
      }
      toast.success(
        t("project.exactSync.convertedToSymlinkToast", {
          defaultValue: "Converted {{name}} to symlink",
          name: skillName,
        })
      );
      await Promise.all([loadSkills(), sharedRefresh]);
      notifyPresetBindingsChanged();
    } catch (error) {
      if (aliveRef.current) {
        toast.error(getErrorMessage(error, t("common.error")));
      }
    } finally {
      if (aliveRef.current) setExactSyncBusyKey(null);
    }
  };

  const handleAdoptUntrackedProjectSkill = async (skill: ProjectSkillGroup) => {
    const activeProjectId = id;
    setExactSyncBusyKey(`adopt:${getSkillKey(skill)}`);
    try {
      // Omit `kind` so both `project_dir` and `linked_workspace` targets match.
      const projectTargets = await listDeploymentTargets({
        includeHidden: true,
      }).catch(() => []);
      if (!aliveRef.current) return;
      const matchingTarget =
        projectTargets.find(
          (target) =>
            target.project_id === activeProjectId &&
            target.agent_key === skill.primaryVariant.agent
        ) ?? projectTargets.find((target) => target.project_id === activeProjectId) ?? null;

      if (matchingTarget) {
        await scanDeploymentTarget(matchingTarget.id).catch(() => {});
        if (!aliveRef.current) return;
        notifySyncInboxChanged();
        openSyncInbox({ targetId: matchingTarget.id });
      } else {
        openSyncInbox();
      }
    } finally {
      if (aliveRef.current) setExactSyncBusyKey(null);
    }
  };

  if (!project) return null;
  const isProjectReady = loadedProjectId === id;

  const renderTrackedVariantSyncActions = (
    skill: ProjectSkillGroup,
    variant: ProjectSkillWithSync,
    mode: "grid" | "list",
    showVariantLabel: boolean
  ) => {
    if (!variant.deployment_id || !variant.exact_sync_state) return null;
    const deploymentId = variant.deployment_id;
    const exactState = variant.exact_sync_state;
    const variantLabel = formatVariantTargetLabel(variant);
    const pulling = exactSyncBusyKey === `pull:${deploymentId}`;
    const pushing = exactSyncBusyKey === `push:${deploymentId}`;
    const merging = exactSyncBusyKey === `merge:${deploymentId}`;
    const converting = exactSyncBusyKey === `link:${deploymentId}`;
    const anyBusy = pulling || pushing || merging || converting;

    const btnClass = showVariantLabel
      ? "inline-flex items-center gap-1 rounded-md border border-border-subtle bg-bg-secondary px-2 py-1 text-[11px] font-medium text-secondary transition-colors outline-none hover:bg-surface-hover disabled:opacity-50"
      : mode === "grid"
        ? "rounded-md px-2 py-1 text-[13px] font-medium text-muted transition-colors outline-none hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
        : "rounded-md p-0.5 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50";

    const labelWithVariant = (base: string) =>
      showVariantLabel ? `${base} · ${variantLabel}` : base;

    return (
      <span
        key={deploymentId}
        data-variant-deployment-id={deploymentId}
        className="inline-flex items-center gap-1"
      >
        {exactState === "target_edited" && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              void handlePullDeployment(deploymentId, skill.name);
            }}
            disabled={anyBusy}
            className={btnClass}
            title={t("project.exactSync.pullToLibraryVariant", {
              defaultValue: "Pull to Library · {{target}}",
              target: variantLabel,
            })}
            aria-label={labelWithVariant(
              t("project.exactSync.pullToLibrary", {
                defaultValue: "Pull to Library",
              })
            )}
          >
            {pulling ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Upload className="h-3.5 w-3.5" />
            )}
            {showVariantLabel && <span>{variantLabel}</span>}
          </button>
        )}

        {exactState === "library_ahead" && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              void handlePushDeployment(deploymentId, skill.name);
            }}
            disabled={anyBusy}
            className={btnClass}
            title={t("project.exactSync.pushToProjectVariant", {
              defaultValue: "Push to Project · {{target}}",
              target: variantLabel,
            })}
            aria-label={labelWithVariant(
              t("project.exactSync.pushToProject", {
                defaultValue: "Push to Project",
              })
            )}
          >
            {pushing ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            {showVariantLabel && <span>{variantLabel}</span>}
          </button>
        )}

        {exactState === "diverged" && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              void handleMergeDeployment(deploymentId, skill.name, variantLabel);
            }}
            disabled={anyBusy}
            className={btnClass}
            title={t("project.exactSync.threeWayMergeVariant", {
              defaultValue: "3-Way Merge · {{target}}",
              target: variantLabel,
            })}
            aria-label={labelWithVariant(
              t("project.exactSync.threeWayMerge", {
                defaultValue: "3-Way Merge",
              })
            )}
          >
            {merging ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <GitMerge className="h-3.5 w-3.5" />
            )}
            {showVariantLabel && <span>{variantLabel}</span>}
          </button>
        )}

        {exactState === "diverged_no_base" && (
          <>
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                setForceConfirm({
                  mode: "pull",
                  deploymentId,
                  skillName: skill.name,
                  targetLabel: variantLabel,
                });
              }}
              disabled={anyBusy}
              className={btnClass}
              title={t("project.exactSync.forcePullVariant", {
                defaultValue: "Pull Target -> Library · {{target}}",
                target: variantLabel,
              })}
              aria-label={labelWithVariant(
                t("project.exactSync.forcePull", {
                  defaultValue: "Pull Target -> Library",
                })
              )}
            >
              {pulling ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Upload className="h-3.5 w-3.5" />
              )}
              {showVariantLabel && <span>{variantLabel}</span>}
            </button>
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                setForceConfirm({
                  mode: "push",
                  deploymentId,
                  skillName: skill.name,
                  targetLabel: variantLabel,
                });
              }}
              disabled={anyBusy}
              className={btnClass}
              title={t("project.exactSync.forcePushVariant", {
                defaultValue: "Push Library -> Project · {{target}}",
                target: variantLabel,
              })}
              aria-label={labelWithVariant(
                t("project.exactSync.forcePush", {
                  defaultValue: "Push Library -> Project",
                })
              )}
            >
              {pushing ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Download className="h-3.5 w-3.5" />
              )}
              {showVariantLabel && <span>{variantLabel}</span>}
            </button>
          </>
        )}

        {canConvertProjectVariantToSymlink(variant, project.path) && (
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              void handleConvertToSymlink(deploymentId, skill.name);
            }}
            disabled={anyBusy}
            className={btnClass}
            title={t("project.exactSync.convertToSymlinkVariant", {
              defaultValue: "Convert to Symlink · {{target}}",
              target: variantLabel,
            })}
            aria-label={labelWithVariant(
              t("project.exactSync.convertToSymlink", {
                defaultValue: "Convert to Symlink",
              })
            )}
          >
            {converting ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Link2 className="h-3.5 w-3.5" />
            )}
            {showVariantLabel && <span>{variantLabel}</span>}
          </button>
        )}
      </span>
    );
  };

  const renderExactOrLegacySyncActions = (
    skill: ProjectSkillGroup,
    mode: "grid" | "list"
  ) => {
    const skillKey = getSkillKey(skill);
    const btnClass =
      mode === "grid"
        ? "rounded-md px-2 py-1 text-[13px] font-medium text-muted transition-colors outline-none hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
        : "rounded-md p-0.5 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50";

    const actionableTracked = skill.variants.filter(
      (variant) =>
        variant.deployment_id &&
        variant.exact_sync_state &&
        (variant.exact_sync_state === "target_edited" ||
          variant.exact_sync_state === "library_ahead" ||
          variant.exact_sync_state === "diverged" ||
          variant.exact_sync_state === "diverged_no_base" ||
          canConvertProjectVariantToSymlink(variant, project.path))
    );

    if (actionableTracked.length > 0) {
      const showVariantLabel = skill.variants.length > 1;
      return (
        <>
          {actionableTracked.map((variant) =>
            renderTrackedVariantSyncActions(skill, variant, mode, showVariantLabel)
          )}
        </>
      );
    }

    if (skill.variants.some(isTrackedDeploymentVariant)) {
      return null;
    }

    if (!skill.primaryVariant.in_center) {
      const adopting = exactSyncBusyKey === `adopt:${skillKey}`;
      return (
        <button
          type="button"
          onClick={(e) => {
            e.stopPropagation();
            void handleAdoptUntrackedProjectSkill(skill);
          }}
          disabled={adopting}
          className={btnClass}
          title={t("project.exactSync.adoptIntoLibrary", {
            defaultValue: "Adopt into Library",
          })}
          aria-label={t("project.exactSync.adoptIntoLibrary", {
            defaultValue: "Adopt into Library",
          })}
        >
          {adopting ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <Inbox className="h-3.5 w-3.5" />
          )}
        </button>
      );
    }

    const isUpdatingCenter = updatingCenterSkill === skillKey;
    const isUpdatingProject = updatingProjectSkill === skillKey;
    const canUpdateCenter =
      skill.status === "project_only" ||
      skill.status === "project_newer" ||
      skill.status === "diverged";
    const canUpdateProject =
      skill.status === "project_newer" ||
      skill.status === "center_newer" ||
      skill.status === "diverged";

    return (
      <>
        {canUpdateCenter && (
          <button
            onClick={(e) => {
              e.stopPropagation();
              void handleUpdateCenter(skill);
            }}
            disabled={isUpdatingCenter || isUpdatingProject}
            className={btnClass}
            title={t("project.updateCenter")}
          >
            {isUpdatingCenter ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Upload className="h-3.5 w-3.5" />
            )}
          </button>
        )}
        {canUpdateProject && (
          <button
            onClick={(e) => {
              e.stopPropagation();
              void handleUpdateProject(skill);
            }}
            disabled={isUpdatingCenter || isUpdatingProject}
            className={btnClass}
            title={
              skill.status === "project_newer"
                ? t("project.resetFromCenter")
                : t("project.updateProject")
            }
          >
            {isUpdatingProject ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : skill.status === "project_newer" ? (
              <RotateCcw className="h-3.5 w-3.5" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
          </button>
        )}
      </>
    );
  };

  return (
    <div className="app-page">
      <div className="app-page-header flex flex-col gap-2.5 pb-3 pr-2">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="min-w-0 flex-[1_1_260px]">
            <h1 className="app-page-title flex items-center gap-2.5">
              <button
                type="button"
                aria-label={revealLabel}
                title={revealLabel}
                onClick={() => void revealProjectFolder(project.id)}
                className="flex cursor-pointer items-center rounded-md outline-none focus-visible:ring-2 focus-visible:ring-border"
              >
                <FolderOpen className="h-5 w-5 text-accent" />
              </button>
              {project.name}
              <span className="app-badge">{groupedSkills.length}</span>
            </h1>
            <p className="mt-1 truncate text-[12px] leading-5 text-muted" title={project.path}>
              {project.path}
              {groupedSkills.length > 0 && ` \u00B7 ${enabledCount} / ${groupedSkills.length} ${t("project.enabled")}`}
            </p>
          </div>

          <div className="flex min-w-0 flex-[2_1_560px] flex-wrap items-center justify-end gap-2">
            <div className="relative w-full min-w-[220px] max-w-[300px]">
              <Search className="absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
              <input
                type="text"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                placeholder={t("project.searchPlaceholder")}
                className="app-input w-full pl-8 font-medium"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
              />
            </div>
            <div className="app-segmented app-toolbar-segmented shrink-0">
              {(["all", "enabled", "disabled"] as const).map((mode) => (
                <button
                  key={mode}
                  onClick={() => setFilterMode(mode)}
                  className={cn(
                    "app-segmented-button",
                    filterMode === mode && "app-segmented-button-active"
                  )}
                >
                  {t(`project.filters.${mode}`)}
                </button>
              ))}
            </div>

            <div className="app-segmented app-toolbar-segmented shrink-0">
              <button
                onClick={loadSkills}
                className="rounded-md p-2 text-muted transition-colors outline-none hover:bg-surface-hover hover:text-secondary"
                title={t("common.refresh")}
              >
                <RefreshCw className={cn("h-4 w-4", loading && "animate-spin")} />
              </button>
              <button
                onClick={() => setViewMode("grid")}
                className={cn(
                  "rounded-md p-2 transition-colors outline-none",
                  viewMode === "grid" ? "bg-surface-active text-secondary" : "text-muted hover:text-tertiary"
                )}
              >
                <LayoutGrid className="h-4 w-4" />
              </button>
              <button
                onClick={() => setViewMode("list")}
                className={cn(
                  "rounded-md p-2 transition-colors outline-none",
                  viewMode === "list" ? "bg-surface-active text-secondary" : "text-muted hover:text-tertiary"
                )}
              >
                <List className="h-4 w-4" />
              </button>

              {/* Selection can stay active in either view. */}
              <span aria-hidden="true" className="mx-1 h-5 w-px shrink-0 self-center bg-border-subtle" />
              <button
                type="button"
                aria-pressed={isMultiSelect}
                onClick={() => isMultiSelect ? exitMultiSelect() : setIsMultiSelect(true)}
                className={cn(
                  "app-segmented-button inline-flex items-center gap-1.5 hover:bg-surface-hover focus-visible:ring-2 focus-visible:ring-border",
                  isMultiSelect && "app-segmented-button-active hover:bg-surface-active hover:text-secondary"
                )}
              >
                <SquareCheck className="h-4 w-4" />
                {isMultiSelect ? t("project.cancelSelect") : t("project.selectMode")}
              </button>
            </div>

            <div className="relative shrink-0">
              <button
                onClick={() => {
                  setShowExportDialog(true);
                  dismissAddCallout();
                }}
                className="app-toolbar-button app-toolbar-button-primary"
              >
                <Plus className="h-3.5 w-3.5" />
                {t("project.addSkill")}
              </button>
              {showAddCallout && groupedSkills.length > 0 && (
                <div className="absolute right-0 top-full z-20 mt-2 w-72 rounded-md border border-border bg-surface p-3 text-[12px] leading-snug shadow-lg">
                  <button
                    onClick={dismissAddCallout}
                    className="absolute right-1.5 top-1.5 rounded-md p-0.5 text-faint hover:text-secondary"
                    aria-label={t("common.close")}
                  >
                    <X className="h-3 w-3" />
                  </button>
                  <p className="pr-4 text-secondary">{t("project.addCallout")}</p>
                </div>
              )}
            </div>
          </div>
        </div>

        {allTags.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="text-[12px] text-muted">{t("mySkills.tags.filter")}</span>
            <button
              onClick={() => setTagFilters(new Set())}
              className={cn(
                "rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
                tagFilters.size === 0
                  ? "bg-accent text-white dark:bg-accent dark:text-white"
                  : "bg-surface-hover text-muted hover:text-secondary"
              )}
            >
              {t("mySkills.tags.allTags")}
            </button>
            {groupedSkills.some((s) => s.tags.length === 0) && (() => {
              const isActive = tagFilters.has(UNTAGGED_FILTER);
              return (
                <button
                  onClick={() => {
                    setTagFilters((prev) => {
                      const next = new Set(prev);
                      if (next.has(UNTAGGED_FILTER)) next.delete(UNTAGGED_FILTER);
                      else next.add(UNTAGGED_FILTER);
                      return next;
                    });
                  }}
                  className={cn(
                    "inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
                    isActive
                      ? "bg-surface-active text-primary"
                      : "border border-dashed border-border text-muted hover:text-secondary"
                  )}
                  title={t("mySkills.tags.untagged")}
                >
                  <CircleSlash className="h-3 w-3" />
                  {t("mySkills.tags.untagged")}
                </button>
              );
            })()}
            {allTags.map((tag) => {
              const active = tagFilters.has(tag);
              return (
                <button
                  key={tag}
                  onClick={() => {
                    setTagFilters((prev) => {
                      const next = new Set(prev);
                      if (next.has(tag)) next.delete(tag);
                      else next.add(tag);
                      return next;
                    });
                  }}
                  className={cn(
                    "rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
                    active ? getTagActiveColor(tag, allTags) : getTagColor(tag, allTags)
                  )}
                >
                  {tag}
                </button>
              );
            })}
          </div>
        )}

        {/* Preset controls: registered project targets use TargetPresetBindingsBar
            as sole preset authority; fall back to legacy PresetBar only when no
            deployment targets exist for the project. */}
        {projectDeploymentTargets.length === 0 &&
          presets.length > 0 &&
          presetBarAgentKeys.length > 0 && (
            <PresetBar
              presets={presets}
              managedSkills={managedSkills}
              agentKeys={presetBarAgentKeys}
              statusMode="logical-skill"
              existsInWorkspace={presetSkillExistsInProject}
              onAddSkill={handleAddPresetSkillToProject}
              onRemoveSkill={handleRemovePresetSkillFromProject}
              onComplete={handlePresetActionComplete}
              confirmRemove={confirmPresetRemoval}
            />
          )}

        {projectDeploymentTargets.length > 0 && (() => {
          const activeTarget =
            projectDeploymentTargets.find((target) => target.id === selectedProjectTargetId) ??
            projectDeploymentTargets[0];
          return (
            <div className="space-y-1.5">
              {projectDeploymentTargets.length > 1 && (
                <div
                  data-testid="project-target-selector"
                  className="flex flex-wrap items-center gap-1.5"
                >
                  <span className="text-[12px] text-muted">
                    {t("presetBindings.bar.targetDirectory", {
                      defaultValue: "Target:",
                    })}
                  </span>
                  {projectDeploymentTargets.map((target) => (
                    <button
                      key={target.id}
                      type="button"
                      data-testid={`project-target-pill-${target.id}`}
                      onClick={() => setSelectedProjectTargetId(target.id)}
                      className={cn(
                        "rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition-colors",
                        target.id === activeTarget.id
                          ? "border-accent bg-accent text-white"
                          : "border-border-subtle bg-surface text-secondary hover:bg-surface-hover"
                      )}
                    >
                      {target.display_name}
                    </button>
                  ))}
                </div>
              )}
              <TargetPresetBindingsBar
                key={activeTarget.id}
                targetId={activeTarget.id}
                targetDisplayName={activeTarget.display_name}
                onChanged={handlePresetActionComplete}
              />
            </div>
          );
        })()}
      </div>

      {isProjectReady && (
        <ProjectDiagnosticsBanner
          overlaps={overlaps}
          nameCollisions={nameCollisions}
          skills={skills}
          removingKey={removingOverlapKey}
          onRequestRemoveOverlap={handleRequestRemoveOverlap}
        />
      )}

      {isMultiSelect && (
        <MultiSelectToolbar
          selectedCount={selectedIds.size}
          isAllSelected={isAllSelected}
          actions={[
            ...(project.supports_skill_toggle && togglableSelectedCount > 0
              ? [{
                  key: "toggle",
                  tone: "primary" as const,
                  label: anyDisabled
                    ? t("project.batchEnable", { count: togglableSelectedCount })
                    : t("project.batchDisable", { count: togglableSelectedCount }),
                  icon: anyDisabled
                    ? <CheckCircle2 className="h-3.5 w-3.5" />
                    : <Circle className="h-3.5 w-3.5" />,
                  busy: batchToggling,
                  onSelect: handleBatchToggleProject,
                }]
              : []),
            ...(updatableProjectCount > 0
              ? [{
                  key: "update-project",
                  label: t("project.batchUpdateProject", { count: updatableProjectCount }),
                  icon: <Download className="h-3.5 w-3.5" />,
                  busy: batchUpdatingProject,
                  onSelect: handleBatchUpdateProject,
                }]
              : []),
            ...(updatableCenterCount > 0
              ? [{
                  key: "update-center",
                  label: t("project.batchUpdateCenter", { count: updatableCenterCount }),
                  icon: <Upload className="h-3.5 w-3.5" />,
                  busy: batchUpdatingCenter,
                  onSelect: handleBatchUpdateCenter,
                }]
              : []),
          ]}
          overflowActions={[
            ...(selectedCenterSkills.length > 0
              ? [{
                  key: "tags",
                  label: t("project.batchEditTags", { count: selectedCenterSkills.length }),
                  icon: <Tag className="h-3.5 w-3.5" />,
                  onSelect: () => setBatchTagDialogOpen(true),
                }]
              : []),
            {
              key: "delete",
              tone: "danger" as const,
              label: t("project.deleteSelected", { count: selectedIds.size }),
              icon: <Trash2 className="h-3.5 w-3.5" />,
              onSelect: () => setBatchDeleteConfirm(true),
            },
          ]}
          labels={{
            hint: t("project.selectHint"),
            selected: t("project.selectedCount", { count: selectedIds.size }),
            selectAll: t("project.selectAll"),
            deselectAll: t("project.deselectAll"),
            cancel: t("common.cancel"),
            more: t("mySkills.moreActions"),
          }}
          onSelectAll={handleSelectAll}
          onCancel={exitMultiSelect}
        />
      )}

      {loading || !isProjectReady ? (
        <div className="flex flex-1 flex-col items-center justify-center pb-20 text-center">
          <div className="text-[13px] text-muted">{t("common.loading")}</div>
        </div>
      ) : filtered.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center pb-20 text-center">
          <Layers className="mb-4 h-12 w-12 text-faint" />
          <h3 className="mb-1.5 text-[14px] font-semibold text-tertiary">
            {groupedSkills.length === 0 ? t("project.noSkills") : t("mySkills.noMatch")}
          </h3>
          <p className="max-w-md text-[13px] text-muted">
            {groupedSkills.length === 0 ? t("project.noSkillsHint") : ""}
          </p>
          {groupedSkills.length === 0 && (
            <button
              onClick={() => {
                setShowExportDialog(true);
                dismissAddCallout();
              }}
              className="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-4 py-2 text-[13px] font-medium text-white transition-colors hover:bg-accent-hover"
            >
              <Plus className="h-3.5 w-3.5" />
              {t("project.addSkillsCta")}
            </button>
          )}
        </div>
      ) : (
        <div
          className={cn(
            "pb-8",
            viewMode === "grid"
              ? "grid grid-cols-2 gap-3 lg:grid-cols-3"
              : "flex flex-col gap-0.5"
          )}
        >
          {filtered.map((skill) => {
            const skillKey = getSkillKey(skill);
            const isSelected = selectedIds.has(skillKey);
            const isToggling = togglingSkill === skillKey;
            const statusMeta = skill.exactSyncState
              ? getExactSyncBadgeMeta(t, skill.exactSyncState)
              : getSyncStatusMeta(t, skill.status);
            const { hasOverlap, hasCollision } = getSkillDiagnosticsFlags(
              skill.variants,
              overlaps,
              nameCollisions
            );
            const assignedAgents = getAssignedAgents(skill.variants);

            if (viewMode === "grid") {
              return (
                <div
                  key={skillKey}
                  className={cn(
                    "app-panel group relative flex h-full cursor-pointer flex-col overflow-hidden shadow-card transition-all hover:-translate-y-px hover:border-border hover:shadow-card-hover",
                    isMultiSelect && isSelected && "ring-1 ring-accent border-accent/40"
                  )}
                  onClick={() =>
                    isMultiSelect ? toggleSelect(skillKey) : handleOpenDetail(skill)
                  }
                >
                  <div className="flex items-center gap-2.5 px-3.5 pt-3 pb-1.5">
                    {/* Fixed slot: status dot, or the checkbox in multi-select */}
                    <div className="flex h-4 w-4 shrink-0 items-center justify-center">
                      {isMultiSelect ? (
                        isSelected
                          ? <SquareCheck className="h-3.5 w-3.5 text-accent" />
                          : <Square className="h-3.5 w-3.5 text-faint" />
                      ) : (
                        <span
                          className={cn(
                            "h-2 w-2 rounded-full",
                            skill.enabledCount === skill.totalCount
                              ? "bg-accent-light shadow-[0_0_0_3px_var(--color-accent-bg)]"
                              : skill.enabledCount > 0
                                ? "bg-amber-500 ring-[3px] ring-amber-500/15"
                                : "bg-surface-active"
                          )}
                          title={`${skill.enabledCount}/${skill.totalCount}`}
                        />
                      )}
                    </div>
                    <h3
                      className="flex-1 truncate text-[14px] font-semibold text-primary"
                      title={skill.name}
                    >
                      {skill.name}
                    </h3>
                    {skill.files.length > 0 && (
                      <span className="flex items-center gap-1 text-[12px] text-faint shrink-0">
                        <FileText className="w-3 h-3" />
                        {skill.files.length}
                      </span>
                    )}
                  </div>

                  <div className="px-3.5 pb-3">
                    <p className="text-[13px] leading-[18px] text-muted truncate">
                      {skill.description || "\u2014"}
                    </p>
                    {skill.tags.length > 0 && (
                      <div className="mt-2 flex flex-wrap items-center gap-1">
                        {skill.tags.map((tag) => (
                          <span
                            key={tag}
                            className={cn(
                              "inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
                              getTagColor(tag, allTags)
                            )}
                          >
                            {tag}
                          </span>
                        ))}
                      </div>
                    )}
                  </div>

                  <div className="mt-auto flex items-center justify-between gap-2 border-t border-border-faint px-3.5 py-2.5">
                    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                      <span className={cn("rounded-full px-2 py-0.5 text-[12px] font-medium", statusMeta.className)}>
                        {statusMeta.label}
                      </span>
                      {hasOverlap && (
                        <span className="rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          {t("project.diagnostics.badgeOverlap", { defaultValue: "Overlap" })}
                        </span>
                      )}
                      {hasCollision && (
                        <span className="rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          {t("project.diagnostics.badgeCollision", { defaultValue: "Collision" })}
                        </span>
                      )}
                      {skill.enabledCount === 0 && (
                        <span className="rounded-full bg-red-500/10 px-2 py-0.5 text-[12px] font-medium text-red-600 dark:text-red-300">
                          {t("project.disabled")}
                        </span>
                      )}
                    </div>
                    {!isMultiSelect && (
                      <div className="flex items-center gap-1.5 shrink-0">
                        <ProjectAgentDots
                          assignedAgents={assignedAgents}
                          targets={exportTargets}
                          limit={4}
                          size="sm"
                          onToggle={(agentKey, enabled) => handleToggleDetailAgent(skill, agentKey, enabled)}
                          pendingKey={
                            togglingAgentTarget?.skillKey === skillKey
                              ? togglingAgentTarget.agent
                              : null
                          }
                        />
                        {renderExactOrLegacySyncActions(skill, "grid")}
                        {project.supports_skill_toggle ? (
                          <ToggleSwitch
                            checked={skill.enabledCount === skill.totalCount}
                            loading={isToggling}
                            onChange={() => handleToggleSkill(skill)}
                            title={
                              skill.enabledCount === skill.totalCount
                                ? t("project.enabled")
                                : t("project.enableSkill")
                            }
                          />
                        ) : null}
                        <button
                          onClick={(e) => { e.stopPropagation(); setDeleteTarget(skill); }}
                          className="rounded-md px-2 py-1 text-muted transition-colors outline-none hover:bg-red-500/10 hover:text-red-500"
                          title={t("project.deleteSkill")}
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    )}
                  </div>
                </div>
              );
            }

            // List view
            return (
              <div
                key={skillKey}
                className={cn(
                  "app-panel group flex cursor-pointer items-center gap-3.5 rounded-xl border-transparent px-3.5 py-3 transition-all hover:border-border hover:bg-surface-hover",
                  isMultiSelect && isSelected && "ring-1 ring-accent border-accent/40"
                )}
                onClick={() =>
                  isMultiSelect ? toggleSelect(skillKey) : handleOpenDetail(skill)
                }
              >
                <div className="flex h-4 w-4 shrink-0 items-center justify-center">
                  {isMultiSelect ? (
                    isSelected
                      ? <SquareCheck className="h-3.5 w-3.5 text-accent" />
                      : <Square className="h-3.5 w-3.5 text-faint" />
                  ) : (
                    <span
                      className={cn(
                        "h-2 w-2 shrink-0 rounded-full",
                        skill.enabledCount === skill.totalCount
                          ? "bg-accent-light shadow-[0_0_0_3px_var(--color-accent-bg)]"
                          : skill.enabledCount > 0
                            ? "bg-amber-500 ring-[3px] ring-amber-500/15"
                            : "bg-surface-active"
                      )}
                      title={`${skill.enabledCount}/${skill.totalCount}`}
                    />
                  )}
                </div>
                <h3
                  className="w-[180px] shrink-0 truncate text-[14px] font-semibold text-secondary"
                  title={skill.name}
                >
                  {skill.name}
                </h3>

                <p className="min-w-0 flex-1 truncate text-[13px] text-muted">
                  {skill.description || "\u2014"}
                </p>

                {skill.tags.length > 0 && (
                  <div className="flex shrink-0 items-center gap-1.5">
                    {skill.tags.map((tag) => (
                      <span
                        key={tag}
                        className={cn(
                          "inline-flex items-center rounded-full px-1.5 py-0.5 text-[11px] font-medium",
                          getTagColor(tag, allTags)
                        )}
                      >
                        {tag}
                      </span>
                    ))}
                  </div>
                )}

                <div className="flex shrink-0 items-center gap-2.5">
                  <span className={cn("rounded-full px-2 py-0.5 text-[12px] font-medium", statusMeta.className)}>
                    {statusMeta.label}
                  </span>
                  {hasOverlap && (
                    <span className="rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                      {t("project.diagnostics.badgeOverlap", { defaultValue: "Overlap" })}
                    </span>
                  )}
                  {hasCollision && (
                    <span className="rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                      {t("project.diagnostics.badgeCollision", { defaultValue: "Collision" })}
                    </span>
                  )}
                  {skill.enabledCount === 0 && (
                    <span className="rounded-full bg-red-500/10 px-2 py-0.5 text-[12px] font-medium text-red-600 dark:text-red-300">
                      {t("project.disabled")}
                    </span>
                  )}
                  {skill.files.length > 0 && (
                    <span className="flex items-center gap-1 text-[12px] text-faint">
                      <FileText className="w-3 h-3" />
                      {skill.files.length}
                    </span>
                  )}
                  <ProjectAgentDots
                    assignedAgents={assignedAgents}
                    targets={exportTargets}
                    limit={4}
                    size="sm"
                    onToggle={
                      isMultiSelect
                        ? undefined
                        : (agentKey, enabled) => handleToggleDetailAgent(skill, agentKey, enabled)
                    }
                    pendingKey={
                      togglingAgentTarget?.skillKey === skillKey
                        ? togglingAgentTarget.agent
                        : null
                    }
                  />
                </div>

                {!isMultiSelect && (
                  <>
                    <div className="flex shrink-0 items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
                      {renderExactOrLegacySyncActions(skill, "list")}
                    </div>
                    {project.supports_skill_toggle ? (
                      <ToggleSwitch
                        checked={skill.enabledCount === skill.totalCount}
                        loading={isToggling}
                        onChange={() => handleToggleSkill(skill)}
                        title={
                          skill.enabledCount === skill.totalCount
                            ? t("project.enabled")
                            : t("project.enableSkill")
                        }
                      />
                    ) : null}
                    <button
                      onClick={(e) => { e.stopPropagation(); setDeleteTarget(skill); }}
                      className="shrink-0 rounded-md p-0.5 text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                      title={t("project.deleteSkill")}
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </button>
                  </>
                )}
              </div>
            );
          })}
        </div>
      )}

      {/* Skill Document Detail Panel */}
      {detailSkill && project && (
        <ProjectSkillDetailPanel
          skill={detailSkill}
          projectPath={project.path}
          targets={exportTargets}
          togglingAgent={
            togglingAgentTarget?.skillKey === getSkillKey(detailSkill)
              ? togglingAgentTarget.agent
              : null
          }
          onToggleAgent={(agentKey, enabled) => handleToggleDetailAgent(detailSkill, agentKey, enabled)}
          renderVariantActions={(variant) =>
            renderTrackedVariantSyncActions(detailSkill, variant, "grid", true)
          }
          docContent={docContent}
          docLoading={docLoading}
          centerDocContent={centerDocContent}
          centerDocLoading={centerDocLoading}
          onClose={() => setDetailSkill(null)}
        />
      )}

      <MergeConflictDialog
        state={mergeConflictState}
        submitting={submittingMerge}
        onClose={() => setMergeConflictState(null)}
        onSubmitResolutions={handleSubmitMergeResolutions}
      />

      <ConfirmDialog
        open={!!overlapConfirm}
        title={
          overlapConfirm?.discardEdits
            ? t("project.diagnostics.discardOverlapTitle", {
                defaultValue: "Discard Edited Project Copy?",
              })
            : t("project.diagnostics.removeOverlapTitle", {
                defaultValue: "Remove Redundant Project Copy?",
              })
        }
        message={
          overlapConfirm?.discardEdits
            ? t("project.diagnostics.discardOverlapMessage", {
                defaultValue:
                  "This project copy at {{path}} contains unpushed edits or local files. Discarding it will permanently delete the project copy and leave the global copy in place.",
                path: overlapConfirm
                  ? `${overlapConfirm.overlap.project_relative_dir}/${overlapConfirm.overlap.project_relative_path}`
                  : "",
              })
            : t("project.diagnostics.removeOverlapMessage", {
                defaultValue:
                  "Remove the redundant project copy of {{name}} at {{path}}? The global deployment remains intact.",
                name: overlapConfirm?.overlap.frontmatter_name ?? "",
                path: overlapConfirm
                  ? `${overlapConfirm.overlap.project_relative_dir}/${overlapConfirm.overlap.project_relative_path}`
                  : "",
              })
        }
        details={overlapConfirm?.conflictDetails}
        tone={overlapConfirm?.discardEdits ? "danger" : "warning"}
        confirmLabel={
          overlapConfirm?.discardEdits
            ? t("project.diagnostics.confirmDiscardCopy", {
                defaultValue: "Discard Project Copy",
              })
            : t("project.diagnostics.removeRedundantCopy", {
                defaultValue: "Remove Redundant Copy",
              })
        }
        onClose={() => {
          if (overlapConfirmKeepOpenRef.current) {
            overlapConfirmKeepOpenRef.current = false;
            return;
          }
          setOverlapConfirm(null);
        }}
        onConfirm={handleConfirmRemoveOverlap}
      />

      <ConfirmDialog
        open={!!forceConfirm}
        title={
          forceConfirm?.mode === "pull"
            ? t("project.exactSync.forcePullConfirmTitle", {
                defaultValue: "Pull Target -> Library (No Base)",
              })
            : t("project.exactSync.forcePushConfirmTitle", {
                defaultValue: "Push Library -> Project (No Base)",
              })
        }
        message={
          forceConfirm?.mode === "pull"
            ? t("project.exactSync.forcePullConfirmMessage", {
                defaultValue:
                  "No common base tree exists for {{name}}. Overwrite the library copy with the project copy and stamp a new sync base?",
                name: forceConfirm?.targetLabel
                  ? `${forceConfirm.skillName} (${forceConfirm.targetLabel})`
                  : forceConfirm?.skillName ?? "",
              })
            : t("project.exactSync.forcePushConfirmMessage", {
                defaultValue:
                  "No common base tree exists for {{name}}. Overwrite the project copy with the library copy and stamp a new sync base?",
                name: forceConfirm?.targetLabel
                  ? `${forceConfirm.skillName} (${forceConfirm.targetLabel})`
                  : forceConfirm?.skillName ?? "",
              })
        }
        tone="warning"
        confirmLabel={
          forceConfirm?.mode === "pull"
            ? t("project.exactSync.forcePull", { defaultValue: "Pull Target -> Library" })
            : t("project.exactSync.forcePush", { defaultValue: "Push Library -> Project" })
        }
        onClose={() => setForceConfirm(null)}
        onConfirm={async () => {
          if (!forceConfirm) return;
          if (forceConfirm.mode === "pull") {
            await handlePullDeployment(forceConfirm.deploymentId, forceConfirm.skillName, true);
          } else {
            await handlePushDeployment(forceConfirm.deploymentId, forceConfirm.skillName, true);
          }
        }}
      />

      {/* Delete Confirm Dialog */}
      <ConfirmDialog
        open={!!deleteTarget}
        title={t("project.deleteSkill")}
        message={t("project.deleteSkillConfirm", { name: deleteTarget?.name })}
        tone="danger"
        onClose={() => setDeleteTarget(null)}
        onConfirm={handleDeleteSkill}
      />

      {/* Portaled so it covers the detail sheet (its agent toggles land here)
          and the sheet's Escape handler leaves the key to it. ConfirmDialog
          calls onClose after onConfirm too; by then the resolver is gone. */}
      {createPortal(
        <ConfirmDialog
          open={!!unsyncedRemoval}
          title={t("project.removeUnsyncedTitle")}
          message={
            unsyncedRemoval && unsyncedRemoval.alsoRemoved > 0
              ? t("project.removeUnsyncedConfirmWithOthers", { count: unsyncedRemoval.alsoRemoved })
              : t("project.removeUnsyncedConfirm")
          }
          details={unsyncedRemoval?.details}
          tone="danger"
          onClose={() => settleUnsyncedRemoval(false)}
          onConfirm={async () => settleUnsyncedRemoval(true)}
        />,
        document.body
      )}

      {/* Batch Delete Confirm Dialog */}
      <ConfirmDialog
        open={batchDeleteConfirm}
        title={t("project.deleteSkill")}
        message={t("project.batchDeleteConfirm", { count: selectedIds.size })}
        tone="danger"
        onClose={() => setBatchDeleteConfirm(false)}
        onConfirm={handleBatchDeleteProject}
      />

      <BatchTagDialog
        open={batchTagDialogOpen}
        skills={selectedCenterSkills}
        allTags={allTags}
        note={t("project.batchTagScopeNote")}
        onClose={() => setBatchTagDialogOpen(false)}
        onApply={handleBatchEditTags}
      />

      {id && (
        <AddSkillsSheet
          open={showExportDialog}
          onClose={() => setShowExportDialog(false)}
          target={{
            kind: "project",
            projectId: id,
            projectName: project?.name ?? "",
            exportTargets,
            projectSkillDirNamesByAgent,
            projectCenterSkillIdsByAgent,
            initialSelectedAgents: initialSheetAgents,
            onPersistLastUsed: handlePersistLastUsedAgents,
          }}
          managedSkills={managedSkills}
          onInstalled={async () => {
            await Promise.all([loadSkills(), refreshProjects()]);
            notifyPresetBindingsChanged();
          }}
        />
      )}
    </div>
  );
}

function ProjectSkillDetailPanel({
  skill,
  projectPath,
  targets,
  togglingAgent,
  onToggleAgent,
  renderVariantActions,
  docContent,
  docLoading,
  centerDocContent,
  centerDocLoading,
  onClose,
}: {
  skill: ProjectSkillGroup;
  projectPath: string;
  targets: ProjectAgentTarget[];
  togglingAgent: string | null;
  onToggleAgent: (agentKey: string, enabled: boolean) => void;
  renderVariantActions: (variant: ProjectSkillWithSync) => ReactNode;
  docContent: string | null;
  docLoading: boolean;
  centerDocContent: string | null;
  centerDocLoading: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [contentTab, setContentTab] = useState<"local" | "diff" | "center">("local");
  const supportsCenterDiff = skill.centerSkillIds.length > 0;
  const trackedVariants = skill.variants.filter(
    (variant) => Boolean(variant.deployment_id && variant.exact_sync_state)
  );
  const toggleItems: AgentToggleItem[] = targets.map((target) => {
    const variant = skill.variants.find((item) => item.agent === target.key);
    return {
      key: target.key,
      displayName: target.display_name,
      enabled: Boolean(variant),
      // A project variant is a folder on disk, so enabled already is the fact.
      deployed: Boolean(variant),
      isAvailable: target.installed && target.enabled,
      disabled: (!variant && (!target.installed || !target.enabled)),
      badgeLabel: !target.installed
        ? t("mySkills.agentToggleNotInstalled")
        : !target.enabled
          ? t("mySkills.agentToggleDisabledGlobally")
          : variant && !variant.enabled
            ? t("project.disabled")
            : null,
    };
  });
  const meta = (
    <>
      <div className="flex flex-wrap items-center gap-2 text-[12px] text-muted">
        <ProjectAgentDots
          assignedAgents={getAssignedAgents(skill.variants)}
          targets={getAgentDotTargets(skill.variants).map((t) => ({
            key: t.key,
            display_name: t.display_name,
            enabled: true,
            installed: true,
            is_custom: false,
          }))}
        />
        {skill.tags.length > 0 && (
          <>
            <span className="mx-0.5 h-3 w-px bg-border-subtle" />
            {skill.tags.map((tag) => (
              <span
                key={tag}
                className="inline-flex items-center rounded-full bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-secondary"
              >
                {tag}
              </span>
            ))}
          </>
        )}
      </div>
      <div className="mt-3 flex items-center gap-4 text-[12px] text-muted">
        <div className="flex min-w-0 items-center gap-1.5">
          <FolderOpen className="h-3.5 w-3.5 shrink-0" />
          <span className="font-mono truncate">{skill.primaryVariant.path}</span>
        </div>
        {skill.files.length > 0 && (
          <div className="flex shrink-0 items-center gap-1.5">
            <FileText className="h-3.5 w-3.5" />
            {skill.files.join(", ")}
          </div>
        )}
      </div>
    </>
  );

  return (
    <DetailSheet
      open={true}
      title={skill.name}
      description={skill.description ? <p className="line-clamp-3">{skill.description}</p> : undefined}
      meta={meta}
      onClose={onClose}
    >
      <AgentToggleSection
        items={toggleItems}
        togglingKey={togglingAgent}
        onToggle={onToggleAgent}
        showPendingSync={false}
        className="mb-4"
      />

      {trackedVariants.length > 0 && (
        <div
          data-testid="project-detail-variant-sync"
          className="mb-4 space-y-2 rounded-xl border border-border-subtle bg-surface/70 p-3"
        >
          <p className="text-[12px] font-semibold text-secondary">
            {t("project.exactSync.perVariantHeading", {
              defaultValue: "Agent Copies & Sync Actions",
            })}
          </p>
          <div className="space-y-1.5">
            {trackedVariants.map((variant) => {
              const badge = variant.exact_sync_state
                ? getExactSyncBadgeMeta(t, variant.exact_sync_state)
                : null;
              const actions = renderVariantActions(variant);
              return (
                <div
                  key={variant.deployment_id}
                  data-detail-variant={variant.deployment_id}
                  className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px]"
                >
                  <div className="min-w-0 flex-1">
                    <span className="font-medium text-primary">
                      {formatVariantTargetLabel(variant)}
                    </span>
                    {badge && (
                      <span
                        className={cn(
                          "ml-2 inline-flex rounded-full px-2 py-0.5 text-[11px] font-medium",
                          badge.className
                        )}
                      >
                        {badge.label}
                      </span>
                    )}
                    {variant.exact_sync_state === "in_sync" &&
                      !canConvertProjectVariantToSymlink(variant, projectPath) &&
                      variant.cannot_convert_reason && (
                        <p className="mt-0.5 text-[11px] text-muted">
                          {variant.cannot_convert_reason}
                        </p>
                      )}
                  </div>
                  {actions && <div className="flex flex-wrap items-center gap-1.5">{actions}</div>}
                </div>
              );
            })}
          </div>
        </div>
      )}

      {supportsCenterDiff && (
        <div className="mb-4 flex flex-wrap items-center gap-2">
          {(["local", "diff", "center"] as const).map((tab) => (
            <button
              key={tab}
              type="button"
              onClick={() => setContentTab(tab)}
              className={cn(
                "rounded-full px-3 py-1.5 text-[12px] font-medium transition-colors",
                contentTab === tab
                  ? "bg-accent text-white"
                  : "bg-surface-hover text-muted hover:text-secondary"
              )}
              disabled={(tab === "diff" || tab === "center") && centerDocLoading}
            >
              {tab === "local"
                ? t("mySkills.docTabs.local")
                : tab === "diff"
                  ? t("mySkills.docTabs.diff")
                  : t("project.docTabs.center")}
            </button>
          ))}
        </div>
      )}

      {docLoading ? (
        <div className="mt-12 text-center text-[13px] text-muted">{t("common.loading")}</div>
      ) : contentTab === "diff" ? (
        docContent && centerDocContent ? (
          <DocumentDiffViewer original={docContent} updated={centerDocContent} />
        ) : centerDocLoading ? (
          <div className="mt-12 text-center text-[13px] text-muted">{t("common.loading")}</div>
        ) : (
          <div className="mt-12 text-center text-[13px] text-muted">{t("mySkills.sourceDiffUnavailable")}</div>
        )
      ) : contentTab === "center" ? (
        centerDocLoading ? (
          <div className="mt-12 text-center text-[13px] text-muted">{t("common.loading")}</div>
        ) : centerDocContent ? (
          <SkillMarkdown content={centerDocContent} />
        ) : (
          <div className="mt-12 text-center text-[13px] text-muted">{t("mySkills.sourceDiffUnavailable")}</div>
        )
      ) : docContent ? (
        <SkillMarkdown content={docContent} />
      ) : (
        <div className="mt-12 text-center text-[13px] text-muted">{t("common.documentMissing")}</div>
      )}
    </DetailSheet>
  );
}
