import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useNavigate } from "react-router-dom";
import {
  CheckCircle2,
  Inbox,
  Loader2,
  RefreshCw,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../utils";
import { IS_MACOS } from "../lib/platform";
import { getErrorMessage } from "../lib/error";
import { useOptionalApp } from "../context/AppContext";
import {
  adoptTargetEntry,
  listDeploymentTargets,
  listInboxItems,
  scanAllDeploymentTargets,
  scanDeploymentTarget,
  setInboxEntryDisposition,
  type DeploymentTargetRecord,
  type InboxItemDto,
  type InboxListDto,
  type UserDisposition,
} from "../lib/targetSyncApi";
import { InboxItemCard } from "./sync-inbox/InboxItemCard";
import { notifySyncInboxChanged, onOpenSyncInbox } from "./sync-inbox/inboxEvents";

type InboxFilterTab =
  | "all"
  | "agent_authored"
  | "vendor_bundled_edited"
  | "library_diverged";

export interface SyncInboxSheetProps {
  open: boolean;
  initialTargetId?: string | null;
  onClose: () => void;
  onChanged?: () => void;
}

export function SyncInboxSheet({
  open,
  initialTargetId = null,
  onClose,
  onChanged,
}: SyncInboxSheetProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const app = useOptionalApp();
  const navigate = useNavigate();

  const [selectedTargetId, setSelectedTargetId] = useState<string>(initialTargetId ?? "");
  const [activeTab, setActiveTab] = useState<InboxFilterTab>("all");
  const [includeBundled, setIncludeBundled] = useState(false);
  const [includeIgnored, setIncludeIgnored] = useState(false);

  const [inbox, setInbox] = useState<InboxListDto | null>(null);
  const [targets, setTargets] = useState<DeploymentTargetRecord[]>([]);
  const [loading, setLoading] = useState(false);
  const [scanning, setScanning] = useState(false);
  const [busyEntryId, setBusyEntryId] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);

  const requestSeqRef = useRef(0);
  const tRef = useRef(t);
  tRef.current = t;

  useEffect(() => {
    if (open) {
      setSelectedTargetId(initialTargetId ?? "");
      setActiveTab("all");
    }
  }, [open, initialTargetId]);

  const loadData = useCallback(async () => {
    if (!open) return;
    const seq = ++requestSeqRef.current;
    setLoading(true);
    try {
      const [nextInbox, nextTargets] = await Promise.all([
        listInboxItems({
          targetId: selectedTargetId || null,
          includeBundled,
          includeIgnored,
        }),
        listDeploymentTargets({ includeHidden: true }).catch(() => [] as DeploymentTargetRecord[]),
      ]);
      if (requestSeqRef.current !== seq) return;
      setInbox(nextInbox);
      setTargets(nextTargets);
      setLoadError(null);
    } catch (error) {
      if (requestSeqRef.current !== seq) return;
      setLoadError(getErrorMessage(error, tRef.current("common.error")));
    } finally {
      if (requestSeqRef.current === seq) {
        setLoading(false);
      }
    }
  }, [open, selectedTargetId, includeBundled, includeIgnored]);

  useEffect(() => {
    void loadData();
  }, [loadData]);

  useEffect(() => {
    if (!open) return;
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !scanning && !busyEntryId) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [open, scanning, busyEntryId, onClose]);

  const targetsById = useMemo(() => {
    const map = new Map<string, DeploymentTargetRecord>();
    for (const target of targets) {
      map.set(target.id, target);
    }
    return map;
  }, [targets]);

  const targetFilterOptions = useMemo(() => {
    const map = new Map<string, { id: string; label: string }>();
    for (const target of targets) {
      map.set(target.id, { id: target.id, label: target.display_name });
    }
    for (const summary of inbox?.targets ?? []) {
      if (!map.has(summary.target_id)) {
        map.set(summary.target_id, {
          id: summary.target_id,
          label: summary.display_name,
        });
      }
    }
    return Array.from(map.values()).sort((a, b) => a.label.localeCompare(b.label));
  }, [targets, inbox]);

  const tabCounts = useMemo(() => {
    const items = inbox?.items ?? [];
    const actionable = items.filter((item) => item.user_disposition === "inbox");
    return {
      all: actionable.filter(
        (item) =>
          item.ownership_class === "agent_authored" ||
          item.ownership_class === "vendor_bundled_edited" ||
          item.ownership_class === "library_diverged"
      ).length,
      agent_authored: actionable.filter((item) => item.ownership_class === "agent_authored").length,
      vendor_bundled_edited: actionable.filter(
        (item) => item.ownership_class === "vendor_bundled_edited"
      ).length,
      library_diverged: actionable.filter((item) => item.ownership_class === "library_diverged")
        .length,
    };
  }, [inbox]);

  const filteredItems = useMemo(() => {
    const items = inbox?.items ?? [];
    if (activeTab === "all") return items;
    return items.filter((item) => item.ownership_class === activeTab);
  }, [inbox, activeTab]);

  const handleScan = async () => {
    setScanning(true);
    try {
      if (selectedTargetId) {
        const summary = await scanDeploymentTarget(selectedTargetId);
        if (summary.skipped_offline) {
          toast.warning(
            t("syncInbox.scanSkippedOffline", {
              defaultValue: "Skipped offline target: {{name}}",
              name: summary.display_name,
            })
          );
        } else {
          toast.success(
            t("syncInbox.scanTargetDone", {
              defaultValue: "Scanned {{name}}",
              name: summary.display_name,
            })
          );
        }
      } else {
        const summaries = await scanAllDeploymentTargets({ includeHidden: false });
        const scannedCount = summaries.filter((s) => !s.skipped_offline).length;
        toast.success(
          t("syncInbox.scanAllDone", {
            defaultValue: "Scanned {{count}} target(s)",
            count: scannedCount,
          })
        );
      }
      await loadData();
      notifySyncInboxChanged();
      onChanged?.();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setScanning(false);
    }
  };

  const handleAdopt = async (
    item: InboxItemDto,
    options: { nameOverride?: string; preferLink: boolean }
  ) => {
    setBusyEntryId(item.id);
    try {
      const result = await adoptTargetEntry(item.id, {
        nameOverride: options.nameOverride ?? null,
        preferLink: options.preferLink,
        dryRun: false,
      });
      toast.success(
        t("syncInbox.adoptedToast", {
          defaultValue: "Adopted {{name}} ({{mode}})",
          name: result.skill_name,
          mode: result.binding_mode,
        })
      );
      await Promise.all([
        loadData(),
        app?.refreshManagedSkills?.() ?? Promise.resolve(),
      ]);
      notifySyncInboxChanged();
      onChanged?.();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setBusyEntryId(null);
    }
  };

  const handleSetDisposition = async (
    item: InboxItemDto,
    disposition: UserDisposition
  ) => {
    setBusyEntryId(item.id);
    try {
      await setInboxEntryDisposition(item.id, disposition);
      if (disposition === "external_owned") {
        toast.success(
          t("syncInbox.markedExternalToast", {
            defaultValue: "Marked as external-owned",
          })
        );
      } else if (disposition === "ignored") {
        toast.success(
          t("syncInbox.ignoredToast", {
            defaultValue: "Ignored inbox item",
          })
        );
      } else {
        toast.success(
          t("syncInbox.restoredToast", {
            defaultValue: "Restored to Sync Inbox",
          })
        );
      }
      await loadData();
      notifySyncInboxChanged();
      onChanged?.();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setBusyEntryId(null);
    }
  };

  const handleOpenMatchedSkill = (skillId: string) => {
    app?.openSkillDetailById?.(skillId);
    navigate("/my-skills");
    onClose();
  };

  if (!open) return null;

  const tabs: { id: InboxFilterTab; label: string; count: number }[] = [
    {
      id: "all",
      label: t("syncInbox.tabs.allActionable", { defaultValue: "All Actionable" }),
      count: tabCounts.all,
    },
    {
      id: "agent_authored",
      label: t("syncInbox.tabs.newSkills", { defaultValue: "New Skills" }),
      count: tabCounts.agent_authored,
    },
    {
      id: "vendor_bundled_edited",
      label: t("syncInbox.tabs.editedBundled", { defaultValue: "Edited Bundled" }),
      count: tabCounts.vendor_bundled_edited,
    },
    {
      id: "library_diverged",
      label: t("syncInbox.tabs.divergedCopies", { defaultValue: "Diverged Copies" }),
      count: tabCounts.library_diverged,
    },
  ];

  return createPortal(
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      className={cn(
        "fixed right-0 bottom-0 left-[220px] z-40 isolate",
        IS_MACOS ? "top-[28px]" : "top-0"
      )}
    >
      <div
        className={
          IS_MACOS
            ? "absolute inset-0 z-0 bg-black/65"
            : "absolute inset-0 z-0 bg-black/60 backdrop-blur-sm"
        }
        onClick={() => {
          if (!scanning && !busyEntryId) onClose();
        }}
      />

      <div className="absolute inset-0 z-10 flex min-h-0 flex-col overflow-hidden border-l border-border-subtle bg-bg-secondary">
        {/* Header */}
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border-subtle px-6 py-4">
          <div className="min-w-0 flex-1">
            <h2
              id={titleId}
              className="flex items-center gap-2 text-[17px] font-semibold tracking-tight text-primary"
            >
              <Inbox className="h-5 w-5 text-accent" />
              {t("syncInbox.title", { defaultValue: "Sync Inbox" })}
              {inbox && (
                <span className="app-badge tabular-nums">{tabCounts.all}</span>
              )}
            </h2>
            <p className="mt-1 text-[12px] text-muted">
              {t("syncInbox.subtitle", {
                defaultValue:
                  "Review new agent-authored skills, edited bundled skills, and diverged target copies.",
              })}
            </p>
          </div>

          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void handleScan()}
              disabled={scanning || loading}
              className="app-toolbar-button app-toolbar-button-secondary px-3"
            >
              {scanning ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <RefreshCw className="h-3.5 w-3.5" />
              )}
              {selectedTargetId
                ? t("syncInbox.actions.scanTarget", { defaultValue: "Scan Target" })
                : t("syncInbox.actions.scanAll", { defaultValue: "Scan All Targets" })}
            </button>

            <button
              type="button"
              onClick={onClose}
              disabled={scanning || !!busyEntryId}
              aria-label={t("common.close")}
              className="rounded-md p-1.5 text-muted transition-colors outline-none hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>

        {/* Filter bar */}
        <div className="flex flex-col gap-3 border-b border-border-subtle bg-surface px-6 py-3">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div role="tablist" className="app-segmented flex-wrap">
              {tabs.map((tab) => (
                <button
                  key={tab.id}
                  type="button"
                  role="tab"
                  aria-selected={activeTab === tab.id}
                  onClick={() => setActiveTab(tab.id)}
                  className={cn(
                    "app-segmented-button inline-flex items-center gap-1.5 py-1.5 text-[12px]",
                    activeTab === tab.id && "app-segmented-button-active"
                  )}
                >
                  <span>{tab.label}</span>
                  <span className="rounded-full bg-surface-hover px-1.5 py-0.5 text-[11px] tabular-nums text-muted">
                    {tab.count}
                  </span>
                </button>
              ))}
            </div>

            <div className="flex items-center gap-2">
              <label
                htmlFor="sync-inbox-target-filter"
                className="text-[12px] font-medium text-muted"
              >
                {t("syncInbox.targetFilterLabel", { defaultValue: "Target" })}
              </label>
              <select
                id="sync-inbox-target-filter"
                value={selectedTargetId}
                onChange={(e) => setSelectedTargetId(e.target.value)}
                className="app-input h-8 min-w-[180px] py-0 text-[12px]"
              >
                <option value="">
                  {t("syncInbox.allTargets", { defaultValue: "All targets" })}
                </option>
                {targetFilterOptions.map((option) => (
                  <option key={option.id} value={option.id}>
                    {option.label}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-4 text-[12px] text-secondary">
            <label className="inline-flex cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                checked={includeBundled}
                onChange={(e) => setIncludeBundled(e.target.checked)}
                className="h-3.5 w-3.5 accent-emerald-600"
              />
              <span>
                {t("syncInbox.toggles.includeBundled", {
                  defaultValue: "Show untouched stock bundled ({{count}})",
                  count: inbox?.vendor_bundled_count ?? 0,
                })}
              </span>
            </label>

            <label className="inline-flex cursor-pointer items-center gap-2">
              <input
                type="checkbox"
                checked={includeIgnored}
                onChange={(e) => setIncludeIgnored(e.target.checked)}
                className="h-3.5 w-3.5 accent-emerald-600"
              />
              <span>
                {t("syncInbox.toggles.includeIgnored", {
                  defaultValue: "Show ignored / external-owned ({{count}})",
                  count: (inbox?.ignored_count ?? 0) + (inbox?.external_owned_count ?? 0),
                })}
              </span>
            </label>
          </div>
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 overflow-y-auto px-6 py-4">
          {loadError && (
            <div className="mb-4 rounded-xl border border-red-500/40 bg-red-500/10 p-3 text-[13px] text-primary">
              {loadError}
            </div>
          )}

          {loading && !inbox ? (
            <div className="flex items-center justify-center gap-2 py-16 text-[13px] text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              {t("common.loading")}
            </div>
          ) : filteredItems.length === 0 ? (
            <div className="app-panel flex flex-col items-center justify-center py-14 text-center">
              <CheckCircle2 className="mb-3 h-8 w-8 text-emerald-600 dark:text-emerald-400" />
              <p className="text-[14px] font-semibold text-primary">
                {t("syncInbox.emptyTitle", { defaultValue: "Nothing waiting in this view" })}
              </p>
              <p className="mt-1 max-w-md text-[13px] text-muted">
                {t("syncInbox.emptyHint", {
                  defaultValue:
                    "Run a target scan to check for newly authored skills, edited bundled skills, or diverged copies.",
                })}
              </p>
            </div>
          ) : (
            <div className="space-y-3 pb-6">
              {filteredItems.map((item) => (
                <InboxItemCard
                  key={item.id}
                  item={item}
                  target={targetsById.get(item.target_id) ?? null}
                  busy={busyEntryId === item.id}
                  onAdopt={handleAdopt}
                  onSetDisposition={handleSetDisposition}
                  onOpenMatchedSkill={handleOpenMatchedSkill}
                />
              ))}
            </div>
          )}
        </div>
      </div>
    </div>,
    document.body
  );
}

/** Global host mounted once in App.tsx so Sidebar, WorkspaceView, ProjectDetail,
 *  and Health can all open SyncInboxSheet (optionally pre-filtered by target). */
export function SyncInboxHost() {
  const [open, setOpen] = useState(false);
  const [targetId, setTargetId] = useState<string | null>(null);

  useEffect(() => {
    return onOpenSyncInbox((detail) => {
      setTargetId(detail.targetId ?? null);
      setOpen(true);
    });
  }, []);

  return (
    <SyncInboxSheet
      open={open}
      initialTargetId={targetId}
      onClose={() => setOpen(false)}
    />
  );
}
