import { useState } from "react";
import { AlertTriangle, GitBranch, Loader2, Pin, RefreshCw, Unlink } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { ConfirmDialog } from "../ConfirmDialog";
import { getErrorMessage } from "../../lib/error";
import { keepSkillAsLocal, updateSkill } from "../../lib/tauri";
import { pinSkill } from "../../lib/pinningApi";
import { setSkillGitSource, type OwnerAction, type OwnerGroup, type OwnerSkill } from "../../lib/healthApi";
import { BUTTON_CLASS, INPUT_CLASS, formatTime, shortRevision } from "./format";

interface Props {
  group: OwnerGroup;
  /** Reload the report after an action changed something. */
  onChanged: () => Promise<void>;
}

const ACTION_ICONS = {
  retry: RefreshCw,
  point_at_another_source: GitBranch,
  keep_local: Unlink,
  pin: Pin,
} as const;

type GroupAction = keyof typeof ACTION_ICONS;

const ACTION_LABELS: Record<GroupAction, string> = {
  retry: "health.actions.retry",
  point_at_another_source: "health.actions.pointAtAnotherSource",
  keep_local: "health.actions.keepLocal",
  pin: "health.actions.pin",
};

function isGroupAction(action: OwnerAction): action is GroupAction {
  return action in ACTION_ICONS;
}

/** Skills that need the owner for one cause, from one repository, with the
 *  cause stated once and the actions that fit it. */
export function OwnerGroupCard({ group, onChanged }: Props) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState<GroupAction | null>(null);
  const [repointing, setRepointing] = useState(false);
  const [confirmingKeepLocal, setConfirmingKeepLocal] = useState(false);

  // Run `act` on every skill of the group in turn, then say what happened.
  const forEachSkill = async (
    action: GroupAction,
    act: (skill: OwnerSkill) => Promise<unknown>,
    doneKey: string
  ) => {
    setBusy(action);
    let done = 0;
    try {
      for (const skill of group.skills) {
        try {
          await act(skill);
          done += 1;
        } catch (error) {
          toast.error(t("health.actions.failed", {
            name: skill.name,
            error: getErrorMessage(error, t("common.requestFailed")),
          }));
        }
      }
      if (done > 0) toast.success(t(doneKey, { count: done }));
      await onChanged();
    } finally {
      setBusy(null);
    }
  };

  const onAction = (action: GroupAction) => {
    switch (action) {
      case "retry":
        return forEachSkill(action, (skill) => updateSkill(skill.id), "health.actions.retried");
      case "pin":
        return forEachSkill(action, (skill) => pinSkill(skill.id), "health.actions.pinned");
      case "keep_local":
        setConfirmingKeepLocal(true);
        return;
      case "point_at_another_source":
        setRepointing((open) => !open);
        return;
    }
  };

  const from = group.repository
    ? t("health.updates.from", { url: group.repository.url })
    : t("health.updates.local");
  const tone = group.cause.startsWith("held_")
    ? "border-amber-500/40 bg-amber-500/10"
    : "border-red-500/40 bg-red-500/10";

  return (
    <section className={cn("app-panel border p-4", tone)} data-group={group.id}>
      <div className="flex items-start gap-3">
        <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
        <div className="min-w-0 flex-1">
          <h3 className="text-[14px] font-semibold text-primary">
            {t(`health.state.${group.cause}`)} · {t("health.updates.skillCount", { count: group.skills.length })}
          </h3>
          <p className="mt-0.5 truncate font-mono text-[12px] text-secondary" title={from}>{from}</p>
          {group.since && (
            <p className="text-[12px] text-muted">{t("health.updates.since", { time: formatTime(group.since) })}</p>
          )}
          {group.error && (
            <p className="mt-2 break-words rounded-md border border-border-subtle bg-surface px-2.5 py-1.5 font-mono text-[12px] text-secondary">
              {group.error}
            </p>
          )}
          {group.next_retry_at && (
            <p className="mt-1 text-[12px] text-muted">
              {t("health.updates.retryAt", { time: formatTime(group.next_retry_at) })}
            </p>
          )}

          <ul className="mt-3 space-y-1">
            {group.skills.map((skill) => (
              <SkillLine key={skill.id} skill={skill} />
            ))}
          </ul>

          <div className="mt-3 flex flex-wrap gap-2">
            {group.actions.filter(isGroupAction).map((action) => {
              const Icon = ACTION_ICONS[action];
              return (
                <button
                  key={action}
                  type="button"
                  onClick={() => void onAction(action)}
                  disabled={busy !== null}
                  className={BUTTON_CLASS}
                >
                  {busy === action ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Icon className="h-3.5 w-3.5" />}
                  {t(ACTION_LABELS[action])}
                </button>
              );
            })}
          </div>

          {repointing && (
            <RepointForm
              skills={group.skills}
              onClose={() => setRepointing(false)}
              onDone={async () => {
                setRepointing(false);
                await onChanged();
              }}
            />
          )}
        </div>
      </div>

      <ConfirmDialog
        open={confirmingKeepLocal}
        title={t("health.keepLocal.title")}
        message={t("health.keepLocal.message")}
        details={group.skills.map((skill) => skill.name)}
        confirmLabel={t("health.keepLocal.confirm")}
        tone="warning"
        onClose={() => setConfirmingKeepLocal(false)}
        onConfirm={() =>
          forEachSkill("keep_local", (skill) => keepSkillAsLocal(skill.id), "health.actions.keptLocal")
        }
      />
    </section>
  );
}

