import { useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Pencil, StickyNote, Trash2 } from "lucide-react";
import {
  clearCurationNote,
  dispatchCurationNotesChanged,
  MAX_CURATION_NOTE_CHARS,
  setCurationNote,
  type CurationNoteScope,
} from "../lib/curationApi";
import { getErrorMessage } from "../lib/error";

export interface CurationNoteEditorProps {
  scope: CurationNoteScope;
  targetKey: string;
  note: string | null | undefined;
  variant?: "inline" | "card";
  label?: string;
  placeholder?: string;
  disabled?: boolean;
  onSaved?: (note: string | null) => void;
  className?: string;
}

function defaultLabelKey(scope: CurationNoteScope): string {
  switch (scope) {
    case "pack":
      return "curationNote.scopeLabel.pack";
    case "preset":
      return "curationNote.scopeLabel.preset";
    case "skill":
    default:
      return "curationNote.scopeLabel.skill";
  }
}

export function CurationNoteEditor({
  scope,
  targetKey,
  note,
  variant = "card",
  label,
  placeholder,
  disabled = false,
  onSaved,
  className = "",
}: CurationNoteEditorProps) {
  const { t } = useTranslation();
  const textareaId = useId();

  const normalizedNote = note?.trim() ? note : "";
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(normalizedNote);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Guard in-flight saves/clears against switching targets while a request is pending.
  const requestGenRef = useRef(0);
  const activeTargetRef = useRef({ scope, targetKey });
  const prevTargetRef = useRef({ scope, targetKey });

  useEffect(() => {
    activeTargetRef.current = { scope, targetKey };
    const targetChanged =
      prevTargetRef.current.scope !== scope ||
      prevTargetRef.current.targetKey !== targetKey;

    if (targetChanged) {
      prevTargetRef.current = { scope, targetKey };
      requestGenRef.current += 1;
      setEditing(false);
      setBusy(false);
      setError(null);
      setDraft(normalizedNote);
    } else if (!editing && !busy) {
      setDraft(normalizedNote);
    }
  }, [scope, targetKey, normalizedNote, editing, busy]);

  const trimmedDraft = draft.trim();
  const charCount = [...trimmedDraft].length;
  const isOverLimit = charCount > MAX_CURATION_NOTE_CHARS;
  const hasPersistedNote = normalizedNote.length > 0;
  const resolvedLabel = label ?? t(defaultLabelKey(scope));
  const resolvedPlaceholder = placeholder ?? t("curationNote.placeholder");
  const canSubmitSave = !disabled && !busy && !isOverLimit;

  const isCurrentRequest = (
    gen: number,
    reqScope: CurationNoteScope,
    reqTargetKey: string,
  ) =>
    requestGenRef.current === gen &&
    activeTargetRef.current.scope === reqScope &&
    activeTargetRef.current.targetKey === reqTargetKey;

  const handleOpenEdit = () => {
    if (disabled || busy) return;
    setDraft(normalizedNote);
    setError(null);
    setEditing(true);
  };

  const handleCancel = () => {
    if (busy) return;
    setDraft(normalizedNote);
    setError(null);
    setEditing(false);
  };

  const handleSave = async () => {
    if (!canSubmitSave) return;

    const reqScope = scope;
    const reqTargetKey = targetKey;
    const gen = ++requestGenRef.current;

    // Saving an empty draft with no existing note is a local cancel.
    if (!trimmedDraft && !hasPersistedNote) {
      setError(null);
      setEditing(false);
      return;
    }

    setBusy(true);
    setError(null);
    try {
      let persisted: string | null;
      if (!trimmedDraft) {
        await clearCurationNote(reqScope, reqTargetKey);
        persisted = null;
      } else {
        const record = await setCurationNote(reqScope, reqTargetKey, trimmedDraft);
        persisted = record.note;
      }

      dispatchCurationNotesChanged({
        scope: reqScope,
        targetKey: reqTargetKey,
        note: persisted,
      });

      if (!isCurrentRequest(gen, reqScope, reqTargetKey)) return;
      setDraft(persisted ?? "");
      setEditing(false);
      onSaved?.(persisted);
    } catch (err) {
      if (!isCurrentRequest(gen, reqScope, reqTargetKey)) return;
      setError(getErrorMessage(err, t("curationNote.saveFailed")));
    } finally {
      if (isCurrentRequest(gen, reqScope, reqTargetKey)) {
        setBusy(false);
      }
    }
  };

  const handleClear = async () => {
    if (disabled || busy || !hasPersistedNote) return;

    const reqScope = scope;
    const reqTargetKey = targetKey;
    const gen = ++requestGenRef.current;

    setBusy(true);
    setError(null);
    try {
      await clearCurationNote(reqScope, reqTargetKey);
      dispatchCurationNotesChanged({
        scope: reqScope,
        targetKey: reqTargetKey,
        note: null,
      });

      if (!isCurrentRequest(gen, reqScope, reqTargetKey)) return;
      setDraft("");
      setEditing(false);
      onSaved?.(null);
    } catch (err) {
      if (!isCurrentRequest(gen, reqScope, reqTargetKey)) return;
      setError(getErrorMessage(err, t("curationNote.clearFailed")));
    } finally {
      if (isCurrentRequest(gen, reqScope, reqTargetKey)) {
        setBusy(false);
      }
    }
  };

  const containerClass =
    variant === "card"
      ? `rounded-xl border border-border-subtle bg-surface p-3 ${className}`
      : `rounded-lg ${className}`;

  if (!editing) {
    if (!hasPersistedNote) {
      return (
        <div className={containerClass} data-testid="curation-note-editor">
          <div className="flex items-center justify-between gap-2">
            {variant === "card" && (
              <span className="inline-flex items-center gap-1.5 text-[12px] font-medium text-muted">
                <StickyNote className="h-3.5 w-3.5" aria-hidden="true" />
                {resolvedLabel}
              </span>
            )}
            <button
              type="button"
              onClick={handleOpenEdit}
              disabled={disabled}
              className="inline-flex items-center gap-1.5 rounded-md px-2 py-1 text-[12px] text-muted transition-colors hover:bg-surface-hover hover:text-primary disabled:opacity-50"
            >
              <StickyNote className="h-3.5 w-3.5" aria-hidden="true" />
              {t("curationNote.addButton")}
            </button>
          </div>
          {error && (
            <p
              role="alert"
              className="mt-2 rounded-lg border border-red-500/20 bg-red-500/10 px-2.5 py-1.5 text-[12px] text-red-600 dark:text-red-400"
            >
              {error}
            </p>
          )}
        </div>
      );
    }

    return (
      <div className={containerClass} data-testid="curation-note-editor">
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0 flex-1">
            {variant === "card" && (
              <div className="mb-1 inline-flex items-center gap-1.5 text-[12px] font-medium text-muted">
                <StickyNote className="h-3.5 w-3.5" aria-hidden="true" />
                {resolvedLabel}
              </div>
            )}
            <p className="whitespace-pre-wrap break-words text-[13px] text-primary">
              {normalizedNote}
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              onClick={handleOpenEdit}
              disabled={disabled || busy}
              aria-label={t("curationNote.editAria", { label: resolvedLabel })}
              className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[12px] text-muted transition-colors hover:bg-surface-hover hover:text-primary disabled:opacity-50"
            >
              <Pencil className="h-3.5 w-3.5" aria-hidden="true" />
              {t("curationNote.editButton")}
            </button>
            <button
              type="button"
              onClick={handleClear}
              disabled={disabled || busy}
              aria-label={t("curationNote.clearAria", { label: resolvedLabel })}
              className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[12px] text-muted transition-colors hover:bg-surface-hover hover:text-red-600 dark:hover:text-red-400 disabled:opacity-50"
            >
              <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
              {t("curationNote.clearButton")}
            </button>
          </div>
        </div>
        {error && (
          <p
            role="alert"
            className="mt-2 rounded-lg border border-red-500/20 bg-red-500/10 px-2.5 py-1.5 text-[12px] text-red-600 dark:text-red-400"
          >
            {error}
          </p>
        )}
      </div>
    );
  }

  return (
    <div className={containerClass} data-testid="curation-note-editor">
      <div className="mb-1.5 flex items-center justify-between gap-2">
        <label
          htmlFor={textareaId}
          className="inline-flex items-center gap-1.5 text-[12px] font-medium text-secondary"
        >
          <StickyNote className="h-3.5 w-3.5" aria-hidden="true" />
          {resolvedLabel}
        </label>
        <span
          className={`text-[11px] tabular-nums ${
            isOverLimit ? "text-red-600 dark:text-red-400 font-medium" : "text-muted"
          }`}
          data-testid="curation-note-char-count"
        >
          {t("curationNote.charCount", {
            count: charCount,
            max: MAX_CURATION_NOTE_CHARS,
          })}
        </span>
      </div>

      <textarea
        id={textareaId}
        value={draft}
        onChange={(event) => {
          setDraft(event.target.value);
          if (error) setError(null);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") {
            event.preventDefault();
            handleCancel();
          } else if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
            event.preventDefault();
            void handleSave();
          }
        }}
        placeholder={resolvedPlaceholder}
        disabled={disabled || busy}
        rows={variant === "inline" ? 2 : 3}
        aria-invalid={isOverLimit || Boolean(error)}
        className="w-full resize-y rounded-lg border border-border-subtle bg-surface px-2.5 py-2 text-[13px] text-primary placeholder:text-muted focus:border-accent focus:outline-none disabled:opacity-50"
      />

      {isOverLimit && (
        <p
          role="alert"
          className="mt-1.5 text-[12px] text-red-600 dark:text-red-400"
        >
          {t("curationNote.tooLong", { max: MAX_CURATION_NOTE_CHARS })}
        </p>
      )}

      {error && (
        <p
          role="alert"
          className="mt-1.5 rounded-lg border border-red-500/20 bg-red-500/10 px-2.5 py-1.5 text-[12px] text-red-600 dark:text-red-400"
        >
          {error}
        </p>
      )}

      <div className="mt-2 flex items-center justify-between gap-2">
        <div>
          {hasPersistedNote && (
            <button
              type="button"
              onClick={handleClear}
              disabled={disabled || busy}
              className="inline-flex items-center gap-1 rounded-lg px-2.5 py-1 text-[12px] text-muted transition-colors hover:bg-surface-hover hover:text-red-600 dark:hover:text-red-400 disabled:opacity-50"
            >
              <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
              {t("curationNote.clearButton")}
            </button>
          )}
        </div>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={handleCancel}
            disabled={busy}
            className="rounded-lg border border-border-subtle px-2.5 py-1 text-[12px] text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            {t("curationNote.cancelButton")}
          </button>
          <button
            type="button"
            onClick={handleSave}
            disabled={!canSubmitSave}
            className="rounded-lg bg-accent px-3 py-1 text-[12px] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
          >
            {busy ? t("curationNote.saving") : t("curationNote.saveButton")}
          </button>
        </div>
      </div>
    </div>
  );
}
