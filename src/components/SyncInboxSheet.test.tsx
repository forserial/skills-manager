// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { DeploymentTargetRecord, InboxItemDto, InboxListDto } from "../lib/targetSyncApi";
import { onSyncInboxChanged } from "./sync-inbox/inboxEvents";
import { SyncInboxSheet } from "./SyncInboxSheet";

const { invoke, toast, refreshManagedSkills, openSkillDetailById } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
  refreshManagedSkills: vi.fn(async () => {}),
  openSkillDetailById: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useOptionalApp: () => ({ refreshManagedSkills, openSkillDetailById }),
}));
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) =>
    typeof opts?.defaultValue === "string"
      ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k) => String(opts[k] ?? ""))
      : key;
  return { useTranslation: () => ({ t }) };
});

const HERMES_GLOBAL_TARGET: DeploymentTargetRecord = {
  id: "global:hermes",
  kind: "global_agent",
  agent_key: "hermes",
  instance_key: null,
  project_id: null,
  display_name: "Hermes Agent",
  skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\skills",
  disabled_dir: null,
  recursive_scan: true,
  sync_mode_override: null,
  auto_link_identical: false,
  discovery_source: "builtin",
  enabled: true,
  hidden: false,
  created_at: 1,
  updated_at: 2,
};

const HERMES_PROFILE_TARGET: DeploymentTargetRecord = {
  ...HERMES_GLOBAL_TARGET,
  id: "instance:hermes:profile:acumatica-dev",
  kind: "agent_instance",
  instance_key: "profile:acumatica-dev",
  display_name: "Hermes (acumatica-dev)",
  skills_dir: "C:\\Users\\me\\AppData\\Local\\hermes\\profiles\\acumatica-dev\\skills",
  sync_mode_override: "copy",
  discovery_source: "hermes_profile",
};

const NEW_SKILL_ITEM: InboxItemDto = {
  id: "entry-new",
  target_id: "global:hermes",
  target_kind: "global_agent",
  target_display_name: "Hermes Agent",
  agent_key: "hermes",
  instance_key: null,
  relative_path: "taught/smart-home-stack",
  found_path: "C:\\Users\\me\\AppData\\Local\\hermes\\skills\\taught\\smart-home-stack",
  frontmatter_name: "smart-home-stack",
  fingerprint: "hash-1",
  ownership_class: "agent_authored",
  matched_skill_id: null,
  matched_skill_name: null,
  user_disposition: "inbox",
  first_seen_at: 1,
  last_seen_at: 2,
  provenance: {
    source: "Hermes",
    last_action: "create",
    recorded_at: "2026-12-14T05:31:37Z",
  },
};

const EDITED_BUNDLED_ITEM: InboxItemDto = {
  id: "entry-bunmod",
  target_id: "instance:hermes:profile:acumatica-dev",
  target_kind: "agent_instance",
  target_display_name: "Hermes (acumatica-dev)",
  agent_key: "hermes",
  instance_key: "profile:acumatica-dev",
  relative_path: "codebase-inspection",
  found_path:
    "C:\\Users\\me\\AppData\\Local\\hermes\\profiles\\acumatica-dev\\skills\\codebase-inspection",
  frontmatter_name: "codebase-inspection",
  fingerprint: "hash-2",
  ownership_class: "vendor_bundled_edited",
  matched_skill_id: null,
  matched_skill_name: null,
  user_disposition: "inbox",
  first_seen_at: 1,
  last_seen_at: 2,
  provenance: null,
};

const UNTOUCHED_BUNDLED_ITEM: InboxItemDto = {
  ...EDITED_BUNDLED_ITEM,
  id: "entry-bunok",
  relative_path: "stock-helper",
  frontmatter_name: "stock-helper",
  ownership_class: "vendor_bundled",
};

function makeInbox(items: InboxItemDto[]): InboxListDto {
  return {
    items,
    total_items: items.length,
    library_match_count: 0,
    vendor_bundled_count: 1,
    third_party_count: 0,
    ignored_count: 0,
    external_owned_count: 0,
    targets: [
      {
        target_id: HERMES_GLOBAL_TARGET.id,
        display_name: HERMES_GLOBAL_TARGET.display_name,
        kind: "global_agent",
        agent_key: "hermes",
        instance_key: null,
        inbox_count: 1,
        agent_authored_count: 1,
        vendor_bundled_edited_count: 0,
        library_diverged_count: 0,
        library_match_count: 0,
        vendor_bundled_count: 0,
        third_party_count: 0,
        ignored_count: 0,
        external_owned_count: 0,
      },
      {
        target_id: HERMES_PROFILE_TARGET.id,
        display_name: HERMES_PROFILE_TARGET.display_name,
        kind: "agent_instance",
        agent_key: "hermes",
        instance_key: "profile:acumatica-dev",
        inbox_count: 1,
        agent_authored_count: 0,
        vendor_bundled_edited_count: 1,
        library_diverged_count: 0,
        library_match_count: 0,
        vendor_bundled_count: 1,
        third_party_count: 0,
        ignored_count: 0,
        external_owned_count: 0,
      },
    ],
  };
}

