import { useState } from "react";
import { RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { getErrorMessage } from "../lib/error";
import {
  checkSkillUpdate,
  keepSkillAsLocal,
  type ManagedSkill,
  type SourceSuggestion,
} from "../lib/tauri";

const badgeClass =
  "inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium";

/** `value` as one word in both PowerShell and POSIX shells, or null when no
 *  quoting reads the same in both. Bare when it holds only characters neither
 *  treats specially; else double-quoted, which both read literally without
 *  " $ ` \ or a typographic double quote; else single-quoted, which both
 *  read literally without a straight or typographic single quote. */
function shellWord(value: string): string | null {
  if (/^[\w./][\w./:@-]*$/.test(value)) return value;
  if (!/["$`\\\u201c\u201d\u201e]/.test(value)) return `"${value}"`;
  if (!/['\u2018\u2019\u201a\u201b]/.test(value)) return `'${value}'`;
  return null;
}

/** The CLI command that points `skill` at `suggestion`, naming the skill by
 *  id since names can repeat, or null when a value cannot be written in both
 *  shells. */
function setSourceCommand(skill: ManagedSkill, suggestion: SourceSuggestion) {
  const words = [shellWord(skill.id), "--git-url", shellWord(suggestion.git_url)];
  if (suggestion.subpath) words.push("--subpath", shellWord(suggestion.subpath));
  if (suggestion.branch) words.push("--branch", shellWord(suggestion.branch));
  if (words.includes(null)) return null;
  return ["skills-manager-cli skills set-source", ...words].join(" ");
}

/** A suggestion as plain values, where no command can be written for it. */
function suggestionValues(suggestion: SourceSuggestion) {
  return [suggestion.git_url, suggestion.subpath, suggestion.branch].filter(Boolean).join(" ");
}

function isFailedUpdateError(skill: ManagedSkill, errorText: string): boolean {
  if (skill.update_status === "update_available") return true;
  return /\b(?:update|merge|reimport)\b/i.test(errorText);
}

/**
 * Surfaces actionable source & update-error notices inside Skill Detail:
 * - `source_gone` & `source_unreachable` (sm-2eo.4): keep-local & watched switch commands.
 * - `update_status === "error"` or non-empty `last_check_error` (sm-566): distinguishes
 *   failed updates from check failures, wraps multi-cause sanitized errors without clipping,
 *   and offers a 1-click Retry / Check Update button.
 */
export function SkillSourceStateNotice({
  skill,
  busy = false,
}: {
  skill: ManagedSkill;
  busy?: boolean;
}) {
  const { t } = useTranslation();
  const { refreshManagedSkills } = useApp();
  const [keeping, setKeeping] = useState(false);
  const [retrying, setRetrying] = useState(false);

  const isGone = skill.update_status === "source_gone";
  const isUnreachable = skill.update_status === "source_unreachable";
  const trimmedError = skill.last_check_error?.trim() ?? "";
  const isUpdateOrCheckError =
    !isGone && !isUnreachable && (skill.update_status === "error" || trimmedError.length > 0);

  if (!isGone && !isUnreachable && !isUpdateOrCheckError) return null;

  const suggestions = isGone ? (skill.suggested_sources ?? []) : [];
  const updateFailed = isUpdateOrCheckError && isFailedUpdateError(skill, trimmedError);
  const canRetryCheck =
    skill.source_type === "git" ||
    skill.source_type === "skillssh" ||
    skill.source_type === "well-known" ||
    Boolean(skill.source_ref);

  const handleKeepLocal = async () => {
    setKeeping(true);
    try {
      await keepSkillAsLocal(skill.id);
      toast.success(t("mySkills.sourceState.keptLocal", { name: skill.name }));
      await refreshManagedSkills();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setKeeping(false);
    }
  };

  const handleRetryCheck = async () => {
    if (retrying || busy) return;
    setRetrying(true);
    try {
      await checkSkillUpdate(skill.id, true);
      await refreshManagedSkills();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setRetrying(false);
    }
  };

  return (
    <section
      className="mb-4 rounded-xl border border-border-subtle bg-surface/70"
      data-testid="source-state-notice"
    >
      <div className="flex flex-wrap items-center gap-2 px-4 py-3">
        {isGone ? (
          <span className={`${badgeClass} bg-surface-active text-muted`}>
            {t("mySkills.updateStatus.sourceGone")}
          </span>
        ) : isUnreachable ? (
          <span className={`${badgeClass} bg-amber-500/12 text-amber-600 dark:text-amber-400`}>
            {t("mySkills.updateStatus.sourceUnreachable")}
          </span>
        ) : (
          <span
            data-testid="source-error-badge"
            className={`${badgeClass} bg-red-500/12 text-red-600 dark:text-red-400`}
          >
            {updateFailed
              ? t("mySkills.sourceState.updateFailedBadge", {
                  defaultValue: "Update failed",
                })
              : t("mySkills.sourceState.checkFailedBadge", {
                  defaultValue: "Check failed",
                })}
          </span>
        )}
        {skill.pin?.pinned && (
          <span className={`${badgeClass} bg-surface-hover text-muted`}>
            {t("mySkills.updateStatus.pinned")}
          </span>
        )}
      </div>
      <div className="space-y-2 border-t border-border-subtle px-4 py-2.5 text-[12px] text-muted">
        {isGone ? (
          <p>{t("mySkills.sourceState.goneHint")}</p>
        ) : isUnreachable ? (
          <p>{t("mySkills.sourceState.unreachableHint")}</p>
        ) : (
          <p>
            {updateFailed
              ? t("mySkills.sourceState.updateFailedHint", {
                  defaultValue:
                    "The last update attempt failed. Review the error details below and retry when ready.",
                })
              : t("mySkills.sourceState.checkFailedHint", {
                  defaultValue:
                    "Checking upstream for updates failed. Your local copy is unchanged.",
                })}
          </p>
        )}

        {(isUnreachable || isUpdateOrCheckError) && trimmedError && (
          <p
            data-testid="source-state-error-detail"
            className="whitespace-pre-wrap break-words rounded-lg border border-border-subtle bg-background/70 px-2.5 py-2 font-mono text-[11px] leading-5 text-secondary"
          >
            {trimmedError}
          </p>
        )}

        {suggestions.length > 0 && (
          <div>
            <p className="font-medium text-secondary">
              {t("mySkills.sourceState.switchSuggestion")}
            </p>
            <ul className="mt-1 space-y-1">
              {suggestions.map((suggestion) => (
                <li
                  key={`${suggestion.git_url}#${suggestion.subpath ?? ""}#${suggestion.branch ?? ""}`}
                  className="break-all font-mono text-[11px]"
                >
                  {setSourceCommand(skill, suggestion) ?? suggestionValues(suggestion)}
                </li>
              ))}
            </ul>
          </div>
        )}

        <div className="flex flex-wrap items-center gap-2 pt-1">
          {(isUnreachable || isUpdateOrCheckError) && canRetryCheck && (
            <button
              type="button"
              onClick={() => void handleRetryCheck()}
              disabled={retrying || busy}
              data-testid="source-state-retry-btn"
              className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-60"
            >
              <RefreshCw
                className={`h-3 w-3 ${retrying ? "animate-spin" : ""}`}
                aria-hidden="true"
              />
              {retrying
                ? t("mySkills.sourceState.retryingCheck", {
                    defaultValue: "Checking…",
                  })
                : t("mySkills.sourceState.retryCheck", {
                    defaultValue: "Check Update",
                  })}
            </button>
          )}
          {(isGone || isUnreachable) && (
            <>
              <button
                type="button"
                onClick={() => void handleKeepLocal()}
                disabled={keeping}
                className="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-60"
              >
                {t("mySkills.sourceState.keepLocal")}
              </button>
              <span className="text-[11px]">{t("mySkills.sourceState.keepLocalHint")}</span>
            </>
          )}
        </div>
      </div>
    </section>
  );
}
