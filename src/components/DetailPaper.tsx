import type { ReactNode } from "react";
import { Loader2, type LucideIcon } from "lucide-react";
import { cn } from "../utils";

/** Elevated document card inside a DetailSheet main column. */
export function DetailPaper({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return <div className={cn("app-panel shadow-card px-6 py-5", className)}>{children}</div>;
}

/** Empty, failed, or loading placeholder inside a detail sheet. */
export function DetailEmptyState({
  icon,
  text,
  loading = false,
}: {
  icon?: LucideIcon;
  text: string;
  loading?: boolean;
}) {
  const Icon = loading ? Loader2 : icon;
  return (
    <div className="flex flex-col items-center gap-2 py-12 text-center">
      {Icon && <Icon className={cn("h-5 w-5 text-faint", loading && "animate-spin")} />}
      <p className="text-[13px] text-muted">{text}</p>
    </div>
  );
}

/** A DetailEmptyState wrapped in a DetailPaper card. */
export function DetailEmptyPaper(props: {
  icon?: LucideIcon;
  text: string;
  loading?: boolean;
}) {
  return (
    <DetailPaper>
      <DetailEmptyState {...props} />
    </DetailPaper>
  );
}
