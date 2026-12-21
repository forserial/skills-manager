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
}

/** Shared segmented tab strip conforming to the UI spec. */
export function SegmentedTabs<K extends string>({
  tabs,
  value,
  onChange,
  className,
  ariaLabel,
}: SegmentedTabsProps<K>) {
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
            type="button"
            role="tab"
            aria-selected={active}
            disabled={tab.disabled}
            onClick={() => onChange(tab.key)}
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
