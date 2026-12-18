import { useEffect, useId, useRef, useState, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";
import {
  BookmarkCheck,
  CheckCircle2,
  Download,
  FileDiff,
  HelpCircle,
  Loader2,
  MessageSquarePlus,
  MessageSquareText,
  PencilLine,
  RotateCcw,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { save as dialogSave } from "@tauri-apps/plugin-dialog";
import type { ManagedSkill } from "../lib/tauri";
import { useOptionalApp } from "../context/AppContext";
import { getErrorMessage } from "../lib/error";
import { cn } from "../utils";
import {
  acceptSkillCheckpoint,
  getSkillLocalDiff,
  isCheckpointSource,
  revertSkillToBaseline,
  type FileChangeState,
  type LocalDiff,
} from "../lib/localChangesApi";
import {
  MAX_CHANGE_NOTE_CHARS,
  exportSkillLocalPatch,
  getSkillChangeNotes,
  setSkillChangeNote,
  type ChangesReport,
  type NotedChange,
} from "../lib/changeNotesApi";
import { ConfirmDialog } from "./ConfirmDialog";
import { SkillSourceDiffViewer } from "./SkillSourceDiffViewer";

const pillClass =
  "inline-flex shrink-0 items-center gap-1.5 rounded-full border border-border-subtle bg-bg-secondary px-2 py-1 text-[12px] text-muted";

const actionClass =
  "inline-flex shrink-0 items-center gap-1.5 rounded-lg px-2.5 py-1 text-[12px] font-medium text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50";

const primaryActionClass =
  "inline-flex shrink-0 items-center gap-1.5 rounded-lg bg-accent px-2.5 py-1 text-[12px] font-medium text-white transition-colors hover:bg-accent-dark disabled:opacity-50";

const STATE_TONE: Record<FileChangeState, string> = {
  modified: "bg-sky-500/10 text-sky-600 dark:text-sky-400",
  added: "bg-emerald-500/10 text-emerald-600 dark:text-emerald-400",
  deleted: "bg-red-500/10 text-red-600 dark:text-red-400",
};

interface SessionCheckpoint {
  revision: string;
  note: string | null;
  recordedAt: number;
}

function shortRevision(revision: string | null): string | null {
  if (!revision) return null;
  const trimmed = revision.startsWith("checkpoint:")
    ? revision.slice("checkpoint:".length)
    : revision;
  return trimmed.slice(0, 8);
}

function formatCheckpointTimestamp(timestampMs: number): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) return "";
  try {
    return new Date(timestampMs).toLocaleString();
  } catch {
    return "";
  }
}

/** "Your changes" (sm-69q.3, sm-w5y.7): diffs, notes, patch export, and
 *  safe revert for git/skills.sh skills, plus first-class local checkpoint
 *  creation, acceptance, and revert for local/import skills. */
