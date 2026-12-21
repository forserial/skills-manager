import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  Activity,
  AlertTriangle,
  ChevronDown,
  ChevronUp,
  FileText,
  Folder,
  FolderOpen,
  Github,
  Globe,
  HardDrive,
  Package,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { useOptionalApp } from "../context/AppContext";
import {
  getHermesUsageSignals,
  listSkillFiles,
  revealSkillFolder,
  type HermesUsageSummary,
} from "../lib/curationApi";
import { getErrorMessage } from "../lib/error";
import { getSegmentedTabId, getSegmentedTabPanelId } from "../lib/segmentedTabs";
import {
  isSkillDeployed,
  isSkillDormant,
  isSkillUndeployedInPreset,
} from "../lib/skillDeployments";
import {
  getSkillDocument,
  getSkillSourceDiff,
  getSourceSkillDocument,
  type ManagedSkill,
  type Project,
  type SkillDocument,
  type SkillSourceDiff,
  type SkillToolToggle,
  type SourceSkillDocument,
  type ToolInfo,
} from "../lib/tauri";
import { CurationNoteEditor } from "./CurationNoteEditor";
import { DetailEmptyPaper, DetailPaper } from "./DetailPaper";
import { DetailSheet } from "./DetailSheet";
import {
  SegmentedTabs,
  type SegmentedTab,
} from "./SegmentedTabs";
import { SkillBorrowedFromSection } from "./SkillBorrowedFromSection";
import { SkillEvaluationSection } from "./SkillEvaluationSection";
import { SkillLocalChangesSection } from "./SkillLocalChangesSection";
import { SkillMarkdown } from "./SkillMarkdown";
import { SkillPinSection } from "./SkillPinSection";
import { SkillProjectsSection } from "./SkillProjectsSection";
import { SkillSourceDiffViewer } from "./SkillSourceDiffViewer";
import { SkillSourceStateNotice } from "./SkillSourceStateNotice";
import { SkillTagEditor } from "./SkillTagEditor";
import { SkillUpstreamCommits } from "./SkillUpstreamCommits";
import { SyncDots } from "./SyncDots";
import {
  SkillFilesBrowser,
  type RequestedSkillFile,
} from "./skill-detail/SkillFilesBrowser";
import { SkillPresetBindingsSection } from "./skill-detail/SkillPresetBindingsSection";

type ContentTabKey = "local" | "files" | "diff" | "source";

type LocalLinkNotice =
  | { kind: "missing"; path: string }
  | { kind: "error"; path: string; cause: string };

interface Props {
  skill: ManagedSkill | null;
  onClose: () => void;
  tools?: ToolInfo[];
  toolToggles?: SkillToolToggle[] | null;
  togglingTool?: string | null;
  onToggleTool?: (tool: string, enabled: boolean) => void;
  /** @deprecated Legacy scenario_skill_tools prop retained optionally for test compatibility. */
  isActivePreset?: boolean;
  projects?: Project[];
  onProjectsChanged?: () => void;
  allTags?: string[];
  hermesUsage?: HermesUsageSummary | null;
}

export function SkillDetailPanel({
  skill,
  onClose,
  tools,
  toolToggles: _legacyToolToggles,
  togglingTool: _legacyTogglingTool,
  onToggleTool: _legacyOnToggleTool,
  isActivePreset: _legacyIsActivePreset,
  projects,
  onProjectsChanged,
  allTags,
  hermesUsage,
}: Props) {
  // Legacy scenario_skill_tools toggle props are preserved on SkillDetailPanelProps
  // for cross-lane caller compatibility; target bindings now replace per-preset toggles.
  void _legacyToolToggles;
  void _legacyTogglingTool;
  void _legacyOnToggleTool;
  void _legacyIsActivePreset;
  if (!skill) return null;

  const panelKey = [
    skill.id,
    skill.updated_at,
    skill.source_type,
    skill.source_ref ?? "",
    skill.source_revision ?? "",
    skill.remote_revision ?? "",
  ].join(":");

  return (
    <SkillDetailPanelContent
      key={panelKey}
      skill={skill}
      onClose={onClose}
      tools={tools}
      projects={projects}
      onProjectsChanged={onProjectsChanged}
      allTags={allTags}
      hermesUsage={hermesUsage}
    />
  );
}

