import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { getErrorMessage } from "../lib/error";
import { keepSkillAsLocal, type ManagedSkill, type SourceSuggestion } from "../lib/tauri";

const badgeClass = "inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium";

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

/** A skill whose copy is gone from its source repository, or whose repository
 *  could not be contacted (sm-2eo.4). Both stay until the owner acts, so the
 *  notice says what is kept and what ends the state, and offers keeping the
 *  copy as a local skill. A pin is shown beside the state (owner's decision,
 *  detail 2), and a gone skill lists the watched upstreams it could switch to
 *  (detail 4), as the backend computed them. */
export function SkillSourceStateNotice({ skill }: { skill: ManagedSkill }) {
  const { t } = useTranslation();
  const { refreshManagedSkills } = useApp();
  const [keeping, setKeeping] = useState(false);
  const isGone = skill.update_status === "source_gone";
  const isUnreachable = skill.update_status === "source_unreachable";

  if (!isGone && !isUnreachable) return null;
  const suggestions = isGone ? (skill.suggested_sources ?? []) : [];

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
        ) : (
          <span className={`${badgeClass} bg-amber-500/12 text-amber-600 dark:text-amber-400`}>
            {t("mySkills.updateStatus.sourceUnreachable")}
          </span>
        )}
        {skill.pin?.pinned && (
          <span className={`${badgeClass} bg-surface-hover text-muted`}>
            {t("mySkills.updateStatus.pinned")}
          </span>
        )}
      </div>
      <div className="space-y-2 border-t border-border-subtle px-4 py-2.5 text-[12px] text-muted">
        <p>{isGone ? t("mySkills.sourceState.goneHint") : t("mySkills.sourceState.unreachableHint")}</p>
        {isUnreachable && skill.last_check_error && (
          <p className="break-words font-mono text-[11px]">{skill.last_check_error}</p>
        )}
        {suggestions.length > 0 && (
          <div>
            <p className="font-medium text-secondary">{t("mySkills.sourceState.switchSuggestion")}</p>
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
          <button
            type="button"
            onClick={handleKeepLocal}
            disabled={keeping}
            className="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-0.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-60"
          >
            {t("mySkills.sourceState.keepLocal")}
          </button>
          <span className="text-[11px]">{t("mySkills.sourceState.keepLocalHint")}</span>
        </div>
      </div>
    </section>
  );
}