export function SkillLocalChangesSection({ skill }: { skill: ManagedSkill }) {
  const { t } = useTranslation();
  const app = useOptionalApp();
  const checkpointNoteInputId = useId();
  const checkpointSource = isCheckpointSource(skill.source_type);

  const [changes, setChanges] = useState<ChangesReport | null>(null);
  const [diff, setDiff] = useState<LocalDiff | null>(null);
  const [diffOpen, setDiffOpen] = useState(false);
  const [loadingDiff, setLoadingDiff] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [savingNote, setSavingNote] = useState(false);

  const [checkpointFormOpen, setCheckpointFormOpen] = useState(false);
  const [checkpointNoteDraft, setCheckpointNoteDraft] = useState("");
  const [savingCheckpoint, setSavingCheckpoint] = useState(false);
  const [sessionCheckpoint, setSessionCheckpoint] = useState<SessionCheckpoint | null>(null);
  const [revertPaths, setRevertPaths] = useState<string[] | null | undefined>(undefined);
  const [reverting, setReverting] = useState(false);

  const diffRequestSeqRef = useRef(0);
  const changesRequestSeqRef = useRef(0);

  useEffect(() => {
    let cancelled = false;
    const reqSeq = ++changesRequestSeqRef.current;
    diffRequestSeqRef.current += 1;
    setDiff(null);
    setDiffOpen(false);
    setLoadingDiff(false);
    setEditing(null);
    setCheckpointFormOpen(false);
    setCheckpointNoteDraft("");
    setRevertPaths(undefined);
    setSessionCheckpoint((prev) => (prev && prev.revision === changes?.baseline_revision ? prev : null));

    getSkillChangeNotes(skill.id)
      .then((result) => {
        if (!cancelled && changesRequestSeqRef.current === reqSeq) {
          setChanges(result);
        }
      })
      .catch((error) => {
        if (cancelled || changesRequestSeqRef.current !== reqSeq) return;
        console.error("Failed to load local changes:", error);
        setChanges(null);
      });

    return () => {
      cancelled = true;
    };
  // Only reset on skill identity/update changes, not local report refreshes.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [skill.id, skill.updated_at]);

  const reloadChanges = async (fallback?: ChangesReport) => {
    const reqSeq = ++changesRequestSeqRef.current;
    try {
      const next = await getSkillChangeNotes(skill.id);
      if (changesRequestSeqRef.current === reqSeq) {
        setChanges(next);
      }
    } catch {
      if (fallback && changesRequestSeqRef.current === reqSeq) {
        setChanges(fallback);
      }
    }
  };

  if (!changes) return null;

  const handleAcceptCheckpoint = async (note: string | null) => {
    // Guard: never overwrite an upstream git/skills.sh baseline with a local checkpoint.
    if (!checkpointSource) return;

    setSavingCheckpoint(true);
    try {
      const result = await acceptSkillCheckpoint(skill.id, note);
      const recordedAtMs = Date.now();
      diffRequestSeqRef.current += 1;
      setSessionCheckpoint({
        revision: result.revision,
        note: result.checkpoint_note ?? null,
        recordedAt: recordedAtMs,
      });
      setCheckpointFormOpen(false);
      setCheckpointNoteDraft("");
      setDiff(null);
      setDiffOpen(false);
      setLoadingDiff(false);
      setEditing(null);

      await reloadChanges({
        skill_id: skill.id,
        name: skill.name,
        state: "clean",
        baseline_revision: result.revision,
        baseline_recorded_at: Math.floor(recordedAtMs / 1000),
        checkpoint_note: result.checkpoint_note ?? null,
        files: [],
        held_notes: [],
      });
      void app?.refreshManagedSkills();

      toast.success(
        result.previous_state === "untracked"
          ? t("localChanges.checkpoint.createdToast", {
              defaultValue: "Checkpoint created for {{name}}",
              name: skill.name,
            })
          : t("localChanges.checkpoint.acceptedToast", {
              defaultValue: "Checkpoint saved for {{name}}",
              name: skill.name,
            }),
      );
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setSavingCheckpoint(false);
    }
  };

  if (changes.state === "untracked") {
    if (!checkpointSource) return null;

    return (
      <section
        data-testid="local-changes-checkpoint-untracked"
        className="mb-4 flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border-subtle bg-surface/70 px-4 py-3"
      >
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <BookmarkCheck className="h-3.5 w-3.5 shrink-0 text-muted" />
            <span className="text-[13px] font-medium text-secondary">
              {t("localChanges.checkpoint.untrackedTitle", {
                defaultValue: "Checkpoint baseline",
              })}
            </span>
          </div>
          <p className="mt-1 text-[12px] text-muted">
            {t("localChanges.checkpoint.untrackedHint", {
              defaultValue: "Create a checkpoint to track and review future local edits to this skill.",
            })}
          </p>
        </div>
        <button
          type="button"
          data-testid="create-checkpoint-btn"
          onClick={() => void handleAcceptCheckpoint(null)}
          disabled={savingCheckpoint}
          className={primaryActionClass}
        >
          {savingCheckpoint ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <BookmarkCheck className="h-3.5 w-3.5" />
          )}
          {t("localChanges.checkpoint.create", { defaultValue: "Create Checkpoint" })}
        </button>
      </section>
    );
  }

  if (changes.state === "clean") {
    if (!checkpointSource) return null;

    const revLabel = shortRevision(changes.baseline_revision ?? sessionCheckpoint?.revision ?? null);
    const fullRev = changes.baseline_revision ?? sessionCheckpoint?.revision ?? undefined;
    const sessionMatchesRevision =
      sessionCheckpoint !== null &&
      (!changes.baseline_revision || sessionCheckpoint.revision === changes.baseline_revision);
    // Prefer persisted `checkpoint_note` and `baseline_recorded_at` (Unix seconds)
    // from the live baseline record so remounts and unrelated `skill.updated_at`
    // bumps never drop the note or substitute an unrelated update timestamp.
    const activeNote =
      changes.checkpoint_note !== undefined
        ? changes.checkpoint_note
        : sessionMatchesRevision
          ? sessionCheckpoint.note
          : null;
    const persistedTimestampMs =
      typeof changes.baseline_recorded_at === "number" && changes.baseline_recorded_at > 0
        ? changes.baseline_recorded_at * 1000
        : null;
    const recordedTimestamp = persistedTimestampMs
      ? formatCheckpointTimestamp(persistedTimestampMs)
      : sessionMatchesRevision
        ? formatCheckpointTimestamp(sessionCheckpoint.recordedAt)
        : "";

    return (
      <section
        data-testid="local-changes-checkpoint-clean"
        className="mb-4 rounded-xl border border-border-subtle bg-surface/70 px-4 py-3"
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="flex min-w-0 items-center gap-2">
            <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-600 dark:text-emerald-400" />
            <span className="text-[13px] font-medium text-secondary">
              {t("localChanges.checkpoint.cleanTitle", {
                defaultValue: "Checkpoint up to date",
              })}
            </span>
          </span>
          <span className="flex shrink-0 items-center gap-2 text-[12px] text-muted">
            {revLabel && (
              <span
                data-testid="checkpoint-revision"
                title={fullRev}
                className="rounded-full border border-border-subtle bg-bg-secondary px-2 py-0.5 font-mono text-[11px] text-muted"
              >
                {revLabel}
              </span>
            )}
            {recordedTimestamp && (
              <span data-testid="checkpoint-timestamp" className="text-[11px] text-muted">
                {recordedTimestamp}
              </span>
            )}
          </span>
        </div>
        {activeNote && (
          <p
            data-testid="checkpoint-note"
            className="mt-1.5 flex min-w-0 items-start gap-1.5 text-[12px] text-muted"
          >
            <MessageSquareText className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span className="break-words">{activeNote}</span>
          </p>
        )}
      </section>
    );
  }

  if (changes.state === "baseline_unknown" || changes.state === "baseline_suspect") {
    return (
      <section
        data-testid="local-changes-unknown"
        className="mb-4 flex items-center gap-2 rounded-xl border border-border-subtle bg-surface/70 px-4 py-3 text-[12px] text-muted"
      >
        <HelpCircle className="h-3.5 w-3.5 shrink-0" />
        <span>
          {changes.state === "baseline_suspect"
            ? t("localChanges.suspectHint")
            : t("localChanges.unknownHint")}
        </span>
      </section>
    );
  }

  const handleToggleDiff = async () => {
    if (diffOpen) {
      setDiffOpen(false);
      return;
    }
    setDiffOpen(true);
    if (diff) return;
    const reqSeq = ++diffRequestSeqRef.current;
    setLoadingDiff(true);
    try {
      const nextDiff = await getSkillLocalDiff(skill.id);
      if (diffRequestSeqRef.current !== reqSeq) return;
      setDiff(nextDiff);
    } catch (error) {
      if (diffRequestSeqRef.current !== reqSeq) return;
      toast.error(getErrorMessage(error, t("common.error")));
      setDiffOpen(false);
    } finally {
      if (diffRequestSeqRef.current === reqSeq) {
        setLoadingDiff(false);
      }
    }
  };

  const handleExport = async () => {
    const path = await dialogSave({
      defaultPath: `${skill.name}-local-changes.patch`,
      filters: [{ name: t("localChanges.exportFilter"), extensions: ["patch", "diff"] }],
    });
    if (!path) return;
    setExporting(true);
    try {
      const result = await exportSkillLocalPatch(skill.id, path);
      toast.success(t("localChanges.exported", { count: result.file_count, path }));
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setExporting(false);
    }
  };

  const handleRevert = async (paths: string[] | null) => {
    setReverting(true);
    try {
      const result = await revertSkillToBaseline(skill.id, paths);
      const count =
        result.restored_files.length +
        result.added_files.length +
        result.deleted_files.length;

      diffRequestSeqRef.current += 1;
      setDiff(null);
      setDiffOpen(false);
      setLoadingDiff(false);
      setEditing(null);
      setCheckpointFormOpen(false);

      const fallback: ChangesReport | undefined = result.local_changes
        ? {
            skill_id: result.local_changes.skill_id,
            name: skill.name,
            state: result.local_changes.state,
            baseline_revision: result.local_changes.baseline_revision,
            baseline_recorded_at: result.local_changes.baseline_recorded_at ?? null,
            checkpoint_note: result.local_changes.checkpoint_note ?? null,
            files: result.local_changes.files.map((file) => ({
              path: file.path,
              state: file.state,
              note: null,
              note_updated_at: null,
            })),
            held_notes: [],
          }
        : undefined;
      await reloadChanges(fallback);
      void app?.refreshManagedSkills();

      toast.success(
        checkpointSource
          ? t("localChanges.checkpoint.revertedToast", {
              defaultValue: "Reverted {{count}} file(s) to checkpoint",
              count,
            })
          : t("localChanges.revert.revertedToast", {
              defaultValue: "Reverted {{count}} file(s) to baseline",
              count,
            }),
      );

      if (result.skipped_diverged_targets && result.skipped_diverged_targets.length > 0) {
        toast.warning(
          t("localChanges.revert.skippedTargetsToast", {
            defaultValue: "Skipped diverged copies: {{targets}}",
            targets: result.skipped_diverged_targets.join(", "),
          }),
        );
      }
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setReverting(false);
    }
  };

  const startEditing = (file: NotedChange) => {
    setEditing(file.path);
    setDraft(file.note ?? "");
  };

  const saveNote = async (path: string) => {
    setSavingNote(true);
    try {
      const note = draft.trim();
      setChanges(await setSkillChangeNote(skill.id, path, note === "" ? null : note));
      setEditing(null);
    } catch (error) {
      toast.error(getErrorMessage(error, t("common.error")));
    } finally {
      setSavingNote(false);
    }
  };

  const handleNoteKey = (event: KeyboardEvent<HTMLInputElement>, path: string) => {
    if (event.key === "Enter") {
      event.preventDefault();
      void saveNote(path);
    } else if (event.key === "Escape") {
      event.preventDefault();
      setEditing(null);
    }
  };

  const handleCheckpointNoteKey = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Enter") {
      event.preventDefault();
      const note = checkpointNoteDraft.trim();
      void handleAcceptCheckpoint(note === "" ? null : note);
    } else if (event.key === "Escape") {
      event.preventDefault();
      setCheckpointFormOpen(false);
    }
  };

  const revertDialogOpen = revertPaths !== undefined;
  const isSingleFileRevert = Array.isArray(revertPaths) && revertPaths.length > 0;
  const revertConfirmTitle = checkpointSource
    ? t("localChanges.checkpoint.revertConfirmTitle", {
        defaultValue: "Revert to checkpoint?",
      })
    : t("localChanges.revert.confirmTitle", {
        defaultValue: "Revert to baseline?",
      });
  const revertConfirmMessage = isSingleFileRevert
    ? checkpointSource
      ? t("localChanges.checkpoint.revertFileConfirmMessage", {
          defaultValue: "Restore {{file}} to the last checkpoint? Local edits to this file will be discarded.",
          file: revertPaths[0],
        })
      : t("localChanges.revert.fileConfirmMessage", {
          defaultValue: "Restore {{file}} to the upstream baseline? Local edits to this file will be discarded.",
          file: revertPaths[0],
        })
    : checkpointSource
      ? t("localChanges.checkpoint.revertConfirmMessage", {
          defaultValue: "Discard all {{count}} changed file(s) in {{name}} and restore the last checkpoint?",
          count: changes.files.length,
          name: skill.name,
        })
      : t("localChanges.revert.confirmMessage", {
          defaultValue: "Discard all {{count}} local edit(s) in {{name}} and restore the upstream baseline?",
          count: changes.files.length,
          name: skill.name,
        });
  const revertConfirmLabel = checkpointSource
    ? t("localChanges.checkpoint.revertAction", { defaultValue: "Revert to Checkpoint" })
    : t("localChanges.revert.action", { defaultValue: "Revert to Baseline" });

  return (
    <section className="mb-4 rounded-xl border border-border-subtle bg-surface/70">
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-3">
        <span className="flex min-w-0 items-center gap-2">
          <span className={pillClass}>
            <PencilLine className="h-3.5 w-3.5" />
            {changes.files.length}
          </span>
          <span className="truncate text-[13px] font-medium text-secondary">
            {checkpointSource
              ? t("localChanges.checkpoint.changedTitle", {
                  defaultValue: "Changes since checkpoint",
                })
              : t("localChanges.title")}
          </span>
        </span>
        <span className="flex shrink-0 flex-wrap items-center gap-1">
          {checkpointSource && (
            <button
              type="button"
              data-testid="accept-checkpoint-toggle"
              aria-expanded={checkpointFormOpen}
              onClick={() => setCheckpointFormOpen((open) => !open)}
              disabled={savingCheckpoint || reverting}
              className={primaryActionClass}
            >
              {savingCheckpoint ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <BookmarkCheck className="h-3.5 w-3.5" />
              )}
              {t("localChanges.checkpoint.accept", { defaultValue: "Accept Checkpoint" })}
            </button>
          )}
          <button
            type="button"
            data-testid="revert-baseline-btn"
            onClick={() => setRevertPaths(null)}
            disabled={reverting || savingCheckpoint}
            className={actionClass}
          >
            {reverting ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <RotateCcw className="h-3.5 w-3.5" />
            )}
            {checkpointSource
              ? t("localChanges.checkpoint.revertAction", { defaultValue: "Revert to Checkpoint" })
              : t("localChanges.revert.action", { defaultValue: "Revert to Baseline" })}
          </button>
          <button type="button" onClick={handleExport} disabled={exporting} className={actionClass}>
            {exporting ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            {t("localChanges.exportPatch")}
          </button>
          <button
            type="button"
            onClick={handleToggleDiff}
            disabled={loadingDiff}
            className={actionClass}
          >
            {loadingDiff ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <FileDiff className="h-3.5 w-3.5" />
            )}
            {diffOpen ? t("localChanges.hideDiff") : t("localChanges.showDiff")}
          </button>
        </span>
      </div>

      {checkpointSource && checkpointFormOpen && (
        <div
          data-testid="accept-checkpoint-form"
          className="border-t border-border-subtle bg-bg-secondary/50 px-4 py-3"
        >
          <label
            htmlFor={checkpointNoteInputId}
            className="block text-[12px] font-medium text-secondary"
          >
            {t("localChanges.checkpoint.noteLabel", {
              defaultValue: "Checkpoint note (optional)",
            })}
          </label>
          <div className="mt-1.5 flex flex-wrap items-center gap-2">
            <input
              id={checkpointNoteInputId}
              type="text"
              autoFocus
              data-testid="checkpoint-note-input"
              value={checkpointNoteDraft}
              maxLength={MAX_CHANGE_NOTE_CHARS}
              disabled={savingCheckpoint}
              placeholder={t("localChanges.checkpoint.notePlaceholder", {
                defaultValue: "Summarize why these edits were accepted",
              })}
              onChange={(event) => setCheckpointNoteDraft(event.target.value)}
              onKeyDown={handleCheckpointNoteKey}
              className="min-w-0 flex-1 rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5 text-[13px] text-secondary outline-none focus:border-accent"
            />
            <button
              type="button"
              onClick={() => setCheckpointFormOpen(false)}
              disabled={savingCheckpoint}
              className={actionClass}
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              data-testid="accept-checkpoint-confirm"
              onClick={() => {
                const note = checkpointNoteDraft.trim();
                void handleAcceptCheckpoint(note === "" ? null : note);
              }}
              disabled={savingCheckpoint}
              className={primaryActionClass}
            >
              {savingCheckpoint && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              {t("localChanges.checkpoint.acceptConfirm", { defaultValue: "Save Checkpoint" })}
            </button>
          </div>
        </div>
      )}

      <ul className="divide-y divide-border-subtle border-t border-border-subtle">
        {changes.files.map((file) => (
          <li key={file.path} className="px-4 py-2">
            <div className="flex min-w-0 items-center gap-2">
              <span
                className={cn(
                  "inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
                  STATE_TONE[file.state],
                )}
              >
                {t(`localChanges.state.${file.state}`)}
              </span>
              <span
                className="min-w-0 flex-1 truncate font-mono text-[13px] text-secondary"
                title={file.path}
              >
                {file.path}
              </span>
              <button
                type="button"
                data-testid="revert-file-btn"
                onClick={() => setRevertPaths([file.path])}
                disabled={reverting || savingCheckpoint}
                aria-label={t("localChanges.revert.fileAriaLabel", {
                  defaultValue: "Revert {{file}}",
                  file: file.path,
                })}
                title={t("localChanges.revert.fileAriaLabel", {
                  defaultValue: "Revert {{file}}",
                  file: file.path,
                })}
                className="shrink-0 rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
              >
                <RotateCcw className="h-3.5 w-3.5" />
              </button>
              {editing !== file.path && (
                <button
                  type="button"
                  data-testid="change-note-edit"
                  onClick={() => startEditing(file)}
                  aria-label={file.note ? t("localChanges.editNote") : t("localChanges.addNote")}
                  title={file.note ? t("localChanges.editNote") : t("localChanges.addNote")}
                  className="shrink-0 rounded-md p-1 text-muted transition-colors hover:bg-surface-hover hover:text-secondary"
                >
                  {file.note ? (
                    <PencilLine className="h-3.5 w-3.5" />
                  ) : (
                    <MessageSquarePlus className="h-3.5 w-3.5" />
                  )}
                </button>
              )}
            </div>
            {editing === file.path ? (
              <div className="mt-2">
                <input
                  type="text"
                  autoFocus
                  data-testid="change-note-input"
                  value={draft}
                  maxLength={MAX_CHANGE_NOTE_CHARS}
                  disabled={savingNote}
                  placeholder={t("localChanges.notePlaceholder")}
                  onChange={(event) => setDraft(event.target.value)}
                  onKeyDown={(event) => handleNoteKey(event, file.path)}
                  className="w-full rounded-lg border border-border-subtle bg-bg-secondary px-2.5 py-1.5 text-[13px] text-secondary outline-none focus:border-accent"
                />
                <div className="mt-1.5 flex items-center justify-between gap-2">
                  <span className="text-[11px] text-muted">{t("localChanges.noteHint")}</span>
                  <span className="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      onClick={() => setEditing(null)}
                      disabled={savingNote}
                      className={actionClass}
                    >
                      {t("common.cancel")}
                    </button>
                    <button
                      type="button"
                      onClick={() => void saveNote(file.path)}
                      disabled={savingNote}
                      className={actionClass}
                    >
                      {savingNote && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                      {t("common.save")}
                    </button>
                  </span>
                </div>
              </div>
            ) : (
              file.note && (
                <p
                  data-testid="change-note"
                  className="mt-1 flex min-w-0 items-start gap-1.5 text-[12px] text-muted"
                >
                  <MessageSquareText className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                  <span className="break-words">{file.note}</span>
                </p>
              )
            )}
          </li>
        ))}
      </ul>

      {diffOpen && diff && (
        <div className="border-t border-border-subtle px-4 py-3">
          {diff.entries ? (
            <SkillSourceDiffViewer entries={diff.entries} />
          ) : (
            <p className="text-[12px] text-muted">{t("localChanges.diffUnavailable")}</p>
          )}
        </div>
      )}

      {/* Portaled out of the DetailSheet so the sheet's Escape handler leaves
          keyboard dismissal to the covering confirm dialog. */}
      {createPortal(
        <ConfirmDialog
          open={revertDialogOpen}
          title={revertConfirmTitle}
          message={revertConfirmMessage}
          details={isSingleFileRevert ? revertPaths : changes.files.map((file) => file.path)}
          confirmLabel={revertConfirmLabel}
          tone="danger"
          onClose={() => setRevertPaths(undefined)}
          onConfirm={async () => {
            await handleRevert(revertPaths ?? null);
          }}
        />,
        document.body,
      )}
    </section>
  );
}
