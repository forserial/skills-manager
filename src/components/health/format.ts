/** An RFC 3339 time in the user's locale, or the text itself if it does not parse. */
export function formatTime(iso: string): string {
  const date = new Date(iso);
  return Number.isNaN(date.getTime()) ? iso : date.toLocaleString();
}

/** The first twelve characters of a revision, as `git log --oneline` shows it. */
export function shortRevision(revision: string): string {
  return revision.slice(0, 12);
}

export const BUTTON_CLASS =
  "inline-flex h-8 items-center gap-1.5 rounded-lg border border-border bg-surface-hover px-2.5 " +
  "text-[13px] font-medium text-tertiary transition-colors hover:bg-surface-active disabled:opacity-50";

export const INPUT_CLASS =
  "h-8 w-full rounded-lg border border-border bg-surface px-2.5 text-[13px] text-primary " +
  "outline-none focus:border-accent-border";
