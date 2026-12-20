import type { TFunction } from "i18next";
import type {
  CollisionPolicy,
  EffectiveEntryStatus,
  EffectiveLoadActionHint,
  EffectiveLoadReportDto,
  EffectiveSkillEntryDto,
  OwnershipClass,
  PromptListingFormat,
  SurfaceRootKind,
} from "../../lib/effectiveLoadApi";

export type EffectiveLoadFilterKey =
  | "all"
  | "active_visible"
  | "shadowed"
  | "duplicate_loaded"
  | "hidden_dmi"
  | "name_collisions"
  | "link_issues"
  | "vendor_tiers";

export function formatTokenCount(tokens: number): string {
  return tokens.toLocaleString("en-US");
}

export function getCollisionPolicyMeta(
  t: TFunction,
  policy: CollisionPolicy
): { label: string; title: string; className: string } {
  switch (policy) {
    case "first_wins_by_name":
      return {
        label: t("effectiveLoad.policy.firstWins", {
          defaultValue: "First Wins by Name",
        }),
        title: t("effectiveLoad.policy.firstWinsDesc", {
          defaultValue:
            "Higher-precedence roots shadow lower-precedence skills sharing the same frontmatter name.",
        }),
        className:
          "border-sky-500/30 bg-sky-500/10 text-sky-700 dark:text-sky-300",
      };
    case "loads_all_duplicates":
      return {
        label: t("effectiveLoad.policy.loadsAllDuplicates", {
          defaultValue: "Loads All Duplicates",
        }),
        title: t("effectiveLoad.policy.loadsAllDuplicatesDesc", {
          defaultValue:
            "Duplicate skills across roots are all loaded into the session prompt.",
        }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "namespaced_vendor":
      return {
        label: t("effectiveLoad.policy.namespacedVendor", {
          defaultValue: "Namespaced Vendor",
        }),
        title: t("effectiveLoad.policy.namespacedVendorDesc", {
          defaultValue:
            "Vendor and plugin skills are namespaced and coexist alongside user-root skills.",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
  }
}

export function getPromptFormatLabel(
  t: TFunction,
  format: PromptListingFormat
): string {
  switch (format) {
    case "compact_name_path":
      return t("effectiveLoad.format.compactNamePath", {
        defaultValue: "Compact · Name + Path",
      });
    case "name_desc_path":
      return t("effectiveLoad.format.nameDescPath", {
        defaultValue: "Name + Desc + Path",
      });
  }
}

export function getRootKindMeta(
  t: TFunction,
  rootKind: SurfaceRootKind
): { label: string; className: string } {
  switch (rootKind.kind) {
    case "project_relative":
      return {
        label: t("effectiveLoad.rootKind.project", { defaultValue: "Project" }),
        className:
          "border-blue-500/30 bg-blue-500/10 text-blue-700 dark:text-blue-300",
      };
    case "shared_user_dir":
      return {
        label: t("effectiveLoad.rootKind.shared", {
          defaultValue: "Shared ~/.agents",
        }),
        className:
          "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
      };
    case "global_agent_dir":
      return {
        label: t("effectiveLoad.rootKind.globalAgent", {
          defaultValue: "Global Agent",
        }),
        className: "border-border bg-surface-hover text-secondary",
      };
    case "instance_target_dir":
      return {
        label: t("effectiveLoad.rootKind.instance", {
          defaultValue: "Instance",
        }),
        className:
          "border-teal-500/30 bg-teal-500/10 text-teal-700 dark:text-teal-300",
      };
    case "vendor_system_dir":
      return {
        label: t("effectiveLoad.rootKind.vendorSystem", {
          defaultValue: "Vendor System",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "vendor_synced_dir":
      return {
        label: t("effectiveLoad.rootKind.vendorSynced", {
          defaultValue: "Vendor Synced",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "vendor_antigravity_plugins":
    case "vendor_codex_plugins":
    case "vendor_claude_plugins":
      return {
        label: t("effectiveLoad.rootKind.vendorPlugin", {
          defaultValue: "Vendor Plugin",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "custom_path":
      return {
        label: t("effectiveLoad.rootKind.custom", { defaultValue: "Custom" }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
  }
}

export function getEntryStatusMeta(
  t: TFunction,
  status: EffectiveEntryStatus
): { label: string; className: string } {
  switch (status) {
    case "active":
      return {
        label: t("effectiveLoad.status.active", { defaultValue: "Active" }),
        className:
          "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
      };
    case "shadowed":
      return {
        label: t("effectiveLoad.status.shadowed", { defaultValue: "Shadowed" }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "duplicate_loaded":
      return {
        label: t("effectiveLoad.status.duplicate", {
          defaultValue: "Duplicate",
        }),
        className:
          "border-orange-500/30 bg-orange-500/10 text-orange-700 dark:text-orange-300",
      };
    case "hidden_dmi":
      return {
        label: t("effectiveLoad.status.hiddenDmi", {
          defaultValue: "Hidden · DMI",
        }),
        className:
          "border-slate-500/30 bg-slate-500/10 text-slate-700 dark:text-slate-300",
      };
    case "broken_link":
      return {
        label: t("effectiveLoad.status.brokenLink", {
          defaultValue: "Broken Link",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
      };
    case "foreign_replaced":
      return {
        label: t("effectiveLoad.status.foreignReplaced", {
          defaultValue: "Foreign Replaced",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
      };
  }
}

export function hasStaleDbRecordBadge(
  entry: Pick<
    EffectiveSkillEntryDto,
    "deployment_id" | "is_foreign_replaced" | "status"
  >
): boolean {
  return (
    Boolean(entry.deployment_id) &&
    (entry.is_foreign_replaced || entry.status === "foreign_replaced")
  );
}

export function getOwnerBadgeMeta(
  t: TFunction,
  entry: Pick<
    EffectiveSkillEntryDto,
    | "deployment_id"
    | "owner_hint"
    | "ownership_class"
    | "is_foreign_replaced"
    | "status"
  >
): { label: string; className: string } {
  if (
    entry.deployment_id &&
    !entry.is_foreign_replaced &&
    entry.status !== "foreign_replaced"
  ) {
    return {
      label: t("effectiveLoad.owner.managed", { defaultValue: "Managed" }),
      className: "border-accent-border bg-accent-bg text-accent",
    };
  }

  switch (entry.owner_hint) {
    case "orca":
      return {
        label: t("effectiveLoad.owner.orca", { defaultValue: "Orca" }),
        className:
          "border-sky-500/30 bg-sky-500/10 text-sky-700 dark:text-sky-300",
      };
    case "hindsight":
      return {
        label: t("effectiveLoad.owner.hindsight", { defaultValue: "Hindsight" }),
        className:
          "border-indigo-500/30 bg-indigo-500/10 text-indigo-700 dark:text-indigo-300",
      };
    case "cua-driver":
      return {
        label: t("effectiveLoad.owner.cuaDriver", {
          defaultValue: "cua-driver",
        }),
        className:
          "border-cyan-500/30 bg-cyan-500/10 text-cyan-700 dark:text-cyan-300",
      };
    case "hermes_hub":
      return {
        label: t("effectiveLoad.owner.hermesHub", {
          defaultValue: "Hermes Hub",
        }),
        className:
          "border-teal-500/30 bg-teal-500/10 text-teal-700 dark:text-teal-300",
      };
    case "hermes_bundled":
      return {
        label: t("effectiveLoad.owner.hermesBundled", {
          defaultValue: "Hermes Stock",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "dev_override":
      return {
        label: t("effectiveLoad.owner.devOverride", {
          defaultValue: "Dev Override",
        }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    case "codex_system":
      return {
        label: t("effectiveLoad.owner.codexSystem", {
          defaultValue: "Codex System",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "claude_synced":
      return {
        label: t("effectiveLoad.owner.claudeSynced", {
          defaultValue: "Claude Synced",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "antigravity_plugin":
      return {
        label: t("effectiveLoad.owner.antigravityPlugin", {
          defaultValue: "Antigravity Plugin",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "codex_plugin":
      return {
        label: t("effectiveLoad.owner.codexPlugin", {
          defaultValue: "Codex Plugin",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "claude_plugin":
      return {
        label: t("effectiveLoad.owner.claudePlugin", {
          defaultValue: "Claude Plugin",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "broken_link":
      return {
        label: t("effectiveLoad.owner.brokenLink", {
          defaultValue: "Broken Link",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
      };
    default:
      break;
  }

  if (entry.owner_hint) {
    return {
      label: entry.owner_hint,
      className: "border-border bg-surface-hover text-tertiary",
    };
  }

  return getOwnershipClassFallback(t, entry.ownership_class);
}

function getOwnershipClassFallback(
  t: TFunction,
  ownershipClass?: OwnershipClass | null
): { label: string; className: string } {
  switch (ownershipClass) {
    case "agent_authored":
      return {
        label: t("effectiveLoad.owner.agentAuthored", {
          defaultValue: "Agent Authored",
        }),
        className:
          "border-blue-500/30 bg-blue-500/10 text-blue-700 dark:text-blue-300",
      };
    case "vendor_bundled":
    case "vendor_bundled_edited":
      return {
        label: t("effectiveLoad.owner.vendorBundled", {
          defaultValue: "Vendor Bundled",
        }),
        className:
          "border-violet-500/30 bg-violet-500/10 text-violet-700 dark:text-violet-300",
      };
    case "third_party":
      return {
        label: t("effectiveLoad.owner.thirdParty", {
          defaultValue: "Third-Party",
        }),
        className: "border-border bg-surface-hover text-tertiary",
      };
    case "broken_link":
      return {
        label: t("effectiveLoad.owner.brokenLink", {
          defaultValue: "Broken Link",
        }),
        className:
          "border-red-500/30 bg-red-500/10 text-red-700 dark:text-red-300",
      };
    case "library_match":
      return {
        label: t("effectiveLoad.owner.libraryMatch", {
          defaultValue: "Library Match",
        }),
        className:
          "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300",
      };
    case "library_diverged":
      return {
        label: t("effectiveLoad.owner.libraryDiverged", {
          defaultValue: "Library Diverged",
        }),
        className:
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
      };
    default:
      return {
        label: t("effectiveLoad.owner.unmanaged", {
          defaultValue: "Unmanaged",
        }),
        className: "border-border-subtle bg-bg-secondary text-muted",
      };
  }
}

export function getRemediationActionKey(hint: EffectiveLoadActionHint): string {
  switch (hint.action) {
    case "undeploy_from_target":
      return `undeploy:${hint.skill_id}:${hint.target_id}`;
    case "forget_deployment_db_only":
      return `forget:${hint.deployment_id}:${hint.target_id}`;
    case "relink_deployment":
      return `relink:${hint.deployment_id}:${hint.skill_id}:${hint.target_id}`;
    case "remove_broken_link":
      return `remove-broken:${hint.entry_id}:${hint.target_id}`;
    case "scan_target":
      return `scan:${hint.target_id}`;
    case "inspect_shadow_diff":
      return `diff:${hint.winner_path}:${hint.shadowed_path}`;
    case "open_skill_detail":
      return `open:${hint.skill_id}`;
  }
}

/**
 * Resource-scoped lock keys preventing conflicting verbs (e.g. Forget DB vs
 * Re-link vs Undeploy) from executing concurrently on the same deployment or
 * on-disk slot (`CODEX-W8-W3-9`).
 */
export function getRemediationResourceKeys(
  hint: EffectiveLoadActionHint,
  entry: Pick<EffectiveSkillEntryDto, "deployment_id" | "path" | "target_id">
): string[] {
  const keys = new Set<string>();
  switch (hint.action) {
    case "forget_deployment_db_only":
    case "relink_deployment":
      keys.add(`dep:${hint.deployment_id}`);
      if (entry.path) keys.add(`slot:${entry.path}`);
      break;
    case "undeploy_from_target":
      if (entry.deployment_id) keys.add(`dep:${entry.deployment_id}`);
      keys.add(`skill-target:${hint.skill_id}:${hint.target_id}`);
      if (entry.path) keys.add(`slot:${entry.path}`);
      break;
    case "remove_broken_link":
      keys.add(`broken-entry:${hint.entry_id}`);
      keys.add(`slot:${hint.path}`);
      break;
    case "scan_target":
      keys.add(`scan-target:${hint.target_id}`);
      break;
    case "inspect_shadow_diff":
    case "open_skill_detail":
      break;
  }
  return Array.from(keys);
}

export function matchesFilter(
  entry: EffectiveSkillEntryDto,
  filter: EffectiveLoadFilterKey
): boolean {
  switch (filter) {
    case "all":
      return true;
    case "active_visible":
      return entry.status === "active";
    case "shadowed":
      return entry.status === "shadowed";
    case "duplicate_loaded":
      return entry.status === "duplicate_loaded";
    case "hidden_dmi":
      return entry.status === "hidden_dmi";
    case "name_collisions":
      return entry.has_name_collision;
    case "link_issues":
      return (
        entry.status === "broken_link" ||
        entry.status === "foreign_replaced" ||
        entry.is_foreign_replaced
      );
    case "vendor_tiers":
      return entry.is_vendor_tier;
  }
}

export function matchesSearch(
  entry: EffectiveSkillEntryDto,
  rawQuery: string
): boolean {
  const query = rawQuery.trim().toLowerCase();
  if (!query) return true;
  return (
    entry.frontmatter_name.toLowerCase().includes(query) ||
    entry.slug.toLowerCase().includes(query) ||
    entry.source_root_label.toLowerCase().includes(query) ||
    (entry.owner_hint?.toLowerCase().includes(query) ?? false) ||
    entry.path.toLowerCase().includes(query) ||
    (entry.shadowed_by_path?.toLowerCase().includes(query) ?? false)
  );
}

export function getFilterCount(
  report: EffectiveLoadReportDto,
  filter: EffectiveLoadFilterKey
): number {
  switch (filter) {
    case "all":
      return report.entries.length;
    case "active_visible":
      return report.counts.active_visible;
    case "shadowed":
      return report.counts.shadowed;
    case "duplicate_loaded":
      return report.counts.duplicate_loaded;
    case "hidden_dmi":
      return report.counts.hidden_dmi;
    case "name_collisions":
      return report.entries.filter((entry) =>
        matchesFilter(entry, "name_collisions")
      ).length;
    case "link_issues":
      return report.entries.filter((entry) =>
        matchesFilter(entry, "link_issues")
      ).length;
    case "vendor_tiers":
      return report.counts.vendor_tier_entries;
  }
}
