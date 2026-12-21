export interface ResolvedRelativeSkillLink {
  path: string;
  anchor: string | null;
}

export type ClassifiedSkillMarkdownHref =
  | { kind: "external"; href: string }
  | { kind: "anchor"; anchor: string }
  | { kind: "relative"; path: string; anchor: string | null }
  | { kind: "blocked" };

const SCHEME_RE = /^[a-z][a-z0-9+.-]*:/i;
const ALLOWED_EXTERNAL_SCHEME_RE = /^(?:https?:\/\/|mailto:)/i;

function safeDecode(raw: string): string | null {
  try {
    return decodeURIComponent(raw);
  } catch {
    try {
      return decodeURI(raw);
    } catch {
      return null;
    }
  }
}

/**
 * Resolve a Markdown link href relative to `currentFilePath` inside a skill root.
 *
 * Returns `null` for:
 * - empty or anchor-only (`#section`) / query-only (`?q=1`) links
 * - external or dangerous schemes (`http:`, `https:`, `mailto:`, `javascript:`, `data:`, `vbscript:`, `file:`)
 * - protocol-relative (`//host/path`) or root-absolute (`/abs`) paths
 * - paths containing NUL bytes, backslashes, or `..` segments escaping above the skill root
 */
export function resolveRelativeSkillPath(
  currentFilePath: string,
  rawHref: string,
): ResolvedRelativeSkillLink | null {
  const trimmed = rawHref.trim();
  if (
    !trimmed ||
    trimmed.startsWith("#") ||
    trimmed.startsWith("?") ||
    trimmed.startsWith("//") ||
    trimmed.startsWith("/") ||
    trimmed.startsWith("\\") ||
    SCHEME_RE.test(trimmed) ||
    trimmed.includes("\0")
  ) {
    return null;
  }

  let beforeHash = trimmed;
  let anchor: string | null = null;
  const hashIdx = trimmed.indexOf("#");
  if (hashIdx !== -1) {
    beforeHash = trimmed.slice(0, hashIdx);
    const rawAnchor = trimmed.slice(hashIdx + 1).trim();
    anchor = rawAnchor.length > 0 ? rawAnchor : null;
  }

  const queryIdx = beforeHash.indexOf("?");
  const rawPath = queryIdx !== -1 ? beforeHash.slice(0, queryIdx) : beforeHash;
  if (!rawPath) return null;

  const decodedPath = safeDecode(rawPath);
  if (
    !decodedPath ||
    decodedPath.includes("\0") ||
    decodedPath.includes("\\") ||
    decodedPath.startsWith("/") ||
    SCHEME_RE.test(decodedPath)
  ) {
    return null;
  }

  const normalizedCurrent = currentFilePath.replace(/\\/g, "/").replace(/^\/+/, "");
  const baseParts = normalizedCurrent
    .split("/")
    .filter((seg) => seg.length > 0 && seg !== ".")
    .slice(0, -1);

  const parts = [...baseParts];
  for (const segment of decodedPath.split("/")) {
    if (segment === "" || segment === ".") continue;
    if (segment === "..") {
      if (parts.length === 0) return null;
      parts.pop();
    } else {
      parts.push(segment);
    }
  }

  if (parts.length === 0) return null;
  return { path: parts.join("/"), anchor };
}

/**
 * Classify every Markdown link href before rendering so blocked schemes,
 * protocol-relative URLs, and root-escaping relative paths never become
 * navigable `<a href>` targets in the WebView (`CODEX-W10-W3-3`).
 */
export function classifySkillMarkdownHref(
  rawHref: string | undefined,
  currentFilePath = "SKILL.md",
): ClassifiedSkillMarkdownHref {
  if (!rawHref) return { kind: "blocked" };
  const trimmed = rawHref.trim();
  if (!trimmed || trimmed.includes("\0")) return { kind: "blocked" };

  if (trimmed.startsWith("#")) {
    const anchor = trimmed.slice(1).trim();
    return anchor ? { kind: "anchor", anchor } : { kind: "blocked" };
  }

  if (trimmed.startsWith("//")) {
    return { kind: "blocked" };
  }

  if (ALLOWED_EXTERNAL_SCHEME_RE.test(trimmed)) {
    return { kind: "external", href: trimmed };
  }

  if (SCHEME_RE.test(trimmed) || trimmed.startsWith("/") || trimmed.startsWith("\\")) {
    return { kind: "blocked" };
  }

  const resolved = resolveRelativeSkillPath(currentFilePath, trimmed);
  if (!resolved) {
    return { kind: "blocked" };
  }
  return { kind: "relative", path: resolved.path, anchor: resolved.anchor };
}

/** Convenience check returning just the normalized path relative to `SKILL.md`, or `null`. */
export function relativeLinkPath(href: string | undefined): string | null {
  if (!href) return null;
  return resolveRelativeSkillPath("SKILL.md", href)?.path ?? null;
}
