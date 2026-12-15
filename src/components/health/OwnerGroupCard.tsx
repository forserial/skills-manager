import { useState } from "react";
import { AlertTriangle, GitBranch, Loader2, Pin, RefreshCw, Unlink } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { cn } from "../../utils";
import { ConfirmDialog } from "../ConfirmDialog";
import { getErrorMessage } from "../../lib/error";
import {
  keepSkillAsLocal,
  reimportLocalSkill,
  updateSkill,
  type ReimportSkillResult,
  type UpdateSkillResult,
} from "../../lib/tauri";
import { pinSkill } from "../../lib/pinningApi";
import { setSkillGitSource, type OwnerAction, type OwnerGroup, type OwnerSkill } from "../../lib/healthApi";
import { BUTTON_CLASS, INPUT_CLASS, formatTime, shortRevision } from "./format";

interface Props {
  group: OwnerGroup;
  /** Reload the report after an action changed something. */
  onChanged: () => Promise<void>;
  /** A check, or another group's action, is running: nothing starts here. */
  locked: boolean;
  /** Tell the page an action of this group started or, report reloaded, ended. */
  onActing: (acting: boolean) => void;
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

/** What an action left a skill in: done, waiting for the owner's decision,
 *  or as unresolved as before (its source still gone or unreachable). */
type Outcome = "resolved" | "held" | "unresolved";

/** Update states an update or a re-import can return without an error,
 *  though the skill's source is no better than before. */
const UNRESOLVED_STATUSES = new Set(["source_unreachable", "source_gone", "source_missing", "error"]);

function isGroupAction(action: OwnerAction): action is GroupAction {
  return action in ACTION_ICONS;
}

/** Skills whose source is a folder on this machine, which a retry imports again. */
function isLocal(skill: OwnerSkill): boolean {
  return skill.source_type === "local" || skill.source_type === "import";
}

/** Whether an update or a re-import changed nothing and waits for the owner. */
function waitsForOwner(result: UpdateSkillResult | ReimportSkillResult): boolean {
  const overwrites = "pending_overwrites" in result ? (result.pending_overwrites ?? []) : [];
  const conflicts = "merge" in result ? (result.merge?.conflicts.length ?? 0) : 0;
  return result.pending_removals.length > 0 || overwrites.length > 0 || conflicts > 0;
}

async function retry(skill: OwnerSkill): Promise<Outcome> {
  const result = isLocal(skill) ? await reimportLocalSkill(skill.id) : await updateSkill(skill.id);
  if (waitsForOwner(result)) return "held";
  return UNRESOLVED_STATUSES.has(result.skill?.update_status ?? "") ? "unresolved" : "resolved";
}

/** Skills that need the owner for one cause, from one repository, with the
 *  cause stated once and the actions that fit it. One action runs at a time. */
export function OwnerGroupCard({ group, onChanged, locked, onActing }: Props) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState<GroupAction | null>(null);
  const [repointing, setRepointing] = useState(false);
  const [confirmingKeepLocal, setConfirmingKeepLocal] = useState(false);
  const held = busy !== null || locked;

  // Run `work` as `action`, holding every action and check on the page until
  // it and the reload it ends with are done. Nothing starts while either runs,
  // even from a confirmation opened before.
  const run = async (action: GroupAction, work: () => Promise<void>) => {
    if (held) return;
    setBusy(action);
    onActing(true);
    try {
      await work();
    } finally {
      setBusy(null);
      onActing(false);
    }
  };

  // Run `act` on every skill of the group in turn, then say what happened.
  const forEachSkill = (
    action: GroupAction,
    act: (skill: OwnerSkill) => Promise<Outcome>,
    resolvedKey: string
  ) => run(action, async () => {
    const tally: Record<Outcome, number> = { resolved: 0, held: 0, unresolved: 0 };
    for (const skill of group.skills) {
      try {
        tally[await act(skill)] += 1;
      } catch (error) {
        toast.error(t("health.actions.failed", {
          name: skill.name,
          error: getErrorMessage(error, t("common.requestFailed")),
        }));
      }
    }
    if (tally.resolved > 0) toast.success(t(resolvedKey, { count: tally.resolved }));
    if (tally.held > 0) toast.warning(t("health.actions.stillHeld", { count: tally.held }));
    if (tally.unresolved > 0) toast.warning(t("health.actions.stillFailing", { count: tally.unresolved }));
    await onChanged();
  });

