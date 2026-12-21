// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type {
  TagFacetMigrationPlan,
  TagFacetMigrationReport,
} from "../lib/curationApi";
import { FacetedTagFilterBar } from "./FacetedTagFilterBar";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  toastSuccess: vi.fn(),
  toastError: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("sonner", () => ({
  toast: {
    success: mocks.toastSuccess,
    error: mocks.toastError,
  },
}));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, opts?: Record<string, unknown>) =>
      key + (opts ? JSON.stringify(opts) : ""),
  }),
}));

beforeEach(() => {
  mocks.invoke.mockReset();
  mocks.toastSuccess.mockReset();
  mocks.toastError.mockReset();
});

afterEach(() => {
  cleanup();
});

const basePlan: TagFacetMigrationPlan = {
  actions: [
    {
      from_tag: "rust",
      to_tag: "domain:rust",
      action: "rename",
      reason: "Prefix unfaceted domain tag",
      affected_skill_count: 2,
      affected_skill_ids: ["s1", "s2"],
      expected_skill_ids: ["s1", "s2"],
    },
    {
      from_tag: "github-tools",
      to_tag: null,
      action: "drop_redundant_source",
      reason: "Matches canonical pack repo",
      affected_skill_count: 1,
      affected_skill_ids: ["s1"],
      expected_skill_ids: ["s1"],
    },
  ],
  total_tags_inspected: 3,
  total_skills_affected: 2,
  drop_profile_tags: false,
};

const dropProfilePlan: TagFacetMigrationPlan = {
  ...basePlan,
  actions: [
    ...basePlan.actions,
    {
      from_tag: "work-profile",
      to_tag: null,
      action: "drop_legacy_profile",
      reason: "Legacy profile tag",
      affected_skill_count: 1,
      affected_skill_ids: ["s2"],
      expected_skill_ids: ["s2"],
    },
  ],
  drop_profile_tags: true,
};