function SkillLine({ skill }: { skill: OwnerSkill }) {
  const { t } = useTranslation();
  const hold = skill.hold;
  const holdText = hold?.automatic && hold.remote_revision
    ? t("health.updates.heldAutomatic", { revision: shortRevision(hold.remote_revision) })
    : hold
      ? t("health.updates.held")
      : null;
  return (
    <li className="text-[13px] text-secondary">
      <span className="font-medium text-primary">{skill.name}</span>
      {holdText && <span className="text-muted"> · {holdText}</span>}
      {skill.error && <span className="block break-words font-mono text-[12px] text-muted">{skill.error}</span>}
      {skill.suggested_sources?.map((suggestion) => (
        <span key={`${suggestion.git_url}#${suggestion.subpath ?? ""}`} className="block text-[12px] text-muted">
          {t("health.updates.suggestion", { url: suggestion.git_url })}
        </span>
      ))}
    </li>
  );
}

interface RepointProps {
  skills: OwnerSkill[];
  onClose: () => void;
  onDone: () => Promise<void>;
}

/** Point one skill of the group at another Git source, in place. */
function RepointForm({ skills, onClose, onDone }: RepointProps) {
  const { t } = useTranslation();
  const suggestionOf = (skill: OwnerSkill | undefined) => skill?.suggested_sources?.[0];
  const [skillId, setSkillId] = useState(skills[0]?.id ?? "");
  const [url, setUrl] = useState(suggestionOf(skills[0])?.git_url ?? "");
  const [subpath, setSubpath] = useState(suggestionOf(skills[0])?.subpath ?? "");
  const [branch, setBranch] = useState(suggestionOf(skills[0])?.branch ?? "");
  const [replace, setReplace] = useState(false);
  const [saving, setSaving] = useState(false);

  const chooseSkill = (id: string) => {
    setSkillId(id);
    const suggestion = suggestionOf(skills.find((skill) => skill.id === id));
    if (suggestion) {
      setUrl(suggestion.git_url);
      setSubpath(suggestion.subpath ?? "");
      setBranch(suggestion.branch ?? "");
    }
  };

  const submit = async (event: React.FormEvent) => {
    event.preventDefault();
    setSaving(true);
    try {
      const result = await setSkillGitSource(skillId, url.trim(), subpath.trim() || null, branch.trim() || null, replace);
      toast.success(t("health.repoint.done", { name: result.name, url: result.clone_url }));
      await onDone();
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.requestFailed")));
    } finally {
      setSaving(false);
    }
  };

  return (
    <form onSubmit={submit} className="mt-3 space-y-2 rounded-lg border border-border-subtle bg-surface p-3" aria-label={t("health.repoint.title")}>
      {skills.length > 1 && (
        <label className="block text-[12px] text-muted">
          {t("health.repoint.skill")}
          <select value={skillId} onChange={(event) => chooseSkill(event.target.value)} className={cn(INPUT_CLASS, "mt-1")}>
            {skills.map((skill) => (
              <option key={skill.id} value={skill.id}>{skill.name}</option>
            ))}
          </select>
        </label>
      )}
      <label className="block text-[12px] text-muted">
        {t("health.repoint.url")}
        <input value={url} onChange={(event) => setUrl(event.target.value)} required className={cn(INPUT_CLASS, "mt-1 font-mono")} />
      </label>
      <div className="grid gap-2 sm:grid-cols-2">
        <label className="block text-[12px] text-muted">
          {t("health.repoint.subpath")}
          <input value={subpath} onChange={(event) => setSubpath(event.target.value)} className={cn(INPUT_CLASS, "mt-1 font-mono")} />
        </label>
        <label className="block text-[12px] text-muted">
          {t("health.repoint.branch")}
          <input value={branch} onChange={(event) => setBranch(event.target.value)} className={cn(INPUT_CLASS, "mt-1 font-mono")} />
        </label>
      </div>
      <label className="flex items-start gap-2 text-[12px] text-secondary">
        <input type="checkbox" checked={replace} onChange={(event) => setReplace(event.target.checked)} className="mt-0.5" />
        {t("health.repoint.replace")}
      </label>
      <div className="flex justify-end gap-2">
        <button type="button" onClick={onClose} className={BUTTON_CLASS}>{t("common.cancel")}</button>
        <button type="submit" disabled={saving || url.trim() === ""} className={BUTTON_CLASS}>
          {saving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
          {t("health.repoint.submit")}
        </button>
      </div>
    </form>
  );
}
