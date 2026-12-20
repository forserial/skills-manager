import { useState } from "react";
import { AlertTriangle, ChevronDown, ChevronRight, Layers } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn, compactHomePath } from "../../utils";
import type { EvaluatedSurfaceRootDto } from "../../lib/effectiveLoadApi";
import { formatTokenCount, getRootKindMeta } from "./labels";

interface EffectiveLoadPrecedenceStackProps {
  roots: EvaluatedSurfaceRootDto[];
  defaultExpanded?: boolean;
}

export function EffectiveLoadPrecedenceStack({
  roots,
  defaultExpanded = true,
}: EffectiveLoadPrecedenceStackProps) {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(defaultExpanded);

  const availableCount = roots.filter((r) => r.available).length;

  return (
    <section className="app-panel overflow-hidden">
      <button
        type="button"
        aria-expanded={expanded}
        data-testid="precedence-stack-toggle"
        onClick={() => setExpanded((prev) => !prev)}
        className="flex w-full items-center justify-between gap-3 px-4 py-3 text-left transition-colors hover:bg-surface-hover outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-accent"
      >
        <div className="flex items-center gap-2">
          {expanded ? (
            <ChevronDown className="h-4 w-4 text-muted" />
          ) : (
            <ChevronRight className="h-4 w-4 text-muted" />
          )}
          <Layers className="h-4 w-4 text-accent" />
          <h2 className="text-[14px] font-semibold text-primary">
            {t("effectiveLoad.precedence.title", {
              defaultValue: "Read-Set Precedence Stack",
            })}
          </h2>
          <span className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted tabular-nums">
            {t("effectiveLoad.precedence.rootCount", {
              available: availableCount,
              total: roots.length,
              defaultValue: "{{available}} / {{total}} roots active",
            })}
          </span>
        </div>
        <span className="text-[12px] text-faint">
          {t("effectiveLoad.precedence.orderHint", {
            defaultValue: "Highest precedence (1) to lowest",
          })}
        </span>
      </button>

      {expanded && (
        <div
          data-testid="precedence-stack-list"
          className="border-t border-border-faint px-4 py-3"
        >
          {roots.length === 0 ? (
            <p className="text-[13px] text-muted">
              {t("effectiveLoad.precedence.empty", {
                defaultValue: "No read roots configured for this surface.",
              })}
            </p>
          ) : (
            <ol className="space-y-2">
              {roots.map((root) => {
                const kindMeta = getRootKindMeta(t, root.kind);
                return (
                  <li
                    key={`${root.rank}-${root.label}-${root.path ?? "none"}`}
                    data-testid={`precedence-root-${root.rank}`}
                    className={cn(
                      "flex flex-wrap items-center justify-between gap-3 rounded-lg border px-3 py-2",
                      root.skip_reason
                        ? "border-amber-500/30 bg-amber-500/10"
                        : !root.available
                          ? "border-border-subtle bg-bg-secondary opacity-70"
                          : "border-border-subtle bg-bg-secondary"
                    )}
                  >
                    <div className="flex min-w-0 flex-1 items-center gap-2.5">
                      <span className="flex h-5 w-5 shrink-0 items-center justify-center rounded-full border border-border bg-surface text-[11px] font-semibold text-secondary tabular-nums">
                        {root.rank}
                      </span>
                      <div className="min-w-0 flex-1">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="text-[13px] font-medium text-primary">
                            {root.label}
                          </span>
                          <span
                            className={cn(
                              "inline-flex items-center rounded-full border px-2 py-0.5 text-[11px] font-medium",
                              kindMeta.className
                            )}
                          >
                            {kindMeta.label}
                          </span>
                          {root.skip_reason && (
                            <span className="inline-flex items-center gap-1 rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                              <AlertTriangle className="h-3 w-3" />
                              {root.skip_reason.kind}
                            </span>
                          )}
                          {!root.available && !root.skip_reason && (
                            <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-faint">
                              {t("effectiveLoad.precedence.notPresent", {
                                defaultValue: "Not present",
                              })}
                            </span>
                          )}
                        </div>
                        {root.path && (
                          <p
                            className="mt-0.5 truncate font-mono text-[11px] text-muted"
                            title={root.path}
                          >
                            {compactHomePath(root.path)}
                          </p>
                        )}
                        {root.skip_reason && (
                          <p className="mt-0.5 text-[12px] text-amber-700 dark:text-amber-300">
                            {root.skip_reason.message}
                          </p>
                        )}
                      </div>
                    </div>

                    <div className="flex flex-wrap items-center gap-2 text-[12px] tabular-nums">
                      <span className="rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
                        {t("effectiveLoad.precedence.activeStat", {
                          count: root.active_count,
                          defaultValue: "{{count}} active",
                        })}
                      </span>
                      {root.shadowed_count > 0 && (
                        <span className="rounded-full border border-amber-500/30 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300">
                          {t("effectiveLoad.precedence.shadowedStat", {
                            count: root.shadowed_count,
                            defaultValue: "{{count}} shadowed",
                          })}
                        </span>
                      )}
                      {root.duplicate_count > 0 && (
                        <span className="rounded-full border border-orange-500/30 bg-orange-500/10 px-2 py-0.5 text-[11px] font-medium text-orange-700 dark:text-orange-300">
                          {t("effectiveLoad.precedence.duplicateStat", {
                            count: root.duplicate_count,
                            defaultValue: "{{count}} duplicate",
                          })}
                        </span>
                      )}
                      {root.hidden_dmi_count > 0 && (
                        <span className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-muted">
                          {t("effectiveLoad.precedence.hiddenDmiStat", {
                            count: root.hidden_dmi_count,
                            defaultValue: "{{count}} hidden",
                          })}
                        </span>
                      )}
                      {root.broken_count > 0 && (
                        <span className="rounded-full border border-red-500/30 bg-red-500/10 px-2 py-0.5 text-[11px] font-medium text-red-700 dark:text-red-300">
                          {t("effectiveLoad.precedence.brokenStat", {
                            count: root.broken_count,
                            defaultValue: "{{count}} broken",
                          })}
                        </span>
                      )}
                      <span className="min-w-[64px] text-right font-mono text-[11px] text-muted">
                        ~{formatTokenCount(root.estimated_tokens)}{" "}
                        {t("effectiveLoad.budget.tokensUnit", {
                          defaultValue: "tok",
                        })}
                      </span>
                    </div>
                  </li>
                );
              })}
            </ol>
          )}
        </div>
      )}
    </section>
  );
}
