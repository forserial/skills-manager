import { AlertTriangle, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { IdentityCollisionWarningDto } from "../../lib/targetSyncApi";

interface IdentityCollisionBannerProps {
  warnings: IdentityCollisionWarningDto[];
  targetLabel?: string;
  /** Present in pre-deploy preview mode so the user can proceed despite non-blocking collisions. */
  onProceedAnyway?: () => void;
  onDismiss: () => void;
  busy?: boolean;
}

/** Non-blocking frontmatter `name:` collision banner (B-11) shown before or
 *  immediately after deploying a skill to a shared or instance target. */
export function IdentityCollisionBanner({
  warnings,
  targetLabel,
  onProceedAnyway,
  onDismiss,
  busy = false,
}: IdentityCollisionBannerProps) {
  const { t } = useTranslation();

  if (warnings.length === 0) return null;

  return (
    <div
      role="alert"
      data-testid="identity-collision-banner"
      className="rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2.5 text-[12px]"
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 items-start gap-2">
          <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
          <div className="min-w-0">
            <p className="font-semibold text-primary">
              {targetLabel
                ? t("deployments.picker.collisionHeadingWithTarget", {
                    defaultValue: "Frontmatter name collision on {{target}} ({{count}})",
                    target: targetLabel,
                    count: warnings.length,
                  })
                : t("deployments.picker.collisionHeading", {
                    defaultValue: "Frontmatter name collision warning ({{count}})",
                    count: warnings.length,
                  })}
            </p>
            <ul className="mt-1 space-y-1 text-secondary">
              {warnings.map((warning, idx) => (
                <li
                  key={`${warning.target_id}:${warning.colliding_relative_path}:${idx}`}
                  className="break-words"
                >
                  <span className="font-mono font-medium text-primary">
                    {warning.frontmatter_name}
                  </span>
                  {" · "}
                  <span>{warning.message}</span>
                  {warning.colliding_relative_path && (
                    <span
                      className="ml-1.5 rounded-full bg-surface px-1.5 py-0.5 font-mono text-[11px] text-muted"
                      title={warning.colliding_path}
                    >
                      {warning.colliding_relative_path}
                    </span>
                  )}
                </li>
              ))}
            </ul>
          </div>
        </div>

        <button
          type="button"
          onClick={onDismiss}
          disabled={busy}
          aria-label={t("common.close")}
          className="rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
        >
          <X className="h-3.5 w-3.5" />
        </button>
      </div>

      {onProceedAnyway && (
        <div className="mt-2.5 flex flex-wrap items-center gap-2 pl-5">
          <button
            type="button"
            disabled={busy}
            onClick={onProceedAnyway}
            className="inline-flex items-center gap-1.5 rounded-lg border border-amber-500/40 bg-amber-500/15 px-2.5 py-1 text-[12px] font-medium text-amber-700 transition-colors hover:bg-amber-500/25 disabled:opacity-50 dark:text-amber-300"
          >
            {t("deployments.picker.deployAnyway", { defaultValue: "Deploy Anyway" })}
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={onDismiss}
            className="rounded-lg border border-border-subtle bg-surface px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            {t("common.cancel")}
          </button>
        </div>
      )}
    </div>
  );
}
