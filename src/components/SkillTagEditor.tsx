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
  /** Called after tags persist for the active `skillId`. Return `true` (or a Promise resolving to `true`) once an authoritative parent refresh has committed. */
  onChanged?: (nextTags: string[]) => Promise<boolean | void> | boolean | void;
  className?: string;
}

const EMPTY_TAG_SEQ_MAP: ReadonlyMap<string, number> = new Map();

function computeWorkingTags(
  baseTags: readonly string[],
  pendingAdded: ReadonlyMap<string, number>,
  pendingRemoved: ReadonlyMap<string, number>,
): string[] {
  const seen = new Set<string>();
  const merged: string[] = [];

  for (const tag of baseTags) {
    if (pendingRemoved.has(tag) || seen.has(tag)) continue;
    seen.add(tag);
    merged.push(tag);
  }
  for (const tag of pendingAdded.keys()) {
    if (seen.has(tag)) continue;
    seen.add(tag);
    merged.push(tag);
  }

  return merged;
}

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    value != null &&
    (typeof value === "object" || typeof value === "function") &&
    typeof (value as PromiseLike<unknown>).then === "function"
  );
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
  const [, setDeltaVersion] = useState(0);

  const inputRef = useRef<HTMLInputElement>(null);
  const requestGenRef = useRef(0);
  const saveSeqRef = useRef(0);
  const activeSkillIdRef = useRef(skillId);
  const propsTagsRef = useRef<string[]>(tags);
  const pendingAddedRef = useRef<Map<string, number>>(new Map());
  const pendingRemovedRef = useRef<Map<string, number>>(new Map());

  propsTagsRef.current = tags;

  useEffect(() => {
    if (activeSkillIdRef.current !== skillId) {
      activeSkillIdRef.current = skillId;
      requestGenRef.current += 1;
      saveSeqRef.current += 1;
      pendingAddedRef.current.clear();
      pendingRemovedRef.current.clear();
      setDeltaVersion((v) => v + 1);
      setEditing(false);
      setInputValue("");
      setBusy(false);
      setError(null);
      return;
    }

    // Reconcile pending local deltas against incoming `props.tags` using
    // order-independent set membership so sorted server readbacks and
    // concurrent external tag additions are always preserved (`CODEX-W10-W3-1`).
    const propsTagSet = new Set(tags);
    let pruned = false;

    for (const tag of Array.from(pendingAddedRef.current.keys())) {
      if (propsTagSet.has(tag)) {
        pendingAddedRef.current.delete(tag);
        pruned = true;
      }
    }
    for (const tag of Array.from(pendingRemovedRef.current.keys())) {
      if (!propsTagSet.has(tag)) {
        pendingRemovedRef.current.delete(tag);
        pruned = true;
      }
    }

    if (pruned) {
      setDeltaVersion((v) => v + 1);
    }
  }, [skillId, tags]);

  const effectiveAdded =
    activeSkillIdRef.current === skillId ? pendingAddedRef.current : EMPTY_TAG_SEQ_MAP;
  const effectiveRemoved =
    activeSkillIdRef.current === skillId ? pendingRemovedRef.current : EMPTY_TAG_SEQ_MAP;
  const displayedTags = computeWorkingTags(tags, effectiveAdded, effectiveRemoved);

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

  const persistTags = async (
    nextTags: string[],
    delta: { kind: "add" | "remove"; tag: string },
  ) => {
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

      const saveSeq = ++saveSeqRef.current;
      if (delta.kind === "add") {
        pendingAddedRef.current.set(delta.tag, saveSeq);
        pendingRemovedRef.current.delete(delta.tag);
      } else {
        pendingRemovedRef.current.set(delta.tag, saveSeq);
        pendingAddedRef.current.delete(delta.tag);
      }
      setDeltaVersion((v) => v + 1);
      setInputValue("");

      const changedResult = onChanged?.(nextTags);
      if (isPromiseLike(changedResult)) {
        void Promise.resolve(changedResult).then(
          (settledValue) => {
            // Prune only when the parent explicitly confirms an authoritative
            // snapshot committed (`=== true`). A failed refresh returning `false`
            // (or void/rejected callbacks) keeps pending edits safe (`CODEX-W10-W3-1`).
            if (settledValue !== true || activeSkillIdRef.current !== reqSkillId) {
              return;
            }
            let pruned = false;
            for (const [tag, entrySeq] of Array.from(pendingAddedRef.current.entries())) {
              if (entrySeq <= saveSeq) {
                pendingAddedRef.current.delete(tag);
                pruned = true;
              }
            }
            for (const [tag, entrySeq] of Array.from(pendingRemovedRef.current.entries())) {
              if (entrySeq <= saveSeq) {
                pendingRemovedRef.current.delete(tag);
                pruned = true;
              }
            }
            if (pruned) {
              setDeltaVersion((v) => v + 1);
            }
          },
          () => {},
        );
      }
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
    const baseTags = computeWorkingTags(
      propsTagsRef.current,
      pendingAddedRef.current,
      pendingRemovedRef.current,
    );
    if (baseTags.includes(raw)) {
      setInputValue("");
      setError(null);
      return;
    }
    await persistTags([...baseTags, raw], { kind: "add", tag: raw });
  };

  const handleRemoveTag = async (tagToRemove: string) => {
    if (disabled || busy) return;
    const baseTags = computeWorkingTags(
      propsTagsRef.current,
      pendingAddedRef.current,
      pendingRemovedRef.current,
    );
    await persistTags(
      baseTags.filter((tag) => tag !== tagToRemove),
      { kind: "remove", tag: tagToRemove },
    );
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