function findButton(root: ParentNode, text: string): HTMLButtonElement {
  const match = Array.from(root.querySelectorAll("button")).find((btn) =>
    btn.textContent?.includes(text)
  );
  if (!match) throw new Error(`Button "${text}" not found`);
  return match;
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

describe("SyncInboxSheet", () => {
  it("renders agent_authored with Adopt & Link vs Adopt (Keep Copy) and custom slug", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_inbox_items") return makeInbox([NEW_SKILL_ITEM]);
      if (cmd === "list_deployment_targets") return [HERMES_GLOBAL_TARGET];
      if (cmd === "adopt_target_entry") {
        return {
          skill_id: "skill-1",
          deployment_id: "dep-1",
          skill_slug: "my-smart-home",
          skill_name: "smart-home-stack",
          central_path: "C:\\skills\\my-smart-home",
          target_id: "global:hermes",
          target_path: NEW_SKILL_ITEM.found_path,
          relative_path: NEW_SKILL_ITEM.relative_path,
          binding_mode: "symlink",
          ownership_class: "agent_authored",
          dry_run: false,
        };
      }
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const card = document.body.querySelector<HTMLElement>('[data-inbox-item="entry-new"]')!;
    expect(card).not.toBeNull();
    expect(card.textContent).toContain("taught/smart-home-stack");
    expect(card.textContent).toContain("Hermes");
    expect(card.textContent).toContain("Adopt & Link");
    expect(card.textContent).toContain("Adopt (Keep Copy)");

    // Open custom slug input and type a custom slug
    await act(async () => {
      findButton(card, "Custom Slug").click();
    });
    const slugInput = card.querySelector<HTMLInputElement>("input[type='text']")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(slugInput, "my-smart-home");
      slugInput.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await act(async () => {
      findButton(card, "Adopt & Link").click();
    });

    expect(invoke).toHaveBeenCalledWith("adopt_target_entry", {
      entryId: "entry-new",
      nameOverride: "my-smart-home",
      preferLink: true,
      dryRun: false,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();
  });

  it("renders vendor_bundled_edited with Edited Bundled badge, copy-only adopt, and Mark Hermes-Owned", async () => {
    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_inbox_items") return makeInbox([EDITED_BUNDLED_ITEM]);
      if (cmd === "list_deployment_targets") return [HERMES_PROFILE_TARGET];
      if (cmd === "adopt_target_entry") {
        return {
          skill_id: "skill-2",
          deployment_id: "dep-2",
          skill_slug: "codebase-inspection",
          skill_name: "codebase-inspection",
          central_path: "C:\\skills\\codebase-inspection",
          target_id: HERMES_PROFILE_TARGET.id,
          target_path: EDITED_BUNDLED_ITEM.found_path,
          relative_path: "codebase-inspection",
          binding_mode: "copy",
          ownership_class: "vendor_bundled_edited",
          dry_run: false,
        };
      }
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const card = document.body.querySelector<HTMLElement>('[data-inbox-item="entry-bunmod"]')!;
    expect(card.textContent).toContain("Edited Bundled");
    // Must NEVER offer Adopt & Link for bundled skills (Owner Decision #3)
    expect(card.textContent).not.toContain("Adopt & Link");
    expect(card.textContent).toContain("Adopt into Library (Copy-Tracked)");
    expect(card.textContent).toContain("Mark Hermes-Owned");

    await act(async () => {
      findButton(card, "Adopt into Library (Copy-Tracked)").click();
    });
    expect(invoke).toHaveBeenCalledWith("adopt_target_entry", {
      entryId: "entry-bunmod",
      nameOverride: null,
      preferLink: false,
      dryRun: false,
    });

    await act(async () => {
      findButton(card, "Mark Hermes-Owned").click();
    });
    expect(invoke).toHaveBeenCalledWith("set_inbox_entry_disposition", {
      entryId: "entry-bunmod",
      disposition: "external_owned",
    });
  });

  it("toggles includeBundled to reveal untouched stock bundled skills", async () => {
    invoke.mockImplementation(async (cmd: string, args?: { includeBundled?: boolean }) => {
      if (cmd === "list_inbox_items") {
        return args?.includeBundled
          ? makeInbox([EDITED_BUNDLED_ITEM, UNTOUCHED_BUNDLED_ITEM])
          : makeInbox([EDITED_BUNDLED_ITEM]);
      }
      if (cmd === "list_deployment_targets") return [HERMES_PROFILE_TARGET];
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    expect(document.body.querySelector('[data-inbox-item="entry-bunok"]')).toBeNull();

    const bundledCheckbox = Array.from(
      document.body.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')
    )[0];
    await act(async () => {
      bundledCheckbox.click();
    });

    expect(invoke).toHaveBeenCalledWith("list_inbox_items", {
      targetId: null,
      includeBundled: true,
      includeIgnored: false,
    });
    expect(document.body.querySelector('[data-inbox-item="entry-bunok"]')).not.toBeNull();
  });

  it("supports target-filtered Hermes profile diff, tracked 3-way merge conflict resolution, and unmanaged library_diverged reconciliation without redundant unfiltered queries", async () => {
    const DIVERGED_UNMANAGED: InboxItemDto = {
      ...EDITED_BUNDLED_ITEM,
      id: "entry-div-unmanaged",
      relative_path: "custom-div",
      frontmatter_name: "custom-div",
      ownership_class: "library_diverged",
      matched_skill_id: "skill-custom-div",
      matched_skill_name: "custom-div",
      can_link: true,
      default_binding_mode: "copy",
    };

    const TRACKED_DIVERGED = {
      deployment_id: "dep-prof-div",
      skill_id: "skill-prof-div",
      skill_name: "acumatica-dev",
      target_id: HERMES_PROFILE_TARGET.id,
      target_display_name: HERMES_PROFILE_TARGET.display_name,
      relative_path: "acumatica-dev",
      target_path: `${HERMES_PROFILE_TARGET.skills_dir}\\acumatica-dev`,
      mode: "copy",
      state: "diverged" as const,
      has_base_tree: true,
      deployed_tree_oid: "oid-base",
      clean_auto_mergeable: false,
      differing_files: ["SKILL.md"],
      library_changed_files: ["SKILL.md"],
      target_changed_files: ["SKILL.md"],
      conflicting_files: ["SKILL.md"],
    };

    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_inbox_items") return makeInbox([DIVERGED_UNMANAGED]);
      if (cmd === "list_deployment_targets") return [HERMES_GLOBAL_TARGET, HERMES_PROFILE_TARGET];
      if (cmd === "classify_target_deployments") return [TRACKED_DIVERGED];
      if (cmd === "get_target_entry_or_deployment_diff") {
        return {
          target_id: HERMES_PROFILE_TARGET.id,
          target_display_name: HERMES_PROFILE_TARGET.display_name,
          skill_id: "skill-prof-div",
          skill_name: "acumatica-dev",
          relative_path: "acumatica-dev",
          target_path: TRACKED_DIVERGED.target_path,
          deployment_id: "dep-prof-div",
          inbox_entry_id: null,
          state: "diverged",
          files: [
            {
              path: "SKILL.md",
              status: "modified",
              content_kind: "text",
              library_present: true,
              target_present: true,
              library_text: "# Library\nline A\n",
              target_text: "# Profile\nline B\n",
              unified_diff: "@@ -1,2 +1,2 @@\n-# Library\n+# Profile\n",
              executable_library: false,
              executable_target: false,
            },
          ],
        };
      }
      if (cmd === "merge_with_target") {
        if (!args?.resolutions) {
          return {
            status: "conflicts",
            deployment_id: "dep-prof-div",
            skill_id: "skill-prof-div",
            skill_name: "acumatica-dev",
            target_id: HERMES_PROFILE_TARGET.id,
            dry_run: false,
            merge_witness: "w-prof-1",
            witness_stale: false,
            auto_merged_files: [],
            conflicts: [
              {
                path: "SKILL.md",
                kind: "text",
                description: "changed in library and target",
                base_content: "# Base",
                library_content: "# Library",
                target_content: "# Profile",
                base_present: true,
                library_present: true,
                target_present: true,
                is_binary: false,
              },
            ],
          };
        }
        return {
          status: "merged",
          deployment_id: "dep-prof-div",
          skill_id: "skill-prof-div",
          skill_name: "acumatica-dev",
          target_id: HERMES_PROFILE_TARGET.id,
          dry_run: false,
          merge_witness: "w-prof-2",
          state_before: "diverged",
          deployed_tree_oid: "oid-merged",
          auto_merged_files: [],
          resolved_files: ["SKILL.md"],
          kept_library_files: [],
          took_target_files: ["SKILL.md"],
          checkpoint_updated: true,
        };
      }
      if (cmd === "bind_diverged_inbox_entry_as_copy") {
        return {
          ...TRACKED_DIVERGED,
          deployment_id: "dep-bound-custom",
          skill_id: "skill-custom-div",
          skill_name: "custom-div",
          state: "diverged_no_base",
        };
      }
      if (cmd === "pull_from_target") return { ok: true, changed: true };
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet
          open={true}
          initialTargetId={HERMES_PROFILE_TARGET.id}
          onClose={vi.fn()}
        />
      </MemoryRouter>
    );
    await act(async () => {});

    // Zero redundant unfiltered initial list_inbox_items call (AGY-W3-7).
    const listCalls = invoke.mock.calls.filter(([cmd]) => cmd === "list_inbox_items");
    expect(listCalls).toHaveLength(1);
    expect(listCalls[0][1]).toEqual({
      targetId: HERMES_PROFILE_TARGET.id,
      includeBundled: false,
      includeIgnored: false,
    });

    // 1. View Diff on tracked diverged profile deployment.
    const trackedCard = document.body.querySelector<HTMLElement>(
      '[data-tracked-deployment="dep-prof-div"]'
    )!;
    expect(trackedCard).not.toBeNull();
    await act(async () => {
      findButton(trackedCard, "View Diff").click();
    });
    expect(invoke).toHaveBeenCalledWith("get_target_entry_or_deployment_diff", {
      deploymentId: "dep-prof-div",
      inboxEntryId: null,
    });
    const diffModal = document.body.querySelector<HTMLElement>('[data-testid="target-diff-modal"]')!;
    expect(diffModal).not.toBeNull();
    expect(diffModal.textContent).toContain("SKILL.md");
    await act(async () => {
      findButton(diffModal, "common.close").click();
    });
    expect(document.body.querySelector('[data-testid="target-diff-modal"]')).toBeNull();

    // 2. 3-Way Merge on tracked profile deployment -> conflict dialog -> Apply with witness.
    await act(async () => {
      findButton(trackedCard, "3-Way Merge").click();
    });
    const mergeDialog = document.body.querySelector<HTMLElement>(
      '[data-testid="merge-conflict-dialog"]'
    )!;
    expect(mergeDialog).not.toBeNull();
    await act(async () => {
      findButton(mergeDialog, "Keep Target").click();
    });
    await act(async () => {
      findButton(mergeDialog, "Apply Merge").click();
    });
    expect(invoke).toHaveBeenCalledWith("merge_with_target", {
      deploymentId: "dep-prof-div",
      resolutions: [{ path: "SKILL.md", strategy: "keep_target" }],
      expectedWitness: "w-prof-1",
      dryRun: false,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();

    // 3. Unmanaged library_diverged -> Pull into Library Skill -> confirm -> bind + force pull.
    const unmanagedCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-div-unmanaged"]'
    )!;
    await act(async () => {
      findButton(unmanagedCard, "Pull into Library Skill").click();
    });
    const confirmPull = Array.from(document.body.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Pull Target -> Library"
    )!;
    await act(async () => {
      confirmPull.click();
    });
    expect(invoke).toHaveBeenCalledWith("bind_diverged_inbox_entry_as_copy", {
      entryId: "entry-div-unmanaged",
    });
    expect(invoke).toHaveBeenCalledWith("pull_from_target", {
      deploymentId: "dep-bound-custom",
      force: true,
      dryRun: false,
    });
  });

  it("prevents a slow global scan from restoring global rows after switching filter to a profile, and reports incomplete scans truthfully", async () => {
    let resolveGlobalScan!: (value: unknown[]) => void;

    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return Promise.resolve([HERMES_GLOBAL_TARGET, HERMES_PROFILE_TARGET]);
      }
      if (cmd === "classify_target_deployments") return Promise.resolve([]);
      if (cmd === "list_inbox_items") {
        if (args?.targetId === HERMES_PROFILE_TARGET.id) {
          return Promise.resolve(makeInbox([EDITED_BUNDLED_ITEM]));
        }
        return Promise.resolve(makeInbox([NEW_SKILL_ITEM]));
      }
      if (cmd === "scan_all_deployment_targets") {
        return new Promise((resolve) => {
          resolveGlobalScan = resolve;
        });
      }
      return Promise.resolve({});
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    expect(document.body.querySelector('[data-inbox-item="entry-new"]')).not.toBeNull();

    // Start global scan (held pending).
    await act(async () => {
      findButton(document.body, "Scan All Targets").click();
    });

    // Switch target dropdown to the Hermes profile while scan is still pending.
    const select = document.body.querySelector<HTMLSelectElement>("#sync-inbox-target-filter")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(select, HERMES_PROFILE_TARGET.id);
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {});

    expect(select.value).toBe(HERMES_PROFILE_TARGET.id);
    expect(document.body.querySelector('[data-inbox-item="entry-bunmod"]')).not.toBeNull();
    expect(document.body.querySelector('[data-inbox-item="entry-new"]')).toBeNull();

    // Global scan completes with 1 incomplete (stale_scan_epoch) + 1 offline target!
    await act(async () => {
      resolveGlobalScan([
        {
          target_id: HERMES_GLOBAL_TARGET.id,
          display_name: HERMES_GLOBAL_TARGET.display_name,
          kind: "global_agent",
          agent_key: "hermes",
          complete: false,
          skipped_offline: false,
          skip_reason: "stale_scan_epoch",
          tracked_deployments: 0,
          reconciled_symlinks: 0,
          agent_authored_count: 0,
          vendor_bundled_count: 0,
          vendor_bundled_edited_count: 0,
          library_match_count: 0,
          library_diverged_count: 0,
          third_party_count: 0,
          pruned_entries: 0,
        },
        {
          target_id: "instance:hermes:wsl:stopped",
          display_name: "Hermes (WSL stopped)",
          kind: "agent_instance",
          agent_key: "hermes",
          complete: false,
          skipped_offline: true,
          skip_reason: "wsl_stopped",
          tracked_deployments: 0,
          reconciled_symlinks: 0,
          agent_authored_count: 0,
          vendor_bundled_count: 0,
          vendor_bundled_edited_count: 0,
          library_match_count: 0,
          library_diverged_count: 0,
          third_party_count: 0,
          pruned_entries: 0,
        },
      ]);
    });
    await act(async () => {});

    // Incomplete scan warned truthfully (never success toast) and profile filter stays active!
    expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("1 incomplete"));
    expect(document.body.querySelector('[data-inbox-item="entry-bunmod"]')).not.toBeNull();
    expect(document.body.querySelector('[data-inbox-item="entry-new"]')).toBeNull();
  });

  it("offers opt-in Adopt & Link alongside Adopt (Keep Copy) on copy-default local Hermes profiles when can_link is true, and hides it when can_link is false", async () => {
    const COPY_DEFAULT_LINKABLE: InboxItemDto = {
      ...NEW_SKILL_ITEM,
      id: "entry-copy-linkable",
      target_id: HERMES_PROFILE_TARGET.id,
      target_kind: "agent_instance",
      target_display_name: HERMES_PROFILE_TARGET.display_name,
      instance_key: "profile:acumatica-dev",
      can_link: true,
      default_binding_mode: "copy",
    };
    const HUB_LOCKED_ITEM: InboxItemDto = {
      ...COPY_DEFAULT_LINKABLE,
      id: "entry-hub-locked",
      relative_path: "hub-skill",
      frontmatter_name: "hub-skill",
      can_link: false,
      cannot_link_reason: "Hub-installed skill",
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_inbox_items") return makeInbox([COPY_DEFAULT_LINKABLE, HUB_LOCKED_ITEM]);
      if (cmd === "list_deployment_targets") return [HERMES_PROFILE_TARGET];
      if (cmd === "classify_target_deployments") return [];
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const linkableCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-copy-linkable"]'
    )!;
    expect(linkableCard.textContent).toContain("Adopt (Keep Copy)");
    expect(linkableCard.textContent).toContain("Adopt & Link");

    const hubCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-hub-locked"]'
    )!;
    expect(hubCard.textContent).toContain("Adopt (Keep Copy)");
    expect(hubCard.textContent).not.toContain("Adopt & Link");
  });

  it("hides previous target cards when switching to a target whose load rejects (M2)", async () => {
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return Promise.resolve([HERMES_GLOBAL_TARGET, HERMES_PROFILE_TARGET]);
      }
      if (cmd === "classify_target_deployments") return Promise.resolve([]);
      if (cmd === "list_inbox_items") {
        if (args?.targetId === HERMES_PROFILE_TARGET.id) {
          return Promise.reject(new Error("profile database offline"));
        }
        return Promise.resolve(makeInbox([NEW_SKILL_ITEM]));
      }
      return Promise.resolve({});
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet
          open={true}
          initialTargetId={HERMES_GLOBAL_TARGET.id}
          onClose={vi.fn()}
        />
      </MemoryRouter>
    );
    await act(async () => {});

    expect(document.body.querySelector('[data-inbox-item="entry-new"]')).not.toBeNull();

    // Switch filter to Hermes profile, which fails to load.
    const select = document.body.querySelector<HTMLSelectElement>("#sync-inbox-target-filter")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(select, HERMES_PROFILE_TARGET.id);
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {});

    const errorBanner = document.body.querySelector<HTMLElement>(
      '[data-testid="sync-inbox-load-error"]'
    );
    expect(errorBanner).not.toBeNull();
    expect(errorBanner?.textContent).toContain("profile database offline");
    expect(errorBanner?.textContent).toContain("Retry");
    // Zero Global Hermes cards or Ignore buttons remain actionable under the profile filter!
    expect(document.body.querySelector('[data-inbox-item="entry-new"]')).toBeNull();
    expect(
      Array.from(document.body.querySelectorAll("button")).find((btn) =>
        btn.textContent?.includes("Ignore")
      )
    ).toBeUndefined();
  });

  it("discards a late merge conflict dialog when the target filter changes while mergeWithTarget is pending (M2)", async () => {
    let resolveGlobalMerge!: (value: unknown) => void;
    const GLOBAL_DIVERGED = {
      deployment_id: "dep-global-div",
      skill_id: "skill-global-div",
      skill_name: "global-skill",
      target_id: HERMES_GLOBAL_TARGET.id,
      target_display_name: HERMES_GLOBAL_TARGET.display_name,
      relative_path: "global-skill",
      target_path: `${HERMES_GLOBAL_TARGET.skills_dir}\\global-skill`,
      mode: "copy",
      state: "diverged" as const,
      has_base_tree: true,
      deployed_tree_oid: "oid-base",
      clean_auto_mergeable: false,
      differing_files: ["SKILL.md"],
      library_changed_files: ["SKILL.md"],
      target_changed_files: ["SKILL.md"],
      conflicting_files: ["SKILL.md"],
    };

    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_deployment_targets") {
        return Promise.resolve([HERMES_GLOBAL_TARGET, HERMES_PROFILE_TARGET]);
      }
      if (cmd === "list_inbox_items") {
        if (args?.targetId === HERMES_PROFILE_TARGET.id) {
          return Promise.resolve(makeInbox([EDITED_BUNDLED_ITEM]));
        }
        return Promise.resolve(makeInbox([]));
      }
      if (cmd === "classify_target_deployments") {
        if (args?.targetId === HERMES_GLOBAL_TARGET.id) {
          return Promise.resolve([GLOBAL_DIVERGED]);
        }
        return Promise.resolve([]);
      }
      if (cmd === "merge_with_target") {
        return new Promise((resolve) => {
          resolveGlobalMerge = resolve;
        });
      }
      return Promise.resolve({});
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet
          open={true}
          initialTargetId={HERMES_GLOBAL_TARGET.id}
          onClose={vi.fn()}
        />
      </MemoryRouter>
    );
    await act(async () => {});

    const trackedCard = document.body.querySelector<HTMLElement>(
      '[data-tracked-deployment="dep-global-div"]'
    )!;
    expect(trackedCard).not.toBeNull();

    // Start 3-Way Merge on Global Hermes (held pending).
    await act(async () => {
      findButton(trackedCard, "3-Way Merge").click();
    });

    // Switch filter to Hermes profile before mergeWithTarget settles.
    const select = document.body.querySelector<HTMLSelectElement>("#sync-inbox-target-filter")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!;
    await act(async () => {
      setter.call(select, HERMES_PROFILE_TARGET.id);
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {});
    expect(document.body.querySelector('[data-inbox-item="entry-bunmod"]')).not.toBeNull();

    // Now resolve the deferred Global Hermes mergeWithTarget with conflicts.
    await act(async () => {
      resolveGlobalMerge({
        status: "conflicts",
        deployment_id: "dep-global-div",
        skill_id: "skill-global-div",
        skill_name: "global-skill",
        target_id: HERMES_GLOBAL_TARGET.id,
        dry_run: false,
        merge_witness: "w-stale-global",
        witness_stale: false,
        auto_merged_files: [],
        conflicts: [
          {
            path: "SKILL.md",
            kind: "text",
            description: "changed on both sides",
            base_content: "# Base",
            library_content: "# Lib",
            target_content: "# Global",
            base_present: true,
            library_present: true,
            target_present: true,
            is_binary: false,
          },
        ],
      });
    });
    await act(async () => {});

    // MergeConflictDialog MUST NOT open over the profile view!
    expect(document.body.querySelector('[data-testid="merge-conflict-dialog"]')).toBeNull();
  });

  it("includes tracked project copy deployments with null sync_mode_override in All Targets view (M3)", async () => {
    const PROJECT_TARGET: DeploymentTargetRecord = {
      id: "project:proj-1:.claude/skills",
      kind: "project_dir",
      agent_key: "claude_code",
      instance_key: ".claude/skills",
      project_id: "proj-1",
      display_name: "demo-app (.claude/skills)",
      skills_dir: "C:\\Users\\me\\demo-app\\.claude\\skills",
      disabled_dir: "C:\\Users\\me\\demo-app\\.claude\\skills-disabled",
      recursive_scan: true,
      sync_mode_override: null,
      auto_link_identical: false,
      discovery_source: "project",
      enabled: true,
      hidden: false,
      created_at: 1,
      updated_at: 2,
    };

    const PROJECT_EDITED_COPY = {
      deployment_id: "dep-proj-edited",
      skill_id: "skill-proj-1",
      skill_name: "project-copy-skill",
      target_id: PROJECT_TARGET.id,
      target_display_name: PROJECT_TARGET.display_name,
      relative_path: "project-copy-skill",
      target_path: `${PROJECT_TARGET.skills_dir}\\project-copy-skill`,
      mode: "copy",
      state: "target_edited" as const,
      has_base_tree: true,
      deployed_tree_oid: "oid-proj-base",
      clean_auto_mergeable: true,
      differing_files: ["SKILL.md"],
      library_changed_files: [],
      target_changed_files: ["SKILL.md"],
      conflicting_files: [],
    };

    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_inbox_items") return makeInbox([]);
      if (cmd === "list_deployment_targets") return [HERMES_GLOBAL_TARGET, PROJECT_TARGET];
      if (cmd === "classify_target_deployments") {
        if (args?.targetId === PROJECT_TARGET.id) return [PROJECT_EDITED_COPY];
        return [];
      }
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const trackedCard = document.body.querySelector<HTMLElement>(
      '[data-tracked-deployment="dep-proj-edited"]'
    );
    expect(trackedCard).not.toBeNull();
    expect(trackedCard?.textContent).toContain("project-copy-skill");
    expect(trackedCard?.textContent).toContain("Pull");
    expect(document.body.textContent).not.toContain("Nothing waiting in this view");
  });

  it("surfaces incomplete-classification warning in All Targets when a target classification rejects (M3)", async () => {
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_inbox_items") return makeInbox([]);
      if (cmd === "list_deployment_targets") {
        return [HERMES_GLOBAL_TARGET, HERMES_PROFILE_TARGET];
      }
      if (cmd === "classify_target_deployments") {
        if (args?.targetId === HERMES_PROFILE_TARGET.id) {
          throw new Error("WSL distro offline");
        }
        return [];
      }
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const warning = document.body.querySelector<HTMLElement>(
      '[data-testid="sync-inbox-classification-warning"]'
    );
    expect(warning).not.toBeNull();
    expect(warning?.textContent).toContain("1 target(s)");
    expect(warning?.textContent).toContain("Retry");
    expect(document.body.textContent).not.toContain("Nothing waiting in this view");
  });

  it("renders owner_hint provenance badges, link_target, hindsight_diverged note, and 1-click Remove Broken Link without Adopt for broken_link items", async () => {
    const ORCA_EXTERNAL_ITEM: InboxItemDto = {
      id: "entry-orca",
      target_id: "global:hermes",
      target_kind: "global_agent",
      target_display_name: "Claude Code",
      agent_key: "claude_code",
      instance_key: null,
      relative_path: "orca-cli",
      found_path: "C:\\Users\\me\\.claude\\skills\\orca-cli",
      frontmatter_name: "orca-cli",
      fingerprint: null,
      ownership_class: "third_party",
      matched_skill_id: null,
      matched_skill_name: null,
      user_disposition: "external_owned",
      owner_hint: "orca",
      link_target: "C:\\Users\\me\\.agents\\skills\\orca-cli",
      hindsight_diverged: false,
      first_seen_at: 1,
      last_seen_at: 2,
      provenance: null,
    };

    const HINDSIGHT_ITEM: InboxItemDto = {
      ...ORCA_EXTERNAL_ITEM,
      id: "entry-hindsight",
      relative_path: "hindsight-coding-agent",
      frontmatter_name: "hindsight-coding-agent",
      owner_hint: "hindsight",
      link_target: null,
      hindsight_diverged: true,
    };

    const BROKEN_LINK_ITEM: InboxItemDto = {
      id: "entry-broken-1",
      target_id: "global:hermes",
      target_kind: "global_agent",
      target_display_name: "Hermes Agent",
      agent_key: "hermes",
      instance_key: null,
      relative_path: "dangling-skill",
      found_path: "C:\\Users\\me\\AppData\\Local\\hermes\\skills\\dangling-skill",
      frontmatter_name: null,
      fingerprint: null,
      ownership_class: "broken_link",
      matched_skill_id: null,
      matched_skill_name: null,
      user_disposition: "inbox",
      owner_hint: "broken_link",
      link_target: "C:\\deleted\\missing-target",
      first_seen_at: 1,
      last_seen_at: 2,
      provenance: null,
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_inbox_items") {
        return makeInbox([ORCA_EXTERNAL_ITEM, HINDSIGHT_ITEM, BROKEN_LINK_ITEM]);
      }
      if (cmd === "list_deployment_targets") return [HERMES_GLOBAL_TARGET];
      if (cmd === "classify_target_deployments") return [];
      if (cmd === "remove_broken_link_entry") {
        return {
          ok: true,
          dry_run: false,
          entry_id: "entry-broken-1",
          target_id: "global:hermes",
          target_display_name: "Hermes Agent",
          relative_path: "dangling-skill",
          path: BROKEN_LINK_ITEM.found_path,
          link_target: BROKEN_LINK_ITEM.link_target,
          removed_from_disk: true,
          db_entry_removed: true,
        };
      }
      return {};
    });

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    const orcaCard = document.body.querySelector<HTMLElement>('[data-inbox-item="entry-orca"]')!;
    expect(orcaCard.querySelector('[data-testid="inbox-owner-hint-badge"]')?.textContent).toBe("Orca");
    expect(orcaCard.querySelector('[data-testid="inbox-link-target"]')?.textContent).toContain(
      "orca-cli"
    );

    const hindsightCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-hindsight"]'
    )!;
    expect(
      hindsightCard.querySelector('[data-testid="inbox-owner-hint-badge"]')?.textContent
    ).toBe("Hindsight");
    expect(hindsightCard.querySelector('[data-testid="inbox-hindsight-diverged"]')).not.toBeNull();

    const brokenCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-broken-1"]'
    )!;
    expect(brokenCard.textContent).toContain("Broken Link");
    expect(brokenCard.querySelector('[data-testid="inbox-link-target"]')?.textContent).toContain(
      "missing-target"
    );
    // Broken links MUST NOT render Adopt buttons
    expect(brokenCard.textContent).not.toContain("Adopt");

    const removeBtn = brokenCard.querySelector<HTMLButtonElement>(
      '[data-testid="remove-broken-link-entry-broken-1"]'
    )!;
    await act(async () => {
      removeBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("remove_broken_link_entry", {
      entryId: "entry-broken-1",
      dryRun: false,
    });
  });

  it("enables Remove Broken Link for eligible links, disables Remove with explanation for protected links, and notifies shared inbox listeners even if unmounted before cleanup resolves (CODEX-W8-W3-19, 20)", async () => {
    const ELIGIBLE_BROKEN: InboxItemDto = {
      id: "entry-broken-eligible",
      target_id: "global:hermes",
      target_kind: "global_agent",
      target_display_name: "Hermes Agent",
      agent_key: "hermes",
      instance_key: null,
      relative_path: "dangling-user",
      found_path: "C:\\Users\\me\\AppData\\Local\\hermes\\skills\\dangling-user",
      frontmatter_name: null,
      fingerprint: null,
      ownership_class: "broken_link",
      matched_skill_id: null,
      matched_skill_name: null,
      user_disposition: "inbox",
      owner_hint: "broken_link",
      link_target: "C:\\deleted\\user-skill",
      can_remove_broken_link: true,
      first_seen_at: 1,
      last_seen_at: 2,
      provenance: null,
    };
    const PROTECTED_BROKEN: InboxItemDto = {
      ...ELIGIBLE_BROKEN,
      id: "entry-broken-protected",
      relative_path: "bundled-dangling",
      found_path: "C:\\Users\\me\\AppData\\Local\\hermes\\skills\\bundled-dangling",
      link_target: "C:\\deleted\\bundled-skill",
      can_remove_broken_link: false,
      broken_link_blocked_reason: "Protected by Hermes .bundled_manifest",
    };

    let resolveCleanup!: (value: unknown) => void;
    invoke.mockImplementation((cmd: string) => {
      if (cmd === "list_inbox_items") {
        return Promise.resolve(makeInbox([ELIGIBLE_BROKEN, PROTECTED_BROKEN]));
      }
      if (cmd === "list_deployment_targets") return Promise.resolve([HERMES_GLOBAL_TARGET]);
      if (cmd === "classify_target_deployments") return Promise.resolve([]);
      if (cmd === "remove_broken_link_entry") {
        return new Promise((resolve) => {
          resolveCleanup = resolve;
        });
      }
      return Promise.resolve({});
    });

    const onInboxChanged = vi.fn();
    const unsubscribe = onSyncInboxChanged(onInboxChanged);

    mount(
      <MemoryRouter>
        <SyncInboxSheet open={true} onClose={vi.fn()} />
      </MemoryRouter>
    );
    await act(async () => {});

    // Protected broken link disables Remove and displays its protection reason
    const protectedCard = document.body.querySelector<HTMLElement>(
      '[data-inbox-item="entry-broken-protected"]'
    )!;
    const protectedBtn = protectedCard.querySelector<HTMLButtonElement>(
      '[data-testid="remove-broken-link-entry-broken-protected"]'
    )!;
    expect(protectedBtn.disabled).toBe(true);
    expect(
      protectedCard.querySelector('[data-testid="inbox-broken-link-blocked-reason"]')?.textContent
    ).toContain("Protected by Hermes .bundled_manifest");
    await act(async () => {
      protectedBtn.click();
    });
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "remove_broken_link_entry")
    ).toHaveLength(0);

    // Eligible broken link starts cleanup, then the sheet closes/unmounts BEFORE it resolves
    const eligibleBtn = document.body.querySelector<HTMLButtonElement>(
      '[data-testid="remove-broken-link-entry-broken-eligible"]'
    )!;
    expect(eligibleBtn.disabled).toBe(false);
    await act(async () => {
      eligibleBtn.click();
    });

    // Unmount SyncInboxSheet while removeBrokenLinkEntry is still pending
    mount(
      <MemoryRouter>
        <SyncInboxSheet open={false} onClose={vi.fn()} />
      </MemoryRouter>
    );
    expect(onInboxChanged).not.toHaveBeenCalled();

    // Cleanup resolves after unmount -> shared inbox listener MUST still fire without local toast
    toast.success.mockClear();
    await act(async () => {
      resolveCleanup({
        ok: true,
        dry_run: false,
        entry_id: "entry-broken-eligible",
        target_id: "global:hermes",
        target_display_name: "Hermes Agent",
        relative_path: "dangling-user",
        path: ELIGIBLE_BROKEN.found_path,
        removed_from_disk: true,
        db_entry_removed: true,
      });
    });

    expect(onInboxChanged).toHaveBeenCalledTimes(1);
    expect(toast.success).not.toHaveBeenCalled();

    unsubscribe();
  });
});
