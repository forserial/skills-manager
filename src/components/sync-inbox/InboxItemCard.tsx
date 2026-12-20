import { useState } from "react";
import {
  Copy,
  Download,
  ExternalLink,
  EyeOff,
  FileDiff,
  FolderGit2,
  GitFork,
  History,
  Link2,
  Link2Off,
  Loader2,
  RotateCcw,
  ShieldAlert,
  Sparkles,
  Trash2,
  Upload,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn, compactHomePath } from "../../utils";
import {
  canLinkInboxEntry,
  formatOwnerHintLabel,
  type DeploymentTargetRecord,
  type InboxItemDto,
  type OwnershipClass,
  type UserDisposition,
} from "../../lib/targetSyncApi";

interface InboxItemCardProps {
  item: InboxItemDto;
  target?: DeploymentTargetRecord | null;
  busy: boolean;
  onAdopt: (
    item: InboxItemDto,
    options: { nameOverride?: string; preferLink: boolean }
  ) => Promise<void>;
  onSetDisposition: (
    item: InboxItemDto,
    disposition: UserDisposition
  ) => Promise<void>;
  onRemoveBrokenLink?: (item: InboxItemDto) => Promise<void>;
  onOpenMatchedSkill?: (skillId: string) => void;
  onViewDiff?: (item: InboxItemDto) => void;
  onReconcileDiverged?: (item: InboxItemDto, direction: "pull" | "push") => void;
}

function leafName(relativePath: string): string {
  const parts = relativePath.split("/").filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : relativePath;
}

function formatProvenanceDate(raw?: string | null): string {
  if (!raw) return "";
  const parsed = new Date(raw);
  if (Number.isNaN(parsed.getTime())) return raw;
  return parsed.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    year: "numeric",
  });
}

