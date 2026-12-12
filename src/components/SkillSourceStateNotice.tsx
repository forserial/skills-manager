import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import type { ManagedSkill } from "../lib/tauri";
import { getWatchedUpstreams, type WatchedUpstream } from "../lib/watchedUpstreamsApi";

const badgeClass = "inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium";

/** The watched upstreams a skill whose source is gone could switch to. A
 *  watch on the very location that is gone is not one. Mirrors
 *  `source_state::switch_suggestions`. */
function switchSuggestions(skill: ManagedSkill, watches: WatchedUpstream[]) {
  const currentUrl = skill.source_ref_resolved ?? skill.source_ref;
  return watches.filter(
    (watch) => watch.git_url !== currentUrl || watch.subpath !== skill.source_subpath
  );
}

/** The CLI command that points `skill` at `watch`. */
function setSourceCommand(skill: ManagedSkill, watch: WatchedUpstream) {
  const parts = ["skills-manager-cli skills set-source", skill.name, "--git-url", watch.git_url];
  if (watch.subpath) parts.push("--subpath", watch.subpath);
  if (watch.branch) parts.push("--branch", watch.branch);
  return parts.join(" ");
}

/** A skill whose copy is gone from its source repository, or whose repository
 *  could not be contacted (sm-2eo.4). Both stay until the owner acts, so the
 *  notice says what is kept and what ends the state. A pin is shown beside the
 *  state (owner's decision, detail 2), and a gone skill lists the watched
 *  upstreams it could switch to (detail 4). */
export function SkillSourceStateNotice({ skill }: { skill: ManagedSkill }) {
  const { t } = useTranslation();
  const isGone = skill.update_status === "source_gone";
  const isUnreachable = skill.update_status === "source_unreachable";
  const [watches, setWatches] = useState<WatchedUpstream[]>([]);

  useEffect(() => {
    if (!isGone) return;
    let cancelled = false;
    getWatchedUpstreams(skill.id)
      .then((found) => {
        if (!cancelled) setWatches(found);
      })
      .catch(() => {
        // The suggestion is a convenience; the notice stands without it.
        if (!cancelled) setWatches([]);
      });
    return () => {
      cancelled = true;
    };
  }, [skill.id, isGone]);

  if (!isGone && !isUnreachable) return null;
  const suggestions = isGone ? switchSuggestions(skill, watches) : [];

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
              {suggestions.map((watch) => (
                <li key={watch.id} className="break-all font-mono text-[11px]">
                  {setSourceCommand(skill, watch)}
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>
    </section>
  );
}