function SkillDetailPanelContent({
  skill,
  onClose,
  tools,
  projects,
  onProjectsChanged,
  allTags,
  hermesUsage,
}: {
  skill: ManagedSkill;
  onClose: () => void;
  tools?: ToolInfo[];
  projects?: Project[];
  onProjectsChanged?: () => void;
  allTags?: string[];
  hermesUsage?: HermesUsageSummary | null;
}) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const tabsIdPrefix = useId();
  const [doc, setDoc] = useState<SkillDocument | null>(null);
  const [sourceDoc, setSourceDoc] = useState<SourceSkillDocument | null>(null);
  const [sourceDocFailed, setSourceDocFailed] = useState(false);
  const [sourceDiff, setSourceDiff] = useState<SkillSourceDiff | null>(null);
  const [sourceDiffFailed, setSourceDiffFailed] = useState(false);
  const [loading, setLoading] = useState(true);
  const [isMetadataExpanded, setIsMetadataExpanded] = useState(false);
  const [contentTab, setContentTab] = useState<ContentTabKey>("local");
  const [requestedFile, setRequestedFile] = useState<RequestedSkillFile | null>(null);
  const [localLinkNotice, setLocalLinkNotice] = useState<LocalLinkNotice | null>(null);
  const [fetchedUsage, setFetchedUsage] = useState<HermesUsageSummary | null>(null);
  const [revealing, setRevealing] = useState(false);
  const [revealError, setRevealError] = useState<string | null>(null);

  const localRequestIdRef = useRef(0);
  const sourceRequestIdRef = useRef(0);
  const diffRequestIdRef = useRef(0);
  const fileJumpSeqRef = useRef(0);
  const localLinkCheckSeqRef = useRef(0);
  const currentSkillIdRef = useRef(skill.id);
  const tRef = useRef(t);
  const mountedRef = useRef(true);
  const sourceRequestedRef = useRef(false);
  const diffRequestedRef = useRef(false);

  currentSkillIdRef.current = skill.id;
  tRef.current = t;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const skillId = skill.id;
  const supportsSourceDiff =
    skill.source_type === "git" ||
    skill.source_type === "skillssh" ||
    ((skill.source_type === "local" || skill.source_type === "import") &&
      Boolean(skill.source_ref));

  const localDocVersion = `${skill.id}:${skill.updated_at}`;

  // Load only the local SKILL.md on initial open (zero remote git/source IPC on open).
  useEffect(() => {
    const requestId = ++localRequestIdRef.current;

    getSkillDocument(skillId)
      .then((nextDoc) => {
        if (requestId === localRequestIdRef.current) {
          setDoc(nextDoc);
        }
      })
      .catch(() => {
        if (requestId === localRequestIdRef.current) {
          setDoc(null);
        }
      })
      .finally(() => {
        if (requestId === localRequestIdRef.current) {
          setLoading(false);
        }
      });
  }, [skillId, localDocVersion]);

  // Lazily load the remote Source document ONLY when the user selects the Source tab.
  useEffect(() => {
    if (contentTab !== "source" || !supportsSourceDiff) return;
    if (sourceRequestedRef.current) return;
    sourceRequestedRef.current = true;

    const requestId = ++sourceRequestIdRef.current;
    getSourceSkillDocument(skillId)
      .then((nextDoc) => {
        if (requestId === sourceRequestIdRef.current) {
          setSourceDoc(nextDoc);
          setSourceDocFailed(false);
        }
      })
      .catch(() => {
        if (requestId === sourceRequestIdRef.current) {
          setSourceDoc(null);
          setSourceDocFailed(true);
        }
      });
  }, [contentTab, supportsSourceDiff, skillId]);

  // Lazily load the whole-directory Diff ONLY when the user selects the Diff tab.
  useEffect(() => {
    if (contentTab !== "diff" || !supportsSourceDiff) return;
    if (diffRequestedRef.current) return;
    diffRequestedRef.current = true;

    const requestId = ++diffRequestIdRef.current;
    getSkillSourceDiff(skillId)
      .then((diff) => {
        if (requestId === diffRequestIdRef.current) {
          setSourceDiff(diff);
          setSourceDiffFailed(false);
        }
      })
      .catch(() => {
        if (requestId === diffRequestIdRef.current) {
          setSourceDiff(null);
          setSourceDiffFailed(true);
        }
      });
  }, [contentTab, supportsSourceDiff, skillId]);

  const contextUsage =
    app?.hermesUsageSignals !== undefined
      ? (app.hermesUsageSignals[skillId] ?? null)
      : undefined;

  // Fetch read-only Hermes usage signals only when neither prop nor AppContext provides them.
  useEffect(() => {
    if (hermesUsage !== undefined || contextUsage !== undefined) return;
    let cancelled = false;
    getHermesUsageSignals()
      .then((map) => {
        if (cancelled || !map || typeof map !== "object") return;
        setFetchedUsage(map[skillId] ?? null);
      })
      .catch(() => {
        if (!cancelled) setFetchedUsage(null);
      });
    return () => {
      cancelled = true;
    };
  }, [hermesUsage, contextUsage, skillId]);

  const effectiveUsage =
    hermesUsage !== undefined
      ? hermesUsage
      : contextUsage !== undefined
        ? contextUsage
        : fetchedUsage;

  const libraryAllTags = useMemo(() => {
    if (allTags) return allTags;
    const tagSet = new Set<string>();
    for (const s of app?.managedSkills ?? []) {
      for (const tag of s.tags) {
        if (tag.trim()) tagSet.add(tag.trim());
      }
    }
    return Array.from(tagSet).sort();
  }, [allTags, app?.managedSkills]);

  const handleRevealFolder = async () => {
    if (revealing) return;
    setRevealing(true);
    setRevealError(null);
    try {
      await revealSkillFolder(skill.id);
    } catch (err) {
      setRevealError(
        getErrorMessage(
          err,
          t("skillFiles.revealFailed", { defaultValue: "Failed to open folder." }),
        ),
      );
    } finally {
      setRevealing(false);
    }
  };

  // Revalidate target file existence on every Local relative-link activation so
  // initial Local open stays free of extra IPC, disk additions/deletions are
  // reflected immediately, missing links always report their specific path, and
  // enumeration errors stay distinct from confirmed missing files (`CODEX-W10-W3-3`).
  const handleLocalRelativeLink = useCallback((resolvedPath: string): boolean => {
    const checkSeq = ++localLinkCheckSeqRef.current;
    const targetSkillId = currentSkillIdRef.current;
    void (async () => {
      try {
        const files = await listSkillFiles(targetSkillId);
        if (
          !mountedRef.current ||
          currentSkillIdRef.current !== targetSkillId ||
          localLinkCheckSeqRef.current !== checkSeq
        ) {
          return;
        }
        const exists = files.some((file) => file.relative_path === resolvedPath);
        if (exists) {
          setLocalLinkNotice(null);
          setRequestedFile({
            path: resolvedPath,
            requestId: ++fileJumpSeqRef.current,
          });
          setContentTab("files");
        } else {
          setLocalLinkNotice({ kind: "missing", path: resolvedPath });
        }
      } catch (err) {
        if (
          !mountedRef.current ||
          currentSkillIdRef.current !== targetSkillId ||
          localLinkCheckSeqRef.current !== checkSeq
        ) {
          return;
        }
        setLocalLinkNotice({
          kind: "error",
          path: resolvedPath,
          cause: getErrorMessage(
            err,
            tRef.current("skillFiles.listFailed", {
              defaultValue: "Failed to list skill files.",
            }),
          ),
        });
      }
    })();
    return true;
  }, []);

  const handleSelectTab = useCallback((nextTab: ContentTabKey) => {
    localLinkCheckSeqRef.current += 1;
    setLocalLinkNotice(null);
    setRequestedFile(null);
    setContentTab(nextTab);
  }, []);

  const sourceIcon = (type: string) => {
    switch (type) {
      case "git":
      case "skillssh":
        return <Github className="h-3.5 w-3.5" />;
      case "local":
      case "import":
        return <HardDrive className="h-3.5 w-3.5" />;
      default:
        return <Globe className="h-3.5 w-3.5" />;
    }
  };

  const sourceTypeLabel = (type: string) => (type === "skillssh" ? "skills.sh" : type);

  const metadataItems = [
    { label: t("mySkills.sourceType"), value: sourceTypeLabel(skill.source_type) },
    { label: t("mySkills.sourceRef"), value: skill.source_ref },
    { label: t("mySkills.sourceResolved"), value: skill.source_ref_resolved },
    { label: t("mySkills.sourceBranch"), value: skill.source_branch },
    { label: t("mySkills.sourceSubpath"), value: skill.source_subpath },
    { label: t("mySkills.sourceRevision"), value: skill.source_revision },
  ].filter((item) => Boolean(item.value));

  const activeDoc = doc?.skill_id === skill.id ? doc : null;
  const activeSourceDoc = sourceDoc?.skill_id === skill.id ? sourceDoc : null;
  const activeSourceDiff = sourceDiff?.skill_id === skill.id ? sourceDiff : null;
  const sourceLoading =
    contentTab === "source" && supportsSourceDiff && !activeSourceDoc && !sourceDocFailed;
  const sourceDiffLoading =
    contentTab === "diff" && supportsSourceDiff && !activeSourceDiff && !sourceDiffFailed;

  const deployed = isSkillDeployed(skill);
  const undeployedInPreset = isSkillUndeployedInPreset(skill);
  const dormant = isSkillDormant(skill);

  const tabs: SegmentedTab<ContentTabKey>[] = [
    { key: "local", label: t("mySkills.docTabs.local", { defaultValue: "Local" }) },
    { key: "files", label: t("skillDetail.tabs.files", { defaultValue: "Files" }) },
    ...(supportsSourceDiff
      ? [
          {
            key: "diff" as const,
            label: t("mySkills.docTabs.diff", { defaultValue: "Diff" }),
          },
          {
            key: "source" as const,
            label: t("mySkills.docTabs.source", { defaultValue: "Source" }),
          },
        ]
      : []),
  ];

  const meta = (
    <div className="flex flex-wrap items-center gap-2 text-[12px] text-muted">
      {deployed ? (
        <span
          data-testid="skill-deployment-status-badge"
          className="inline-flex items-center rounded-full bg-emerald-500/12 px-2 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-400"
        >
          {t("skillDetail.status.deployed", { defaultValue: "Deployed" })}
        </span>
      ) : undeployedInPreset ? (
        <span
          data-testid="skill-deployment-status-badge"
          className="inline-flex items-center rounded-full bg-amber-500/12 px-2 py-0.5 text-[11px] font-medium text-amber-600 dark:text-amber-400"
        >
          {t("skillDetail.status.undeployedInPreset", {
            defaultValue: "Undeployed (in preset)",
          })}
        </span>
      ) : dormant ? (
        <span
          data-testid="skill-deployment-status-badge"
          className="inline-flex items-center rounded-full bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-muted"
        >
          {t("skillDetail.status.dormant", { defaultValue: "Dormant" })}
        </span>
      ) : null}

      {skill.pack_label && (
        <span
          data-testid="skill-pack-badge"
          title={skill.pack_key}
          className="inline-flex items-center gap-1 rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] text-secondary"
        >
          <Package className="h-3 w-3 text-muted" aria-hidden="true" />
          {skill.pack_label}
        </span>
      )}

      {effectiveUsage && (effectiveUsage.use_count > 0 || effectiveUsage.view_count > 0) && (
        <span
          data-testid="skill-hermes-usage-badge"
          title={[
            effectiveUsage.sources.length > 0
              ? `Profiles: ${effectiveUsage.sources.join(", ")}`
              : null,
            effectiveUsage.last_used_at ? `Last used: ${effectiveUsage.last_used_at}` : null,
          ]
            .filter(Boolean)
            .join(" · ")}
          className="inline-flex items-center gap-1 rounded-full bg-sky-500/12 px-2 py-0.5 text-[11px] font-medium text-sky-600 dark:text-sky-400"
        >
          <Activity className="h-3 w-3" aria-hidden="true" />
          {effectiveUsage.use_count > 0
            ? t("skillDetail.hermesUses", {
                defaultValue: "Hermes: {{count}} uses",
                count: effectiveUsage.use_count,
              })
            : t("skillDetail.hermesViews", {
                defaultValue: "Hermes: {{count}} views",
                count: effectiveUsage.view_count,
              })}
        </span>
      )}

      {tools && <SyncDots skill={skill} tools={tools} size="sm" includeOrphan />}
    </div>
  );

  const headerActions = (
    <button
      type="button"
      onClick={() => void handleRevealFolder()}
      disabled={revealing}
      data-testid="skill-detail-reveal-btn"
      title={skill.central_path}
      className="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-1 text-[12px] text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
    >
      <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
      <span>{t("skillFiles.revealFolder", { defaultValue: "Reveal Folder" })}</span>
    </button>
  );

  const aside = (
    <div className="divide-y divide-border-faint">
      {/* Portable Skill Curation Note (strictly separate from per-file fork diff notes) */}
      <div className="p-4">
        <CurationNoteEditor
          scope="skill"
          targetKey={skill.id}
          note={skill.curation_note ?? null}
          variant="card"
        />
      </div>

      {/* Facet-Aware Tags */}
      <div className="p-4">
        <h3 className="mb-2 text-[11px] font-medium uppercase tracking-[0.08em] text-faint">
          {t("skillDetail.aside.tags", { defaultValue: "Tags" })}
        </h3>
        <SkillTagEditor
          skillId={skill.id}
          tags={skill.tags}
          allTags={libraryAllTags}
          onChanged={() => app?.refreshManagedSkills()}
        />
      </div>

      {/* Presets & Target Exclusions */}
      <div className="p-4">
        <SkillPresetBindingsSection skill={skill} />
      </div>

      {/* Unified Multi-Scope Deployments (Global, Shared, Profiles/Instances, Projects) */}
      <div className="p-4">
        <SkillProjectsSection
          skill={skill}
          projects={projects ?? []}
          onChanged={onProjectsChanged}
        />
      </div>

      {/* Pinning */}
      <div className="p-4">
        <SkillPinSection skill={skill} />
      </div>

      {/* Source & Library Path */}
      <div className="p-4 space-y-2">
        <div className="flex min-w-0 items-center gap-2 text-[12px] text-muted">
          <Folder className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
          <span className="truncate font-mono" title={skill.central_path}>
            {skill.central_path}
          </span>
        </div>
        {revealError && (
          <p role="alert" className="text-[12px] text-red-600 dark:text-red-400">
            {revealError}
          </p>
        )}
        {metadataItems.length > 0 && (
          <div className="rounded-xl border border-border-subtle bg-bg-secondary/60">
            <button
              type="button"
              onClick={() => setIsMetadataExpanded((prev) => !prev)}
              aria-expanded={isMetadataExpanded}
              aria-controls="skill-source-metadata"
              className="flex w-full items-center justify-between gap-2 px-3 py-2 text-left"
            >
              <span className="flex min-w-0 items-center gap-1.5">
                <span className="inline-flex shrink-0 items-center gap-1 rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-muted">
                  {sourceIcon(skill.source_type)}
                  {sourceTypeLabel(skill.source_type)}
                </span>
                <span className="truncate text-[12px] font-medium text-secondary">
                  {t("mySkills.sourceType")}
                </span>
              </span>
              {isMetadataExpanded ? (
                <ChevronUp className="h-3.5 w-3.5 shrink-0 text-muted" />
              ) : (
                <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted" />
              )}
            </button>
            {isMetadataExpanded && (
              <div
                id="skill-source-metadata"
                className="space-y-2 border-t border-border-subtle px-3 py-2.5"
              >
                {metadataItems.map((item) => (
                  <div key={item.label} className="min-w-0">
                    <div className="text-[11px] font-medium uppercase tracking-[0.08em] text-faint">
                      {item.label}
                    </div>
                    <div
                      className="mt-0.5 truncate font-mono text-[12px] text-secondary"
                      title={item.value ?? undefined}
                    >
                      {item.value}
                    </div>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );

  return (
    <DetailSheet
      open={true}
      title={skill.name}
      icon={sourceIcon(skill.source_type)}
      description={skill.description ?? undefined}
      meta={meta}
      actions={headerActions}
      aside={aside}
      onClose={onClose}
    >
      <SkillSourceStateNotice skill={skill} />

      <SkillLocalChangesSection skill={skill} />

      <SkillEvaluationSection skill={skill} />

      <SkillBorrowedFromSection skill={skill} />

      <div className="mb-4 flex flex-wrap items-center justify-between gap-2">
        <SegmentedTabs
          idPrefix={tabsIdPrefix}
          tabs={tabs}
          value={contentTab}
          onChange={handleSelectTab}
          ariaLabel={t("skillDetail.tabs.aria", { defaultValue: "Skill document views" })}
        />
        {activeSourceDoc && contentTab === "source" && (
          <span className="rounded-full border border-border-subtle bg-surface px-2 py-1 text-[12px] text-muted">
            {activeSourceDoc.source_label} · {activeSourceDoc.revision.slice(0, 7)}
          </span>
        )}
      </div>

      <div
        role="tabpanel"
        id={getSegmentedTabPanelId(tabsIdPrefix, contentTab)}
        aria-labelledby={getSegmentedTabId(tabsIdPrefix, contentTab)}
      >
      {contentTab === "files" ? (
        <SkillFilesBrowser
          skillId={skill.id}
          requestedFile={requestedFile}
        />
      ) : contentTab === "diff" ? (
        sourceDiffLoading ? (
          <DetailEmptyPaper
            loading
            text={t("common.loading", { defaultValue: "Loading…" })}
          />
        ) : activeSourceDiff ? (
          <>
            {(skill.source_type === "git" || skill.source_type === "skillssh") && (
              <SkillUpstreamCommits skillId={skill.id} />
            )}
            <SkillSourceDiffViewer entries={activeSourceDiff.entries} />
          </>
        ) : sourceDiffFailed ? (
          <DetailEmptyPaper
            icon={FileText}
            text={t("mySkills.sourceDiffUnavailable", {
              defaultValue: "Source diff unavailable.",
            })}
          />
        ) : (
          <DetailEmptyPaper
            loading
            text={t("common.loading", { defaultValue: "Loading…" })}
          />
        )
      ) : contentTab === "source" ? (
        sourceLoading ? (
          <DetailEmptyPaper
            loading
            text={t("common.loading", { defaultValue: "Loading…" })}
          />
        ) : activeSourceDoc ? (
          <DetailPaper>
            <SkillMarkdown content={activeSourceDoc.content} />
          </DetailPaper>
        ) : (
          <DetailEmptyPaper
            icon={FileText}
            text={t("mySkills.sourceDiffUnavailable", {
              defaultValue: "Source document unavailable.",
            })}
          />
        )
      ) : loading ? (
        <DetailEmptyPaper
          loading
          text={t("common.loading", { defaultValue: "Loading…" })}
        />
      ) : activeDoc ? (
        <>
          {localLinkNotice && (
            <div
              role="alert"
              data-testid={
                localLinkNotice.kind === "missing"
                  ? "local-missing-link-notice"
                  : "local-link-error-notice"
              }
              className={
                localLinkNotice.kind === "missing"
                  ? "mb-3 flex items-start justify-between gap-2 rounded-lg border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-[12px] text-amber-700 dark:text-amber-300"
                  : "mb-3 flex items-start justify-between gap-2 rounded-lg border border-red-500/25 bg-red-500/10 px-3 py-2 text-[12px] text-red-700 dark:text-red-300"
              }
            >
              <span className="inline-flex min-w-0 items-start gap-2">
                <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                <span className="break-words">
                  {localLinkNotice.kind === "missing"
                    ? t("skillDetail.files.referencedFileMissing", {
                        path: localLinkNotice.path,
                        defaultValue:
                          "Referenced file \"{{path}}\" was not found in this skill directory.",
                      })
                    : t("skillDetail.files.enumerationError", {
                        path: localLinkNotice.path,
                        error: localLinkNotice.cause,
                        defaultValue: "Could not check \"{{path}}\": {{error}}",
                      })}
                </span>
              </span>
              <button
                type="button"
                onClick={() => setLocalLinkNotice(null)}
                aria-label={t("common.close")}
                className={
                  localLinkNotice.kind === "missing"
                    ? "shrink-0 rounded-md p-0.5 text-amber-700 transition-colors hover:bg-amber-500/15 dark:text-amber-300"
                    : "shrink-0 rounded-md p-0.5 text-red-700 transition-colors hover:bg-red-500/15 dark:text-red-300"
                }
              >
                <X className="h-3.5 w-3.5" aria-hidden="true" />
              </button>
            </div>
          )}
          <DetailPaper>
            <SkillMarkdown
              content={activeDoc.content}
              currentFilePath="SKILL.md"
              onRelativeLinkClick={handleLocalRelativeLink}
            />
          </DetailPaper>
        </>
      ) : (
        <DetailEmptyPaper
          icon={FileText}
          text={t("common.documentMissing", { defaultValue: "Document missing." })}
        />
      )}
      </div>
    </DetailSheet>
  );
}