function ownershipBadgeMeta(
  ownershipClass: OwnershipClass,
  t: (key: string, opts?: Record<string, unknown>) => string
): { label: string; className: string } {
  switch (ownershipClass) {
    case "agent_authored":
      return {
        label: t("syncInbox.badge.agentAuthored", { defaultValue: "New Skill" }),
        className:
          "border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
      };
    case "vendor_bundled_edited":
      return {
        label: t("syncInbox.badge.editedBundled", { defaultValue: "Edited Bundled" }),
        className:
          "border border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "library_diverged":
      return {
        label: t("syncInbox.badge.libraryDiverged", { defaultValue: "Diverged Copy" }),
        className:
          "border border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "vendor_bundled":
      return {
        label: t("syncInbox.badge.vendorBundled", { defaultValue: "Stock Bundled" }),
        className: "border border-border-subtle bg-bg-secondary text-muted",
      };
    case "third_party":
      return {
        label: t("syncInbox.badge.thirdParty", { defaultValue: "Third-Party" }),
        className: "border border-border-subtle bg-bg-secondary text-muted",
      };
    case "broken_link":
      return {
        label: t("syncInbox.badge.brokenLink", { defaultValue: "Broken Link" }),
        className:
          "border border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
      };
    default:
      return {
        label: ownershipClass,
        className: "border border-border-subtle bg-bg-secondary text-muted",
      };
  }
}

export function InboxItemCard({
  item,
  target,
  busy,
  onAdopt,
  onSetDisposition,
  onRemoveBrokenLink,
  onOpenMatchedSkill,
  onViewDiff,
  onReconcileDiverged,
}: InboxItemCardProps) {
  const { t } = useTranslation();
  const [slugInput, setSlugInput] = useState("");
  const [showSlugInput, setShowSlugInput] = useState(false);

  const displayName = item.frontmatter_name?.trim() || leafName(item.relative_path);
  const badge = ownershipBadgeMeta(item.ownership_class, t);
  const ownerHintLabel = formatOwnerHintLabel(item.owner_hint, t);
  const showOwnerHintBadge =
    Boolean(ownerHintLabel) &&
    !(item.ownership_class === "broken_link" && item.owner_hint === "broken_link");
  const isDismissed = item.user_disposition !== "inbox";
  const isBrokenLink = item.ownership_class === "broken_link";
  const canRemoveBrokenLink = item.can_remove_broken_link !== false;
  const brokenLinkBlockedReason =
    item.broken_link_blocked_reason?.trim() ||
    t("syncInbox.brokenLinkProtectedFallback", {
      defaultValue: "Protected broken link cannot be removed automatically.",
    });
  const brokenBlockedDescId = `inbox-broken-blocked-${item.id}`;
  const isEditedBundled = item.ownership_class === "vendor_bundled_edited";
  const isUntouchedBundled = item.ownership_class === "vendor_bundled";
  const isDiverged = item.ownership_class === "library_diverged";
  const canLink = canLinkInboxEntry(item, target);
  const preferCopyPrimary =
    item.default_binding_mode === "copy" ||
    (item.default_binding_mode === undefined && target?.sync_mode_override === "copy");
  const canCompareWithLibrary = Boolean(
    onViewDiff && item.matched_skill_id && (isDiverged || isEditedBundled)
  );

  const trimmedSlug = slugInput.trim() || undefined;
  const externalOwnedLabel =
    item.agent_key === "hermes" || isEditedBundled
      ? t("syncInbox.actions.markHermesOwned", { defaultValue: "Mark Hermes-Owned" })
      : t("syncInbox.actions.markExternalOwned", { defaultValue: "Mark External-Owned" });

  return (
    <article
      data-inbox-item={item.id}
      className="app-panel flex flex-col gap-3 p-4"
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="truncate text-[14px] font-semibold text-primary">
              {displayName}
            </h3>
            <span
              className={cn(
                "inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
                badge.className
              )}
            >
              {badge.label}
            </span>
            {showOwnerHintBadge && (
              <span
                data-testid="inbox-owner-hint-badge"
                data-owner-hint={item.owner_hint ?? undefined}
                className="inline-flex items-center rounded-full border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-700 dark:text-sky-300"
              >
                {ownerHintLabel}
              </span>
            )}
            {isDismissed && (
              <span className="inline-flex items-center rounded-full border border-border-subtle bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-muted">
                {item.user_disposition === "external_owned"
                  ? t("syncInbox.disposition.externalOwned", { defaultValue: "External-Owned" })
                  : t("syncInbox.disposition.ignored", { defaultValue: "Ignored" })}
              </span>
            )}
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-[12px] text-muted">
            <span className="inline-flex items-center gap-1 font-medium text-secondary">
              <FolderGit2 className="h-3.5 w-3.5 text-muted" />
              {item.target_display_name}
            </span>
            <span aria-hidden="true">·</span>
            <span className="font-mono text-tertiary" title={item.found_path}>
              {item.relative_path}
            </span>
          </div>

          {item.link_target && (
            <div
              data-testid="inbox-link-target"
              className="mt-1 flex min-w-0 items-center gap-1.5 text-[11px] text-muted"
            >
              {isBrokenLink ? (
                <Link2Off className="h-3 w-3 shrink-0 text-red-500" />
              ) : (
                <Link2 className="h-3 w-3 shrink-0 text-faint" />
              )}
              <span
                className={cn(
                  "truncate font-mono",
                  isBrokenLink ? "text-red-600 dark:text-red-400" : "text-secondary"
                )}
                title={item.link_target}
              >
                → {compactHomePath(item.link_target)}
              </span>
            </div>
          )}
        </div>
      </div>

      {item.hindsight_diverged && (
        <div
          data-testid="inbox-hindsight-diverged"
          className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[12px] text-secondary"
        >
          {t("syncInbox.hindsightDivergedHint", {
            defaultValue:
              "This Hindsight skill copy differs from ~/.agents/skills.",
          })}
        </div>
      )}

      {isBrokenLink && (
        <div
          className={cn(
            "flex items-start gap-2 rounded-lg border px-3 py-2 text-[12px] leading-5 text-secondary",
            canRemoveBrokenLink
              ? "border-red-500/30 bg-red-500/10"
              : "border-amber-500/35 bg-amber-500/10"
          )}
        >
          <Link2Off
            className={cn(
              "mt-0.5 h-3.5 w-3.5 shrink-0",
              canRemoveBrokenLink ? "text-red-500" : "text-amber-600 dark:text-amber-400"
            )}
          />
          {canRemoveBrokenLink ? (
            <p>
              {t("syncInbox.brokenLinkHint", {
                defaultValue:
                  "This symlink or junction points to a missing destination and cannot be adopted. Remove the dangling link to clean up the target folder.",
              })}
            </p>
          ) : (
            <p
              id={brokenBlockedDescId}
              data-testid="inbox-broken-link-blocked-reason"
              className="text-amber-700 dark:text-amber-300"
            >
              {brokenLinkBlockedReason}
            </p>
          )}
        </div>
      )}

      {item.provenance && (
        <div className="flex items-center gap-1.5 text-[12px] text-muted">
          <History className="h-3.5 w-3.5 shrink-0 text-faint" />
          <span>
            {t("syncInbox.provenance", {
              defaultValue: "Last {{action}} by {{source}}{{date}}",
              action: item.provenance.last_action,
              source: item.provenance.source,
              date: item.provenance.recorded_at
                ? ` · ${formatProvenanceDate(item.provenance.recorded_at)}`
                : "",
            })}
          </span>
        </div>
      )}

      {isEditedBundled && (
        <div className="flex items-start gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[12px] leading-5 text-secondary">
          <ShieldAlert className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
          <p>
            {t("syncInbox.editedBundledHint", {
              defaultValue:
                "Hermes modified this built-in bundled skill in place. Adopting creates a copy-tracked fork in your library without replacing the bundled directory with a symlink.",
            })}
          </p>
        </div>
      )}

      {isUntouchedBundled && (
        <p className="text-[12px] text-muted">
          {t("syncInbox.untouchedBundledHint", {
            defaultValue:
              "Matches Hermes's stock .bundled_manifest hash. Hidden from the default inbox unless you choose to fork it.",
          })}
        </p>
      )}

      {isDiverged && item.matched_skill_name && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-violet-500/30 bg-violet-500/10 px-3 py-2 text-[12px] text-secondary">
          <span className="inline-flex items-center gap-1.5">
            <GitFork className="h-3.5 w-3.5 shrink-0 text-violet-600 dark:text-violet-400" />
            {t("syncInbox.matchedLibrarySkill", {
              defaultValue: "Diverged from library skill: {{name}}",
              name: item.matched_skill_name,
            })}
          </span>
          <div className="flex flex-wrap items-center gap-1.5">
            {canCompareWithLibrary && (
              <button
                type="button"
                disabled={busy}
                onClick={() => onViewDiff?.(item)}
                className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[12px] font-medium text-violet-700 transition-colors hover:bg-violet-500/15 disabled:opacity-50 dark:text-violet-300"
              >
                <FileDiff className="h-3 w-3" />
                {t("syncInbox.actions.viewDiff", { defaultValue: "View Diff" })}
              </button>
            )}
            {item.matched_skill_id && onOpenMatchedSkill && (
              <button
                type="button"
                onClick={() => onOpenMatchedSkill(item.matched_skill_id!)}
                className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[12px] font-medium text-violet-700 transition-colors hover:bg-violet-500/15 dark:text-violet-300"
              >
                <ExternalLink className="h-3 w-3" />
                {t("syncInbox.actions.openLibrarySkill", { defaultValue: "Open in Library" })}
              </button>
            )}
          </div>
        </div>
      )}

      {!isDismissed && isBrokenLink && (
        <div className="flex flex-wrap items-center gap-2 pt-1">
          {onRemoveBrokenLink && (
            <button
              type="button"
              data-testid={`remove-broken-link-${item.id}`}
              disabled={busy || !canRemoveBrokenLink}
              aria-describedby={!canRemoveBrokenLink ? brokenBlockedDescId : undefined}
              title={!canRemoveBrokenLink ? brokenLinkBlockedReason : undefined}
              onClick={() => {
                if (!canRemoveBrokenLink) return;
                void onRemoveBrokenLink(item);
              }}
              className="inline-flex items-center gap-1.5 rounded-lg border border-red-500/35 bg-red-500/10 px-3 py-1.5 text-[12px] font-medium text-red-700 transition-colors hover:bg-red-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:text-red-300"
            >
              {busy ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Trash2 className="h-3.5 w-3.5" />
              )}
              {t("syncInbox.actions.removeBrokenLink", {
                defaultValue: "Remove Broken Link",
              })}
            </button>
          )}
          <button
            type="button"
            disabled={busy}
            onClick={() => void onSetDisposition(item, "ignored")}
            className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1.5 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
          >
            <EyeOff className="h-3.5 w-3.5" />
            {t("syncInbox.actions.ignore", { defaultValue: "Ignore" })}
          </button>
        </div>
      )}

      {!isDismissed && !isBrokenLink && (
        <div className="flex flex-col gap-2.5 pt-1">
          {showSlugInput && (
            <div className="flex flex-wrap items-center gap-2">
              <label
                htmlFor={`inbox-slug-${item.id}`}
                className="text-[12px] font-medium text-muted"
              >
                {t("syncInbox.customSlugLabel", { defaultValue: "Library slug" })}
              </label>
              <input
                id={`inbox-slug-${item.id}`}
                type="text"
                value={slugInput}
                onChange={(e) => setSlugInput(e.target.value)}
                placeholder={leafName(item.relative_path)}
                disabled={busy}
                className="app-input h-8 max-w-[260px] flex-1 font-mono text-[12px]"
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
              />
            </div>
          )}

          <div className="flex flex-wrap items-center gap-2">
            {isEditedBundled || isUntouchedBundled ? (
              <>
                {canCompareWithLibrary && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => onViewDiff?.(item)}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    <FileDiff className="h-3.5 w-3.5" />
                    {t("syncInbox.actions.viewDiff", { defaultValue: "View Diff" })}
                  </button>
                )}
                <button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    void onAdopt(item, { nameOverride: trimmedSlug, preferLink: false })
                  }
                  className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                >
                  {busy ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {t("syncInbox.actions.adoptCopyTracked", {
                    defaultValue: "Adopt into Library (Copy-Tracked)",
                  })}
                </button>
              </>
            ) : isDiverged ? (
              <>
                {item.matched_skill_id && onReconcileDiverged && (
                  <>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => onReconcileDiverged(item, "pull")}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                    >
                      {busy ? (
                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                      ) : (
                        <Upload className="h-3.5 w-3.5" />
                      )}
                      {t("syncInbox.actions.pullIntoLibrarySkill", {
                        defaultValue: "Pull into Library Skill",
                      })}
                    </button>
                    <button
                      type="button"
                      disabled={busy}
                      onClick={() => onReconcileDiverged(item, "push")}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                    >
                      <Download className="h-3.5 w-3.5" />
                      {t("syncInbox.actions.pushLibraryToTarget", {
                        defaultValue: "Push Library to Target",
                      })}
                    </button>
                  </>
                )}
                <button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    void onAdopt(item, { nameOverride: trimmedSlug, preferLink: false })
                  }
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-[12px] font-medium transition-colors disabled:opacity-50",
                    item.matched_skill_id && onReconcileDiverged
                      ? "border border-border-subtle bg-surface text-secondary hover:bg-surface-hover"
                      : "border border-accent-border bg-accent-dark text-white hover:bg-accent"
                  )}
                >
                  {busy ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {t("syncInbox.actions.adoptAsCopy", {
                    defaultValue: "Adopt as Separate Copy",
                  })}
                </button>
              </>
            ) : preferCopyPrimary ? (
              <>
                <button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    void onAdopt(item, { nameOverride: trimmedSlug, preferLink: false })
                  }
                  className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                >
                  {busy ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {t("syncInbox.actions.adoptKeepCopy", {
                    defaultValue: "Adopt (Keep Copy)",
                  })}
                </button>

                {canLink && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() =>
                      void onAdopt(item, { nameOverride: trimmedSlug, preferLink: true })
                    }
                    className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-3 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                  >
                    {busy ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Link2 className="h-3.5 w-3.5" />
                    )}
                    {t("syncInbox.actions.adoptAndLink", { defaultValue: "Adopt & Link" })}
                  </button>
                )}
              </>
            ) : (
              <>
                {canLink && (
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() =>
                      void onAdopt(item, { nameOverride: trimmedSlug, preferLink: true })
                    }
                    className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
                  >
                    {busy ? (
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    ) : (
                      <Link2 className="h-3.5 w-3.5" />
                    )}
                    {t("syncInbox.actions.adoptAndLink", { defaultValue: "Adopt & Link" })}
                  </button>
                )}

                <button
                  type="button"
                  disabled={busy}
                  onClick={() =>
                    void onAdopt(item, { nameOverride: trimmedSlug, preferLink: false })
                  }
                  className={cn(
                    "inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-[12px] font-medium transition-colors disabled:opacity-50",
                    canLink
                      ? "border border-border-subtle bg-surface text-secondary hover:bg-surface-hover"
                      : "border border-accent-border bg-accent-dark text-white hover:bg-accent"
                  )}
                >
                  {busy ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Copy className="h-3.5 w-3.5" />
                  )}
                  {t("syncInbox.actions.adoptKeepCopy", {
                    defaultValue: "Adopt (Keep Copy)",
                  })}
                </button>
              </>
            )}

            <button
              type="button"
              disabled={busy}
              onClick={() => setShowSlugInput((v) => !v)}
              className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              <Sparkles className="h-3.5 w-3.5" />
              {t("syncInbox.actions.customSlug", { defaultValue: "Custom Slug" })}
            </button>

            <button
              type="button"
              disabled={busy}
              onClick={() => void onSetDisposition(item, "external_owned")}
              className="inline-flex items-center gap-1 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
            >
              {externalOwnedLabel}
            </button>

            <button
              type="button"
              disabled={busy}
              onClick={() => void onSetDisposition(item, "ignored")}
              className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1.5 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              <EyeOff className="h-3.5 w-3.5" />
              {t("syncInbox.actions.ignore", { defaultValue: "Ignore" })}
            </button>
          </div>
        </div>
      )}

      {isDismissed && (
        <div className="flex flex-wrap items-center gap-2 pt-1">
          <button
            type="button"
            disabled={busy}
            onClick={() => void onSetDisposition(item, "inbox")}
            className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-3 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            {busy ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <RotateCcw className="h-3.5 w-3.5" />
            )}
            {t("syncInbox.actions.restoreToInbox", { defaultValue: "Restore to Inbox" })}
          </button>
        </div>
      )}
    </article>
  );
}
