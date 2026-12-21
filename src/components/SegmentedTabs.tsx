import { useId, useRef } from "react";
import { getSegmentedTabId, getSegmentedTabPanelId } from "../lib/segmentedTabs";
import { cn } from "../utils";

export interface SegmentedTab<K extends string> {
  key: K;
  label: string;
  disabled?: boolean;
  badge?: string | number | null;
}

interface SegmentedTabsProps<K extends string> {
  tabs: SegmentedTab<K>[];
  value: K;
  onChange: (key: K) => void;
  className?: string;
  ariaLabel?: string;
  /** Optional prefix shared with the parent's `role="tabpanel"` element. */
  idPrefix?: string;
}

/**
 * Shared segmented tab strip conforming to the UI spec and WAI-ARIA Tabs
 * keyboard pattern (roving `tabIndex`, Left/Right/Home/End navigation, and
 * linked `aria-controls` panel IDs — `CODEX-W10-W3-8`).
 */
export function SegmentedTabs<K extends string>({
  tabs,
  value,
  onChange,
  className,
  ariaLabel,
  idPrefix,
}: SegmentedTabsProps<K>) {
  const generatedId = useId();
  const prefix = idPrefix ?? generatedId;
  const buttonRefs = useRef<Record<string, HTMLButtonElement | null>>({});

  const enabledTabs = tabs.filter((tab) => !tab.disabled);

  const handleKeyDown = (event: React.KeyboardEvent<HTMLButtonElement>, currentKey: K) => {
    if (enabledTabs.length === 0) return;
    const currentIdx = enabledTabs.findIndex((tab) => tab.key === currentKey);
    if (currentIdx === -1) return;

    let nextTab: SegmentedTab<K> | null = null;
    if (event.key === "ArrowRight") {
      nextTab = enabledTabs[(currentIdx + 1) % enabledTabs.length];
    } else if (event.key === "ArrowLeft") {
      nextTab = enabledTabs[(currentIdx - 1 + enabledTabs.length) % enabledTabs.length];
    } else if (event.key === "Home") {
      nextTab = enabledTabs[0];
    } else if (event.key === "End") {
      nextTab = enabledTabs[enabledTabs.length - 1];
    } else {
      return;
    }

    event.preventDefault();
    if (nextTab.key !== value) {
      onChange(nextTab.key);
    }
    buttonRefs.current[nextTab.key]?.focus();
  };

  return (
    <div
      role="tablist"
      aria-label={ariaLabel}
      className={cn("app-segmented w-fit", className)}
    >
      {tabs.map((tab) => {
        const active = value === tab.key;
        return (
          <button
            key={tab.key}
            ref={(el) => {
              buttonRefs.current[tab.key] = el;
            }}
            id={getSegmentedTabId(prefix, tab.key)}
            type="button"
            role="tab"
            aria-selected={active}
            aria-controls={getSegmentedTabPanelId(prefix, tab.key)}
            tabIndex={active ? 0 : -1}
            disabled={tab.disabled}
            onClick={() => onChange(tab.key)}
            onKeyDown={(event) => handleKeyDown(event, tab.key)}
            className={cn(
              "app-segmented-button inline-flex items-center gap-1.5 py-1.5 text-[12px] disabled:cursor-not-allowed disabled:opacity-50",
              active && "app-segmented-button-active",
            )}
          >
            <span>{tab.label}</span>
            {tab.badge !== undefined && tab.badge !== null && (
              <span className="rounded-full bg-surface-hover px-1.5 py-0.5 text-[11px] font-medium tabular-nums text-muted">
                {tab.badge}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}
