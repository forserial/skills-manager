import { Search, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { EffectiveLoadReportDto } from "../../lib/effectiveLoadApi";
import {
  formatTokenCount,
  getFilterCount,
  getPromptFormatLabel,
  type EffectiveLoadFilterKey,
} from "./labels";

interface EffectiveLoadBudgetStripProps {
  report: EffectiveLoadReportDto;
  activeFilter: EffectiveLoadFilterKey;
  onSelectFilter: (filter: EffectiveLoadFilterKey) => void;
  searchQuery: string;
  onSearchChange: (value: string) => void;
  filteredCount: number;
}

const FILTER_ORDER: readonly EffectiveLoadFilterKey[] = [
  "all",
  "active_visible",
  "shadowed",
  "duplicate_loaded",
  "hidden_dmi",
  "name_collisions",
  "link_issues",
  "vendor_tiers",
];

function getFilterLabel(
  t: ReturnType<typeof useTranslation>["t"],
  filter: EffectiveLoadFilterKey
): string {
  switch (filter) {
    case "all":
      return t("effectiveLoad.filters.all", { defaultValue: "All" });
    case "active_visible":
      return t("effectiveLoad.filters.activeVisible", {
        defaultValue: "Active Visible",
      });
    case "shadowed":
      return t("effectiveLoad.filters.shadowed", { defaultValue: "Shadowed" });
    case "duplicate_loaded":
      return t("effectiveLoad.filters.duplicates", {
        defaultValue: "Duplicates",
      });
    case "hidden_dmi":
      return t("effectiveLoad.filters.hiddenDmi", {
        defaultValue: "Hidden (DMI)",
      });
    case "name_collisions":
      return t("effectiveLoad.filters.nameCollisions", {
        defaultValue: "Name Collisions",
      });
    case "link_issues":
      return t("effectiveLoad.filters.linkIssues", {
        defaultValue: "Link Issues",
      });
    case "vendor_tiers":
      return t("effectiveLoad.filters.vendorTiers", {
        defaultValue: "Vendor Tiers",
      });
  }
}

function getFilterAccentClass(
  filter: EffectiveLoadFilterKey,
  count: number,
  isActive: boolean
): string {
  if (isActive) {
    return "border-accent-border bg-accent-bg text-primary";
  }
  if (count === 0) {
    return "border-border-subtle bg-bg-secondary text-faint hover:text-muted";
  }
  switch (filter) {
    case "link_issues":
      return "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300 hover:bg-red-500/15";
    case "shadowed":
    case "duplicate_loaded":
    case "name_collisions":
      return "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300 hover:bg-amber-500/15";
    default:
      return "border-border-subtle bg-surface text-secondary hover:bg-surface-hover";
  }
}

export function EffectiveLoadBudgetStrip({
  report,
  activeFilter,
  onSelectFilter,
  searchQuery,
  onSearchChange,
  filteredCount,
}: EffectiveLoadBudgetStripProps) {
  const { t } = useTranslation();
  const { budget } = report;
  const formatLabel = getPromptFormatLabel(t, budget.format);

  const ceiling = budget.ceiling_tokens ?? null;
  const pct =
    ceiling && ceiling > 0
      ? budget.utilization_pct ?? (budget.total_tokens / ceiling) * 100
      : null;
  const roundedPct = pct !== null ? Math.round(pct) : null;
  const isCritical = pct !== null && pct >= 90;
  const isWarning = pct !== null && pct >= 75 && pct < 90;

  const userBarPct =
    ceiling && ceiling > 0
      ? Math.min(100, (budget.user_roots_tokens / ceiling) * 100)
      : 0;
  const vendorBarPct =
    ceiling && ceiling > 0
      ? Math.min(100 - userBarPct, (budget.vendor_tiers_tokens / ceiling) * 100)
      : 0;

  return (
    <section className="app-panel p-4 space-y-4">
      {/* Budget Gauge or Breakdown */}
      {ceiling !== null && ceiling > 0 ? (
        <div
          data-testid="budget-gauge"
          className="space-y-2.5"
        >
          <div className="flex flex-wrap items-baseline justify-between gap-2">
            <div className="flex flex-wrap items-baseline gap-2">
              <h2 className="text-[14px] font-semibold text-primary">
                {t("effectiveLoad.budget.title", {
                  defaultValue: "Context Listing Budget",
                })}
              </h2>
              <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted">
                {t("effectiveLoad.budget.estFormat", {
                  format: formatLabel,
                  defaultValue: "Est. · {{format}}",
                })}
              </span>
            </div>
            <div className="flex items-baseline gap-2 tabular-nums">
              <span className="text-[14px] font-semibold text-primary">
                ~{formatTokenCount(budget.total_tokens)}
              </span>
              <span className="text-[12px] text-muted">
                / {formatTokenCount(ceiling)}{" "}
                {t("effectiveLoad.budget.tokensUnit", { defaultValue: "tok" })}
              </span>
              {roundedPct !== null && (
                <span
                  data-testid="budget-utilization-pct"
                  className={cn(
                    "rounded-full border px-2 py-0.5 text-[11px] font-semibold tabular-nums",
                    isCritical
                      ? "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300"
                      : isWarning
                        ? "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300"
                        : "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
                  )}
                >
                  {roundedPct}%
                </span>
              )}
            </div>
          </div>

          {/* Stacked progress bar */}
          <div
            role="meter"
            aria-label={t("effectiveLoad.budget.meterLabel", {
              defaultValue: "Estimated skill listing token budget",
            })}
            aria-valuemin={0}
            aria-valuemax={ceiling}
            aria-valuenow={budget.total_tokens}
            className="flex h-2.5 w-full overflow-hidden rounded-full bg-surface-active"
          >
            {userBarPct > 0 && (
              <div
                style={{ width: `${userBarPct}%` }}
                className={cn(
                  "h-full transition-all",
                  isCritical
                    ? "bg-red-500"
                    : isWarning
                      ? "bg-amber-500"
                      : "bg-accent"
                )}
              />
            )}
            {vendorBarPct > 0 && (
              <div
                style={{ width: `${vendorBarPct}%` }}
                className="h-full bg-sky-500 transition-all"
              />
            )}
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2 text-[12px] text-muted">
            <div className="flex flex-wrap items-center gap-4 tabular-nums">
              <span className="inline-flex items-center gap-1.5">
                <span
                  aria-hidden="true"
                  className={cn(
                    "h-2 w-2 rounded-full",
                    isCritical
                      ? "bg-red-500"
                      : isWarning
                        ? "bg-amber-500"
                        : "bg-accent"
                  )}
                />
                {t("effectiveLoad.budget.userRoots", {
                  defaultValue: "Managed & User Roots",
                })}
                :{" "}
                <strong className="font-medium text-secondary">
                  ~{formatTokenCount(budget.user_roots_tokens)}
                </strong>
              </span>
              <span className="inline-flex items-center gap-1.5">
                <span
                  aria-hidden="true"
                  className="h-2 w-2 rounded-full bg-sky-500"
                />
                {t("effectiveLoad.budget.vendorTiers", {
                  defaultValue: "Vendor Tiers",
                })}
                :{" "}
                <strong className="font-medium text-secondary">
                  ~{formatTokenCount(budget.vendor_tiers_tokens)}
                </strong>
              </span>
            </div>
            {budget.note && (
              <p className="text-[12px] text-faint">{budget.note}</p>
            )}
          </div>
        </div>
      ) : (
        <div
          data-testid="budget-breakdown"
          className="space-y-2.5"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="text-[14px] font-semibold text-primary">
                {t("effectiveLoad.budget.estimatedCostTitle", {
                  defaultValue: "Estimated Listing Footprint",
                })}
              </h2>
              <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted">
                {t("effectiveLoad.budget.estFormat", {
                  format: formatLabel,
                  defaultValue: "Est. · {{format}}",
                })}
              </span>
            </div>
            {budget.note && (
              <span className="text-[12px] text-faint">{budget.note}</span>
            )}
          </div>

          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
            <div className="rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2">
              <div className="text-[11px] font-medium text-muted">
                {t("effectiveLoad.budget.userRoots", {
                  defaultValue: "Managed & User Roots",
                })}
              </div>
              <div className="mt-0.5 text-[14px] font-semibold text-primary tabular-nums">
                ~{formatTokenCount(budget.user_roots_tokens)}{" "}
                <span className="text-[12px] font-normal text-muted">
                  {t("effectiveLoad.budget.tokensUnit", {
                    defaultValue: "tok",
                  })}
                </span>
              </div>
            </div>
            <div className="rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2">
              <div className="text-[11px] font-medium text-muted">
                {t("effectiveLoad.budget.vendorTiers", {
                  defaultValue: "Vendor Tiers",
                })}
              </div>
              <div className="mt-0.5 text-[14px] font-semibold text-primary tabular-nums">
                ~{formatTokenCount(budget.vendor_tiers_tokens)}{" "}
                <span className="text-[12px] font-normal text-muted">
                  {t("effectiveLoad.budget.tokensUnit", {
                    defaultValue: "tok",
                  })}
                </span>
              </div>
            </div>
            <div className="rounded-lg border border-border-subtle bg-bg-secondary px-3 py-2">
              <div className="text-[11px] font-medium text-muted">
                {t("effectiveLoad.budget.totalEstTokens", {
                  defaultValue: "Total Est. Tokens",
                })}
              </div>
              <div className="mt-0.5 text-[14px] font-semibold text-primary tabular-nums">
                ~{formatTokenCount(budget.total_tokens)}{" "}
                <span className="text-[12px] font-normal text-muted">
                  {t("effectiveLoad.budget.tokensUnit", {
                    defaultValue: "tok",
                  })}
                </span>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Interactive Filter Pills + Search */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border-faint pt-3">
        <div
          role="group"
          aria-label={t("effectiveLoad.filters.groupLabel", {
            defaultValue: "Filter skill entries",
          })}
          className="flex flex-wrap items-center gap-1.5"
        >
          {FILTER_ORDER.map((filterKey) => {
            const count = getFilterCount(report, filterKey);
            const isActive = activeFilter === filterKey;
            return (
              <button
                key={filterKey}
                type="button"
                aria-pressed={isActive}
                data-testid={`filter-pill-${filterKey}`}
                onClick={() => onSelectFilter(filterKey)}
                className={cn(
                  "inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[12px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-accent",
                  getFilterAccentClass(filterKey, count, isActive)
                )}
              >
                <span>{getFilterLabel(t, filterKey)}</span>
                <span className="rounded-full bg-surface-active/60 px-1.5 text-[11px] tabular-nums">
                  {count}
                </span>
              </button>
            );
          })}
        </div>

        <div className="flex items-center gap-2.5">
          <span
            data-testid="filtered-entries-summary"
            className="text-[12px] text-faint tabular-nums"
          >
            {t("effectiveLoad.filters.showingCount", {
              shown: filteredCount,
              total: report.entries.length,
              defaultValue: "Showing {{shown}} of {{total}}",
            })}
          </span>
          <div className="relative w-[220px]">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-faint" />
            <input
              type="search"
              value={searchQuery}
              onChange={(e) => onSearchChange(e.target.value)}
              data-testid="effective-load-search"
              placeholder={t("effectiveLoad.filters.searchPlaceholder", {
                defaultValue: "Filter by name, root, owner, path...",
              })}
              aria-label={t("effectiveLoad.filters.searchPlaceholder", {
                defaultValue: "Filter by name, root, owner, path...",
              })}
              className="h-8 w-full rounded-lg border border-border-subtle bg-bg-secondary pl-8 pr-7 text-[12px] text-primary outline-none transition-colors placeholder:text-faint focus:border-accent"
            />
            {searchQuery && (
              <button
                type="button"
                onClick={() => onSearchChange("")}
                aria-label={t("effectiveLoad.filters.clearSearch", {
                  defaultValue: "Clear search",
                })}
                className="absolute right-1.5 top-1/2 -translate-y-1/2 rounded-md p-0.5 text-muted hover:text-primary"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}
