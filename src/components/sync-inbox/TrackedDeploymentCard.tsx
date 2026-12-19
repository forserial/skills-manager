import {
  Download,
  FileDiff,
  FolderGit2,
  GitMerge,
  Loader2,
  Upload,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { DeploymentSyncStatus } from "../../lib/targetSyncApi";
import { getExactSyncBadgeMeta } from "../../views/project-detail/projectSyncHelpers";

interface TrackedDeploymentCardProps {
  deployment: DeploymentSyncStatus;
  busy: boolean;
  onViewDiff: (deployment: DeploymentSyncStatus) => void;
  onPull: (deployment: DeploymentSyncStatus) => Promise<void>;
  onPush: (deployment: DeploymentSyncStatus) => Promise<void>;
  onMerge: (deployment: DeploymentSyncStatus) => Promise<void>;
  onRequestForce: (
    deployment: DeploymentSyncStatus,
    direction: "pull" | "push"
  ) => void;
}

export function TrackedDeploymentCard({
  deployment,
  busy,
  onViewDiff,
  onPull,
  onPush,
  onMerge,
  onRequestForce,
}: TrackedDeploymentCardProps) {
  const { t } = useTranslation();
  const badge = getExactSyncBadgeMeta(t, deployment.state);
  const changedFiles = deployment.differing_files;

  return (
    <article
      data-tracked-deployment={deployment.deployment_id}
      className="app-panel flex flex-col gap-3 p-4"
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="truncate text-[14px] font-semibold text-primary">
              {deployment.skill_name}
            </h3>
            <span
              className={cn(
                "inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
                badge.className
              )}
            >
              {badge.label}
            </span>
            <span className="inline-flex items-center rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 text-[11px] text-muted">
              {t("syncInbox.trackedCopyBadge", { defaultValue: "Tracked Copy" })}
            </span>
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-[12px] text-muted">
            <span className="inline-flex items-center gap-1 font-medium text-secondary">
              <FolderGit2 className="h-3.5 w-3.5 text-muted" />
              {deployment.target_display_name}
            </span>
            <span aria-hidden="true">·</span>
            <span className="font-mono text-tertiary" title={deployment.target_path}>
              {deployment.relative_path}
            </span>
          </div>
        </div>
      </div>

      {changedFiles.length > 0 && (
        <p className="text-[12px] text-muted">
          {t("syncInbox.differingFilesSummary", {
            defaultValue: "Changed files ({{count}}): {{files}}",
            count: changedFiles.length,
            files: changedFiles.slice(0, 4).join(", ") + (changedFiles.length > 4 ? ", ..." : ""),
          })}
        </p>
      )}

      <div className="flex flex-wrap items-center gap-2 pt-1">
        <button
          type="button"
          disabled={busy}
          onClick={() => onViewDiff(deployment)}
          className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
        >
          <FileDiff className="h-3.5 w-3.5" />
          {t("syncInbox.actions.viewDiff", { defaultValue: "View Diff" })}
        </button>

        {deployment.state === "target_edited" && (
          <button
            type="button"
            disabled={busy}
            onClick={() => void onPull(deployment)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
          >
            {busy ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Upload className="h-3.5 w-3.5" />
            )}
            {t("project.exactSync.pullToLibrary", { defaultValue: "Pull to Library" })}
          </button>
        )}

        {deployment.state === "library_ahead" && (
          <button
            type="button"
            disabled={busy}
            onClick={() => void onPush(deployment)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
          >
            {busy ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            {t("syncInbox.actions.pushToTarget", { defaultValue: "Push to Target" })}
          </button>
        )}

        {deployment.state === "diverged" && (
          <button
            type="button"
            disabled={busy}
            onClick={() => void onMerge(deployment)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-accent-border bg-accent-dark px-3 py-1.5 text-[12px] font-medium text-white transition-colors hover:bg-accent disabled:opacity-50"
          >
            {busy ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <GitMerge className="h-3.5 w-3.5" />
            )}
            {t("project.exactSync.threeWayMerge", { defaultValue: "3-Way Merge" })}
          </button>
        )}

        {deployment.state === "diverged_no_base" && (
          <>
            <button
              type="button"
              disabled={busy}
              onClick={() => onRequestForce(deployment, "pull")}
              className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
            >
              <Upload className="h-3.5 w-3.5" />
              {t("project.exactSync.forcePull", { defaultValue: "Pull Target -> Library" })}
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => onRequestForce(deployment, "push")}
              className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle bg-surface px-2.5 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
            >
              <Download className="h-3.5 w-3.5" />
              {t("syncInbox.actions.forcePushTarget", {
                defaultValue: "Push Library -> Target",
              })}
            </button>
          </>
        )}
      </div>
    </article>
  );
}
