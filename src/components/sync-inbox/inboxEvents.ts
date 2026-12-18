export interface OpenSyncInboxDetail {
  targetId?: string | null;
}

const OPEN_EVENT = "skills-manager:sync-inbox-open";
const CHANGED_EVENT = "skills-manager:sync-inbox-changed";

export function openSyncInbox(options?: OpenSyncInboxDetail): void {
  window.dispatchEvent(
    new CustomEvent<OpenSyncInboxDetail>(OPEN_EVENT, {
      detail: { targetId: options?.targetId ?? null },
    })
  );
}

export function onOpenSyncInbox(
  handler: (detail: OpenSyncInboxDetail) => void
): () => void {
  const listener = (event: Event) => {
    handler((event as CustomEvent<OpenSyncInboxDetail>).detail ?? {});
  };
  window.addEventListener(OPEN_EVENT, listener);
  return () => window.removeEventListener(OPEN_EVENT, listener);
}

export function notifySyncInboxChanged(): void {
  window.dispatchEvent(new CustomEvent(CHANGED_EVENT));
}

export function onSyncInboxChanged(handler: () => void): () => void {
  window.addEventListener(CHANGED_EVENT, handler);
  return () => window.removeEventListener(CHANGED_EVENT, handler);
}
