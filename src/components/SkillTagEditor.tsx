import { useEffect, useMemo, useRef, useState } from "react";
import { Plus, Tag, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { setSkillTags } from "../lib/tauri";
import { getErrorMessage } from "../lib/error";
import {
  isValidTagString,
  parseTagFacet,
  type KnownTagFacet,
} from "../lib/tagFacets";
import { cn } from "../utils";

export interface SkillTagEditorProps {
  skillId: string;
  tags: string[];
  allTags?: string[];
  disabled?: boolean;
  /** Optional custom persistence callback; defaults to `setSkillTags(skillId, nextTags)`. */
  onSaveTags?: (nextTags: string[]) => Promise<void> | void;
  /** Called after tags persist for the active `skillId`. */
  onChanged?: (nextTags: string[]) => void;
  className?: string;
}

const FACET_QUICK_PREFIXES: readonly KnownTagFacet[] = [
  "domain",
  "workflow",
  "origin",
];

function facetChipClasses(rawTag: string): string {
  const parsed = parseTagFacet(rawTag);
  switch (parsed.facet) {
    case "domain":
      return "bg-blue-500/15 text-blue-600 dark:text-blue-400";
    case "workflow":
      return "bg-amber-500/15 text-amber-600 dark:text-amber-400";
    case "origin":
      return "bg-violet-500/15 text-violet-600 dark:text-violet-400";
    case "custom":
      return "bg-cyan-500/15 text-cyan-600 dark:text-cyan-400";
    default:
      return "bg-surface-hover text-secondary";
  }
}

/**
 * Facet-aware skill tag editor supporting `domain:`, `workflow:`, `origin:`,
 * custom `facet:value`, and unfaceted tags with library autocomplete and
 * per-skill in-flight mutation guards.
 */
export function SkillTagEditor({
  skillId,
  tags,
  allTags = [],
  disabled = false,
  onSaveTags,
  onChanged,
  className,
}: SkillTagEditorProps) {
  const { t } = useTranslation();
  const [editing, setEditing] = useState(false);
  const [inputValue, setInputValue] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [acknowledgedTags, setAcknowledgedTags] = useState<string[]>(tags);

  const inputRef = useRef<HTMLInputElement>(null);
  const requestGenRef = useRef(0);
  const activeSkillIdRef = useRef(skillId);
  const acknowledgedTagsRef = useRef<string[]>(tags);
  const prevPropsTagsKeyRef = useRef(JSON.stringify(tags));
  const pendingLocalSyncRef = useRef(false);

  const propsTagsKey = JSON.stringify(tags);

  useEffect(() => {
    if (activeSkillIdRef.current !== skillId) {
      activeSkillIdRef.current = skillId;
      requestGenRef.current += 1;
      pendingLocalSyncRef.current = false;
      acknowledgedTagsRef.current = tags;
      prevPropsTagsKeyRef.current = propsTagsKey;
      setAcknowledgedTags(tags);
      setEditing(false);
      setInputValue("");
      setBusy(false);
      setError(null);
      return;
    }

    // Reconcile incoming `props.tags` only when the parent actually delivered
    // a new snapshot (or once it catches up to our latest acknowledged local
    // edit), so sequential edits before parent refresh finishes build on the
    // latest acknowledged tag list (`CODEX-W10-W3-1`).
    if (propsTagsKey !== prevPropsTagsKeyRef.current) {
      prevPropsTagsKeyRef.current = propsTagsKey;
      const ackKey = JSON.stringify(acknowledgedTagsRef.current);
      if (!pendingLocalSyncRef.current || propsTagsKey === ackKey) {
        pendingLocalSyncRef.current = false;
        acknowledgedTagsRef.current = tags;
        setAcknowledgedTags(tags);
      }
    }
  }, [skillId, tags, propsTagsKey]);

  const displayedTags = acknowledgedTags;

  const suggestions = useMemo(() => {
    const existing = new Set(displayedTags);
    const needle = inputValue.trim().toLowerCase();
    const seen = new Set<string>();
    const filtered: string[] = [];
    for (const candidate of allTags) {
      const trimmed = candidate.trim();
      if (!trimmed || existing.has(trimmed) || seen.has(trimmed)) continue;
      if (needle && !trimmed.toLowerCase().includes(needle)) continue;
      seen.add(trimmed);
      filtered.push(trimmed);
      if (filtered.length >= 12) break;
    }
    return filtered;
  }, [allTags, displayedTags, inputValue]);

  const persistTags = async (nextTags: string[]) => {
    const reqSkillId = skillId;
    const gen = ++requestGenRef.current;

    setBusy(true);
    setError(null);
    try {
      if (onSaveTags) {
        await onSaveTags(nextTags);
      } else {
        await setSkillTags(reqSkillId, nextTags);
      }
      if (requestGenRef.current !== gen || activeSkillIdRef.current !== reqSkillId) {
        return;
      }
      acknowledgedTagsRef.current = nextTags;
      pendingLocalSyncRef.current = JSON.stringify(nextTags) !== prevPropsTagsKeyRef.current;
      setAcknowledgedTags(nextTags);
      setInputValue("");
      onChanged?.(nextTags);
    } catch (err) {
      if (requestGenRef.current !== gen || activeSkillIdRef.current !== reqSkillId) {
        return;
      }
      setError(
        getErrorMessage(
          err,
          t("skillTags.saveFailed", { defaultValue: "Failed to update tags." }),
        ),
      );
    } finally {
      if (requestGenRef.current === gen && activeSkillIdRef.current === reqSkillId) {
        setBusy(false);
      }
    }
  };

  const handleAddTag = async (explicitTag?: string) => {
    if (disabled || busy) return;
    const raw = (explicitTag ?? inputValue).trim();
    if (!raw) {
      setEditing(false);
      setError(null);
      return;
    }
    if (!isValidTagString(raw)) {
      setError(
        t("skillTags.invalidTag", {
          defaultValue: "Enter a valid tag or facet:value (for example domain:rust).",
        }),
      );
      return;
    }
    const baseTags = acknowledgedTagsRef.current;
    if (baseTags.includes(raw)) {
      setInputValue("");
      setError(null);
      return;
    }
    await persistTags([...baseTags, raw]);
  };

  const handleRemoveTag = async (tagToRemove: string) => {
    if (disabled || busy) return;
    const baseTags = acknowledgedTagsRef.current;
    await persistTags(baseTags.filter((tag) => tag !== tagToRemove));
  };

  const applyPrefixChip = (facet: KnownTagFacet) => {
    const trimmed = inputValue.trim();
    const colonIdx = trimmed.indexOf(":");
    const tail = colonIdx !== -1 ? trimmed.slice(colonIdx + 1).trim() : trimmed;
    setInputValue(`${facet}:${tail}`);
    setError(null);
    inputRef.current?.focus();
  };

  return (
    <div data-testid="skill-tag-editor" className={cn("space-y-2", className)}>
      <div className="flex flex-wrap items-center gap-1.5">
        {displayedTags.map((tag) => {
          const parsed = parseTagFacet(tag);
          return (
            <span
              key={tag}
              data-testid={`skill-tag-chip-${tag}`}
              className={cn(
                "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium",
                facetChipClasses(tag),
              )}
            >
              {parsed.isPrefixed ? (
                <span>
                  <span className="opacity-75">
                    {parsed.customFacet ?? parsed.facet}:
                  </span>
                  {parsed.value}
                </span>
              ) : (
                <span>{tag}</span>
              )}
              {!disabled && (
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void handleRemoveTag(tag)}
                  aria-label={t("skillTags.removeAria", {
                    defaultValue: "Remove tag {{tag}}",
                    tag,
                  })}
                  className="inline-flex rounded-full p-0.5 opacity-70 transition-opacity hover:opacity-100 disabled:opacity-40"
                >
                  <X className="h-2.5 w-2.5" aria-hidden="true" />
                </button>
              )}
            </span>
          );
        })}

        {!editing && !disabled && (
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              setEditing(true);
              setError(null);
            }}
            data-testid="skill-tag-add-btn"
            className="inline-flex items-center gap-1 rounded-full border border-dashed border-border-subtle px-2 py-0.5 text-[11px] text-muted transition-colors hover:border-accent hover:text-primary disabled:opacity-50"
          >
            <Plus className="h-3 w-3" aria-hidden="true" />
            {displayedTags.length === 0
              ? t("skillTags.addFirst", { defaultValue: "Add tag" })
              : t("skillTags.addShort", { defaultValue: "Tag" })}
          </button>
        )}
      </div>

      {editing && (
        <div className="space-y-1.5 rounded-lg border border-border-subtle bg-bg-secondary/60 p-2">
          <div className="flex flex-wrap items-center gap-1">
            <Tag className="h-3 w-3 text-muted" aria-hidden="true" />
            {FACET_QUICK_PREFIXES.map((facet) => (
              <button
                key={facet}
                type="button"
                disabled={busy}
                onClick={() => applyPrefixChip(facet)}
                data-testid={`skill-tag-prefix-${facet}`}
                className="rounded-full bg-surface-hover px-2 py-0.5 text-[11px] font-medium text-secondary transition-colors hover:text-primary disabled:opacity-50"
              >
                {facet}:
              </button>
            ))}
          </div>

          <div className="flex items-center gap-1.5">
            <input
              ref={inputRef}
              type="text"
              value={inputValue}
              disabled={busy}
              onChange={(e) => {
                setInputValue(e.target.value);
                if (error) setError(null);
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  void handleAddTag();
                } else if (e.key === "Escape") {
                  e.preventDefault();
                  setEditing(false);
                  setInputValue("");
                  setError(null);
                }
              }}
              placeholder={t("skillTags.inputPlaceholder", {
                defaultValue: "domain:rust or tag name…",
              })}
              aria-label={t("skillTags.inputAria", { defaultValue: "Add tag" })}
              autoCapitalize="none"
              autoCorrect="off"
              autoComplete="off"
              spellCheck={false}
              autoFocus
              className="min-w-0 flex-1 rounded-lg border border-border-subtle bg-surface px-2 py-1 text-[12px] text-primary placeholder:text-muted focus:border-accent focus:outline-none disabled:opacity-50"
            />
            <button
              type="button"
              disabled={busy || !inputValue.trim()}
              onClick={() => void handleAddTag()}
              className="rounded-lg bg-accent px-2.5 py-1 text-[12px] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
            >
              {t("skillTags.addConfirm", { defaultValue: "Add" })}
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                setEditing(false);
                setInputValue("");
                setError(null);
              }}
              className="rounded-lg border border-border-subtle px-2 py-1 text-[12px] text-muted hover:bg-surface-hover hover:text-secondary disabled:opacity-50"
            >
              {t("common.cancel", { defaultValue: "Cancel" })}
            </button>
          </div>

          {suggestions.length > 0 && (
            <div
              data-testid="skill-tag-suggestions"
              className="flex flex-wrap gap-1 pt-0.5"
            >
              {suggestions.map((suggestion) => (
                <button
                  key={suggestion}
                  type="button"
                  disabled={busy}
                  onClick={() => void handleAddTag(suggestion)}
                  className="rounded-full border border-border-subtle bg-surface px-2 py-0.5 text-[11px] text-secondary transition-colors hover:border-accent hover:text-primary disabled:opacity-50"
                >
                  {suggestion}
                </button>
              ))}
            </div>
          )}
        </div>
      )}

      {error && (
        <p
          role="alert"
          data-testid="skill-tag-error"
          className="text-[12px] text-red-600 dark:text-red-400"
        >
          {error}
        </p>
      )}
    </div>
  );
}
