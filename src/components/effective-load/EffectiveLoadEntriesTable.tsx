import {
  AlertTriangle,
  ExternalLink,
  GitCompare,
  Layers,
  Link2,
  Loader2,
  ScanSearch,
  Trash2,
  Unlink,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn, compactHomePath } from "../../utils";
import type {
  CollisionPolicy,
  EffectiveLoadActionHint,
  EffectiveSkillEntryDto,
} from "../../lib/effectiveLoadApi";
import {
  formatTokenCount,
  getEntryStatusMeta,
  getOwnerBadgeMeta,
  getRemediationActionKey,
  getRemediationResourceKeys,
  hasStaleDbRecordBadge,
} from "./labels";

interface EffectiveLoadEntriesTableProps {
  entries: EffectiveSkillEntryDto[];
  collisionPolicy: CollisionPolicy;
  busyActionKeys: ReadonlySet<string>;
  busyResourceKeys?: ReadonlySet<string>;
  onRunRemediation: (
    hint: EffectiveLoadActionHint,
    entry: EffectiveSkillEntryDto
  ) => void;
  hasActiveFilters: boolean;
  onClearFilters: () => void;
}

function getActionButtonMeta(
  t: ReturnType<typeof useTranslation>["t"],
  hint: EffectiveLoadActionHint
): {
  label: string;
  icon: typeof Trash2;
  tone: "danger" | "warning" | "neutral";
  testIdPrefix: string;
} {
  switch (hint.action) {
    case "undeploy_from_target":
      return {
        label: t("effectiveLoad.remediation.undeploy", {
          defaultValue: "Undeploy",
        }),
        icon: Unlink,
        tone: "warning",
        testIdPrefix: "action-undeploy",
      };
    case "forget_deployment_db_only":
      return {
        label: t("effectiveLoad.remediation.forgetDb", {
          defaultValue: "Forget DB",
        }),
        icon: Trash2,
        tone: "warning",
        testIdPrefix: "action-forget-db",
      };
    case "relink_deployment":
      return {
        label: t("effectiveLoad.remediation.relink", {
          defaultValue: "Re-link",
        }),
        icon: Link2,
        tone: "neutral",
        testIdPrefix: "action-relink",
      };
    case "remove_broken_link":
      return {
        label: t("effectiveLoad.remediation.removeBrokenLink", {
          defaultValue: "Remove Link",
        }),
        icon: Trash2,
        tone: "danger",
        testIdPrefix: "action-remove-broken",
      };
    case "scan_target":
      return {
        label: t("effectiveLoad.remediation.scanTarget", {
          defaultValue: "Scan Target",
        }),
        icon: ScanSearch,
        tone: "neutral",
        testIdPrefix: "action-scan-target",
      };
    case "inspect_shadow_diff":
      return {
        label: t("effectiveLoad.remediation.inspectDiff", {
          defaultValue: "Compare",
        }),
        icon: GitCompare,
        tone: "neutral",
        testIdPrefix: "action-inspect-diff",
      };
    case "open_skill_detail":
      return {
        label: t("effectiveLoad.remediation.openSkill", {
          defaultValue: "Open",
        }),
        icon: ExternalLink,
        tone: "neutral",
        testIdPrefix: "action-open-skill",
      };
  }
}

function getActionToneClass(tone: "danger" | "warning" | "neutral"): string {
  switch (tone) {
    case "danger":
      return "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300 hover:bg-red-500/20";
    case "warning":
      return "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 hover:bg-amber-500/20";
    case "neutral":
      return "border-border-subtle bg-surface text-secondary hover:bg-surface-hover hover:text-primary";
  }
}

