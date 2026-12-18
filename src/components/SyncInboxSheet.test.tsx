// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { DeploymentTargetRecord, InboxItemDto, InboxListDto } from "../lib/targetSyncApi";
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
});