describe("FacetedTagFilterBar", () => {
  it("groups tags by facet with accurate per-tag skill counts and toggles filters", async () => {
    const onToggle = vi.fn();
    const onClear = vi.fn();
    const tags = [
      "domain:rust",
      "workflow:review",
      "origin:fork",
      "team:platform",
      "legacy",
    ];
    const skills = [
      { tags: ["domain:rust", "workflow:review"] },
      { tags: ["domain:rust", "legacy"] },
      { tags: ["origin:fork", "team:platform"] },
      { tags: [] },
    ];

    const node = mount(
      <FacetedTagFilterBar
        tags={tags}
        skills={skills}
        selected={new Set(["domain:rust"])}
        onToggle={onToggle}
        onClear={onClear}
        hasUntagged={true}
      />,
    );

    expect(node.querySelector('[data-testid="faceted-tag-group-domain"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="faceted-tag-group-workflow"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="faceted-tag-group-origin"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="faceted-tag-group-custom"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="faceted-tag-group-unfaceted"]')).not.toBeNull();

    expect(
      node.querySelector('[data-testid="faceted-tag-count-domain:rust"]')?.textContent,
    ).toBe("2");
    expect(
      node.querySelector('[data-testid="faceted-tag-count-legacy"]')?.textContent,
    ).toBe("1");

    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="faceted-tag-pill-workflow:review"]')!.click();
    });
    expect(onToggle).toHaveBeenCalledWith("workflow:review");

    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="faceted-tags-clear"]')!.click();
    });
    expect(onClear).toHaveBeenCalledTimes(1);
  });

  it("guards against stale preview responses when dropProfileTags toggles and passes the exact previewed plan on Apply", async () => {
    let resolveFirst!: (plan: TagFacetMigrationPlan) => void;
    let resolveSecond!: (plan: TagFacetMigrationPlan) => void;
    let previewCall = 0;

    const appliedReport: TagFacetMigrationReport = {
      dry_run: false,
      applied_actions: 3,
      renamed_tags: 1,
      deleted_tags: 2,
      skipped_tags: 0,
      affected_skill_ids: ["s1", "s2"],
      actions: dropProfilePlan.actions,
    };

    mocks.invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "preview_tag_facet_migration") {
        previewCall += 1;
        if (previewCall === 1) {
          expect(args).toEqual({ dropProfileTags: false });
          return new Promise<TagFacetMigrationPlan>((resolve) => {
            resolveFirst = resolve;
          });
        }
        expect(args).toEqual({ dropProfileTags: true });
        return new Promise<TagFacetMigrationPlan>((resolve) => {
          resolveSecond = resolve;
        });
      }
      if (cmd === "apply_tag_facet_migration") {
        return Promise.resolve(appliedReport);
      }
      return Promise.resolve(null);
    });

    const onTagsMigrated = vi.fn(async () => {});
    const node = mount(
      <FacetedTagFilterBar
        tags={["rust", "github-tools", "work-profile"]}
        skills={[{ tags: ["rust"] }]}
        selected={new Set()}
        onToggle={vi.fn()}
        onClear={vi.fn()}
        hasUntagged={false}
        onTagsMigrated={onTagsMigrated}
      />,
    );

    // Open modal -> first preview starts, Apply must be disabled.
    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="organize-tags-btn"]')!.click();
    });
    const modal = document.body.querySelector<HTMLElement>(
      '[data-testid="tag-facet-migration-modal"]',
    )!;
    expect(modal).not.toBeNull();
    expect(
      modal.querySelector<HTMLButtonElement>('[data-testid="migrate-apply-btn"]')!.disabled,
    ).toBe(true);

    // Toggle dropProfileTags BEFORE the first preview finishes -> triggers second preview.
    await act(async () => {
      modal.querySelector<HTMLInputElement>('[data-testid="migrate-drop-profile-checkbox"]')!.click();
    });

    // Now the stale first preview resolves -> must be discarded; Apply MUST remain disabled.
    await act(async () => {
      resolveFirst(basePlan);
    });
    expect(
      modal.querySelector<HTMLButtonElement>('[data-testid="migrate-apply-btn"]')!.disabled,
    ).toBe(true);
    expect(modal.querySelector('[data-testid="migrate-renames-section"]')).toBeNull();

    // Now the matching second preview resolves -> renders all 3 sections and enables Apply.
    await act(async () => {
      resolveSecond(dropProfilePlan);
    });
    expect(modal.querySelector('[data-testid="migrate-renames-section"]')).not.toBeNull();
    expect(modal.querySelector('[data-testid="migrate-redundant-drops-section"]')).not.toBeNull();
    expect(modal.querySelector('[data-testid="migrate-profile-drops-section"]')).not.toBeNull();

    const applyBtn = modal.querySelector<HTMLButtonElement>('[data-testid="migrate-apply-btn"]')!;
    expect(applyBtn.disabled).toBe(false);

    await act(async () => {
      applyBtn.click();
    });

    expect(mocks.invoke).toHaveBeenCalledWith("apply_tag_facet_migration", {
      plan: dropProfilePlan,
      dropProfileTags: true,
      dryRun: false,
    });
    expect(onTagsMigrated).toHaveBeenCalledTimes(1);
    expect(mocks.toastSuccess).toHaveBeenCalledTimes(1);
    expect(document.body.querySelector('[data-testid="tag-facet-migration-modal"]')).toBeNull();
  });

  it("surfaces stale-plan apply errors inline inside the modal with Refresh preview", async () => {
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "preview_tag_facet_migration") return basePlan;
      if (cmd === "apply_tag_facet_migration") {
        throw new Error("Stale preview plan: tags changed concurrently");
      }
      return null;
    });

    const node = mount(
      <FacetedTagFilterBar
        tags={["rust"]}
        skills={[{ tags: ["rust"] }]}
        selected={new Set()}
        onToggle={vi.fn()}
        onClear={vi.fn()}
        hasUntagged={false}
      />,
    );

    await act(async () => {
      node.querySelector<HTMLButtonElement>('[data-testid="organize-tags-btn"]')!.click();
    });

    const modal = document.body.querySelector<HTMLElement>(
      '[data-testid="tag-facet-migration-modal"]',
    )!;
    await act(async () => {
      modal.querySelector<HTMLButtonElement>('[data-testid="migrate-apply-btn"]')!.click();
    });

    const alert = modal.querySelector('[data-testid="migrate-apply-error"]');
    expect(alert?.textContent).toContain("Stale preview plan: tags changed concurrently");

    // Clicking Refresh preview inside the alert re-runs preview and clears the apply error.
    await act(async () => {
      modal.querySelector<HTMLButtonElement>('[data-testid="migrate-refresh-preview-btn"]')!.click();
    });
    expect(modal.querySelector('[data-testid="migrate-apply-error"]')).toBeNull();
    expect(
      mocks.invoke.mock.calls.filter(([cmd]) => cmd === "preview_tag_facet_migration"),
    ).toHaveLength(2);
  });

  it("traps Tab/Shift+Tab focus inside the Organize Tags modal, marks background inert, and restores focus on Escape (CODEX-W10-W3-7)", async () => {
    mocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "preview_tag_facet_migration") return basePlan;
      return null;
    });

    const node = mount(
      <FacetedTagFilterBar
        tags={["rust"]}
        skills={[{ tags: ["rust"] }]}
        selected={new Set()}
        onToggle={vi.fn()}
        onClear={vi.fn()}
        hasUntagged={false}
      />,
    );

    const trigger = node.querySelector<HTMLButtonElement>('[data-testid="organize-tags-btn"]')!;
    trigger.focus();
    expect(document.activeElement).toBe(trigger);

    await act(async () => {
      trigger.click();
    });

    const modal = document.body.querySelector<HTMLElement>(
      '[data-testid="tag-facet-migration-modal"]',
    )!;
    expect(modal).not.toBeNull();
    // Initial focus moved into modal and background root is marked inert + aria-hidden.
    expect(modal.contains(document.activeElement)).toBe(true);
    expect(node.getAttribute("aria-hidden")).toBe("true");
    expect(node.hasAttribute("inert")).toBe(true);

    const focusables = Array.from(
      modal.querySelectorAll<HTMLElement>("button:not([disabled]), input:not([disabled])"),
    );
    expect(focusables.length).toBeGreaterThanOrEqual(2);
    const first = focusables[0];
    const last = focusables[focusables.length - 1];

    // Shift+Tab from first focusable wraps to last inside modal.
    first.focus();
    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }),
      );
    });
    expect(document.activeElement).toBe(last);

    // Tab from last focusable wraps to first inside modal.
    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Tab", shiftKey: false, bubbles: true, cancelable: true }),
      );
    });
    expect(document.activeElement).toBe(first);

    // Escape closes modal, clears background inert/aria-hidden, and restores focus to trigger.
    await act(async () => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
      );
    });
    expect(document.body.querySelector('[data-testid="tag-facet-migration-modal"]')).toBeNull();
    expect(node.getAttribute("aria-hidden")).toBeNull();
    expect(node.hasAttribute("inert")).toBe(false);
    expect(document.activeElement).toBe(trigger);
  });
});