  const onAction = (action: GroupAction) => {
    switch (action) {
      case "retry":
        return forEachSkill(action, retry, "health.actions.retried");
      case "pin":
        return forEachSkill(action, async (skill) => {
          await pinSkill(skill.id);
          return "resolved";
        }, "health.actions.pinned");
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
            <p className="text-[12px] text-muted">{t("health.updates.heldSince", { time: formatTime(group.since) })}</p>
          )}
          {group.last_checked_at && (
            <p className="text-[12px] text-muted">
              {t("health.updates.lastChecked", { time: formatTime(group.last_checked_at) })}
            </p>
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
                  disabled={held}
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
              locked={held}
              saving={busy === "point_at_another_source"}
              run={(work) => run("point_at_another_source", work)}
              onClose={() => setRepointing(false)}
              onChanged={onChanged}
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
        disabled={held}
        onClose={() => setConfirmingKeepLocal(false)}
        onConfirm={() =>
          forEachSkill("keep_local", async (skill) => {
            await keepSkillAsLocal(skill.id);
            return "resolved";
          }, "health.actions.keptLocal")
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
      {skill.suggested_sources?.map((suggestion) => (
        // One watch per address, folder and branch: its id tells them apart.
        <span key={suggestion.watch_id} className="block text-[12px] text-muted">
          {t("health.updates.suggestion", { url: suggestion.git_url })}
        </span>
      ))}
    </li>
  );
}

/** What the form holds for one skill. */
interface RepointFields {
  skillId: string;
  url: string;
  subpath: string;
  branch: string;
  replace: boolean;
  /** The suggestion the form was filled from, by address and watch: its
   *  watch is sent as the folder's and branch's origin, whatever the address. */
  suggestedUrl: string | null;
  suggestedWatchId: string | null;
  /** The watched upstream the address shows, while it is the suggestion's:
   *  the backend points the skill at the address kept with the watch. */
  watchId: string | null;
  /** The owner edited the folder, or the branch: it replaces the watch's own. */
  subpathEdited: boolean;
  branchEdited: boolean;
  /** The watch's folder, or branch, may have lost part of its name: the
   *  owner confirms it, or replaces it, first, whatever the address. */
  subpathUnverified: boolean;
  branchUnverified: boolean;
  /** The owner confirmed the watch's folder and branch as shown. */
  locationConfirmed: boolean;
  error: string | null;
}

/** A fresh form for `skill`, filled from its first suggested source if any. */
function fieldsFor(skill: OwnerSkill | undefined): RepointFields {
  const suggestion = skill?.suggested_sources?.[0];
  return {
    skillId: skill?.id ?? "",
    url: suggestion?.git_url ?? "",
    subpath: suggestion?.subpath ?? "",
    branch: suggestion?.branch ?? "",
    replace: false,
    suggestedUrl: suggestion?.git_url ?? null,
    suggestedWatchId: suggestion?.watch_id ?? null,
    watchId: suggestion?.watch_id ?? null,
    subpathEdited: false,
    branchEdited: false,
    subpathUnverified: suggestion?.subpath_unverified ?? false,
    branchUnverified: suggestion?.branch_unverified ?? false,
    locationConfirmed: false,
    error: null,
  };
}

/** `value` trimmed, or null when nothing is left of it. */
function given(value: string): string | null {
  return value.trim() || null;
}

interface RepointProps {
  skills: OwnerSkill[];
  /** An action or a check is running: nothing starts meanwhile. */
  locked: boolean;
  /** This form's change is the action running. */
  saving: boolean;
  /** Run the change as the group's action, holding the page until it ends. */
  run: (work: () => Promise<void>) => Promise<void>;
  onClose: () => void;
  onChanged: () => Promise<void>;
}

/** Point one skill of the group at another Git source, in place. */
function RepointForm({ skills, locked, saving, run, onClose, onChanged }: RepointProps) {
  const { t } = useTranslation();
  const [fields, setFields] = useState(() => fieldsFor(skills[0]));
  // A reloaded report may no longer list the skill chosen: start over, so
  // that its consent to replace the library copy never comes back with it.
  if (skills.length > 0 && !skills.some((skill) => skill.id === fields.skillId)) {
    setFields(fieldsFor(skills[0]));
  }
  const edit = (change: Partial<RepointFields>) => setFields({ ...fields, ...change });
  // The address still the suggestion's keeps its watch.
  const editUrl = (url: string) => {
    const isSuggested = fields.suggestedUrl !== null && url.trim() === fields.suggestedUrl.trim();
    edit({ url, watchId: isSuggested ? fields.suggestedWatchId : null });
  };
  // A suggested folder or branch kept as shown may be one the owner never saw
  // whole, under the watch's address or another. Editing one of them says
  // nothing about the other.
  const awaitsConfirmation =
    (fields.subpathUnverified && !fields.subpathEdited) || (fields.branchUnverified && !fields.branchEdited);

  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    // What the owner submitted, whatever the form shows meanwhile.
    const target = fields;
    const name = skills.find((skill) => skill.id === target.skillId)?.name ?? target.skillId;
    void run(async () => {
      try {
        const result = await setSkillGitSource(
          target.skillId,
          {
            gitUrl: target.url.trim(),
            watchId: target.watchId,
            originWatchId: target.suggestedWatchId,
            subpath: given(target.subpath),
            branch: given(target.branch),
            subpathGiven: target.subpathEdited,
            branchGiven: target.branchEdited,
            locationConfirmed: target.locationConfirmed,
          },
          target.replace
        );
        toast.success(t("health.repoint.done", { name: result.name, url: result.clone_url }));
        onClose();
      } catch (error) {
        const message = getErrorMessage(error, t("common.requestFailed"));
        setFields({ ...target, error: message });
        // The source may have changed before the error: the reload can take
        // this form away, and the toast still says what went wrong.
        toast.error(t("health.actions.failed", { name, error: message }));
      }
      await onChanged();
    });
  };

  return (
    <form onSubmit={submit} className="mt-3 space-y-2 rounded-lg border border-border-subtle bg-surface p-3" aria-label={t("health.repoint.title")}>
      {skills.length > 1 && (
        <label className="block text-[12px] text-muted">
          {t("health.repoint.skill")}
          <select
            value={fields.skillId}
            onChange={(event) => setFields(fieldsFor(skills.find((skill) => skill.id === event.target.value)))}
            disabled={locked}
            className={cn(INPUT_CLASS, "mt-1")}
          >
            {skills.map((skill) => (
              <option key={skill.id} value={skill.id}>{skill.name}</option>
            ))}
          </select>
        </label>
      )}
      <label className="block text-[12px] text-muted">
        {t("health.repoint.url")}
        <input
          value={fields.url}
          onChange={(event) => editUrl(event.target.value)}
          disabled={locked}
          required
          className={cn(INPUT_CLASS, "mt-1 font-mono")}
        />
      </label>
      <div className="grid gap-2 sm:grid-cols-2">
        <label className="block text-[12px] text-muted">
          {t("health.repoint.subpath")}
          <input
            value={fields.subpath}
            onChange={(event) => edit({ subpath: event.target.value, subpathEdited: true })}
            disabled={locked}
            className={cn(INPUT_CLASS, "mt-1 font-mono")}
          />
        </label>
        <label className="block text-[12px] text-muted">
          {t("health.repoint.branch")}
          <input
            value={fields.branch}
            onChange={(event) => edit({ branch: event.target.value, branchEdited: true })}
            disabled={locked}
            className={cn(INPUT_CLASS, "mt-1 font-mono")}
          />
        </label>
      </div>
      {awaitsConfirmation && (
        <label className="flex items-start gap-2 text-[12px] text-secondary">
          <input
            type="checkbox"
            checked={fields.locationConfirmed}
            onChange={(event) => edit({ locationConfirmed: event.target.checked })}
            disabled={locked}
            className="mt-0.5"
          />
          {t("health.repoint.confirmLocation")}
        </label>
      )}
      <label className="flex items-start gap-2 text-[12px] text-secondary">
        <input
          type="checkbox"
          checked={fields.replace}
          onChange={(event) => edit({ replace: event.target.checked })}
          disabled={locked}
          className="mt-0.5"
        />
        {t("health.repoint.replace")}
      </label>
      {fields.error && (
        <p role="alert" className="break-words rounded-md border border-red-500/40 bg-red-500/10 px-2.5 py-1.5 font-mono text-[12px] text-secondary">
          {fields.error}
        </p>
      )}
      <div className="flex justify-end gap-2">
        <button type="button" onClick={onClose} disabled={locked} className={BUTTON_CLASS}>{t("common.cancel")}</button>
        <button
          type="submit"
          disabled={locked || fields.url.trim() === "" || (awaitsConfirmation && !fields.locationConfirmed)}
          className={BUTTON_CLASS}
        >
          {saving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
          {t("health.repoint.submit")}
        </button>
      </div>
    </form>
  );
}
