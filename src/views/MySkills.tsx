import { onBackupStatusChanged } from "../lib/backupStatusEvents";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Search,
  LayoutGrid,
  List,
  CheckCircle2,
  Github,
  HardDrive,
  Globe,
  Layers,
  RefreshCw,
  RotateCcw,
  GitBranch,
  ArrowUpCircle,
  Wrench,
  Loader2,
  X,
  Plus,
  SquareCheck,
  Square,
  GripVertical,
  Circle,
  FolderOpen,
  FolderSync,
  FolderTree,
  AlertTriangle,
  Activity,
  ArrowUpDown,
  Pencil,
  Share2,
  Tag,
  Trash2,
} from "lucide-react";
import { open as dialogOpen } from "@tauri-apps/plugin-dialog";
import { useNavigate } from "react-router-dom";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../utils";
import { useApp } from "../context/AppContext";
import { useSkillViewMode } from "../hooks/useSkillViewMode";
import { useMultiSelect } from "../hooks/useMultiSelect";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { HeldUpdateDialog } from "../components/HeldUpdateDialog";
import { MergeConflictDialog } from "../components/MergeConflictDialog";
import { TagRenameDialog } from "../components/TagRenameDialog";
import { SkillDetailPanel } from "../components/SkillDetailPanel";
import { MultiSelectToolbar } from "../components/MultiSelectToolbar";
import { BatchTagDialog } from "../components/BatchTagDialog";
import { BatchSyncAgentDialog } from "../components/BatchSyncAgentDialog";
import {
  BatchTargetDeployDialog,
  type BatchTargetMode,
} from "../components/skill-targets/BatchTargetDeployDialog";
import {
  PresetCompositionHeader,
  type PresetMembershipFilter,
} from "../components/presets/PresetCompositionHeader";
import { ExtractCoreDialog } from "../components/presets/ExtractCoreDialog";
import type {
  ExtractCorePresetResult,
  PresetCompositionDetailDto,
  PresetProvenanceSkill,
  PresetSummaryRef,
} from "../lib/presetBindingsApi";
import { SyncDots } from "../components/SyncDots";
import { ToggleSwitch } from "../components/ToggleSwitch";
import { CardActionMenu } from "../components/CardActionMenu";
import { EvaluationGradeBadge } from "../components/EvaluationGradeBadge";
import { useEvaluateCardAction } from "../hooks/useEvaluateCardAction";
import { useForkCardAction } from "../hooks/useForkCardAction";
import { useLocalChangeMarkers } from "../hooks/useLocalChangeMarkers";
import { LocalChangeMarker } from "../components/LocalChangeMarker";
import { useWatchedUpstreamMarkers } from "../hooks/useWatchedUpstreamMarkers"; // sm-69q.13
import { WatchedUpstreamMarker } from "../components/WatchedUpstreamMarker";
import { OrphanedFoldersNotice } from "../components/OrphanedFoldersNotice"; // sm-69q.16
import { EditedFilterPill } from "../components/EditedFilterPill"; // sm-69q.24
import { countEdited, isEdited } from "../lib/localStateFilter";
import {
  countSkillsByDeployment,
  formatInstanceLabel,
  formatProjectName,
  formatSharedLabel,
  getSkillDeployments,
  groupDeploymentsByScope,
  hasDeploymentWarning,
  isDeploymentActive,
  isSkillDormant,
  isSkillUndeployedInPreset,
  matchesDeploymentFilter,
  type DeploymentFilterMode,
} from "../lib/skillDeployments";
import {
  getCurationNotes,
  listSkillPacks,
  onCurationNotesChanged,
  type PackSummaryDto,
} from "../lib/curationApi";
import * as api from "../lib/tauri";
import { getTagColor, pruneStaleTagFilters, UNTAGGED_FILTER } from "../lib/skillTags";
import type {
  ManagedSkill,
  Preset,
  ToolInfo,
  GitBackupStatus,
} from "../lib/tauri";
import { getErrorMessage } from "../lib/error";
import { normalizeSkillSearch, skillSearchMatches } from "../lib/skillSearch";
import { countHiddenSelected, hiddenSelectionTexts } from "../lib/selectionVisibility";
import { buildSkillRows, renderedSkillIds, type SkillListRow } from "../lib/skillRows";
import { channelsForSkills } from "../lib/skillChannels";
import { ChannelPills } from "../components/ChannelPills";
import { SourcePicker } from "../components/SourcePicker";
import { FacetedTagFilterBar } from "../components/FacetedTagFilterBar";
import { PackGroupHeader } from "../components/PackGroupHeader";
import {
  getSkillSourceInfo,
  type SkillSourceGroup,
  type SkillSourceKind,
} from "../lib/skillSource";
import {
  DndContext,
  closestCenter,
  KeyboardSensor,
  PointerSensor,
  useSensor,
  useSensors,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  rectSortingStrategy,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";

interface SortableSkillItemProps {
  id: string;
  disabled: boolean;
  className?: string;
  /** Overrides the handle styling (grid cards render it inside the status-dot slot). */
  handleClassName?: string;
  handleTitle?: string;
  children: (dragHandle: React.ReactNode) => React.ReactNode;
}

function SortableSkillItem({
  id,
  disabled,
  className,
  handleClassName,
  handleTitle,
  children,
}: SortableSkillItemProps) {
  const {
    attributes,
    listeners,
    setNodeRef,
    setActivatorNodeRef,
    transform,
    transition,
    isDragging,
  } = useSortable({ id, disabled });

  const style = {
    transform: CSS.Transform.toString(transform),
    transition,
    opacity: isDragging ? 0.5 : undefined,
  };

  const handle = !disabled ? (
    <div
      ref={setActivatorNodeRef}
      {...attributes}
      {...listeners}
      onClick={(e) => e.stopPropagation()}
      title={handleTitle}
      className={
        handleClassName ??
        "flex cursor-grab items-center justify-center rounded-md p-1 text-faint transition-colors hover:bg-surface-hover hover:text-muted active:cursor-grabbing"
      }
    >
      <GripVertical className="h-4 w-4" />
    </div>
  ) : null;

  return (
    <div ref={setNodeRef} style={style} className={cn("h-full", className)}>
      {children(handle)}
    </div>
  );
}

function getToolDisplayName(toolKey: string, tools: ToolInfo[]) {
  return tools.find((tool) => tool.key === toolKey)?.display_name || toolKey;
}

function centralDirName(skill: ManagedSkill) {
  return skill.central_path.split(/[\\/]/).filter(Boolean).pop() || skill.name;
}

type EvalGradeFilter = "all" | "A" | "B" | "C" | "D" | "F" | "ungraded" | "stale";
type WatchFilter = "all" | "watched" | "moved";
type SkillSortMode = "name" | "updated" | "grade" | "hermes_used" | "dormant_first";

function evalGradeRank(grade: string | null | undefined): number {
  switch (grade?.trim().toUpperCase()) {
    case "A":
      return 5;
    case "B":
      return 4;
    case "C":
      return 3;
    case "D":
      return 2;
    case "F":
      return 1;
    default:
      return 0;
  }
}

function compareSkillsByNameThenId(a: ManagedSkill, b: ManagedSkill): number {
  const aName = a.name.toLowerCase();
  const bName = b.name.toLowerCase();
  if (aName !== bName) return aName < bName ? -1 : 1;
  return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
}

function dormantSortRank(skill: ManagedSkill): number {
  if (isSkillDormant(skill)) return 0;
  if (isSkillUndeployedInPreset(skill)) return 1;
  return 2;
}

function sanitizeErrorReason(raw: string): string {
  return raw
    .replace(/([a-z][a-z0-9+.-]*:\/\/)([^/\s@]+)@/gi, "$1***@")
    .replace(/\s+/g, " ")
    .trim();
}

function formatBatchFailureSummary(failed: readonly string[], maxShown = 3): string {
  const cleaned = failed.map(sanitizeErrorReason).filter(Boolean);
  if (cleaned.length === 0) return "";
  const head = cleaned.slice(0, maxShown).join("; ");
  const remaining = cleaned.length - maxShown;
  return remaining > 0 ? `${head} (+${remaining})` : head;
}

function toSkillSourceKind(packKind: string): SkillSourceKind {
  if (packKind === "repo") return "repo";
  if (packKind === "site") return "site";
  if (packKind === "local_import" || packKind === "local_folder" || packKind === "path") {
    return "path";
  }
  return "unknown";
}

function getCanonicalPackInfo(skill: ManagedSkill): {
  key: string;
  label: string | null;
  packKind: string;
  sourceKind: SkillSourceKind;
} {
  const explicitKey = skill.pack_key?.trim();
  if (explicitKey) {
    const packKind = skill.pack_kind?.trim() || "unknown";
    return {
      key: explicitKey,
      label: skill.pack_label?.trim() || (explicitKey === "unknown" ? null : explicitKey),
      packKind,
      sourceKind: toSkillSourceKind(packKind),
    };
  }
  const fallback = getSkillSourceInfo(skill);
  return {
    key: fallback.key,
    label: fallback.label,
    packKind: fallback.kind === "path" ? "local_folder" : fallback.kind,
    sourceKind: fallback.kind,
  };
}

function buildCanonicalPackGroups(skills: ManagedSkill[]): {
  groups: SkillSourceGroup[];
  kindByKey: Map<string, string>;
} {
  const groups = new Map<string, SkillSourceGroup>();
  const kindByKey = new Map<string, string>();

  for (const skill of skills) {
    const info = getCanonicalPackInfo(skill);
    if (!kindByKey.has(info.key)) {
      kindByKey.set(info.key, info.packKind);
    }
    const existing = groups.get(info.key);
    if (existing) {
      existing.count += 1;
      existing.skills.push(skill);
    } else {
      groups.set(info.key, {
        key: info.key,
        label: info.label,
        kind: info.sourceKind,
        count: 1,
        skills: [skill],
      });
    }
  }

  const sorted = Array.from(groups.values()).sort((a, b) => {
    if (a.kind === "unknown" || b.kind === "unknown") {
      return a.kind === b.kind ? 0 : a.kind === "unknown" ? 1 : -1;
    }
    return (
      b.count - a.count ||
      (a.label || a.key).localeCompare(b.label || b.key, undefined, {
        sensitivity: "base",
      })
    );
  });

  return { groups: sorted, kindByKey };
}

const MAX_FALLBACK_CHAIN_HOPS = 32;

/**
 * Fallback cycle-safe transitive inheritance lookup used while
 * `get_preset_composition` is in flight or unavailable in minimal test harnesses.
 *
 * Uses a linear O(V + E) BFS predecessor map and reconstructs bounded display
 * chains lazily only for presets that actually own a skill.
 */
function buildFallbackInheritedMap(
  viewedPreset: Preset,
  presets: readonly Preset[],
  skills: readonly ManagedSkill[],
): Map<string, PresetProvenanceSkill> {
  const map = new Map<string, PresetProvenanceSkill>();
  const directIncludes = viewedPreset.included_preset_ids ?? [];
  if (directIncludes.length === 0 || presets.length === 0) return map;

  const presetById = new Map<string, Preset>();
  for (const preset of presets) {
    presetById.set(preset.id, preset);
  }

  // parentByDescendant maps each reachable descendant preset ID to its BFS
  // predecessor (`null` for direct includes of `viewedPreset`).
  const parentByDescendant = new Map<string, string | null>();
  const visited = new Set<string>([viewedPreset.id]);
  const queue: string[] = [];

  for (const childId of directIncludes) {
    if (visited.has(childId)) continue;
    visited.add(childId);
    parentByDescendant.set(childId, null);
    queue.push(childId);
  }

  for (let head = 0; head < queue.length; head += 1) {
    const currentId = queue[head];
    const currentPreset = presetById.get(currentId);
    for (const nextId of currentPreset?.included_preset_ids ?? []) {
      if (visited.has(nextId)) continue;
      visited.add(nextId);
      parentByDescendant.set(nextId, currentId);
      queue.push(nextId);
    }
  }

  if (parentByDescendant.size === 0) return map;

  const chainCache = new Map<string, PresetSummaryRef[]>();
  const buildChain = (descendantId: string): PresetSummaryRef[] => {
    const cached = chainCache.get(descendantId);
    if (cached) return cached;

    const reversed: PresetSummaryRef[] = [];
    let cursor: string | null | undefined = descendantId;
    while (cursor && reversed.length < MAX_FALLBACK_CHAIN_HOPS) {
      const p = presetById.get(cursor);
      reversed.push({
        id: cursor,
        name: p?.name ?? cursor,
        icon: p?.icon ?? null,
      });
      cursor = parentByDescendant.get(cursor);
    }
    reversed.reverse();
    chainCache.set(descendantId, reversed);
    return reversed;
  };

  for (const skill of skills) {
    const chains: PresetSummaryRef[][] = [];
    for (const presetId of skill.preset_ids) {
      if (parentByDescendant.has(presetId)) {
        chains.push(buildChain(presetId));
      }
    }
    if (chains.length > 0) {
      map.set(skill.id, {
        skill_id: skill.id,
        direct: skill.preset_ids.includes(viewedPreset.id),
        via_chains: chains,
      });
    }
  }

  return map;
}

export function MySkills() {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const {
    presets = [],
    viewedPreset,
    setViewedPresetId,
    tools,
    managedSkills: skills,
    refreshPresets,
    refreshManagedSkills,
    refreshTools,
    refreshProjects,
    detailSkillId,
    openSkillDetailById,
    closeSkillDetail,
    projects,
    evaluationSummaries,
    hermesUsageSignals = {},
  } = useApp();
  const evaluateAction = useEvaluateCardAction();
  const { forkAction, dialog: forkDialog } = useForkCardAction();
  const localMarkers = useLocalChangeMarkers(skills);
  const watchedMarkers = useWatchedUpstreamMarkers(skills);
  const [viewMode, setViewMode, groupBySource, setGroupBySource] = useSkillViewMode();
  // Grouping is a view preference, so it persists; which groups are open is
  // session state, because a group the user expanded once is not a statement
  // about the next launch.
  // Explicit open/closed choice per source. A source the user never touched
  // keeps its default: a group of one starts open, since collapsing it by
  // default would hide the only skill it holds without saving a row.
  const [groupOpen, setGroupOpen] = useState<Record<string, boolean>>({});
  const [sourceSelection, setSourceSelection] = useState<Set<string>>(new Set());
  const [filterMode, setFilterMode] = useState<"all" | "enabled" | "available">("all");
  // Which channel (`source_type`) a skill came through — git, skills.sh, a
  // site, a local install, an import. Distinct from the Source grouping below.
  const [channelFilters, setChannelFilters] = useState<Set<string>>(new Set());
  const [tagFilters, setTagFilters] = useState<Set<string>>(new Set());
  const [editedOnly, setEditedOnly] = useState(false); // sm-69q.24
  const [deploymentFilter, setDeploymentFilter] = useState<DeploymentFilterMode>("all");
  const [evalGradeFilter, setEvalGradeFilter] = useState<EvalGradeFilter>("all");
  const [watchFilter, setWatchFilter] = useState<WatchFilter>("all");
  const [sortMode, setSortMode] = useState<SkillSortMode>("name");
  const [allTags, setAllTags] = useState<string[]>([]);
  const [packSummariesByKey, setPackSummariesByKey] = useState<Record<string, PackSummaryDto>>({});
  const [packNotesByKey, setPackNotesByKey] = useState<Record<string, string | null>>({});
  const packDataReqRef = useRef(0);
  const [packDeploySkillIds, setPackDeploySkillIds] = useState<string[] | null>(null);
  // Tag management from the filter bar (#233): right-click a tag pill to
  // rename (dialog) or delete (confirm). Left-click stays "filter only".
  const [tagMenu, setTagMenu] = useState<{ tag: string; x: number; y: number } | null>(null);
  const [tagToRename, setTagToRename] = useState<string | null>(null);
  const [tagToDelete, setTagToDelete] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [deletingIds, setDeletingIds] = useState<Set<string>>(new Set());
  const refreshAfterDeleteRef = useRef<number | null>(null);
  const [batchDeleteConfirm, setBatchDeleteConfirm] = useState(false);
  const [batchTagDialogOpen, setBatchTagDialogOpen] = useState(false);
  const [batchSyncDialogOpen, setBatchSyncDialogOpen] = useState(false);
  const [batchTargetDialogMode, setBatchTargetDialogMode] = useState<BatchTargetMode | null>(null);
  const [batchToggling, setBatchToggling] = useState(false);
  const [checkingAll, setCheckingAll] = useState(false);
  const [checkingSkillId, setCheckingSkillId] = useState<string | null>(null);
  const [updatingSkillId, setUpdatingSkillId] = useState<string | null>(null);
  const [batchUpdating, setBatchUpdating] = useState(false);
  const [togglingTarget, setTogglingTarget] = useState<{ skillId: string; tool: string } | null>(null);
  const [gitStatus, setGitStatus] = useState<GitBackupStatus | null>(null);
  const [gitRemoteConfig, setGitRemoteConfig] = useState("");
  const [tagEditSkillId, setTagEditSkillId] = useState<string | null>(null);
  const [menuSkillId, setMenuSkillId] = useState<string | null>(null);
  const [skillToDelete, setSkillToDelete] = useState<ManagedSkill | null>(null);
  const [tagInput, setTagInput] = useState("");
  const tagInputRef = useRef<HTMLInputElement>(null);

  const [presetSkillOrder, setPresetSkillOrder] = useState<string[]>([]);
  const [compositionDetail, setCompositionDetail] = useState<PresetCompositionDetailDto | null>(null);
  const [membershipFilter, setMembershipFilter] = useState<PresetMembershipFilter>("all");
  const [extractCoreOpen, setExtractCoreOpen] = useState(false);

  const viewedPresetName = viewedPreset?.name || t("mySkills.currentPresetFallback");

  useEffect(() => {
    setMembershipFilter("all");
  }, [viewedPreset?.id]);

  const { directSkillIds, inheritedSkillMap } = useMemo(() => {
    const direct = new Set<string>();
    if (!viewedPreset) {
      return { directSkillIds: direct, inheritedSkillMap: new Map<string, PresetProvenanceSkill>() };
    }

    for (const skill of skills) {
      if (skill.preset_ids.includes(viewedPreset.id)) {
        direct.add(skill.id);
      }
    }

    if (compositionDetail && compositionDetail.preset_id === viewedPreset.id) {
      const inherited = new Map<string, PresetProvenanceSkill>();
      for (const entry of compositionDetail.inherited_skills) {
        inherited.set(entry.skill_id, entry);
      }
      return { directSkillIds: direct, inheritedSkillMap: inherited };
    }

    return {
      directSkillIds: direct,
      inheritedSkillMap: buildFallbackInheritedMap(viewedPreset, presets, skills),
    };
  }, [viewedPreset, skills, presets, compositionDetail]);

  const handleSelectMembershipFilter = useCallback(
    (nextFilter: PresetMembershipFilter) => {
      if (filterMode === "enabled" && membershipFilter === nextFilter) {
        setFilterMode("all");
        setMembershipFilter("all");
        return;
      }
      setFilterMode("enabled");
      setMembershipFilter(nextFilter);
    },
    [filterMode, membershipFilter],
  );

  const handleCompositionMutated = useCallback(async () => {
    await Promise.all([refreshPresets(), refreshManagedSkills()]);
  }, [refreshManagedSkills, refreshPresets]);

  const handleExtractCoreComplete = useCallback(
    async (result: ExtractCorePresetResult) => {
      await Promise.all([refreshPresets(), refreshManagedSkills()]);
      if (result.created_preset_id) {
        setViewedPresetId?.(result.created_preset_id);
      }
      toast.success(
        t("extractCore.successToast", {
          name: result.name,
          count: result.extracted_skill_ids.length,
          defaultValue: "Extracted {{count}} shared skill(s) into \"{{name}}\".",
        }),
      );
    },
    [refreshManagedSkills, refreshPresets, setViewedPresetId, t],
  );

  // Fetch sort order whenever active preset changes
  useEffect(() => {
    if (!viewedPreset) {
      setPresetSkillOrder([]);
      return;
    }
    api.getPresetSkillOrder(viewedPreset.id).then(setPresetSkillOrder).catch(() => {});
  }, [viewedPreset, skills]);

  // Skills with an unresolved sync conflict get a "needs attention" badge
  // that jumps to the Backup page (merge-engine design §4 UI).
  const [conflictIds, setConflictIds] = useState<Set<string>>(new Set());
  useEffect(() => {
    api.gitBackupPendingConflicts()
      .then((rows) => setConflictIds(new Set(rows.map((row) => row.skill_id))))
      .catch(() => setConflictIds(new Set()));
  }, [skills]);

  const refreshAllTags = useCallback(async () => {
    try {
      const tags = await api.getAllTags();
      setAllTags(tags);
    } catch {
      // not critical
    }
  }, []);

  useEffect(() => {
    void refreshAllTags();
  }, [skills, refreshAllTags]);

  const refreshPackMetadata = useCallback(async () => {
    const seq = ++packDataReqRef.current;
    try {
      const [packs, packNotes] = await Promise.all([
        listSkillPacks().catch(() => []),
        getCurationNotes("pack").catch(() => []),
      ]);
      if (packDataReqRef.current !== seq) return;

      const summaryMap: Record<string, PackSummaryDto> = {};
      if (Array.isArray(packs)) {
        for (const pack of packs) {
          summaryMap[pack.pack_key] = pack;
        }
      }
      setPackSummariesByKey(summaryMap);

      const noteMap: Record<string, string | null> = {};
      if (Array.isArray(packNotes)) {
        for (const record of packNotes) {
          if (record.scope === "pack" && record.note.trim()) {
            noteMap[record.target_key] = record.note;
          }
        }
      }
      if (Array.isArray(packs)) {
        for (const pack of packs) {
          if (pack.curation_note?.trim() && !(pack.pack_key in noteMap)) {
            noteMap[pack.pack_key] = pack.curation_note;
          }
        }
      }
      setPackNotesByKey(noteMap);
    } catch {
      // Best-effort enrichment; pack headers still render from loaded skills.
    }
  }, []);

  useEffect(() => {
    if (!groupBySource) return;
    void refreshPackMetadata();
  }, [groupBySource, skills, refreshPackMetadata]);

  useEffect(() => {
    return onCurationNotesChanged((detail) => {
      if (detail.scope !== "pack") return;
      if (detail.targetKey && detail.note !== undefined) {
        const key = detail.targetKey;
        const nextNote = detail.note ? detail.note : null;
        packDataReqRef.current += 1;
        setPackNotesByKey((prev) => ({
          ...prev,
          [key]: nextNote,
        }));
        setPackSummariesByKey((prev) => {
          const existing = prev[key];
          if (!existing) return prev;
          return {
            ...prev,
            [key]: { ...existing, curation_note: nextNote },
          };
        });
        return;
      }
      if (groupBySource) {
        void refreshPackMetadata();
      }
    });
  }, [groupBySource, refreshPackMetadata]);

  const handleTagsMigrated = useCallback(async () => {
    await Promise.all([refreshManagedSkills(), refreshAllTags()]);
  }, [refreshManagedSkills, refreshAllTags]);

  // Prune tag filters whose pill disappeared (e.g. its last skill was deleted),
  // otherwise a stale filter silently hides everything. An empty skill list
  // says nothing about which tags are valid, so wait for one before pruning.
  // A tag still carried by a loaded skill counts as available even when it is
  // missing from `allTags`: that list is refetched asynchronously and lags
  // `skills`, and in that window a rename would otherwise drop the filter that
  // `replaceTagInFilters` just moved onto the new name.
  useEffect(() => {
    if (skills.length === 0) return;
    const hasUntagged = skills.some((skill) => skill.tags.length === 0);
    const available = [...allTags, ...skills.flatMap((skill) => skill.tags)];
    setTagFilters((prev) => pruneStaleTagFilters(prev, available, hasUntagged));
  }, [allTags, skills]);

  // Close the tag context menu on Escape (click-outside is handled by its backdrop).
  useEffect(() => {
    if (!tagMenu) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setTagMenu(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [tagMenu]);

  const toggleFilter = (set: Set<string>, value: string): Set<string> => {
    const next = new Set(set);
    if (next.has(value)) next.delete(value);
    else next.add(value);
    return next;
  };

  // The Channel pills: the known channels always, plus any this build does not
  // name, so a skill is never unreachable by the filter that claims to list it.
  const channels = useMemo(() => channelsForSkills(skills), [skills]);

  // Whether the untagged pill has anything to filter: an empty pill would lie.
  const hasUntaggedSkill = useMemo(() => skills.some((s) => s.tags.length === 0), [skills]);

  // One definition of "a search is in progress": the same normalization that
  // decides which skills match, so a query of `-` or `_` cannot open every
  // Source while filtering nothing.
  const normalizedQuery = normalizeSkillSearch(search);

  // A filter can outlive the control that set it (the tag row hides itself once
  // no tag is left), so the empty state carries the way out. `filterMode` is
  // reset too — its control never hides, but a button labelled "clear filters"
  // that leaves one of them on is a lie.
  const hasActiveFilters =
    normalizedQuery !== "" ||
    channelFilters.size > 0 ||
    tagFilters.size > 0 ||
    sourceSelection.size > 0 ||
    editedOnly ||
    deploymentFilter !== "all" ||
    evalGradeFilter !== "all" ||
    watchFilter !== "all" ||
    filterMode !== "all" ||
    membershipFilter !== "all";
  const clearFilters = () => {
    setSearch("");
    setChannelFilters(new Set());
    setTagFilters(new Set());
    setEditedOnly(false);
    setDeploymentFilter("all");
    setEvalGradeFilter("all");
    setWatchFilter("all");
    setSourceSelection(new Set());
    setFilterMode("all");
    setMembershipFilter("all");
  };

  const skillDisplayNames = useMemo(() => {
    const nameCounts = new Map<string, number>();
    for (const skill of skills) {
      nameCounts.set(skill.name, (nameCounts.get(skill.name) || 0) + 1);
    }

    const displayNames = new Map<string, string>();
    for (const skill of skills) {
      const dirName = centralDirName(skill);
      displayNames.set(
        skill.id,
        (nameCounts.get(skill.name) || 0) > 1 && dirName !== skill.name
          ? dirName
          : skill.name
      );
    }
    return displayNames;
  }, [skills]);

  const { filtered, sourceOptions, preSelectionSourceGroups, packKindByKey } = useMemo(() => {
    const result = skills.filter((skill) => {
      const displayName = skillDisplayNames.get(skill.id) || skill.name;
      const matchesSearch = skillSearchMatches(normalizedQuery, [
        skill.name,
        displayName,
        centralDirName(skill),
        skill.description,
      ]);
      if (!matchesSearch) return false;

      if (channelFilters.size > 0 && !channelFilters.has(skill.source_type)) return false;

      if (tagFilters.size > 0) {
        const wantUntagged = tagFilters.has(UNTAGGED_FILTER);
        const matchUntagged = wantUntagged && skill.tags.length === 0;
        const matchTag = skill.tags.some((t) => tagFilters.has(t));
        if (!matchUntagged && !matchTag) return false;
      }

      if (editedOnly && !isEdited(localMarkers[skill.id])) return false;

      if (!matchesDeploymentFilter(skill, deploymentFilter)) return false;

      if (evalGradeFilter !== "all") {
        const summary = evaluationSummaries[skill.id];
        const normalizedGrade = summary?.grade?.trim().toUpperCase() || null;
        if (evalGradeFilter === "ungraded") {
          // Verdict-only evaluations with `grade == null` count as ungraded.
          if (normalizedGrade !== null) return false;
        } else if (evalGradeFilter === "stale") {
          if (!summary?.stale) return false;
        } else if (normalizedGrade !== evalGradeFilter) {
          return false;
        }
      }

      if (watchFilter !== "all") {
        const marker = watchedMarkers[skill.id];
        if (watchFilter === "watched" && (marker?.watch_count ?? 0) === 0) return false;
        if (watchFilter === "moved" && (marker?.moved_count ?? 0) === 0) return false;
      }

      if (!viewedPreset) return true;

      const isDirect = directSkillIds.has(skill.id);
      const isInherited = inheritedSkillMap.has(skill.id);
      const isEffective = isDirect || isInherited;

      if (filterMode === "enabled") {
        if (membershipFilter === "direct") return isDirect;
        if (membershipFilter === "inherited") return isInherited;
        return isEffective;
      }
      if (filterMode === "available") return !isEffective;
      return true;
    });

    if (sortMode === "updated") {
      result.sort((a, b) => {
        if (b.updated_at !== a.updated_at) return b.updated_at - a.updated_at;
        return compareSkillsByNameThenId(a, b);
      });
    } else if (sortMode === "grade") {
      result.sort((a, b) => {
        const sumA = evaluationSummaries[a.id];
        const sumB = evaluationSummaries[b.id];
        const rankDiff = evalGradeRank(sumB?.grade) - evalGradeRank(sumA?.grade);
        if (rankDiff !== 0) return rankDiff;
        const scoreDiff = (sumB?.score_value ?? -1) - (sumA?.score_value ?? -1);
        if (scoreDiff !== 0) return scoreDiff;
        return compareSkillsByNameThenId(a, b);
      });
    } else if (sortMode === "hermes_used") {
      result.sort((a, b) => {
        const usesA = hermesUsageSignals[a.id]?.use_count ?? 0;
        const usesB = hermesUsageSignals[b.id]?.use_count ?? 0;
        if (usesB !== usesA) return usesB - usesA;
        return compareSkillsByNameThenId(a, b);
      });
    } else if (sortMode === "dormant_first") {
      result.sort((a, b) => {
        const rankDiff = dormantSortRank(a) - dormantSortRank(b);
        if (rankDiff !== 0) return rankDiff;
        return compareSkillsByNameThenId(a, b);
      });
    } else if (viewedPreset) {
      // Default sort preserves preset tiers and manual drag order when viewing a preset.
      result.sort((a, b) => {
        const aTier = directSkillIds.has(a.id)
          ? 0
          : inheritedSkillMap.has(a.id)
            ? 1
            : 2;
        const bTier = directSkillIds.has(b.id)
          ? 0
          : inheritedSkillMap.has(b.id)
            ? 1
            : 2;
        if (aTier !== bTier) return aTier - bTier;
        if (aTier === 0) {
          const aOrder = presetSkillOrder.indexOf(a.id);
          const bOrder = presetSkillOrder.indexOf(b.id);
          if (aOrder !== -1 && bOrder !== -1) return aOrder - bOrder;
          if (aOrder !== -1) return -1;
          if (bOrder !== -1) return 1;
        }
        return a.name.localeCompare(b.name);
      });
    } else {
      result.sort(compareSkillsByNameThenId);
    }

    // Candidates, and the grouping to reuse below, come from the result
    // *before* the source selection is applied. Otherwise picking a source
    // would remove the others from the menu the user needs in order to switch
    // sources.
    const { groups, kindByKey } = buildCanonicalPackGroups(result);
    const candidates = groups.map(({ key, label, count }) => ({ key, label, count }));

    if (sourceSelection.size === 0) {
      return {
        filtered: result,
        sourceOptions: candidates,
        preSelectionSourceGroups: groups,
        packKindByKey: kindByKey,
      };
    }

    return {
      filtered: result.filter((skill) => sourceSelection.has(getCanonicalPackInfo(skill).key)),
      sourceOptions: candidates,
      preSelectionSourceGroups: groups,
      packKindByKey: kindByKey,
    };
  }, [
    skills,
    skillDisplayNames,
    normalizedQuery,
    channelFilters,
    tagFilters,
    editedOnly,
    deploymentFilter,
    evalGradeFilter,
    watchFilter,
    sortMode,
    evaluationSummaries,
    watchedMarkers,
    hermesUsageSignals,
    localMarkers,
    sourceSelection,
    filterMode,
    membershipFilter,
    viewedPreset,
    directSkillIds,
    inheritedSkillMap,
    presetSkillOrder,
  ]);
  const editedCount = useMemo(() => countEdited(skills, localMarkers), [skills, localMarkers]);
  const deploymentCounts = useMemo(() => countSkillsByDeployment(skills), [skills]);

  // Without a source selection the groups from above already describe
  // `filtered`; only a narrowing selection forces a rebuild.
  const sourceGroups = useMemo(() => {
    if (!groupBySource) return null;
    if (sourceSelection.size === 0) return preSelectionSourceGroups;
    const labels = new Map(preSelectionSourceGroups.map((group) => [group.key, group.label]));
    return buildCanonicalPackGroups(filtered).groups.map((group) => {
      const known = labels.get(group.key);
      return known === undefined ? group : { ...group, label: known };
    });
  }, [groupBySource, sourceSelection.size, preSelectionSourceGroups, filtered]);

  // A search forces every Source open: a query that matched something inside a
  // collapsed group would otherwise look like no match at all.
  const searching = normalizedQuery !== "";
  const sourceRows = useMemo<SkillListRow[]>(
    () =>
      buildSkillRows({
        groups: sourceGroups,
        skills: filtered,
        openBySource: groupOpen,
        searching,
      }),
    [sourceGroups, filtered, groupOpen, searching]
  );

  const {
    isMultiSelect, setIsMultiSelect,
    selectedIds,
    toggleSelect,
    isAllSelected,
    anyDisabled,
    handleSelectAll,
    exitMultiSelect,
  } = useMultiSelect({
    items: skills,
    // Collapsing a group is a display choice, so the selection still covers the
    // whole filtered list: select-all and bulk delete must not be bounded by
    // which groups happen to be open.
    filtered,
    getKey: (s) => s.id,
    isItemActive: (s) =>
      viewedPreset ? directSkillIds.has(s.id) || inheritedSkillMap.has(s.id) : true,
    filterSignal: JSON.stringify([
      search,
      [...channelFilters].sort(),
      [...tagFilters].sort(),
      [...sourceSelection].sort(),
      editedOnly,
      deploymentFilter,
      evalGradeFilter,
      watchFilter,
      filterMode,
      membershipFilter,
      viewedPreset?.id ?? null,
    ]),
    escapeEnabled:
      !batchTagDialogOpen &&
      !batchSyncDialogOpen &&
      batchTargetDialogMode === null &&
      packDeploySkillIds === null &&
      !batchDeleteConfirm,
  });

  const selectSkillIds = useCallback(
    (ids: readonly string[]) => {
      if (ids.length === 0) return;
      const desired = new Set(ids);
      setIsMultiSelect(true);
      for (const existingId of selectedIds) {
        if (!desired.has(existingId)) toggleSelect(existingId);
      }
      for (const nextId of desired) {
        if (!selectedIds.has(nextId)) toggleSelect(nextId);
      }
    },
    [selectedIds, setIsMultiSelect, toggleSelect],
  );

  // Selected skills with no row on screen: the skills of a Source collapsed
  // after they were picked, the ones select-all swept up while collapsed, and
  // ones a filter no longer matches since they were picked (removing a tag the
  // tag filter is on, say). Bulk actions run on the selection, not on the
  // rendered rows, so this is the gap between what the user selected and what
  // they can count.
  const hiddenSelectedCount = useMemo(
    () =>
      isMultiSelect ? countHiddenSelected(selectedIds, renderedSkillIds(sourceRows)) : 0,
    [isMultiSelect, sourceRows, selectedIds]
  );
  const hiddenTexts = hiddenSelectionTexts(t, selectedIds.size, hiddenSelectedCount);

  const selectedSkill = useMemo(
    () => skills.find((skill) => skill.id === detailSkillId) || null,
    [detailSkillId, skills]
  );

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const handleDragEnd = useCallback(
    async (event: DragEndEvent) => {
      const { active, over } = event;
      if (!over || active.id === over.id || !viewedPreset) return;

      // Only reorder enabled skills (they are always at the front)
      const enabledSkills = filtered.filter((s) => s.preset_ids.includes(viewedPreset.id));
      const oldIndex = enabledSkills.findIndex((s) => s.id === active.id);
      const newIndex = enabledSkills.findIndex((s) => s.id === over.id);
      if (oldIndex === -1 || newIndex === -1) return;

      const reordered = [...enabledSkills];
      const [moved] = reordered.splice(oldIndex, 1);
      reordered.splice(newIndex, 0, moved);

      // Optimistic update
      setPresetSkillOrder(reordered.map((s) => s.id));

      try {
        await api.reorderPresetSkills(viewedPreset.id, reordered.map((s) => s.id));
      } catch {
        // Revert on failure
        await api.getPresetSkillOrder(viewedPreset.id).then(setPresetSkillOrder).catch(() => {});
      }
    },
    [filtered, viewedPreset]
  );

  // Grouped or non-default sorted order differs from preset manual order, so
  // drag-and-drop stays disabled whenever grouping or an alternate sort is active.
  const canDrag = !!viewedPreset && !groupBySource && sortMode === "name";

  useEffect(() => onBackupStatusChanged(setGitStatus), []);

  const refreshGitStatus = useCallback(async () => {
    try {
      await api.gitBackupFetch().catch(() => {});
      const status = await api.gitBackupStatus();
      setGitStatus(status);
    } catch {
      // not critical
    }
  }, []);

  // Local-only status refresh: no `git fetch`, so it can fire from
  // dependency-driven effects without driving the file-watcher → refresh
  // → fetch feedback loop.
  const refreshGitStatusLocal = useCallback(async () => {
    try {
      const status = await api.gitBackupStatus();
      setGitStatus(status);
    } catch {
      // not critical
    }
  }, []);

  useEffect(() => {
    (async () => {
      const savedRemote = (await api.getSettings("git_backup_remote_url").catch(() => null))?.trim() || "";
      const status = await api.gitBackupStatus().catch(() => null);
      setGitStatus(status);
      // The saved setting is the single source of truth. Do not backfill from
      // `.git/config` — that made a cleared URL reappear after disconnect (#260).
      setGitRemoteConfig(savedRemote);
    })();
  }, []);

  useEffect(() => {
    const handleWindowFocus = () => {
      refreshGitStatus();
    };
    const handleVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        refreshGitStatus();
      }
    };

    window.addEventListener("focus", handleWindowFocus);
    document.addEventListener("visibilitychange", handleVisibilityChange);
    return () => {
      window.removeEventListener("focus", handleWindowFocus);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    };
  }, [refreshGitStatus]);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      refreshGitStatusLocal();
    }, 400);
    return () => window.clearTimeout(timer);
  }, [skills, refreshGitStatusLocal]);

  const handleToggleSkillTarget = useCallback(
    async (skill: ManagedSkill, toolKey: string, enabled: boolean) => {
      if (togglingTarget) return;
      setTogglingTarget({ skillId: skill.id, tool: toolKey });
      const displayName = getToolDisplayName(toolKey, tools);
      try {
        if (enabled) {
          await api.syncSkillToTool(skill.id, toolKey);
          toast.success(t("mySkills.targetInstalled", { name: skill.name, agent: displayName }));
        } else {
          await api.unsyncSkillFromTool(skill.id, toolKey);
          toast.success(t("mySkills.targetUninstalled", { name: skill.name, agent: displayName }));
        }
        await refreshManagedSkills();
      } catch (error: unknown) {
        toast.error(getErrorMessage(error, t("common.error")));
        await refreshManagedSkills();
      } finally {
        setTogglingTarget(null);
      }
    },
    [togglingTarget, tools, t, refreshManagedSkills]
  );

  const scheduleRefreshAfterDelete = useCallback(() => {
    if (refreshAfterDeleteRef.current !== null) {
      window.clearTimeout(refreshAfterDeleteRef.current);
    }
    refreshAfterDeleteRef.current = window.setTimeout(() => {
      refreshAfterDeleteRef.current = null;
      void Promise.all([refreshManagedSkills(), refreshPresets()]);
    }, 300);
  }, [refreshManagedSkills, refreshPresets]);

  useEffect(() => {
    return () => {
      if (refreshAfterDeleteRef.current !== null) {
        window.clearTimeout(refreshAfterDeleteRef.current);
      }
    };
  }, []);

  const handleDeleteSkill = useCallback(
    (skill: ManagedSkill) => {
      setDeletingIds((prev) => {
        if (prev.has(skill.id)) return prev;
        const next = new Set(prev);
        next.add(skill.id);
        return next;
      });
      void (async () => {
        try {
          await api.deleteManagedSkill(skill.id);
          if (selectedSkill?.id === skill.id) closeSkillDetail();
          toast.success(`${skill.name} ${t("mySkills.deleted")}`);
        } catch (error: unknown) {
          toast.error(getErrorMessage(error, t("common.error")));
        } finally {
          setDeletingIds((prev) => {
            if (!prev.has(skill.id)) return prev;
            const next = new Set(prev);
            next.delete(skill.id);
            return next;
          });
          scheduleRefreshAfterDelete();
        }
      })();
    },
    [selectedSkill, closeSkillDetail, t, scheduleRefreshAfterDelete]
  );

  const handleBatchDelete = async () => {
    const ids = Array.from(selectedIds);
    try {
      const result = await api.deleteManagedSkills(ids);
      if (selectedSkill && ids.includes(selectedSkill.id) && !result.failed.includes(selectedSkill.id)) {
        closeSkillDetail();
      }
      if (result.deleted > 0) {
        toast.success(t("mySkills.batchDeleted", { count: result.deleted }));
      }
      if (result.failed.length > 0) {
        toast.error(t("mySkills.batchDeleteFailed", { count: result.failed.length }));
      }
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      exitMultiSelect();
      setBatchDeleteConfirm(false);
      await Promise.all([refreshManagedSkills(), refreshPresets()]);
    }
  };

  const handleBatchEditTags = async (adds: string[], removes: string[]) => {
    const selectedSkillsList = skills.filter((s) => selectedIds.has(s.id));
    let updated = 0;
    let failed = 0;
    for (const skill of selectedSkillsList) {
      const removeSet = new Set(removes);
      const remaining = skill.tags.filter((tag) => !removeSet.has(tag));
      const merged = [...remaining];
      for (const tag of adds) {
        if (!merged.includes(tag)) merged.push(tag);
      }
      const changed =
        merged.length !== skill.tags.length ||
        merged.some((tag, i) => tag !== skill.tags[i]);
      if (!changed) continue;
      try {
        await api.setSkillTags(skill.id, merged);
        updated++;
      } catch {
        failed++;
      }
    }
    if (updated > 0) {
      toast.success(t("mySkills.batchTagsUpdated", { count: updated }));
    }
    if (failed > 0) {
      toast.error(t("mySkills.batchTagsFailed", { count: failed }));
    }
    await refreshManagedSkills();
    await refreshAllTags();
  };

  const handleBatchTogglePreset = async () => {
    if (!viewedPreset || batchToggling) return;
    const enabling = anyDisabled;
    let count = 0;
    let failed = 0;
    setBatchToggling(true);
    try {
      for (const skill of togglableSelectedSkills) {
        try {
          if (enabling) {
            await api.addSkillToPreset(skill.id, viewedPreset.id);
          } else {
            await api.removeSkillFromPreset(skill.id, viewedPreset.id);
          }
          count++;
        } catch {
          failed++;
          // continue with remaining
        }
      }
      if (count > 0) {
        toast.success(enabling
          ? t("mySkills.batchEnabled", { count })
          : t("mySkills.batchDisabled", { count }));
      }
      if (failed > 0) {
        toast.error(t("mySkills.batchToggleFailed", { count: failed }));
      }
      await Promise.all([refreshManagedSkills(), refreshPresets()]);
    } finally {
      setBatchToggling(false);
    }
  };

  const handleBatchSyncAgents = async (agentKeys: string[]) => {
    const selectedSkillsList = skills.filter((s) => selectedIds.has(s.id));
    let synced = 0;
    let failed = 0;
    for (const skill of selectedSkillsList) {
      for (const agentKey of agentKeys) {
        if (skill.targets.some((target) => target.tool === agentKey)) continue;
        try {
          await api.syncSkillToTool(skill.id, agentKey);
          synced++;
        } catch {
          failed++;
        }
      }
    }
    if (synced > 0) {
      toast.success(t("mySkills.batchSynced", { count: synced }));
    }
    if (failed > 0) {
      toast.error(t("mySkills.batchSyncFailed", { count: failed }));
    }
    await Promise.all([refreshManagedSkills(), refreshTools()]);
  };

  /** Skills a batch update found gone from, or unable to reach, their source (sm-2eo.4). */
  const toastSourceStates = (result: api.BatchUpdateSkillsResult) => {
    const gone = result.source_gone ?? [];
    if (gone.length > 0) {
      toast.info(t("mySkills.batchSourceGone", { count: gone.length }));
    }
    const unreachable = result.source_unreachable ?? [];
    if (unreachable.length > 0) {
      toast.warning(t("mySkills.batchSourceUnreachable", { count: unreachable.length }));
    }
  };

  const handleBatchRefresh = async () => {
    const refreshableSkills = skills.filter((skill) => selectedIds.has(skill.id) && canRefresh(skill));
    if (refreshableSkills.length === 0) return;

    setBatchUpdating(true);
    try {
      const result = await api.batchUpdateSkills(refreshableSkills.map((skill) => skill.id));
      if (result.refreshed > 0) {
        toast.success(t("mySkills.batchUpdated", { count: result.refreshed }));
      }
      toastSourceStates(result);
      if (result.unchanged > 0) {
        toast.info(t("mySkills.batchAlreadyUpToDate", { count: result.unchanged }));
      }
      if (result.held_back.length > 0) {
        toast.warning(
          t("mySkills.batchHeldBack", {
            count: result.held_back.length,
            names: result.held_back.slice(0, 3).join("、"),
          })
        );
      }
      if (result.failed.length > 0) {
        const details = formatBatchFailureSummary(result.failed);
        toast.error(
          details
            ? t("mySkills.batchUpdateFailedDetail", {
                count: result.failed.length,
                details,
              })
            : t("mySkills.batchUpdateFailed", { count: result.failed.length }),
        );
      }
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(
        t("mySkills.batchUpdateFailedDetail", {
          count: refreshableSkills.length,
          details: reason,
        }),
      );
    } finally {
      await refreshManagedSkills();
      setBatchUpdating(false);
    }
  };

  /** The update the user has been asked to confirm, and what it would remove. */
  const [pendingRemoval, setPendingRemoval] = useState<{
    skill: ManagedSkill;
    removals: api.PendingRemoval[];
    approval: string | null;
    /** Local edits the update would replace, and why (sm-69q.4). */
    overwrites?: api.PendingOverwrite[];
    overwriteReason?: api.OverwriteReason | null;
    /** Set when the pending replacement is a relink, so confirming re-uses the
     *  directory the user already chose instead of asking for it again. */
    relinkSource?: string;
  } | null>(null);

  /** An update held over merge conflicts (sm-69q.6). */
  const [mergeHold, setMergeHold] = useState<{
    skill: ManagedSkill;
    report: api.MergeReport;
  } | null>(null);

  const handleUpdateAvailableSkills = async () => {
    const updatableSkills = skills.filter(
      (skill) => skill.update_status === "update_available" && canRefresh(skill)
    );
    if (updatableSkills.length === 0) return;

    setBatchUpdating(true);
    try {
      const result = await api.batchUpdateSkills(updatableSkills.map((skill) => skill.id));
      if (result.refreshed > 0) {
        toast.success(t("mySkills.batchUpdated", { count: result.refreshed }));
      }
      toastSourceStates(result);
      if (result.unchanged > 0) {
        toast.info(t("mySkills.batchAlreadyUpToDate", { count: result.unchanged }));
      }
      if (result.held_back.length > 0) {
        toast.warning(
          t("mySkills.batchHeldBack", {
            count: result.held_back.length,
            names: result.held_back.slice(0, 3).join("、"),
          })
        );
      }
      if (result.failed.length > 0) {
        const details = formatBatchFailureSummary(result.failed);
        toast.error(
          details
            ? t("mySkills.batchUpdateFailedDetail", {
                count: result.failed.length,
                details,
              })
            : t("mySkills.batchUpdateFailed", { count: result.failed.length }),
        );
      }
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(
        t("mySkills.batchUpdateFailedDetail", {
          count: updatableSkills.length,
          details: reason,
        }),
      );
    } finally {
      await refreshManagedSkills();
      setBatchUpdating(false);
    }
  };

  const handleTogglePreset = async (skill: ManagedSkill) => {
    if (!viewedPreset) return;
    const isDirect = directSkillIds.has(skill.id);
    const isInheritedOnly = inheritedSkillMap.has(skill.id) && !isDirect;
    if (isInheritedOnly) return;
    if (isDirect) {
      await api.removeSkillFromPreset(skill.id, viewedPreset.id);
      toast.success(`${skill.name} ${t("mySkills.disabledInPreset")}`);
    } else {
      await api.addSkillToPreset(skill.id, viewedPreset.id);
      toast.success(`${skill.name} ${t("mySkills.enabledInPreset")}`);
    }
    await Promise.all([refreshManagedSkills(), refreshPresets()]);
  };

  const handleCheckAllUpdates = async () => {
    setCheckingAll(true);
    try {
      await api.checkAllSkillUpdates(true);
      toast.success(t("mySkills.updateActions.checkedAll"));
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      await refreshManagedSkills();
      setCheckingAll(false);
    }
  };

  const handleCheckUpdate = async (skill: ManagedSkill) => {
    setCheckingSkillId(skill.id);
    try {
      await api.checkSkillUpdate(skill.id, true);
      await refreshManagedSkills();
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(t("mySkills.skillCheckFailed", { name: skill.name, reason }));
      await refreshManagedSkills();
    } finally {
      setCheckingSkillId(null);
    }
  };

  const handleRefreshSkill = async (skill: ManagedSkill, approvedRemovals?: string) => {
    setUpdatingSkillId(skill.id);
    try {
      if (skill.source_type === "local" || skill.source_type === "import") {
        const result = await api.reimportLocalSkill(skill.id, approvedRemovals);
        if (result.pending_removals.length > 0) {
          setPendingRemoval({
            skill,
            removals: result.pending_removals,
            approval: result.removal_approval,
          });
          return;
        }
        toast.success(t("mySkills.updateActions.reimported"));
      } else {
        const result = await api.updateSkill(skill.id, approvedRemovals);
        // Merged with conflicts (sm-69q.6): nothing was changed; ask per file.
        if (result.merge && result.merge.conflicts.length > 0) {
          setMergeHold({ skill, report: result.merge });
          return;
        }
        // Nothing was changed: the update would have taken away files the new
        // version does not have (#256), or replaced local edits (sm-69q.4).
        // Show them and let the user decide.
        const overwrites = result.pending_overwrites ?? [];
        if (result.pending_removals.length > 0 || overwrites.length > 0) {
          setPendingRemoval({
            skill,
            removals: result.pending_removals,
            approval: result.removal_approval,
            overwrites,
            overwriteReason: result.overwrite_reason ?? null,
          });
          return;
        }
        const mergedCount = (result.merge?.merged.length ?? 0) + (result.merge?.resolved.length ?? 0);
        if (result.skill.update_status === "source_gone") {
          toast.info(t("mySkills.updateStatus.sourceGone"));
        } else if (result.skill.update_status === "source_unreachable") {
          toast.warning(t("mySkills.updateStatus.sourceUnreachable"));
        } else if (result.content_changed && mergedCount > 0) {
          toast.success(t("mergeUpdate.applied", { count: mergedCount }));
        } else if (result.content_changed) {
          toast.success(t("mySkills.updateActions.updated"));
        } else {
          toast.info(t("mySkills.updateActions.alreadyUpToDate"));
        }
      }
      await refreshManagedSkills();
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(t("mySkills.skillUpdateFailed", { name: skill.name, reason }));
      await refreshManagedSkills();
    } finally {
      setUpdatingSkillId(null);
    }
  };

  const handleRelinkSource = async (
    skill: ManagedSkill,
    presetSource?: string,
    approvedRemovals?: string,
  ) => {
    const selected =
      presetSource ?? (await dialogOpen({ directory: true, multiple: false }));
    if (!selected || Array.isArray(selected)) return;

    setUpdatingSkillId(skill.id);
    try {
      const result = await api.relinkLocalSkillSource(
        skill.id,
        selected,
        approvedRemovals,
      );
      if (result.pending_removals.length > 0) {
        setPendingRemoval({
          skill,
          removals: result.pending_removals,
          approval: result.removal_approval,
          relinkSource: selected,
        });
        return;
      }
      toast.success(t("mySkills.updateActions.relinked"));
      await refreshManagedSkills();
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(t("mySkills.relinkFailed", { name: skill.name, reason }));
      await refreshManagedSkills();
    } finally {
      setUpdatingSkillId(null);
    }
  };

  const handleDetachSource = async (skill: ManagedSkill) => {
    setUpdatingSkillId(skill.id);
    try {
      await api.detachLocalSkillSource(skill.id);
      toast.success(t("mySkills.updateActions.detachedSource"));
      await refreshManagedSkills();
    } catch (error: unknown) {
      const reason = sanitizeErrorReason(getErrorMessage(error, t("common.error")));
      toast.error(t("mySkills.detachFailed", { name: skill.name, reason }));
      await refreshManagedSkills();
    } finally {
      setUpdatingSkillId(null);
    }
  };

  const handleAddTag = async (skill: ManagedSkill, inputValue?: string) => {
    const trimmed = (inputValue ?? tagInput).trim();
    if (!trimmed || skill.tags.includes(trimmed)) {
      setTagInput("");
      return;
    }
    try {
      await api.setSkillTags(skill.id, [...skill.tags, trimmed]);
      toast.success(t("mySkills.tags.tagAdded"));
      setTagEditSkillId(null);
      setTagInput("");
      await refreshManagedSkills();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    }
  };

  const handleRemoveTag = async (skill: ManagedSkill, tagToRemove: string) => {
    try {
      await api.setSkillTags(skill.id, skill.tags.filter((t) => t !== tagToRemove));
      toast.success(t("mySkills.tags.tagsUpdated"));
      await refreshManagedSkills();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    }
  };

  // Replace `oldTag` with `newTag` in the active filter set so the current
  // filtering survives a rename/delete.
  const replaceTagInFilters = (oldTag: string, newTag?: string) =>
    setTagFilters((prev) => {
      if (!prev.has(oldTag)) return prev;
      const next = new Set(prev);
      next.delete(oldTag);
      if (newTag) next.add(newTag);
      return next;
    });

  // Throws on failure so the rename dialog stays open (it only closes after a
  // resolved onRename), matching how RenamePresetDialog behaves.
  const handleRenameTag = async (newName: string) => {
    const oldName = tagToRename;
    if (oldName === null) return;
    const trimmed = newName.trim();
    if (!trimmed || trimmed === oldName) return;
    try {
      await api.renameTag(oldName, trimmed);
      replaceTagInFilters(oldName, trimmed);
      toast.success(t("mySkills.tags.tagRenamed"));
      await refreshManagedSkills();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
      throw error;
    }
  };

  const handleDeleteTag = async () => {
    const tag = tagToDelete;
    if (tag === null) return;
    try {
      await api.deleteTag(tag);
      replaceTagInFilters(tag);
      toast.success(t("mySkills.tags.tagDeleted"));
      await refreshManagedSkills();
    } catch (error: unknown) {
      toast.error(getErrorMessage(error, t("common.error")));
    }
  };

  const getTagOptions = (skill: ManagedSkill, keyword: string) => {
    const needle = keyword.trim().toLowerCase();
    return allTags.filter((tag) => {
      if (skill.tags.includes(tag)) return false;
      if (!needle) return true;
      return tag.toLowerCase().includes(needle);
    });
  };

  type GitToolbarMode =
    | "loading"
    | "uninitialized"
    | "needs_remote"
    | "needs_fix"
    | "up_to_date"
    | "pending_changes";

  const getGitToolbarMode = (): GitToolbarMode => {
    if (!gitStatus) return "loading";
    if (!gitStatus.is_repo) return "uninitialized";
    if (!gitStatus.remote_url && !gitRemoteConfig) return "needs_remote";
    if (
      gitStatus.upstream_health === "unrelated_histories"
      || gitStatus.upstream_health === "detached"
    ) {
      return "needs_fix";
    }
    // First-push case: remote is set but upstream tracking is not yet established.
    // Treat as a normal pending sync — the push path will set upstream automatically.
    if (gitStatus.upstream_health === "no_upstream") {
      return "pending_changes";
    }
    if (gitStatus.has_changes || gitStatus.ahead > 0 || gitStatus.behind > 0) {
      return "pending_changes";
    }
    return "up_to_date";
  };

  const getGitStatusMeta = (mode: GitToolbarMode) => {
    if (gitStatus?.upstream_health === "push_failed") {
      return {
        icon: ArrowUpCircle,
        label: t("backup.pushFailure.title"),
        className: "text-red-500",
        iconClassName: "",
      };
    }
    if (mode === "loading") {
      return {
        icon: Loader2,
        label: t("backup.status.loading"),
        className: "text-muted",
        iconClassName: "animate-spin",
      };
    }
    if (mode === "uninitialized" || mode === "needs_remote") {
      return {
        icon: GitBranch,
        label: t("backup.status.notConnected"),
        className: "text-muted",
        iconClassName: "",
      };
    }
    if (mode === "needs_fix") {
      return {
        icon: Wrench,
        label: t("backup.status.needsFix"),
        className: "text-red-500",
        iconClassName: "",
      };
    }
    if (mode === "pending_changes") {
      return {
        icon: ArrowUpCircle,
        label: t("backup.status.pending"),
        className: "text-amber-600 dark:text-amber-400",
        iconClassName: "",
      };
    }
    return {
      icon: CheckCircle2,
      label: t("backup.status.synced"),
      className: "text-muted",
      iconClassName: "",
    };
  };

  const sourceIcon = (type: string) => {
    switch (type) {
      case "git":
      case "skillssh":
        return <Github className="h-3 w-3" />;
      case "local":
      case "import":
        return <HardDrive className="h-3 w-3" />;
      default:
        return <Globe className="h-3 w-3" />;
    }
  };

  const canRefresh = (skill: ManagedSkill) =>
    !skill.pin?.pinned && // sm-69q.5: a pinned skill is never updated
    (skill.source_type === "git" ||
      skill.source_type === "skillssh" ||
      ((skill.source_type === "local" || skill.source_type === "import") && !!skill.source_ref));

  const anyRefreshableSelected = useMemo(
    () => skills.some((skill) => selectedIds.has(skill.id) && canRefresh(skill)),
    [skills, selectedIds]
  );
  const availableUpdateCount = useMemo(
    () => skills.filter((skill) => skill.update_status === "update_available" && canRefresh(skill)).length,
    [skills]
  );
  const refreshableSelectedCount = useMemo(
    () => skills.filter((skill) => selectedIds.has(skill.id) && canRefresh(skill)).length,
    [skills, selectedIds]
  );
  /**
   * Only the selected skills the toggle would actually change — a mixed selection
   * enables the ones that are off, so the button must not count the rest.
   */
  const togglableSelectedSkills = useMemo(() => {
    if (!viewedPreset) return [];
    const enabling = anyDisabled;
    return skills.filter((skill) => {
      if (!selectedIds.has(skill.id)) return false;
      const isDirect = directSkillIds.has(skill.id);
      const isInheritedOnly = inheritedSkillMap.has(skill.id) && !isDirect;
      if (isInheritedOnly) return false;
      return isDirect !== enabling;
    });
  }, [skills, selectedIds, viewedPreset, anyDisabled, directSkillIds, inheritedSkillMap]);

  const sourceTypeLabel = (skill: ManagedSkill) =>
    skill.source_type === "skillssh" ? "skills.sh" : skill.source_type;

  const refreshLabel = (skill: ManagedSkill) =>
    skill.source_type === "local" || skill.source_type === "import"
      ? t("mySkills.updateActions.reimport")
      : t("mySkills.updateActions.update");

  type SkillStatusBadge = {
    label: string;
    className: string;
    title?: string;
    isError?: boolean;
    isUpdateBadge?: boolean;
  };

  const statusBadge = (skill: ManagedSkill): SkillStatusBadge | null => {
    const errorDetail = skill.last_check_error?.trim() || null;
    if (skill.update_status === "update_available" && skill.pin?.pinned) {
      return {
        label: t("pin.badge"),
        className: "bg-surface-hover text-muted",
      };
    }
    if (skill.update_status === "update_available") {
      return {
        label: "Update",
        className: "bg-amber-500/12 text-amber-600 dark:text-amber-400",
        isUpdateBadge: true,
      };
    }
    if (skill.update_status === "source_missing") {
      return {
        label: t("mySkills.updateStatus.sourceMissing"),
        className: "bg-red-500/10 text-red-600 dark:text-red-300",
        title: errorDetail ?? undefined,
      };
    }
    if (skill.update_status === "error") {
      return {
        label: t("mySkills.updateStatus.error"),
        className: "bg-red-500/10 text-red-600 dark:text-red-300",
        title: errorDetail ?? t("mySkills.updateStatus.error"),
        isError: true,
      };
    }
    return null;
  };

  /** A source state (sm-2eo.4), with the pin beside it when there is one:
   *  neither may hide the other (owner's decision, detail 2). Also attaches an
   *  accessible error badge whenever `last_check_error` is non-empty (sm-566). */
  const statusBadges = (skill: ManagedSkill): SkillStatusBadge[] => {
    const errorDetail = skill.last_check_error?.trim() || null;
    const sourceState: SkillStatusBadge | null =
      skill.update_status === "source_gone"
        ? { label: t("mySkills.updateStatus.sourceGone"), className: "bg-surface-active text-muted" }
        : skill.update_status === "source_unreachable"
          ? {
              label: t("mySkills.updateStatus.sourceUnreachable"),
              className: "bg-amber-500/12 text-amber-600 dark:text-amber-400",
              title: errorDetail ?? undefined,
              isError: Boolean(errorDetail),
            }
          : null;

    const result: SkillStatusBadge[] = [];
    if (sourceState && skill.pin?.pinned) {
      result.push(sourceState, {
        label: t("mySkills.updateStatus.pinned"),
        className: "bg-surface-hover text-muted",
      });
    } else {
      const badge = sourceState ?? statusBadge(skill);
      if (badge) result.push(badge);
    }

    if (errorDetail && !result.some((badge) => badge.isError)) {
      result.push({
        label: t("mySkills.updateStatus.error"),
        className: "bg-red-500/10 text-red-600 dark:text-red-300",
        title: errorDetail,
        isError: true,
      });
    }

    return result;
  };

  const renderDormancyStateBadge = (skill: ManagedSkill) => {
    if (isSkillUndeployedInPreset(skill)) {
      return (
        <span
          data-testid="skill-in-preset-badge"
          className="inline-flex shrink-0 items-center rounded-full bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300"
        >
          {t("deployments.inPresetBadge", { defaultValue: "In Preset" })}
        </span>
      );
    }
    if (isSkillDormant(skill)) {
      return (
        <span
          data-testid="skill-dormant-badge"
          className="inline-flex shrink-0 items-center rounded-full bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-muted"
        >
          {t("deployments.dormantBadge", { defaultValue: "Dormant" })}
        </span>
      );
    }
    return null;
  };

  const renderHermesUsagePill = (skill: ManagedSkill) => {
    const usage = hermesUsageSignals[skill.id];
    if (!usage || usage.use_count <= 0) return null;
    const tooltip = t("mySkills.hermesUsageTooltip", {
      uses: usage.use_count,
      views: usage.view_count,
      profiles: usage.profile_count,
      defaultValue: "Hermes: {{uses}} uses · {{views}} views across {{profiles}} profile(s)",
    });
    return (
      <span
        data-testid={`skill-hermes-usage-${skill.id}`}
        title={tooltip}
        aria-label={tooltip}
        className="inline-flex shrink-0 items-center gap-1 rounded-full bg-violet-500/10 px-2 py-0.5 text-[11px] font-medium text-violet-700 tabular-nums dark:text-violet-300"
      >
        <Activity className="h-3 w-3 shrink-0" aria-hidden="true" />
        {t("mySkills.hermesUsageBadge", {
          count: usage.use_count,
          defaultValue: "Hermes · {{count}}",
        })}
      </span>
    );
  };

  const toggleDeploymentFilter = (mode: Exclude<DeploymentFilterMode, "all">) => {
    setDeploymentFilter((current) => (current === mode ? "all" : mode));
  };

  const renderNonGlobalScopeBadges = (skill: ManagedSkill) => {
    const grouped = groupDeploymentsByScope(getSkillDeployments(skill));
    if (
      grouped.shared.length === 0 &&
      grouped.instance.length === 0 &&
      grouped.project.length === 0
    ) {
      return null;
    }

    const sharedHasWarning = grouped.shared.some(hasDeploymentWarning);
    const sharedHasActive = grouped.shared.some(isDeploymentActive);
    const sharedTitles = grouped.shared.map((dep) => {
      const label = formatSharedLabel(dep);
      return hasDeploymentWarning(dep) ? `${label} (${dep.status})` : label;
    });

    const instanceHasWarning = grouped.instance.some(hasDeploymentWarning);
    const instanceHasActive = grouped.instance.some(isDeploymentActive);
    const instanceTitles = grouped.instance.map((dep) => {
      const label = formatInstanceLabel(dep);
      return hasDeploymentWarning(dep) ? `${label} (${dep.status})` : label;
    });
    const instanceLabel =
      grouped.instance.length === 1
        ? formatInstanceLabel(grouped.instance[0])
        : t("deployments.card.instanceCount", {
            defaultValue: "{{count}} profiles",
            count: grouped.instance.length,
          });

    const projectNames = Array.from(
      new Set(grouped.project.map((dep) => formatProjectName(dep, projects))),
    );
    const projectHasWarning = grouped.project.some(hasDeploymentWarning);
    const projectHasActive = grouped.project.some(isDeploymentActive);
    const projectLabel =
      projectNames.length === 1
        ? projectNames[0]
        : t("deployments.card.projectCount", {
            defaultValue: "{{count}} projects",
            count: projectNames.length,
          });

    return (
      <>
        {grouped.shared.length > 0 && (
          <span
            data-testid="skill-shared-scope-badge"
            title={sharedTitles.join(", ")}
            className={cn(
              "inline-flex max-w-[140px] shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium",
              sharedHasWarning
                ? "bg-amber-500/12 text-amber-600 dark:text-amber-400"
                : sharedHasActive
                  ? "bg-violet-500/10 text-violet-600 dark:text-violet-400"
                  : "bg-surface-hover text-muted",
            )}
          >
            {sharedHasWarning ? (
              <AlertTriangle className="h-3 w-3 shrink-0" />
            ) : (
              <FolderSync className="h-3 w-3 shrink-0" />
            )}
            <span className="truncate">
              {t("deployments.scope.sharedShort", { defaultValue: "Shared" })}
            </span>
          </span>
        )}
        {grouped.instance.length > 0 && (
          <span
            data-testid="skill-instance-scope-badge"
            title={instanceTitles.join(", ")}
            className={cn(
              "inline-flex max-w-[140px] shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium",
              instanceHasWarning
                ? "bg-amber-500/12 text-amber-600 dark:text-amber-400"
                : instanceHasActive
                  ? "bg-sky-500/10 text-sky-600 dark:text-sky-400"
                  : "bg-surface-hover text-muted",
            )}
          >
            {instanceHasWarning ? (
              <AlertTriangle className="h-3 w-3 shrink-0" />
            ) : (
              <Layers className="h-3 w-3 shrink-0" />
            )}
            <span className="truncate">{instanceLabel}</span>
          </span>
        )}
        {grouped.project.length > 0 && (
          <span
            data-testid="skill-project-scope-badge"
            title={projectNames.join(", ")}
            className={cn(
              "inline-flex max-w-[140px] shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium",
              projectHasWarning
                ? "bg-amber-500/12 text-amber-600 dark:text-amber-400"
                : projectHasActive
                  ? "bg-emerald-500/10 text-emerald-600 dark:text-emerald-400"
                  : "bg-surface-hover text-muted",
            )}
          >
            {projectHasWarning ? (
              <AlertTriangle className="h-3 w-3 shrink-0" />
            ) : (
              <FolderOpen className="h-3 w-3 shrink-0" />
            )}
            <span className="truncate">{projectLabel}</span>
          </span>
        )}
      </>
    );
  };

  const renderInheritedViaBadge = (
    skill: ManagedSkill,
    isDirect: boolean,
    inheritedInfo: PresetProvenanceSkill | undefined,
  ) => {
    if (!inheritedInfo) return null;
    const chains = inheritedInfo.via_chains ?? [];
    const primaryChain = chains[0] ?? [];
    const ownerRef = primaryChain[primaryChain.length - 1] ?? primaryChain[0] ?? null;
    if (!ownerRef) return null;
    const tooltip = chains
      .map((chain) => chain.map((node) => node.name).join(" → "))
      .join("; ");
    const label = isDirect
      ? t("presetComposition.alsoViaPreset", {
          preset: ownerRef.name,
          defaultValue: "+ via {{preset}}",
        })
      : t("presetComposition.viaPreset", {
          preset: ownerRef.name,
          defaultValue: "via {{preset}}",
        });

    return (
      <button
        type="button"
        data-testid={`skill-inherited-via-${skill.id}`}
        title={tooltip || ownerRef.name}
        onClick={(event) => {
          event.stopPropagation();
          setViewedPresetId?.(ownerRef.id);
        }}
        className="inline-flex max-w-[160px] shrink-0 items-center gap-1 rounded-full border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 transition-colors hover:bg-sky-500/20 dark:text-sky-300"
      >
        <span className="truncate">{label}</span>
      </button>
    );
  };

  return (
    <div className="app-page">
      <div className="app-page-header pr-2 pb-1 flex items-center justify-between gap-3">
        <h1 className="app-page-title flex items-center gap-2">
          {t("mySkills.title")}
          <span className="app-badge">
            {skills.length}
          </span>
        </h1>

      </div>

      <OrphanedFoldersNotice
        skills={skills}
        onAdopted={async () => {
          await refreshManagedSkills();
        }}
      />

      {viewedPreset && (
        <PresetCompositionHeader
          preset={viewedPreset}
          presets={presets}
          membershipFilter={membershipFilter}
          presetScopeActive={filterMode === "enabled"}
          inheritedFilterCount={inheritedSkillMap.size}
          onSelectMembershipFilter={handleSelectMembershipFilter}
          onCompositionLoaded={setCompositionDetail}
          onSelectPreset={(presetId) => setViewedPresetId?.(presetId)}
          onOpenExtractCore={() => setExtractCoreOpen(true)}
          onCompositionMutated={handleCompositionMutated}
        />
      )}

      <div className="app-toolbar">
        <div className="flex flex-1 items-center gap-3">
          <div className="relative w-full min-w-[200px] max-w-[280px]">
            <Search className="absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
            <input
              type="text"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder={t("mySkills.searchPlaceholder")}
              className="app-input w-full pl-9 font-medium"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
            />
          </div>

          <div className="app-segmented app-toolbar-segmented shrink-0">
            {(["all", "enabled", "available"] as const).map((mode) => (
              <button
                key={mode}
                onClick={() => {
                  setFilterMode(mode);
                  if (mode !== "enabled") setMembershipFilter("all");
                }}
                className={cn(
                  "app-segmented-button",
                  filterMode === mode && "app-segmented-button-active"
                )}
              >
                {t(`mySkills.filters.${mode}`)}
              </button>
            ))}
          </div>

        </div>

        {/* Keep all library actions in one toolbar so they wrap together. */}
        <div className="flex items-center gap-3">
          <div className="app-segmented app-toolbar-segmented shrink-0">
            {(() => {
              const mode = getGitToolbarMode();
              const meta = getGitStatusMeta(mode);
              const Icon = meta.icon;
              return (
                <button
                  type="button"
                  onClick={() => navigate("/backup")}
                  className={cn(
                    "inline-flex items-center gap-1 rounded-md px-3 py-2 text-[13px] font-medium transition-colors hover:bg-surface-hover hover:text-secondary",
                    meta.className
                  )}
                  title={t("sidebar.backup")}
                >
                  <Icon className={cn("h-3.5 w-3.5", meta.iconClassName)} />
                  {meta.label}
                </button>
              );
            })()}
            <button
              onClick={handleCheckAllUpdates}
              disabled={checkingAll}
              className="ml-2 mr-2 inline-flex items-center gap-1 rounded-md border-l border-border-subtle pl-4 pr-3 py-2 text-[13px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              <RefreshCw className={cn("h-3.5 w-3.5", checkingAll && "animate-spin")} />
              {t("mySkills.updateActions.checkAll")}
            </button>
            <button
              onClick={handleUpdateAvailableSkills}
              disabled={batchUpdating || availableUpdateCount === 0}
              className="mr-2 inline-flex items-center gap-1 rounded-md px-3 py-2 text-[13px] font-medium text-accent-light transition-colors hover:bg-accent-bg disabled:opacity-50"
            >
              <RotateCcw className={cn("h-3.5 w-3.5", batchUpdating && "animate-spin")} />
              {t("mySkills.updateActions.updateAvailable", { count: availableUpdateCount })}
            </button>
            <span aria-hidden="true" className="mx-1 h-5 w-px shrink-0 self-center bg-border-subtle" />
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
            <button
              onClick={() => setGroupBySource(!groupBySource)}
              aria-pressed={groupBySource}
              className={cn(
                "rounded-md p-2 transition-colors outline-none",
                groupBySource ? "bg-surface-active text-secondary" : "text-muted hover:text-tertiary"
              )}
              title={t("mySkills.groupBySource")}
              aria-label={t("mySkills.groupBySource")}
            >
              <FolderTree className="h-4 w-4" />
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
              {isMultiSelect ? t("mySkills.cancelSelect") : t("mySkills.selectMode")}
            </button>
          </div>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1 px-1 -mt-2 -mb-3">
        <ChannelPills
          channels={channels}
          selected={channelFilters}
          onToggle={(channel) => setChannelFilters(toggleFilter(channelFilters, channel))}
          className="gap-1"
        />
        <SourcePicker
          candidates={sourceOptions}
          selected={sourceSelection}
          onChange={setSourceSelection}
        />
        <EditedFilterPill count={editedCount} active={editedOnly} onToggle={() => setEditedOnly((on) => !on)} />
        {(skills.length > 0 || deploymentFilter !== "all") && (
          <>
            <span aria-hidden="true" className="mx-0.5 h-3 w-px bg-border-subtle" />
            <div
              data-testid="deployment-filter-group"
              className="flex flex-wrap items-center gap-1"
            >
              {(
                [
                  {
                    mode: "deployed" as const,
                    label: t("deployments.filters.deployed", { defaultValue: "Deployed" }),
                    count: deploymentCounts.deployed,
                    visible: true,
                  },
                  {
                    mode: "undeployed_in_preset" as const,
                    label: t("deployments.filters.undeployedInPreset", {
                      defaultValue: "In Preset",
                    }),
                    count: deploymentCounts.undeployedInPreset,
                    visible:
                      deploymentCounts.undeployedInPreset > 0 ||
                      deploymentFilter === "undeployed_in_preset",
                  },
                  {
                    mode: "dormant" as const,
                    label: t("deployments.filters.dormant", { defaultValue: "Dormant" }),
                    count: deploymentCounts.dormant,
                    visible: true,
                  },
                  {
                    mode: "global" as const,
                    label: t("deployments.scope.global", { defaultValue: "Global" }),
                    count: deploymentCounts.global,
                    visible: deploymentCounts.global > 0 || deploymentFilter === "global",
                  },
                  {
                    mode: "shared" as const,
                    label: t("deployments.scope.sharedShort", { defaultValue: "Shared" }),
                    count: deploymentCounts.shared,
                    visible: deploymentCounts.shared > 0 || deploymentFilter === "shared",
                  },
                  {
                    mode: "instance" as const,
                    label: t("deployments.scope.instance", { defaultValue: "Profiles" }),
                    count: deploymentCounts.instance,
                    visible: deploymentCounts.instance > 0 || deploymentFilter === "instance",
                  },
                  {
                    mode: "project" as const,
                    label: t("deployments.scope.project", { defaultValue: "Projects" }),
                    count: deploymentCounts.project,
                    visible: deploymentCounts.project > 0 || deploymentFilter === "project",
                  },
                ]
              )
                .filter((pill) => pill.visible)
                .map((pill) => {
                  const active = deploymentFilter === pill.mode;
                  return (
                    <button
                      key={pill.mode}
                      type="button"
                      data-testid={`deployment-filter-${pill.mode}`}
                      aria-pressed={active}
                      onClick={() => toggleDeploymentFilter(pill.mode)}
                      className={cn(
                        "inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
                        active
                          ? "bg-accent text-white dark:bg-accent dark:text-white"
                          : "bg-surface-hover text-muted hover:text-secondary",
                      )}
                    >
                      <span>{pill.label}</span>
                      <span
                        data-testid={`deployment-count-${pill.mode}`}
                        className={cn("text-[11px]", active ? "text-white/80" : "opacity-70")}
                      >
                        {pill.count}
                      </span>
                    </button>
                  );
                })}
            </div>
          </>
        )}
        <span aria-hidden="true" className="mx-0.5 h-3 w-px bg-border-subtle" />

        <div className="flex flex-wrap items-center gap-1.5">
          <select
            data-testid="eval-grade-filter"
            aria-label={t("mySkills.curationFilters.gradeLabel", {
              defaultValue: "Filter by evaluation grade",
            })}
            value={evalGradeFilter}
            onChange={(event) => setEvalGradeFilter(event.target.value as EvalGradeFilter)}
            className="rounded-lg border border-border-subtle bg-surface px-2 py-0.5 text-[12px] font-medium text-secondary outline-none transition-colors hover:border-border focus:border-accent"
          >
            <option value="all">
              {t("mySkills.curationFilters.allGrades", { defaultValue: "All Grades" })}
            </option>
            <option value="A">A</option>
            <option value="B">B</option>
            <option value="C">C</option>
            <option value="D">D</option>
            <option value="F">F</option>
            <option value="ungraded">
              {t("mySkills.curationFilters.ungraded", { defaultValue: "Ungraded" })}
            </option>
            <option value="stale">
              {t("mySkills.curationFilters.stale", { defaultValue: "Stale" })}
            </option>
          </select>

          <select
            data-testid="watch-filter"
            aria-label={t("mySkills.curationFilters.watchLabel", {
              defaultValue: "Filter by watched upstream",
            })}
            value={watchFilter}
            onChange={(event) => setWatchFilter(event.target.value as WatchFilter)}
            className="rounded-lg border border-border-subtle bg-surface px-2 py-0.5 text-[12px] font-medium text-secondary outline-none transition-colors hover:border-border focus:border-accent"
          >
            <option value="all">
              {t("mySkills.curationFilters.watchAll", { defaultValue: "All Watches" })}
            </option>
            <option value="watched">
              {t("mySkills.curationFilters.watched", { defaultValue: "Watched" })}
            </option>
            <option value="moved">
              {t("mySkills.curationFilters.upstreamMoved", { defaultValue: "Upstream Moved" })}
            </option>
          </select>

          <div className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2 py-0.5">
            <ArrowUpDown className="h-3 w-3 shrink-0 text-muted" aria-hidden="true" />
            <select
              data-testid="skill-sort-selector"
              aria-label={t("mySkills.sort.label", { defaultValue: "Sort skills" })}
              value={sortMode}
              onChange={(event) => setSortMode(event.target.value as SkillSortMode)}
              className="bg-transparent text-[12px] font-medium text-secondary outline-none"
            >
              <option value="name">
                {t("mySkills.sort.name", { defaultValue: "Name" })}
              </option>
              <option value="updated">
                {t("mySkills.sort.updated", { defaultValue: "Updated" })}
              </option>
              <option value="grade">
                {t("mySkills.sort.grade", { defaultValue: "Grade" })}
              </option>
              <option value="hermes_used">
                {t("mySkills.sort.hermesUsed", { defaultValue: "Hermes Most Used" })}
              </option>
              <option value="dormant_first">
                {t("mySkills.sort.dormantFirst", { defaultValue: "Dormant First" })}
              </option>
            </select>
          </div>
        </div>

        {(allTags.length > 0 || hasUntaggedSkill) && (
          <div className="mt-1 w-full">
            <FacetedTagFilterBar
              tags={allTags}
              skills={skills}
              selected={tagFilters}
              onToggle={(tag) => setTagFilters(toggleFilter(tagFilters, tag))}
              onClear={() => setTagFilters(new Set())}
              hasUntagged={hasUntaggedSkill}
              onTagContextMenu={(tag, event) =>
                setTagMenu({
                  tag,
                  x: Math.min(event.clientX, window.innerWidth - 160),
                  y: Math.min(event.clientY, window.innerHeight - 90),
                })
              }
              onTagsMigrated={handleTagsMigrated}
            />
          </div>
        )}
      </div>

      {isMultiSelect && (
        <MultiSelectToolbar
          selectedCount={selectedIds.size}
          isAllSelected={isAllSelected}
          actions={[
            ...(viewedPreset && togglableSelectedSkills.length > 0
              ? [{
                  key: "toggle",
                  tone: "primary" as const,
                  label: anyDisabled
                    ? t("mySkills.batchEnable", { count: togglableSelectedSkills.length })
                    : t("mySkills.batchDisable", { count: togglableSelectedSkills.length }),
                  icon: anyDisabled
                    ? <CheckCircle2 className="h-3.5 w-3.5" />
                    : <Circle className="h-3.5 w-3.5" />,
                  busy: batchToggling,
                  onSelect: handleBatchTogglePreset,
                }]
              : []),
            {
              key: "sync",
              label: t("mySkills.batchSyncAgents", { count: selectedIds.size }),
              icon: <Share2 className="h-3.5 w-3.5" />,
              onSelect: () => setBatchSyncDialogOpen(true),
            },
            {
              key: "deploy-target",
              label: t("deployments.picker.deployToTarget", {
                defaultValue: "Deploy to Target ({{count}})",
                count: selectedIds.size,
              }),
              icon: <Layers className="h-3.5 w-3.5" />,
              onSelect: () => setBatchTargetDialogMode("deploy"),
            },
            {
              key: "undeploy-target",
              label: t("deployments.picker.undeployFromTarget", {
                defaultValue: "Undeploy from Target ({{count}})",
                count: selectedIds.size,
              }),
              icon: <FolderSync className="h-3.5 w-3.5" />,
              onSelect: () => setBatchTargetDialogMode("undeploy"),
            },
            {
              key: "tags",
              label: t("mySkills.batchEditTags", { count: selectedIds.size }),
              icon: <Tag className="h-3.5 w-3.5" />,
              onSelect: () => setBatchTagDialogOpen(true),
            },
          ]}
          overflowActions={[
            ...(anyRefreshableSelected
              ? [{
                  key: "update",
                  label: t("mySkills.batchUpdate", { count: refreshableSelectedCount }),
                  icon: <RotateCcw className="h-3.5 w-3.5" />,
                  busy: batchUpdating,
                  onSelect: handleBatchRefresh,
                }]
              : []),
            {
              key: "delete",
              tone: "danger" as const,
              label: t("mySkills.deleteSelected", { count: selectedIds.size }),
              icon: <Trash2 className="h-3.5 w-3.5" />,
              onSelect: () => setBatchDeleteConfirm(true),
            },
          ]}
          labels={{
            hint: t("mySkills.selectHint"),
            selected: t("mySkills.selectedCount", { count: selectedIds.size }),
            hiddenSelected: hiddenTexts.toolbarNote,
            selectAll: t("mySkills.selectAll"),
            deselectAll: t("mySkills.deselectAll"),
            cancel: t("common.cancel"),
            more: t("mySkills.moreActions"),
          }}
          onSelectAll={handleSelectAll}
          onCancel={exitMultiSelect}
        />
      )}

      {filtered.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center pb-20 text-center">
          <Layers className="mb-4 h-12 w-12 text-faint" />
          <h3 className="mb-1.5 text-[14px] font-semibold text-tertiary">{t("mySkills.noSkills")}</h3>
          <p className="text-[13px] text-muted">
            {skills.length === 0 ? t("mySkills.addFirst") : t("mySkills.noMatch")}
          </p>
          {hasActiveFilters && (
            <button onClick={clearFilters} className="app-button-secondary mt-4">
              {t("mySkills.clearFilters")}
            </button>
          )}
        </div>
      ) : (
        <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleDragEnd}>
          <SortableContext
            items={filtered.map((s) => s.id)}
            strategy={viewMode === "grid" ? rectSortingStrategy : verticalListSortingStrategy}
          >
          <div
            className={cn(
              "pb-8",
              viewMode === "grid"
                ? "grid grid-cols-2 gap-3 lg:grid-cols-3"
                : "flex flex-col gap-0.5"
            )}
          >
          {sourceRows.map((row) => {
            if (row.kind === "group") {
              const packSummary = packSummariesByKey[row.group.key] ?? null;
              const packKind =
                packSummary?.pack_kind ?? packKindByKey.get(row.group.key) ?? row.group.kind;
              const packLabel =
                packSummary?.pack_label ||
                row.group.label ||
                t("mySkills.sourcePicker.unknownSource");
              const packNote = Object.prototype.hasOwnProperty.call(
                packNotesByKey,
                row.group.key,
              )
                ? packNotesByKey[row.group.key]
                : (packSummary?.curation_note ?? null);

              return (
                <PackGroupHeader
                  key={`group-${row.group.key}`}
                  packKey={row.group.key}
                  packLabel={packLabel}
                  packKind={packKind}
                  summary={packSummary}
                  skills={row.group.skills}
                  hermesUsageSignals={hermesUsageSignals}
                  watchedMarkers={watchedMarkers}
                  packNote={packNote}
                  expanded={row.expanded}
                  collapsible={row.collapsible}
                  onToggleExpand={() =>
                    setGroupOpen((prev) => ({ ...prev, [row.group.key]: !row.expanded }))
                  }
                  onSelectPack={selectSkillIds}
                  onSelectDormant={selectSkillIds}
                  onDeployPack={(ids) => {
                    if (ids.length === 0) return;
                    setPackDeploySkillIds(ids);
                    setBatchTargetDialogMode("deploy");
                  }}
                  onNoteSaved={(key, saved) => {
                    const nextNote = saved ? saved : null;
                    setPackNotesByKey((prev) => ({
                      ...prev,
                      [key]: nextNote,
                    }));
                    setPackSummariesByKey((prev) => {
                      const existing = prev[key];
                      if (!existing) return prev;
                      return {
                        ...prev,
                        [key]: { ...existing, curation_note: nextNote },
                      };
                    });
                  }}
                  className={cn(viewMode === "grid" && "col-span-full")}
                />
              );
            }

            const skill = row.skill;
            const isDirectInPreset = viewedPreset ? directSkillIds.has(skill.id) : false;
            const inheritedInfo = viewedPreset ? inheritedSkillMap.get(skill.id) : undefined;
            const isInheritedInPreset = Boolean(inheritedInfo);
            const isInheritedOnly = isInheritedInPreset && !isDirectInPreset;
            const enabledInPreset = isDirectInPreset || isInheritedInPreset;
            const primaryInheritedOwnerName =
              inheritedInfo?.via_chains?.[0]?.[inheritedInfo.via_chains[0].length - 1]?.name ??
              inheritedInfo?.via_chains?.[0]?.[0]?.name ??
              "";
            const badges = statusBadges(skill);
            const hasListError =
              skill.update_status === "error" || Boolean(skill.last_check_error?.trim());
            const canRetryListCheck =
              hasListError &&
              skill.update_status !== "source_gone" &&
              (skill.source_type === "git" ||
                skill.source_type === "skillssh" ||
                skill.source_type === "well-known" ||
                Boolean(skill.source_ref?.trim()));
            const hasUpdate =
              skill.update_status === "update_available" && canRefresh(skill);
            // The header pill is hidden in multi-select, so the body badge has to
            // take over — otherwise the update state vanishes entirely.
            const showUpdatePill = hasUpdate && !isMultiSelect;
            const visibleCardBadges = showUpdatePill
              ? badges.filter((badge) => !badge.isUpdateBadge)
              : badges;
            const isMissingLocalSource =
              skill.update_status === "source_missing"
              && (skill.source_type === "local" || skill.source_type === "import");
            const displayName = skillDisplayNames.get(skill.id) || skill.name;

            if (viewMode === "grid") {
              return (
                <SortableSkillItem
                  key={skill.id}
                  id={skill.id}
                  disabled={!canDrag || !isDirectInPreset}
                  className={
                    tagEditSkillId === skill.id || menuSkillId === skill.id
                      ? "relative z-30"
                      : undefined
                  }
                  handleTitle={t("mySkills.dragToReorder")}
                  handleClassName="absolute inset-0 flex cursor-grab items-center justify-center rounded-md text-faint opacity-0 transition-opacity hover:text-muted group-hover:opacity-100 focus:opacity-100 active:cursor-grabbing"
                >
                {(dragHandle) => (
                <div
                  className={cn(
                    "app-panel group relative flex h-full cursor-pointer flex-col shadow-card transition-all hover:-translate-y-px hover:border-border hover:shadow-card-hover",
                    isMultiSelect && selectedIds.has(skill.id) && "ring-1 ring-accent border-accent/40"
                  )}
                  onClick={() =>
                    isMultiSelect ? toggleSelect(skill.id) : openSkillDetailById(skill.id)
                  }
                >
                  {deletingIds.has(skill.id) && (
                    <div className="absolute inset-0 z-20 flex items-center justify-center rounded-xl bg-surface/70 backdrop-blur-[1px]">
                      <Loader2 className="h-5 w-5 animate-spin text-muted" />
                    </div>
                  )}

                  <div className="flex items-center gap-2.5 px-3.5 pt-3 pb-1.5">
                    {/* Fixed-width slot: status dot / drag handle on hover / checkbox in multi-select */}
                    <div className="relative flex h-4 w-4 shrink-0 items-center justify-center">
                      {isMultiSelect ? (
                        selectedIds.has(skill.id)
                          ? <SquareCheck className="h-3.5 w-3.5 text-accent" />
                          : <Square className="h-3.5 w-3.5 text-faint" />
                      ) : (
                        <>
                          <span
                            className={cn(
                              "h-2 w-2 rounded-full transition-opacity",
                              canDrag && isDirectInPreset && "group-hover:opacity-0",
                              isDirectInPreset
                                ? "bg-accent-light shadow-[0_0_0_3px_var(--color-accent-bg)]"
                                : isInheritedOnly
                                  ? "bg-sky-500"
                                  : "bg-surface-active"
                            )}
                            title={
                              isInheritedOnly
                                ? t("presetComposition.inheritedToggleHint", {
                                    preset: primaryInheritedOwnerName,
                                    defaultValue:
                                      "Inherited via {{preset}} — edit membership in that preset",
                                  })
                                : enabledInPreset
                                  ? t("mySkills.enabledButton")
                                  : t("mySkills.notInPreset")
                            }
                          />
                          {isDirectInPreset && dragHandle}
                        </>
                      )}
                    </div>
                    <h3
                      className="flex-1 truncate text-[14px] font-semibold text-primary group-hover:text-accent-light"
                      title={displayName}
                    >
                      {displayName}
                    </h3>
                    {showUpdatePill && (
                      <button
                        onClick={(e) => { e.stopPropagation(); handleRefreshSkill(skill); }}
                        disabled={updatingSkillId === skill.id}
                        className="inline-flex shrink-0 items-center gap-1 rounded-full bg-amber-500/12 px-2 py-0.5 text-[11px] font-medium text-amber-600 outline-none transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-400"
                        title={refreshLabel(skill)}
                      >
                        <RotateCcw className={cn("h-2.5 w-2.5", updatingSkillId === skill.id && "animate-spin")} />
                        {t("mySkills.updateActions.update")}
                      </button>
                    )}
                    {!isMultiSelect && (
                      <>
                        <CardActionMenu
                          label={t("mySkills.moreActions")}
                          onOpenChange={(open) => setMenuSkillId(open ? skill.id : null)}
                          className={cn(
                            "transition-opacity",
                            menuSkillId === skill.id
                              ? "opacity-100"
                              : "opacity-0 group-hover:opacity-100"
                          )}
                          actions={[
                            {
                              key: "check",
                              label: t("mySkills.updateActions.check"),
                              icon: <RefreshCw className={cn("h-3.5 w-3.5", checkingSkillId === skill.id && "animate-spin")} />,
                              disabled: checkingSkillId === skill.id,
                              onSelect: () => handleCheckUpdate(skill),
                            },
                            ...(canRefresh(skill)
                              ? [{
                                  key: "refresh",
                                  label: refreshLabel(skill),
                                  icon: <RotateCcw className={cn("h-3.5 w-3.5", updatingSkillId === skill.id && "animate-spin")} />,
                                  disabled: updatingSkillId === skill.id,
                                  onSelect: () => handleRefreshSkill(skill),
                                }]
                              : []),
                            evaluateAction(skill.id),
                            forkAction(skill),
                            {
                              key: "delete",
                              label: t("common.delete"),
                              icon: <Trash2 className="h-3.5 w-3.5" />,
                              danger: true,
                              onSelect: () => setSkillToDelete(skill),
                            },
                          ]}
                        />
                        <ToggleSwitch
                          checked={enabledInPreset}
                          disabled={!viewedPreset || isInheritedOnly}
                          onChange={() => handleTogglePreset(skill)}
                          title={
                            isInheritedOnly
                              ? t("presetComposition.inheritedToggleHint", {
                                  preset: primaryInheritedOwnerName,
                                  defaultValue:
                                    "Inherited via {{preset}} — edit membership in that preset",
                                })
                              : isDirectInPreset
                                ? t("mySkills.enabledButton")
                                : t("mySkills.enable")
                          }
                        />
                      </>
                    )}
                  </div>

                  <div className="px-3.5 pb-3">
                    <p className="text-[13px] leading-[18px] text-muted truncate">
                      {skill.description || "—"}
                    </p>
                    {(visibleCardBadges.length > 0 || conflictIds.has(skill.id) || evaluationSummaries[skill.id] || localMarkers[skill.id] || !!watchedMarkers[skill.id]?.moved_count || (hermesUsageSignals[skill.id]?.use_count ?? 0) > 0 || isSkillUndeployedInPreset(skill) || isSkillDormant(skill)) && (
                      <div className="mt-2 flex flex-wrap items-center gap-1.5">
                        <EvaluationGradeBadge summary={evaluationSummaries[skill.id]} />
                        <LocalChangeMarker marker={localMarkers[skill.id]} />
                        <WatchedUpstreamMarker marker={watchedMarkers[skill.id]} />
                        {renderHermesUsagePill(skill)}
                        {renderDormancyStateBadge(skill)}
                        {conflictIds.has(skill.id) && (
                          <button
                            onClick={(e) => { e.stopPropagation(); navigate("/backup"); }}
                            className="rounded-full bg-amber-500/12 px-2 py-0.5 text-[13px] font-medium text-amber-600 transition-colors hover:bg-amber-500/20 dark:text-amber-400"
                            title={t("mySkills.needsAttentionHint")}
                          >
                            {t("mySkills.needsAttention")}
                          </button>
                        )}
                        {visibleCardBadges.map((badge) => (
                          <span
                            key={badge.label}
                            data-testid={badge.isError ? `skill-error-badge-${skill.id}` : undefined}
                            role={badge.isError ? "status" : undefined}
                            title={badge.title}
                            aria-label={
                              badge.isError && badge.title
                                ? `${badge.label}: ${badge.title}`
                                : undefined
                            }
                            className={cn(
                              "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[12px] font-medium",
                              badge.className
                            )}
                          >
                            {badge.isError && (
                              <AlertTriangle className="h-3 w-3 shrink-0" aria-hidden="true" />
                            )}
                            {badge.label}
                          </span>
                        ))}
                        {canRetryListCheck && !isMultiSelect && (
                          <button
                            type="button"
                            data-testid={`skill-error-retry-${skill.id}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              void handleCheckUpdate(skill);
                            }}
                            disabled={checkingSkillId === skill.id}
                            title={t("mySkills.updateActions.retryCheck", {
                              defaultValue: "Retry check",
                            })}
                            className="inline-flex items-center gap-1 rounded-full border border-border-subtle px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                          >
                            <RefreshCw
                              className={cn(
                                "h-2.5 w-2.5",
                                checkingSkillId === skill.id && "animate-spin",
                              )}
                            />
                            {t("mySkills.updateActions.retryCheck", {
                              defaultValue: "Retry",
                            })}
                          </button>
                        )}
                        {isMissingLocalSource && (
                          <>
                            <button
                              onClick={(e) => { e.stopPropagation(); handleRelinkSource(skill); }}
                              disabled={updatingSkillId === skill.id}
                              className="rounded-full border border-border-subtle px-2 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                            >
                              {t("mySkills.updateActions.relink")}
                            </button>
                            <button
                              onClick={(e) => { e.stopPropagation(); handleDetachSource(skill); }}
                              disabled={updatingSkillId === skill.id}
                              className="rounded-full border border-border-subtle px-2 py-0.5 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
                            >
                              {t("mySkills.updateActions.detachSource")}
                            </button>
                          </>
                        )}
                      </div>
                    )}
                    <div className="mt-2 flex flex-wrap items-center gap-1">
                      {skill.tags.map((tag) => (
                        <span
                          key={tag}
                          className={cn(
                            "group/tag inline-flex items-center gap-0.5 rounded-full px-2 py-0.5 text-[11px] font-medium",
                            getTagColor(tag, allTags)
                          )}
                        >
                          {tag}
                          <button
                            onClick={(e) => { e.stopPropagation(); handleRemoveTag(skill, tag); }}
                            className="hidden group-hover/tag:inline-flex rounded-full p-0 opacity-60 hover:opacity-100"
                          >
                            <X className="h-2.5 w-2.5" />
                          </button>
                        </span>
                      ))}
                      {tagEditSkillId === skill.id ? (
                        <div className="relative" onClick={(e) => e.stopPropagation()}>
                          <input
                            ref={tagInputRef}
                            type="text"
                            value={tagInput}
                            onChange={(e) => setTagInput(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter") { handleAddTag(skill); }
                              if (e.key === "Escape") { setTagEditSkillId(null); setTagInput(""); }
                            }}
                            onBlur={() => {
                              if (tagInput.trim()) handleAddTag(skill);
                              else { setTagEditSkillId(null); setTagInput(""); }
                            }}
                            placeholder={t("mySkills.tags.addTag")}
                            className="h-5 w-28 rounded-full border border-border-subtle bg-transparent px-1.5 text-[11px] text-secondary outline-none focus:border-accent"
                            autoCapitalize="none"
                            autoCorrect="off"
                            autoComplete="off"
                            spellCheck={false}
                            autoFocus
                          />
                          {getTagOptions(skill, tagInput).length > 0 && (
                            <div className="absolute left-0 top-6 z-50 max-h-56 min-w-[112px] max-w-[180px] overflow-y-auto rounded-md border border-border-subtle bg-surface p-1 shadow-lg">
                              {getTagOptions(skill, tagInput).map((tagOption) => (
                                <button
                                  key={tagOption}
                                  type="button"
                                  onMouseDown={(e) => e.preventDefault()}
                                  onClick={(e) => { e.stopPropagation(); handleAddTag(skill, tagOption); }}
                                  className="w-full truncate rounded-md px-1.5 py-1 text-left text-[11px] text-secondary hover:bg-surface-hover"
                                  title={tagOption}
                                >
                                  {tagOption}
                                </button>
                              ))}
                            </div>
                          )}
                        </div>
                      ) : (
                        <button
                          onClick={(e) => { e.stopPropagation(); setTagEditSkillId(skill.id); setTagInput(""); }}
                          className="inline-flex items-center rounded-full p-0.5 text-faint transition-colors hover:text-muted opacity-0 group-hover:opacity-100"
                          title={t("mySkills.tags.addTag")}
                        >
                          <Plus className="h-3 w-3" />
                        </button>
                      )}
                    </div>
                  </div>

                  <div className="mt-auto flex items-center justify-between gap-2 border-t border-border-faint px-3.5 py-2.5">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <span className="inline-flex shrink-0 items-center gap-1 text-[12px] text-muted">
                        {sourceIcon(skill.source_type)}
                        {sourceTypeLabel(skill)}
                      </span>
                      {isDirectInPreset && (
                        <>
                          <span className="text-faint">·</span>
                          <span className="truncate text-[12px] font-medium text-amber-600 dark:text-amber-400/80">
                            {viewedPresetName}
                          </span>
                        </>
                      )}
                      {renderInheritedViaBadge(skill, isDirectInPreset, inheritedInfo)}
                    </div>
                    <div className="flex shrink-0 flex-wrap items-center justify-end gap-1.5">
                      {renderNonGlobalScopeBadges(skill)}
                      <SyncDots
                        className="shrink-0"
                        skill={skill}
                        tools={tools}
                        limit={6}
                        onToggle={
                          isMultiSelect
                            ? undefined
                            : (tool, enabled) => handleToggleSkillTarget(skill, tool, enabled)
                        }
                        pendingKey={togglingTarget?.skillId === skill.id ? togglingTarget.tool : null}
                      />
                    </div>
                  </div>
                </div>
                )}
                </SortableSkillItem>
              );
            }

            return (
              <SortableSkillItem
                key={skill.id}
                id={skill.id}
                disabled={!canDrag || !isDirectInPreset}
                className={menuSkillId === skill.id ? "relative z-30" : undefined}
                handleTitle={t("mySkills.dragToReorder")}
                handleClassName="absolute inset-0 flex cursor-grab items-center justify-center rounded-md text-faint opacity-0 transition-opacity hover:text-muted group-hover:opacity-100 focus:opacity-100 active:cursor-grabbing"
              >
              {(dragHandle) => (
              <div
                className={cn(
                  "app-panel group relative flex cursor-pointer items-center gap-3.5 rounded-xl border-transparent px-3.5 py-3 transition-all hover:border-border hover:bg-surface-hover",
                  isMultiSelect && selectedIds.has(skill.id) && "ring-1 ring-accent border-accent/40"
                )}
                onClick={() =>
                  isMultiSelect ? toggleSelect(skill.id) : openSkillDetailById(skill.id)
                }
              >
                {deletingIds.has(skill.id) && (
                  <div className="absolute inset-0 z-20 flex items-center justify-center rounded-xl bg-surface/70 backdrop-blur-[1px]">
                    <Loader2 className="h-5 w-5 animate-spin text-muted" />
                  </div>
                )}
                {/* Same fixed slot as the grid card: status dot / drag handle / checkbox */}
                <div className="relative flex h-4 w-4 shrink-0 items-center justify-center">
                  {isMultiSelect ? (
                    selectedIds.has(skill.id)
                      ? <SquareCheck className="h-3.5 w-3.5 text-accent" />
                      : <Square className="h-3.5 w-3.5 text-faint" />
                  ) : (
                    <>
                      <span
                        className={cn(
                          "h-2 w-2 rounded-full transition-opacity",
                          canDrag && isDirectInPreset && "group-hover:opacity-0",
                          isDirectInPreset
                            ? "bg-accent-light shadow-[0_0_0_3px_var(--color-accent-bg)]"
                            : isInheritedOnly
                              ? "bg-sky-500"
                              : "bg-surface-active"
                        )}
                        title={
                          isInheritedOnly
                            ? t("presetComposition.inheritedToggleHint", {
                                preset: primaryInheritedOwnerName,
                                defaultValue:
                                  "Inherited via {{preset}} — edit membership in that preset",
                              })
                            : enabledInPreset
                              ? t("mySkills.enabledButton")
                              : t("mySkills.notInPreset")
                        }
                      />
                      {isDirectInPreset && dragHandle}
                    </>
                  )}
                </div>

                <h3
                  className="w-[180px] shrink-0 truncate text-[14px] font-semibold text-secondary group-hover:text-primary"
                  title={displayName}
                >
                  {displayName}
                </h3>

                <p className="min-w-0 flex-1 truncate text-[13px] text-muted">
                  {skill.description || "—"}
                </p>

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

                <div className="flex shrink-0 items-center gap-2.5">
                  {conflictIds.has(skill.id) && (
                    <button
                      onClick={(e) => { e.stopPropagation(); navigate("/backup"); }}
                      className="rounded-full bg-amber-500/12 px-2 py-0.5 text-[12px] font-medium text-amber-600 transition-colors hover:bg-amber-500/20 dark:text-amber-400"
                      title={t("mySkills.needsAttentionHint")}
                    >
                      {t("mySkills.needsAttention")}
                    </button>
                  )}
                  {hasUpdate && !isMultiSelect && (
                    <button
                      onClick={(e) => { e.stopPropagation(); handleRefreshSkill(skill); }}
                      disabled={updatingSkillId === skill.id}
                      className="inline-flex shrink-0 items-center gap-1 rounded-full bg-amber-500/12 px-2 py-0.5 text-[11px] font-medium text-amber-600 outline-none transition-colors hover:bg-amber-500/20 disabled:opacity-50 dark:text-amber-400"
                      title={refreshLabel(skill)}
                    >
                      <RotateCcw className={cn("h-2.5 w-2.5", updatingSkillId === skill.id && "animate-spin")} />
                      {t("mySkills.updateActions.update")}
                    </button>
                  )}
                  {visibleCardBadges.map((badge) => (
                    <span
                      key={badge.label}
                      data-testid={badge.isError ? `skill-error-badge-${skill.id}` : undefined}
                      role={badge.isError ? "status" : undefined}
                      title={badge.title}
                      aria-label={
                        badge.isError && badge.title
                          ? `${badge.label}: ${badge.title}`
                          : undefined
                      }
                      className={cn(
                        "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[12px] font-medium",
                        badge.className
                      )}
                    >
                      {badge.isError && (
                        <AlertTriangle className="h-3 w-3 shrink-0" aria-hidden="true" />
                      )}
                      {badge.label}
                    </span>
                  ))}
                  {canRetryListCheck && !isMultiSelect && (
                    <button
                      type="button"
                      data-testid={`skill-error-retry-${skill.id}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        void handleCheckUpdate(skill);
                      }}
                      disabled={checkingSkillId === skill.id}
                      title={t("mySkills.updateActions.retryCheck", {
                        defaultValue: "Retry check",
                      })}
                      className="inline-flex shrink-0 items-center gap-1 rounded-full border border-border-subtle px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      <RefreshCw
                        className={cn(
                          "h-2.5 w-2.5",
                          checkingSkillId === skill.id && "animate-spin",
                        )}
                      />
                      {t("mySkills.updateActions.retryCheck", {
                        defaultValue: "Retry",
                      })}
                    </button>
                  )}
                  <EvaluationGradeBadge summary={evaluationSummaries[skill.id]} />
                  <LocalChangeMarker marker={localMarkers[skill.id]} />
                  <WatchedUpstreamMarker marker={watchedMarkers[skill.id]} />
                  {renderHermesUsagePill(skill)}
                  {renderDormancyStateBadge(skill)}
                  {renderNonGlobalScopeBadges(skill)}
                  <SyncDots
                    skill={skill}
                    tools={tools}
                    limit={6}
                    size="sm"
                    onToggle={
                      isMultiSelect
                        ? undefined
                        : (tool, enabled) => handleToggleSkillTarget(skill, tool, enabled)
                    }
                    pendingKey={togglingTarget?.skillId === skill.id ? togglingTarget.tool : null}
                  />
                  <span className="inline-flex items-center gap-1 text-[13px] text-muted">
                    {sourceIcon(skill.source_type)}
                    {sourceTypeLabel(skill)}
                  </span>
                  {isDirectInPreset && (
                    <span className="text-[13px] font-medium text-amber-600 dark:text-amber-400/80">
                      {viewedPresetName}
                    </span>
                  )}
                  {renderInheritedViaBadge(skill, isDirectInPreset, inheritedInfo)}
                </div>

                {isMissingLocalSource && !isMultiSelect && (
                  <div className="flex shrink-0 items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
                    <button
                      onClick={(e) => { e.stopPropagation(); handleRelinkSource(skill); }}
                      disabled={updatingSkillId === skill.id}
                      className="rounded-md px-2 py-0.5 text-[13px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      {t("mySkills.updateActions.relink")}
                    </button>
                    <button
                      onClick={(e) => { e.stopPropagation(); handleDetachSource(skill); }}
                      disabled={updatingSkillId === skill.id}
                      className="rounded-md px-2 py-0.5 text-[13px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
                    >
                      {t("mySkills.updateActions.detachSource")}
                    </button>
                  </div>
                )}

                {!isMultiSelect && (
                  <div className="flex shrink-0 items-center gap-2">
                    <CardActionMenu
                      label={t("mySkills.moreActions")}
                      onOpenChange={(open) => setMenuSkillId(open ? skill.id : null)}
                      className={cn(
                        "transition-opacity",
                        menuSkillId === skill.id
                          ? "opacity-100"
                          : "opacity-0 group-hover:opacity-100"
                      )}
                      actions={[
                        {
                          key: "check",
                          label: t("mySkills.updateActions.check"),
                          icon: <RefreshCw className={cn("h-3.5 w-3.5", checkingSkillId === skill.id && "animate-spin")} />,
                          disabled: checkingSkillId === skill.id,
                          onSelect: () => handleCheckUpdate(skill),
                        },
                        ...(canRefresh(skill)
                          ? [{
                              key: "refresh",
                              label: refreshLabel(skill),
                              icon: <RotateCcw className={cn("h-3.5 w-3.5", updatingSkillId === skill.id && "animate-spin")} />,
                              disabled: updatingSkillId === skill.id,
                              onSelect: () => handleRefreshSkill(skill),
                            }]
                          : []),
                        evaluateAction(skill.id),
                        forkAction(skill),
                        {
                          key: "delete",
                          label: t("common.delete"),
                          icon: <Trash2 className="h-3.5 w-3.5" />,
                          danger: true,
                          onSelect: () => setSkillToDelete(skill),
                        },
                      ]}
                    />
                    <ToggleSwitch
                      checked={enabledInPreset}
                      disabled={!viewedPreset || isInheritedOnly}
                      onChange={() => handleTogglePreset(skill)}
                      title={
                        isInheritedOnly
                          ? t("presetComposition.inheritedToggleHint", {
                              preset: primaryInheritedOwnerName,
                              defaultValue:
                                "Inherited via {{preset}} — edit membership in that preset",
                            })
                          : isDirectInPreset
                            ? t("mySkills.enabledButton")
                            : t("mySkills.enable")
                      }
                    />
                  </div>
                )}
              </div>
              )}
              </SortableSkillItem>
            );
          })}
        </div>
          </SortableContext>
        </DndContext>
      )}

      <SkillDetailPanel
        key={selectedSkill?.id ?? "skill-detail-empty"}
        skill={selectedSkill}
        onClose={closeSkillDetail}
        tools={tools}
        projects={projects}
        onProjectsChanged={refreshProjects}
        allTags={allTags}
        hermesUsage={
          selectedSkill ? (hermesUsageSignals[selectedSkill.id] ?? null) : null
        }
      />

      <HeldUpdateDialog
        open={pendingRemoval !== null}
        skillName={pendingRemoval?.skill.name ?? ""}
        removals={pendingRemoval?.removals ?? []}
        overwrites={pendingRemoval?.overwrites}
        reason={pendingRemoval?.overwriteReason}
        onClose={() => setPendingRemoval(null)}
        onConfirm={async () => {
          const target = pendingRemoval?.skill;
          const approval = pendingRemoval?.approval ?? undefined;
          const relinkSource = pendingRemoval?.relinkSource;
          setPendingRemoval(null);
          if (!target) return;
          if (relinkSource) {
            await handleRelinkSource(target, relinkSource, approval);
          } else {
            await handleRefreshSkill(target, approval);
          }
        }}
      />
      <MergeConflictDialog
        open={mergeHold !== null}
        skillName={mergeHold?.skill.name ?? ""}
        report={mergeHold?.report ?? null}
        onClose={() => {
          const target = mergeHold?.skill;
          setMergeHold(null);
          if (!target) return;
          // Cancelling drops the pending merge; the library was never touched.
          api
            .abortSkillMerge(target.id)
            .then(() => toast.info(t("mergeUpdate.aborted")))
            .catch((error: unknown) => toast.error(getErrorMessage(error, t("common.error"))));
        }}
        onOpenVersions={(path) => {
          const target = mergeHold?.skill;
          if (!target) return;
          api
            .revealSkillMergeVersions(target.id, path)
            .catch((error: unknown) => toast.error(getErrorMessage(error, t("common.error"))));
        }}
        onApply={async (choices) => {
          const target = mergeHold?.skill;
          if (!target) return;
          try {
            for (const [path, take] of Object.entries(choices)) {
              await api.resolveSkillMerge(target.id, path, take);
            }
          } catch (error: unknown) {
            toast.error(getErrorMessage(error, t("common.error")));
            return;
          }
          setMergeHold(null);
          // With every conflict decided, updating again applies the merge.
          await handleRefreshSkill(target);
        }}
      />
      {forkDialog}
      <ConfirmDialog
        open={batchDeleteConfirm}
        message={hiddenTexts.deleteConfirm}
        onClose={() => setBatchDeleteConfirm(false)}
        onConfirm={handleBatchDelete}
      />
      <ConfirmDialog
        open={skillToDelete !== null}
        title={t("mySkills.delete")}
        message={t("mySkills.deleteConfirm", { name: skillToDelete?.name || "" })}
        onClose={() => setSkillToDelete(null)}
        onConfirm={async () => {
          if (skillToDelete) handleDeleteSkill(skillToDelete);
        }}
      />
      <ConfirmDialog
        open={tagToDelete !== null}
        title={t("mySkills.tags.deleteTag")}
        message={t("mySkills.tags.deleteConfirm", { tag: tagToDelete || "" })}
        onClose={() => setTagToDelete(null)}
        onConfirm={handleDeleteTag}
      />
      <TagRenameDialog
        open={tagToRename !== null}
        currentName={tagToRename || ""}
        onClose={() => setTagToRename(null)}
        onRename={handleRenameTag}
      />
      {tagMenu && (
        <>
          {/* Backdrop closes on left- or right-click outside the menu. Explicit
              z-index (z-40/z-50) to avoid the macOS WKWebView stacking bug. */}
          <div
            className="fixed inset-0 z-40"
            onClick={() => setTagMenu(null)}
            onContextMenu={(e) => {
              e.preventDefault();
              setTagMenu(null);
            }}
          />
          <div
            className="fixed z-50 min-w-[140px] overflow-hidden rounded-lg border border-border bg-surface py-1 shadow-2xl"
            style={{ top: tagMenu.y, left: tagMenu.x }}
          >
            <button
              onClick={() => {
                setTagToRename(tagMenu.tag);
                setTagMenu(null);
              }}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[13px] text-secondary hover:bg-surface-hover"
            >
              <Pencil className="h-3.5 w-3.5" />
              {t("mySkills.tags.renameTag")}
            </button>
            <button
              onClick={() => {
                setTagToDelete(tagMenu.tag);
                setTagMenu(null);
              }}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-[13px] text-red-600 dark:text-red-400 hover:bg-surface-hover"
            >
              <Trash2 className="h-3.5 w-3.5" />
              {t("mySkills.tags.deleteTag")}
            </button>
          </div>
        </>
      )}
      <BatchTagDialog
        open={batchTagDialogOpen}
        skills={skills.filter((s) => selectedIds.has(s.id))}
        allTags={allTags}
        onClose={() => setBatchTagDialogOpen(false)}
        onApply={handleBatchEditTags}
      />

      <BatchSyncAgentDialog
        open={batchSyncDialogOpen}
        skills={skills.filter((s) => selectedIds.has(s.id))}
        tools={tools}
        onClose={() => setBatchSyncDialogOpen(false)}
        onApply={handleBatchSyncAgents}
      />

      <BatchTargetDeployDialog
        open={batchTargetDialogMode !== null}
        initialMode={batchTargetDialogMode ?? "deploy"}
        skills={
          packDeploySkillIds !== null
            ? skills.filter((s) => packDeploySkillIds.includes(s.id))
            : skills.filter((s) => selectedIds.has(s.id))
        }
        onClose={() => {
          setBatchTargetDialogMode(null);
          setPackDeploySkillIds(null);
        }}
        onDeployed={() => {
          void refreshManagedSkills();
        }}
      />

      <ExtractCoreDialog
        open={extractCoreOpen}
        initialPresetId={viewedPreset?.id ?? null}
        presets={presets}
        managedSkills={skills}
        onClose={() => setExtractCoreOpen(false)}
        onExtracted={handleExtractCoreComplete}
      />
    </div>
  );
}
