import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { createPortal } from "react-dom";
import {
  AlertTriangle,
  ArrowRight,
  CircleSlash,
  Loader2,
  RefreshCw,
  Sparkles,
  Trash2,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../utils";
import type { ManagedSkill } from "../lib/tauri";
import {
  getTagActiveColor,
  getTagColor,
  UNTAGGED_FILTER,
} from "../lib/skillTags";
import {
  countSkillsByTag,
  groupTagsByFacet,
  type ParsedTagFacet,
} from "../lib/tagFacets";
import {
  applyTagFacetMigration,
  previewTagFacetMigration,
  type TagFacetMigrationAction,
  type TagFacetMigrationPlan,
} from "../lib/curationApi";
import { getErrorMessage } from "../lib/error";

export interface FacetedTagFilterBarProps {
  /** Every tag present in the library. */
  tags: string[];
  /** Skills used to compute per-tag and untagged counts. */
  skills: readonly Pick<ManagedSkill, "tags">[];
  selected: ReadonlySet<string>;
  onToggle: (tag: string) => void;
  onClear: () => void;
  hasUntagged: boolean;
  onTagContextMenu?: (tag: string, event: MouseEvent) => void;
  onTagsMigrated?: () => Promise<void> | void;
  className?: string;
}

function tagPillDisplayLabel(parsed: ParsedTagFacet): string {
  if (parsed.facet === "domain" || parsed.facet === "workflow" || parsed.facet === "origin") {
    return parsed.value;
  }
  return parsed.raw;
}

function partitionPlanActions(actions: readonly TagFacetMigrationAction[]) {
  const renames: TagFacetMigrationAction[] = [];
  const redundantDrops: TagFacetMigrationAction[] = [];
  const profileDrops: TagFacetMigrationAction[] = [];
  let keptCount = 0;

  for (const action of actions) {
    if (action.action === "rename") renames.push(action);
    else if (action.action === "drop_redundant_source") redundantDrops.push(action);
    else if (action.action === "drop_legacy_profile") profileDrops.push(action);
    else if (action.action === "keep_already_faceted") keptCount += 1;
  }

  return { renames, redundantDrops, profileDrops, keptCount };
}

const MODAL_FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
].join(", ");

function getModalFocusableElements(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(MODAL_FOCUSABLE_SELECTOR)).filter(
    (el) => !el.hasAttribute("disabled") && el.getAttribute("aria-hidden") !== "true",
  );
}