function EntryTableGroup({
  title,
  subtitle,
  entries,
  collisionPolicy,
  groupTestId,
  busyActionKeys,
  busyResourceKeys,
  onRunRemediation,
}: {
  title: string;
  subtitle: string;
  entries: EffectiveSkillEntryDto[];
  collisionPolicy: CollisionPolicy;
  groupTestId: string;
  busyActionKeys: ReadonlySet<string>;
  busyResourceKeys: ReadonlySet<string>;
  onRunRemediation: (
    hint: EffectiveLoadActionHint,
    entry: EffectiveSkillEntryDto
  ) => void;
}) {
  const { t } = useTranslation();
  const captionId = `${groupTestId}-caption`;

  return (
    <section
      data-testid={groupTestId}
      className="app-panel overflow-hidden"
    >
      <div className="flex flex-wrap items-baseline justify-between gap-2 border-b border-border-faint px-4 py-3">
        <div className="flex items-center gap-2">
          <h3 id={captionId} className="text-[14px] font-semibold text-primary">
            {title}
          </h3>
          <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted tabular-nums">
            {entries.length}
          </span>
        </div>
        <p className="text-[12px] text-faint">{subtitle}</p>
      </div>

      <div
        tabIndex={0}
        role="region"
        aria-labelledby={captionId}
        className="overflow-x-auto outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-accent"
      >
        <table className="w-full min-w-[760px] border-collapse text-left">
          <thead>
            <tr className="border-b border-border-subtle bg-bg-secondary text-[11px] font-semibold uppercase tracking-[0.04em] text-muted">
              <th scope="col" className="px-4 py-2.5">
                {t("effectiveLoad.table.colSkill", { defaultValue: "Skill" })}
              </th>
              <th scope="col" className="w-[136px] px-3 py-2.5">
                {t("effectiveLoad.table.colStatus", { defaultValue: "Status" })}
              </th>
              <th scope="col" className="w-[240px] px-3 py-2.5">
                {t("effectiveLoad.table.colSourceOwner", {
                  defaultValue: "Source & Owner",
                })}
              </th>
              <th scope="col" className="w-[96px] px-3 py-2.5 text-right">
                {t("effectiveLoad.table.colCost", {
                  defaultValue: "Est. Cost",
                })}
              </th>
              <th scope="col" className="w-[220px] px-4 py-2.5 text-right">
                {t("effectiveLoad.table.colActions", {
                  defaultValue: "Actions",
                })}
              </th>
            </tr>
          </thead>
          <tbody className="divide-y divide-border-faint">
            {entries.map((entry, idx) => {
              const statusMeta = getEntryStatusMeta(t, entry.status);
              const ownerMeta = getOwnerBadgeMeta(t, entry);
              const showStaleDbBadge = hasStaleDbRecordBadge(entry);
              const showSlug =
                entry.slug.trim() !== "" &&
                entry.slug.toLowerCase() !==
                  entry.frontmatter_name.toLowerCase();
              const isDimmedCost =
                entry.status === "shadowed" ||
                entry.status === "hidden_dmi" ||
                entry.status === "broken_link";
              const hints = entry.remediations ?? [];
              const coexistHint =
                collisionPolicy === "namespaced_vendor" &&
                entry.is_vendor_tier &&
                entry.has_name_collision &&
                !entry.shadowed_by_path
                  ? hints.find(
                      (h): h is Extract<
                        EffectiveLoadActionHint,
                        { action: "inspect_shadow_diff" }
                      > => h.action === "inspect_shadow_diff"
                    )
                  : undefined;

              return (
                <tr
                  key={`${entry.source_root_rank}-${entry.path}-${idx}`}
                  data-testid={`entry-row-${entry.normalized_key}-${entry.source_root_rank}`}
                  className="align-top transition-colors hover:bg-surface-hover/60"
                >
                  <th scope="row" className="px-4 py-3 font-normal">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="text-[13px] font-semibold text-primary">
                        {entry.frontmatter_name}
                      </span>
                      {showSlug && (
                        <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 font-mono text-[11px] text-muted">
                          {entry.slug}
                        </span>
                      )}
                      {entry.has_name_collision && (
                        <span className="inline-flex items-center gap-1 rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          <AlertTriangle className="h-3 w-3" />
                          {t("effectiveLoad.table.nameCollisionBadge", {
                            defaultValue: "Collision",
                          })}
                        </span>
                      )}
                      {entry.is_foreign_replaced &&
                        entry.status !== "foreign_replaced" && (
                          <span className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 text-[11px] font-medium text-red-700 dark:text-red-300">
                            {t("effectiveLoad.status.foreignReplaced", {
                              defaultValue: "Foreign Replaced",
                            })}
                          </span>
                        )}
                    </div>
                    <p
                      className="mt-1 break-all font-mono text-[11px] text-muted"
                      title={entry.path}
                    >
                      {compactHomePath(entry.path)}
                    </p>
                    {entry.shadowed_by_path && (
                      <p
                        className="mt-1 break-all text-[11px] text-amber-700 dark:text-amber-300"
                        title={entry.shadowed_by_path}
                      >
                        {entry.status === "duplicate_loaded"
                          ? t("effectiveLoad.table.alsoLoadedFrom", {
                              path: compactHomePath(entry.shadowed_by_path),
                              defaultValue: "Also loaded from {{path}}",
                            })
                          : t("effectiveLoad.table.shadowedBy", {
                              path: compactHomePath(entry.shadowed_by_path),
                              defaultValue: "Shadowed by {{path}}",
                            })}
                      </p>
                    )}
                    {coexistHint && (
                      <p
                        className="mt-1 break-all text-[11px] text-violet-700 dark:text-violet-300"
                        title={coexistHint.winner_path}
                      >
                        {t("effectiveLoad.table.coexistsWithUser", {
                          path: compactHomePath(coexistHint.winner_path),
                          defaultValue: "Coexists with user skill at {{path}}",
                        })}
                      </p>
                    )}
                    {entry.link_target && (
                      <p
                        className="mt-1 break-all font-mono text-[11px] text-faint"
                        title={entry.link_target}
                      >
                        {t("effectiveLoad.table.linkTarget", {
                          target: compactHomePath(entry.link_target),
                          defaultValue: "Link -> {{target}}",
                        })}
                      </p>
                    )}
                  </th>

                  <td className="px-3 py-3">
                    <span
                      className={cn(
                        "inline-flex items-center rounded-full border px-2 py-0.5 text-[11px] font-medium whitespace-nowrap",
                        statusMeta.className
                      )}
                    >
                      {statusMeta.label}
                    </span>
                  </td>

                  <td className="px-3 py-3">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="rounded-full border border-border-subtle bg-bg-secondary px-1.5 py-0.5 text-[11px] font-semibold text-muted tabular-nums">
                        #{entry.source_root_rank}
                      </span>
                      <span className="text-[12px] font-medium text-secondary">
                        {entry.source_root_label}
                      </span>
                    </div>
                    <div className="mt-1.5 flex flex-wrap items-center gap-1">
                      <span
                        className={cn(
                          "inline-flex items-center rounded-full border px-2 py-0.5 text-[11px] font-medium",
                          ownerMeta.className
                        )}
                      >
                        {ownerMeta.label}
                      </span>
                      {showStaleDbBadge && (
                        <span
                          data-testid={`stale-db-record-badge-${entry.normalized_key}`}
                          className="inline-flex items-center rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
                        >
                          {t("effectiveLoad.owner.staleDbRecord", {
                            defaultValue: "Stale DB Record",
                          })}
                        </span>
                      )}
                      {(entry.preset_provenance?.length ?? 0) > 0 &&
                        entry.preset_provenance!.map((chain, chainIdx) => (
                          <span
                            key={`${chain}-${chainIdx}`}
                            data-testid={`preset-provenance-chip-${entry.normalized_key}-${chainIdx}`}
                            title={t("effectiveLoad.presetProvenance.chipTitle", {
                              defaultValue: "Supplied by preset: {{chain}}",
                              chain,
                            })}
                            className="inline-flex items-center gap-1 rounded-full border border-accent/30 bg-accent/10 px-2 py-0.5 text-[11px] font-medium text-accent"
                          >
                            <Layers className="h-3 w-3 shrink-0" />
                            <span>{chain}</span>
                          </span>
                        ))}
                      {entry.is_ad_hoc_on_bound_target && (
                        <span
                          data-testid={`ad-hoc-badge-${entry.normalized_key}`}
                          title={t("effectiveLoad.presetProvenance.adHocTitle", {
                            defaultValue:
                              "Deployed ad-hoc outside this target's bound presets",
                          })}
                          className="inline-flex items-center rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-secondary"
                        >
                          {t("effectiveLoad.presetProvenance.adHocBadge", {
                            defaultValue: "Ad-hoc",
                          })}
                        </span>
                      )}
                    </div>
                  </td>

                  <td className="px-3 py-3 text-right font-mono text-[12px] tabular-nums">
                    <span
                      className={cn(
                        isDimmedCost ? "text-faint line-through" : "text-secondary"
                      )}
                    >
                      ~{formatTokenCount(entry.estimated_tokens)}{" "}
                      {t("effectiveLoad.budget.tokensUnit", {
                        defaultValue: "tok",
                      })}
                    </span>
                  </td>

                  <td className="px-4 py-3">
                    {hints.length === 0 ? (
                      <div className="text-right text-[11px] text-faint">-</div>
                    ) : (
                      <div className="flex flex-wrap justify-end gap-1.5">
                        {hints.map((hint) => {
                          const actionKey = getRemediationActionKey(hint);
                          const isActionBusy = busyActionKeys.has(actionKey);
                          const resourceKeys = getRemediationResourceKeys(
                            hint,
                            entry
                          );
                          const isResourceLocked = resourceKeys.some((k) =>
                            busyResourceKeys.has(k)
                          );
                          const isDisabled = isActionBusy || isResourceLocked;
                          const meta = getActionButtonMeta(t, hint);
                          const Icon = meta.icon;
                          return (
                            <button
                              key={actionKey}
                              type="button"
                              disabled={isDisabled}
                              aria-busy={isActionBusy || undefined}
                              data-testid={`${meta.testIdPrefix}-${entry.normalized_key}`}
                              onClick={() => onRunRemediation(hint, entry)}
                              className={cn(
                                "inline-flex items-center gap-1 rounded-md border px-2 py-1 text-[11px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-accent disabled:cursor-not-allowed disabled:opacity-50",
                                getActionToneClass(meta.tone)
                              )}
                            >
                              {isActionBusy ? (
                                <Loader2 className="h-3 w-3 animate-spin" />
                              ) : (
                                <Icon className="h-3 w-3" />
                              )}
                              <span>{meta.label}</span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </section>
  );
}

export function EffectiveLoadEntriesTable({
  entries,
  collisionPolicy,
  busyActionKeys,
  busyResourceKeys,
  onRunRemediation,
  hasActiveFilters,
  onClearFilters,
}: EffectiveLoadEntriesTableProps) {
  const { t } = useTranslation();
  const lockedResources = busyResourceKeys ?? EMPTY_LOCK_SET;

  if (entries.length === 0) {
    return (
      <section
        data-testid="effective-load-empty"
        className="app-panel flex flex-col items-center justify-center gap-2 px-6 py-10 text-center"
      >
        <p className="text-[14px] font-medium text-secondary">
          {hasActiveFilters
            ? t("effectiveLoad.table.emptyFiltered", {
                defaultValue: "No skill entries match the current filter.",
              })
            : t("effectiveLoad.table.emptySurface", {
                defaultValue: "No skills were found in this surface's read-set.",
              })}
        </p>
        {hasActiveFilters && (
          <button
            type="button"
            onClick={onClearFilters}
            className="app-toolbar-button app-toolbar-button-secondary h-8 px-3 text-[12px]"
          >
            {t("effectiveLoad.filters.resetFilters", {
              defaultValue: "Clear filters",
            })}
          </button>
        )}
      </section>
    );
  }

  const userEntries = entries.filter((entry) => !entry.is_vendor_tier);
  const vendorEntries = entries.filter((entry) => entry.is_vendor_tier);

  return (
    <div className="space-y-4">
      {userEntries.length > 0 && (
        <EntryTableGroup
          title={t("effectiveLoad.groups.managedAndUser", {
            defaultValue: "Managed & User Roots",
          })}
          subtitle={t("effectiveLoad.groups.managedAndUserDesc", {
            defaultValue:
              "Project, shared ~/.agents/skills, global agent, and instance targets.",
          })}
          entries={userEntries}
          collisionPolicy={collisionPolicy}
          groupTestId="entries-group-user"
          busyActionKeys={busyActionKeys}
          busyResourceKeys={lockedResources}
          onRunRemediation={onRunRemediation}
        />
      )}

      {vendorEntries.length > 0 && (
        <EntryTableGroup
          title={t("effectiveLoad.groups.vendorTiers", {
            defaultValue: "Read-Only Vendor Tiers",
          })}
          subtitle={t("effectiveLoad.groups.vendorTiersDesc", {
            defaultValue:
              "Enabled vendor plugins, synced bundles, and built-in system skills.",
          })}
          entries={vendorEntries}
          collisionPolicy={collisionPolicy}
          groupTestId="entries-group-vendor"
          busyActionKeys={busyActionKeys}
          busyResourceKeys={lockedResources}
          onRunRemediation={onRunRemediation}
        />
      )}
    </div>
  );
}

const EMPTY_LOCK_SET: ReadonlySet<string> = new Set();
