import type { TagFacetKind } from "./curationApi";
import type { ManagedSkill } from "./tauri";

export type KnownTagFacet = "domain" | "workflow" | "origin";
export type TagFacetGroupKey = TagFacetKind | "unfaceted";

export const TAG_FACET_GROUP_ORDER: readonly TagFacetGroupKey[] = [
  "domain",
  "workflow",
  "origin",
  "custom",
  "unfaceted",
];

const KNOWN_FACET_SET: ReadonlySet<string> = new Set<KnownTagFacet>([
  "domain",
  "workflow",
  "origin",
]);

// Matches Rust `core::tag_facets::is_valid_custom_prefix`:
// lowercase ASCII letter or digit followed by lowercase ASCII letters, digits, `-`, or `_`.
const CUSTOM_FACET_PREFIX_RE = /^[a-z0-9][a-z0-9_-]*$/;

function hasControlChar(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}

export interface ParsedTagFacet {
  raw: string;
  facet: TagFacetKind | null;
  customFacet: string | null;
  value: string;
  isPrefixed: boolean;
}

export interface TagFacetGroup {
  key: TagFacetGroupKey;
  tags: ParsedTagFacet[];
}

export function isValidCustomFacetPrefix(prefix: string): boolean {
  return CUSTOM_FACET_PREFIX_RE.test(prefix.trim());
}

/**
 * Parse a persisted tag into its explicit facet and display value, mirroring
 * Rust `core::tag_facets::parse_tag` while distinguishing unprefixed tags
 * (`facet: null`) for UI facet grouping.
 */
export function parseTagFacet(raw: string): ParsedTagFacet {
  const trimmed = raw.trim();
  if (!trimmed) {
    return {
      raw: "",
      facet: null,
      customFacet: null,
      value: "",
      isPrefixed: false,
    };
  }

  const colonIndex = trimmed.indexOf(":");
  if (colonIndex !== -1) {
    const prefix = trimmed.slice(0, colonIndex).trim();
    const value = trimmed.slice(colonIndex + 1).trim();
    if (prefix.length > 0 && value.length > 0) {
      const lowerPrefix = prefix.toLowerCase();
      if (KNOWN_FACET_SET.has(lowerPrefix)) {
        return {
          raw: trimmed,
          facet: lowerPrefix as KnownTagFacet,
          customFacet: null,
          value,
          isPrefixed: true,
        };
      }
      if (CUSTOM_FACET_PREFIX_RE.test(prefix)) {
        return {
          raw: trimmed,
          facet: "custom",
          customFacet: prefix,
          value,
          isPrefixed: true,
        };
      }
    }
  }

  return {
    raw: trimmed,
    facet: null,
    customFacet: null,
    value: trimmed,
    isPrefixed: false,
  };
}

/**
 * Validate whether `raw` is acceptable as a persisted tag in `skill_tags` and
 * `core::tag_facets::parse_tag` (non-empty after trim, no control characters,
 * and if a colon is present, both prefix and value are valid).
 */
export function isValidTagString(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || hasControlChar(trimmed)) {
    return false;
  }
  const colonIndex = trimmed.indexOf(":");
  if (colonIndex === -1) {
    return true;
  }
  const prefix = trimmed.slice(0, colonIndex).trim();
  const value = trimmed.slice(colonIndex + 1).trim();
  if (!prefix || !value) {
    return false;
  }
  const lowerPrefix = prefix.toLowerCase();
  return KNOWN_FACET_SET.has(lowerPrefix) || CUSTOM_FACET_PREFIX_RE.test(prefix);
}

/**
 * Format a facet and value into a canonical persisted tag string matching
 * Rust `core::tag_facets::format_faceted_tag`.
 */
export function formatFacetedTag(
  facet: TagFacetKind | null,
  value: string,
  customFacet?: string | null,
): string {
  const trimmedValue = value.trim();
  if (!trimmedValue || hasControlChar(trimmedValue)) {
    throw new Error("Tag value cannot be empty or contain control characters");
  }

  if (facet === null) {
    if (!isValidTagString(trimmedValue)) {
      throw new Error(`Invalid tag syntax: ${trimmedValue}`);
    }
    return trimmedValue;
  }

  if (facet === "custom") {
    const trimmedCustom = (customFacet ?? "").trim();
    if (!CUSTOM_FACET_PREFIX_RE.test(trimmedCustom)) {
      throw new Error(`Invalid custom facet prefix: ${trimmedCustom}`);
    }
    return `${trimmedCustom}:${trimmedValue}`;
  }

  return `${facet}:${trimmedValue}`;
}

function compareParsedTags(a: ParsedTagFacet, b: ParsedTagFacet): number {
  if (a.facet === "custom" && b.facet === "custom") {
    const prefixCmp = (a.customFacet ?? "").localeCompare(
      b.customFacet ?? "",
      "en",
      { sensitivity: "base" },
    );
    if (prefixCmp !== 0) return prefixCmp;
  }
  const valCmp = a.value.localeCompare(b.value, "en", { sensitivity: "base" });
  if (valCmp !== 0) return valCmp;
  return a.raw < b.raw ? -1 : a.raw > b.raw ? 1 : 0;
}

/**
 * Group a collection of tags into deterministic sorted facet buckets
 * (`domain`, `workflow`, `origin`, `custom`, `unfaceted`), omitting empty groups.
 */
export function groupTagsByFacet(tags: Iterable<string>): TagFacetGroup[] {
  const seen = new Set<string>();
  const buckets = new Map<TagFacetGroupKey, ParsedTagFacet[]>();
  for (const key of TAG_FACET_GROUP_ORDER) {
    buckets.set(key, []);
  }

  for (const raw of tags) {
    const trimmed = raw.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    const parsed = parseTagFacet(trimmed);
    const bucketKey: TagFacetGroupKey = parsed.facet ?? "unfaceted";
    buckets.get(bucketKey)!.push(parsed);
  }

  const groups: TagFacetGroup[] = [];
  for (const key of TAG_FACET_GROUP_ORDER) {
    const entries = buckets.get(key)!;
    if (entries.length === 0) continue;
    entries.sort(compareParsedTags);
    groups.push({ key, tags: entries });
  }
  return groups;
}

/** Compute per-tag distinct skill counts across a list of skills. */
export function countSkillsByTag(
  skills: readonly Pick<ManagedSkill, "tags">[],
): Map<string, number> {
  const counts = new Map<string, number>();
  for (const skill of skills) {
    const uniqueOnSkill = new Set<string>();
    for (const raw of skill.tags) {
      const trimmed = raw.trim();
      if (!trimmed || uniqueOnSkill.has(trimmed)) continue;
      uniqueOnSkill.add(trimmed);
      counts.set(trimmed, (counts.get(trimmed) ?? 0) + 1);
    }
  }
  return counts;
}