export function FacetedTagFilterBar({
  tags,
  skills,
  selected,
  onToggle,
  onClear,
  hasUntagged,
  onTagContextMenu,
  onTagsMigrated,
  className,
}: FacetedTagFilterBarProps) {
  const { t } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;

  const facetGroups = useMemo(() => groupTagsByFacet(tags), [tags]);
  const tagCounts = useMemo(() => countSkillsByTag(skills), [skills]);
  const untaggedCount = useMemo(
    () => skills.filter((skill) => skill.tags.length === 0).length,
    [skills],
  );

  // Migration modal state
  const [modalOpen, setModalOpen] = useState(false);
  const [dropProfileTags, setDropProfileTags] = useState(false);
  const [previewPlan, setPreviewPlan] = useState<TagFacetMigrationPlan | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);
  const [applyError, setApplyError] = useState<string | null>(null);

  // Monotonic generation counter invalidates any out-of-order preview response
  // when `dropProfileTags` toggles or the modal closes/reopens.
  const previewGenRef = useRef(0);
  const mountedRef = useRef(true);
  const modalRootRef = useRef<HTMLDivElement>(null);
  const modalCardRef = useRef<HTMLDivElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const applyingRef = useRef(applying);
  applyingRef.current = applying;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadPreview = useCallback(
    async (includeDropProfile: boolean) => {
      const gen = ++previewGenRef.current;
      // Clear previous plan immediately so Apply can never execute against stale consent.
      setPreviewPlan(null);
      setPreviewLoading(true);
      setPreviewError(null);
      setApplyError(null);

      try {
        const plan = await previewTagFacetMigration(includeDropProfile);
        if (!mountedRef.current || previewGenRef.current !== gen) return;
        setPreviewPlan(plan);
      } catch (err) {
        if (!mountedRef.current || previewGenRef.current !== gen) return;
        setPreviewError(
          getErrorMessage(
            err,
            tRef.current("tagFacets.migration.previewFailed", {
              defaultValue: "Could not preview tag organization.",
            }),
          ),
        );
      } finally {
        if (mountedRef.current && previewGenRef.current === gen) {
          setPreviewLoading(false);
        }
      }
    },
    [],
  );

  useEffect(() => {
    if (!modalOpen) {
      previewGenRef.current += 1;
      setPreviewPlan(null);
      setPreviewLoading(false);
      setPreviewError(null);
      setApplyError(null);
      return;
    }
    void loadPreview(dropProfileTags);
  }, [modalOpen, dropProfileTags, loadPreview]);

  useEffect(() => {
    if (!modalOpen) return;

    const modalRoot = modalRootRef.current;
    const modalCard = modalCardRef.current;
    const restoreSiblings: Array<{
      el: HTMLElement;
      prevAriaHidden: string | null;
      prevInertAttr: boolean;
      prevInertProp: boolean;
    }> = [];

    if (typeof document !== "undefined" && modalRoot) {
      for (const child of Array.from(document.body.children)) {
        if (!(child instanceof HTMLElement)) continue;
        if (child === modalRoot || child.contains(modalRoot)) continue;
        const inertEl = child as HTMLElement & { inert?: boolean };
        restoreSiblings.push({
          el: child,
          prevAriaHidden: child.getAttribute("aria-hidden"),
          prevInertAttr: child.hasAttribute("inert"),
          prevInertProp: Boolean(inertEl.inert),
        });
        child.setAttribute("aria-hidden", "true");
        child.setAttribute("inert", "");
        inertEl.inert = true;
      }
    }

    if (modalCard) {
      const focusables = getModalFocusableElements(modalCard);
      (focusables[0] ?? modalCard).focus();
    }

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        if (!applyingRef.current) {
          event.preventDefault();
          setModalOpen(false);
        }
        return;
      }
      if (event.key !== "Tab") return;
      const card = modalCardRef.current;
      if (!card) return;
      const focusables = getModalFocusableElements(card);
      if (focusables.length === 0) {
        event.preventDefault();
        card.focus();
        return;
      }
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const active = document.activeElement as HTMLElement | null;
      const insideModal = Boolean(active && card.contains(active));

      if (event.shiftKey) {
        if (!insideModal || active === first || active === card) {
          event.preventDefault();
          last.focus();
        }
      } else if (!insideModal || active === last) {
        event.preventDefault();
        first.focus();
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      for (const entry of restoreSiblings) {
        if (entry.prevAriaHidden === null) entry.el.removeAttribute("aria-hidden");
        else entry.el.setAttribute("aria-hidden", entry.prevAriaHidden);

        const inertEl = entry.el as HTMLElement & { inert?: boolean };
        if (entry.prevInertAttr) entry.el.setAttribute("inert", "");
        else entry.el.removeAttribute("inert");
        inertEl.inert = entry.prevInertProp;
      }
      const prev = previousFocusRef.current;
      previousFocusRef.current = null;
      if (prev && prev.isConnected && !prev.hasAttribute("disabled")) {
        prev.focus();
      }
    };
  }, [modalOpen]);

  const planBuckets = useMemo(
    () => partitionPlanActions(previewPlan?.actions ?? []),
    [previewPlan],
  );
  const actionableCount =
    planBuckets.renames.length +
    planBuckets.redundantDrops.length +
    planBuckets.profileDrops.length;

  const canApply =
    !previewLoading &&
    !applying &&
    previewPlan !== null &&
    previewPlan.drop_profile_tags === dropProfileTags &&
    actionableCount > 0;

  const handleOpenModal = () => {
    if (typeof document !== "undefined" && document.activeElement instanceof HTMLElement) {
      previousFocusRef.current = document.activeElement;
    } else {
      previousFocusRef.current = null;
    }
    setDropProfileTags(false);
    setModalOpen(true);
  };

  const handleCloseModal = () => {
    if (applying) return;
    setModalOpen(false);
  };

  const handleApplyMigration = async () => {
    if (!canApply || !previewPlan) return;
    setApplying(true);
    setApplyError(null);
    try {
      const report = await applyTagFacetMigration({
        plan: previewPlan,
        dropProfileTags,
        dryRun: false,
      });
      await onTagsMigrated?.();
      toast.success(
        t("tagFacets.migration.appliedToast", {
          applied: report.applied_actions,
          renamed: report.renamed_tags,
          deleted: report.deleted_tags,
          skipped: report.skipped_tags,
          defaultValue:
            "Applied {{applied}} tag change(s) ({{renamed}} renamed, {{deleted}} deleted, {{skipped}} skipped).",
        }),
      );
      if (mountedRef.current) {
        setModalOpen(false);
      }
    } catch (err) {
      if (!mountedRef.current) return;
      setApplyError(
        getErrorMessage(
          err,
          t("tagFacets.migration.applyFailed", {
            defaultValue: "Failed to apply tag organization plan.",
          }),
        ),
      );
    } finally {
      if (mountedRef.current) {
        setApplying(false);
      }
    }
  };

  const modalContent = modalOpen ? (
    <div
      ref={modalRootRef}
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
      role="dialog"
      aria-modal="true"
      aria-labelledby="tag-facet-migration-title"
      data-testid="tag-facet-migration-modal"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={handleCloseModal}
      />
      <div
        ref={modalCardRef}
        tabIndex={-1}
        className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-xl flex-col rounded-xl border border-border bg-surface p-5 shadow-2xl focus:outline-none"
      >
        <div className="mb-3 flex items-start justify-between gap-3">
          <div>
            <h2
              id="tag-facet-migration-title"
              className="flex items-center gap-2 text-[14px] font-semibold text-primary"
            >
              <Sparkles className="h-4 w-4 text-accent" aria-hidden="true" />
              {t("tagFacets.migration.title", { defaultValue: "Organize Tags into Facets" })}
            </h2>
            <p className="mt-0.5 text-[12px] text-muted">
              {t("tagFacets.migration.subtitle", {
                defaultValue:
                  "Preview proposed renames and cleanup before modifying any skill tags.",
              })}
            </p>
          </div>
          <button
            type="button"
            onClick={handleCloseModal}
            disabled={applying}
            aria-label={t("common.cancel")}
            className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <label className="mb-3 flex cursor-pointer items-center gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px] text-secondary">
          <input
            type="checkbox"
            data-testid="migrate-drop-profile-checkbox"
            checked={dropProfileTags}
            disabled={applying}
            onChange={(event) => setDropProfileTags(event.target.checked)}
            className="h-3.5 w-3.5 accent-accent"
          />
          <span>
            {t("tagFacets.migration.dropProfileLabel", {
              defaultValue: "Also drop legacy profile tags (now represented by presets/targets)",
            })}
          </span>
        </label>

        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto pr-1">
          {previewLoading && (
            <div
              data-testid="migrate-preview-loading"
              className="flex items-center gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-3 py-4 text-[12px] text-muted"
            >
              <Loader2 className="h-4 w-4 animate-spin" />
              <span>
                {t("tagFacets.migration.loadingPreview", {
                  defaultValue: "Computing tag organization preview…",
                })}
              </span>
            </div>
          )}

          {!previewLoading && previewError && (
            <div
              role="alert"
              data-testid="migrate-preview-error"
              className="flex items-start justify-between gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2.5 text-[12px] text-red-700 dark:text-red-300"
            >
              <span>{previewError}</span>
              <button
                type="button"
                onClick={() => void loadPreview(dropProfileTags)}
                className="inline-flex shrink-0 items-center gap-1 rounded-md border border-red-500/30 px-2 py-0.5 text-[11px] font-medium hover:bg-red-500/15"
              >
                <RefreshCw className="h-3 w-3" />
                {t("tagFacets.migration.refreshPreview", { defaultValue: "Refresh preview" })}
              </button>
            </div>
          )}

          {!previewLoading && !previewError && previewPlan && (
            <>
              <div className="flex flex-wrap items-center gap-2 text-[12px] text-muted">
                <span>
                  {t("tagFacets.migration.summaryStats", {
                    tags: previewPlan.total_tags_inspected,
                    skills: previewPlan.total_skills_affected,
                    defaultValue:
                      "Inspected {{tags}} tag(s) · {{skills}} skill(s) affected",
                  })}
                </span>
                {planBuckets.keptCount > 0 && (
                  <span className="rounded-full bg-surface-hover px-2 py-0.5 text-[11px] text-muted">
                    {t("tagFacets.migration.keptCount", {
                      count: planBuckets.keptCount,
                      defaultValue: "{{count}} already faceted",
                    })}
                  </span>
                )}
              </div>

              {actionableCount === 0 ? (
                <div
                  data-testid="migrate-no-changes"
                  className="rounded-lg border border-border-subtle bg-bg-secondary px-3 py-4 text-center text-[13px] text-muted"
                >
                  {t("tagFacets.migration.noChanges", {
                    defaultValue: "All tags are already organized — nothing to change.",
                  })}
                </div>
              ) : (
                <>
                  {planBuckets.renames.length > 0 && (
                    <section data-testid="migrate-renames-section" className="space-y-1.5">
                      <h3 className="text-[12px] font-semibold text-secondary">
                        {t("tagFacets.migration.renamesHeading", {
                          count: planBuckets.renames.length,
                          defaultValue: "Proposed renames ({{count}})",
                        })}
                      </h3>
                      <ul className="space-y-1">
                        {planBuckets.renames.map((action) => (
                          <li
                            key={`rename-${action.from_tag}`}
                            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5 text-[12px]"
                          >
                            <span className="inline-flex min-w-0 items-center gap-1.5 font-medium text-primary">
                              <span className="truncate text-muted">{action.from_tag}</span>
                              <ArrowRight className="h-3 w-3 shrink-0 text-accent" />
                              <span className="truncate">{action.to_tag}</span>
                            </span>
                            <span className="shrink-0 text-[11px] text-muted tabular-nums">
                              {t("tagFacets.migration.affectedSkillsCount", {
                                count: action.affected_skill_count,
                                defaultValue: "{{count}} skill(s)",
                              })}
                            </span>
                          </li>
                        ))}
                      </ul>
                    </section>
                  )}

                  {planBuckets.redundantDrops.length > 0 && (
                    <section data-testid="migrate-redundant-drops-section" className="space-y-1.5">
                      <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-amber-700 dark:text-amber-300">
                        <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                        {t("tagFacets.migration.redundantDropsHeading", {
                          count: planBuckets.redundantDrops.length,
                          defaultValue: "Redundant source tags to remove ({{count}})",
                        })}
                      </h3>
                      <ul className="space-y-1">
                        {planBuckets.redundantDrops.map((action) => (
                          <li
                            key={`drop-src-${action.from_tag}`}
                            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-500/25 bg-amber-500/10 px-2.5 py-1.5 text-[12px]"
                          >
                            <span className="truncate font-medium text-primary">
                              {action.from_tag}
                            </span>
                            <span className="shrink-0 text-[11px] text-muted tabular-nums">
                              {t("tagFacets.migration.affectedSkillsCount", {
                                count: action.affected_skill_count,
                                defaultValue: "{{count}} skill(s)",
                              })}
                            </span>
                          </li>
                        ))}
                      </ul>
                    </section>
                  )}

                  {planBuckets.profileDrops.length > 0 && (
                    <section data-testid="migrate-profile-drops-section" className="space-y-1.5">
                      <h3 className="flex items-center gap-1.5 text-[12px] font-semibold text-red-700 dark:text-red-300">
                        <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
                        {t("tagFacets.migration.profileDropsHeading", {
                          count: planBuckets.profileDrops.length,
                          defaultValue: "Legacy profile tags to remove ({{count}})",
                        })}
                      </h3>
                      <ul className="space-y-1">
                        {planBuckets.profileDrops.map((action) => (
                          <li
                            key={`drop-prof-${action.from_tag}`}
                            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-red-500/25 bg-red-500/10 px-2.5 py-1.5 text-[12px]"
                          >
                            <span className="truncate font-medium text-primary">
                              {action.from_tag}
                            </span>
                            <span className="shrink-0 text-[11px] text-muted tabular-nums">
                              {t("tagFacets.migration.affectedSkillsCount", {
                                count: action.affected_skill_count,
                                defaultValue: "{{count}} skill(s)",
                              })}
                            </span>
                          </li>
                        ))}
                      </ul>
                    </section>
                  )}
                </>
              )}
            </>
          )}

          {applyError && (
            <div
              role="alert"
              data-testid="migrate-apply-error"
              className="flex items-start justify-between gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2.5 text-[12px] text-red-700 dark:text-red-300"
            >
              <span className="inline-flex items-start gap-1.5">
                <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" aria-hidden="true" />
                <span>{applyError}</span>
              </span>
              <button
                type="button"
                data-testid="migrate-refresh-preview-btn"
                disabled={previewLoading || applying}
                onClick={() => void loadPreview(dropProfileTags)}
                className="inline-flex shrink-0 items-center gap-1 rounded-md border border-red-500/30 px-2 py-0.5 text-[11px] font-medium hover:bg-red-500/15 disabled:opacity-50"
              >
                <RefreshCw className="h-3 w-3" />
                {t("tagFacets.migration.refreshPreview", { defaultValue: "Refresh preview" })}
              </button>
            </div>
          )}
        </div>

        <div className="mt-4 flex items-center justify-between gap-2 border-t border-border-faint pt-3">
          <button
            type="button"
            onClick={() => void loadPreview(dropProfileTags)}
            disabled={previewLoading || applying}
            className="inline-flex items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <RefreshCw className={cn("h-3.5 w-3.5", previewLoading && "animate-spin")} />
            {t("tagFacets.migration.refreshPreview", { defaultValue: "Refresh preview" })}
          </button>

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={handleCloseModal}
              disabled={applying}
              className="rounded-lg px-3 py-1.5 text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              data-testid="migrate-apply-btn"
              onClick={() => void handleApplyMigration()}
              disabled={!canApply}
              className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[13px] font-medium text-white transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              {applying && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              {applying
                ? t("tagFacets.migration.applying", { defaultValue: "Applying…" })
                : t("tagFacets.migration.applyButton", {
                    count: actionableCount,
                    defaultValue: "Apply ({{count}})",
                  })}
            </button>
          </div>
        </div>
      </div>
    </div>
  ) : null;

  return (
    <div
      data-testid="faceted-tag-filter-bar"
      className={cn("flex w-full flex-col gap-1.5", className)}
    >
      <div className="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          data-testid="faceted-tags-all"
          aria-pressed={selected.size === 0}
          onClick={onClear}
          className={cn(
            "rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
            selected.size === 0
              ? "bg-accent text-white dark:bg-accent dark:text-white"
              : "bg-surface-hover text-muted hover:text-secondary",
          )}
        >
          {t("mySkills.tags.allTags")}
        </button>

        {hasUntagged && (
          <button
            type="button"
            data-testid="faceted-tags-untagged"
            aria-pressed={selected.has(UNTAGGED_FILTER)}
            onClick={() => onToggle(UNTAGGED_FILTER)}
            title={t("tagFacets.untagged")}
            className={cn(
              "inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
              selected.has(UNTAGGED_FILTER)
                ? "bg-surface-active text-primary"
                : "border border-dashed border-border text-muted hover:text-secondary",
            )}
          >
            <CircleSlash className="h-3 w-3" />
            <span>{t("tagFacets.untagged")}</span>
            <span className="text-[11px] opacity-70 tabular-nums">{untaggedCount}</span>
          </button>
        )}

        {selected.size > 0 && (
          <button
            type="button"
            data-testid="faceted-tags-clear"
            onClick={onClear}
            className="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary"
          >
            <X className="h-3 w-3" />
            {t("tagFacets.clearSelection", { defaultValue: "Clear tags" })}
          </button>
        )}

        {tags.length > 0 && (
          <button
            type="button"
            data-testid="organize-tags-btn"
            onClick={handleOpenModal}
            className="ml-auto inline-flex items-center gap-1 rounded-full border border-border-subtle bg-surface px-2.5 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:border-border hover:bg-surface-hover hover:text-primary"
          >
            <Sparkles className="h-3 w-3 text-accent" aria-hidden="true" />
            {t("tagFacets.migrateButton")}
          </button>
        )}
      </div>

      {facetGroups.length > 0 && (
        <div className="flex flex-col gap-1">
          {facetGroups.map((group) => (
            <div
              key={group.key}
              data-testid={`faceted-tag-group-${group.key}`}
              className="flex flex-wrap items-center gap-1"
            >
              <span className="mr-0.5 text-[11px] font-semibold text-muted">
                {t(`tagFacets.groups.${group.key}`)}
              </span>
              {group.tags.map((parsed) => {
                const active = selected.has(parsed.raw);
                const count = tagCounts.get(parsed.raw) ?? 0;
                const display = tagPillDisplayLabel(parsed);
                return (
                  <button
                    key={parsed.raw}
                    type="button"
                    data-testid={`faceted-tag-pill-${parsed.raw}`}
                    aria-pressed={active}
                    onClick={() => onToggle(parsed.raw)}
                    onContextMenu={
                      onTagContextMenu
                        ? (event) => {
                            event.preventDefault();
                            onTagContextMenu(parsed.raw, event);
                          }
                        : undefined
                    }
                    title={
                      onTagContextMenu
                        ? `${parsed.raw} — ${t("mySkills.tags.manageHint")}`
                        : parsed.raw
                    }
                    className={cn(
                      "inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[12px] font-medium transition-colors",
                      active ? getTagActiveColor(parsed.raw, tags) : getTagColor(parsed.raw, tags),
                    )}
                  >
                    <span>{display}</span>
                    <span
                      data-testid={`faceted-tag-count-${parsed.raw}`}
                      className={cn("text-[11px] tabular-nums", active ? "opacity-85" : "opacity-70")}
                    >
                      {count}
                    </span>
                  </button>
                );
              })}
            </div>
          ))}
        </div>
      )}

      {modalContent && typeof document !== "undefined"
        ? createPortal(modalContent, document.body)
        : modalContent}
    </div>
  );
}
