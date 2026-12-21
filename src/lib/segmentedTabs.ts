export function getSegmentedTabId(idPrefix: string, key: string): string {
  return `${idPrefix}-tab-${key}`;
}

export function getSegmentedTabPanelId(idPrefix: string, key: string): string {
  return `${idPrefix}-panel-${key}`;
}
