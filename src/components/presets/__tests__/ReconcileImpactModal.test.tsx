// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../../../test-utils/mount";
import type { TargetReconcileImpactPreview } from "../../../lib/presetBindingsApi";
import { ReconcileImpactModal } from "../ReconcileImpactModal";

const { invoke, toast, refreshPresets, refreshManagedSkills } = vi.hoisted(() => ({
  invoke: vi.fn(),
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
  refreshPresets: vi.fn(async () => {}),
  refreshManagedSkills: vi.fn(async () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../../../context/AppContext", () => ({
  useOptionalApp: () => ({
    managedSkills: [],
    refreshPresets,
    refreshManagedSkills,
  }),
}));
vi.mock("react-i18next", () => {
  const t = (key: string, opts?: Record<string, unknown>) => {
    const raw = typeof opts?.defaultValue === "string" ? opts.defaultValue : key;
    if (!opts) return raw;
    return raw.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""));
  };
  return { useTranslation: () => ({ t }) };
});

function makePreview(pruneExtras: boolean): TargetReconcileImpactPreview {
  return {
    target_id: "shared:user_agents",
    target_status: "ready",
    drift: {
      target_id: "shared:user_agents",
      target_display_name: "Shared (~/.agents/skills)",
      target_kind: "shared_dir",
      target_enabled: true,
      reachability: "online",
      bound_presets: [{ id: "p-core", name: "Core" }],
      desired_count: 2,
      in_sync_count: 1,
      missing_count: 1,
      blocked_disabled_count: 0,
      blocked_foreign_count: 0,
      excluded_present_count: 0,
      excluded_absent_count: 0,
      ad_hoc_extra_count: 1,
      is_drifted: true,
      items: [
        { skill_id: "s-add", skill_name: "new-skill", status: "missing" },
        { skill_id: "s-extra", skill_name: "ad-hoc-skill", status: "ad_hoc_extra" },
      ],
    },
    planned_additions: ["s-add"],
    planned_removals: pruneExtras ? ["s-extra", "s-stale-db"] : [],
    planned_removal_paths: pruneExtras ? ["C:\\Users\\me\\.agents\\skills\\ad-hoc-skill"] : [],
    blocked_additions: [],
    blocked_removals: [],
    identity_warnings: [
      {
        frontmatter_name: "dup-name",
        normalized_key: "dup-name",
        target_id: "shared:user_agents",
        candidate_skill_id: "s-add",
        candidate_relative_path: "new-skill",
        colliding_relative_path: "existing-skill",
        colliding_path: "C:\\Users\\me\\.agents\\skills\\existing-skill",
        colliding_source: "managed",
        message: "Frontmatter name collides with existing-skill",
      },
    ],
    surface_impacts: [
      {
        surface_id: "codex",
        display_name: "Codex CLI",
        delta: {
          surface_id: "codex",
          before_tokens: 1000,
          after_tokens: pruneExtras ? 900 : 1200,
          token_delta: pruneExtras ? -100 : 200,
          newly_active: [
            {
              frontmatter_name: "new-skill",
              normalized_key: "new-skill",
              slug: "new-skill",
              path: "/p/new-skill",
              estimated_tokens: 200,
            },
          ],
          newly_shadowed: [],
          newly_unshadowed: [],
          new_duplicates: [],
          new_name_collisions: [],
        },
      },
    ],
  };
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  cleanup();
});

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("ReconcileImpactModal", () => {
  it("previews additive vs prune modes, renders surface deltas and collisions, and confirms reconcile", async () => {
    const onClose = vi.fn();
    const onReconciled = vi.fn();
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "preview_target_preset_reconcile") {
        return makePreview(Boolean(args?.pruneExtras));
      }
      if (cmd === "reconcile_target_presets") {
        return {
          ok: true,
          dry_run: false,
          target_id: "shared:user_agents",
          target_display_name: "Shared (~/.agents/skills)",
          status: "reconciled",
          deployed: [{ skill_id: "s-add", skill_name: "new-skill", action: "deploy" }],
          undeployed: [],
          pruned: [{ skill_id: "s-extra", skill_name: "ad-hoc-skill", action: "prune_extra" }],
          blocked: [],
          failed: [],
        };
      }
      return null;
    });

    const view = mount(
      <ReconcileImpactModal
        open={true}
        targetId="shared:user_agents"
        onClose={onClose}
        onReconciled={onReconciled}
      />
    );
    await flush();

    expect(invoke).toHaveBeenCalledWith("preview_target_preset_reconcile", {
      targetId: "shared:user_agents",
      pruneExtras: false,
      includeSurfaceImpact: true,
    });
    expect(view.textContent).toContain("new-skill");
    expect(view.textContent).toContain("Codex CLI");
    expect(view.textContent).toContain("+200 tok");
    expect(view.querySelector('[data-testid="impact-identity-warnings"]')?.textContent).toContain("dup-name");

    // Toggle to Prune Ad-Hoc Extras mode
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-mode-prune"]')!.click();
    });
    await flush();

    expect(invoke).toHaveBeenCalledWith("preview_target_preset_reconcile", {
      targetId: "shared:user_agents",
      pruneExtras: true,
      includeSurfaceImpact: true,
    });
    expect(view.textContent).toContain("ad-hoc-skill");
    expect(view.textContent).toContain("1 removal(s) are database-only cleanups");
    expect(view.textContent).toContain("-100 tok");

    // Check allowDiscardCopyEdits and confirm
    const discardCheckbox = view.querySelector<HTMLInputElement>(
      '[data-testid="impact-discard-copy-edits"]'
    )!;
    await act(async () => discardCheckbox.click());
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-confirm-btn"]')!.click();
    });
    await flush();

    expect(invoke).toHaveBeenCalledWith("reconcile_target_presets", {
      targetId: "shared:user_agents",
      pruneExtras: true,
      allowDiscardCopyEdits: true,
      dryRun: false,
    });
    expect(onReconciled).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("fires exactly one preview when opened with initialPruneExtras=true, resets discard flag on mode switch, deduplicates blocked items, and keeps modal open on ok:false", async () => {
    const onClose = vi.fn();
    const onReconciled = vi.fn();

    const blockedPreview = (pruneExtras: boolean): TargetReconcileImpactPreview => ({
      ...makePreview(pruneExtras),
      blocked_removals: [
        {
          skill_id: "s-extra",
          skill_name: "ad-hoc-skill",
          action: "blocked_conflict",
          message: "Unpushed copy edits",
        },
      ],
    });

    let reconcileMode: "partial" | "offline" = "partial";
    invoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "preview_target_preset_reconcile") {
        return blockedPreview(Boolean(args?.pruneExtras));
      }
      if (cmd === "reconcile_target_presets") {
        if (reconcileMode === "partial") {
          return {
            ok: false,
            dry_run: false,
            target_id: "shared:user_agents",
            target_display_name: "Shared (~/.agents/skills)",
            status: "partial",
            status_reason: "Copy edits blocked removal",
            deployed: [],
            undeployed: [],
            pruned: [],
            blocked: [
              {
                skill_id: "s-extra",
                skill_name: "ad-hoc-skill",
                action: "blocked_conflict",
                message: "Unpushed copy edits",
              },
            ],
            failed: [],
          };
        }
        return {
          ok: false,
          dry_run: false,
          target_id: "shared:user_agents",
          target_display_name: "Shared (~/.agents/skills)",
          status: "target_offline",
          status_reason: "Target went offline",
          deployed: [],
          undeployed: [],
          pruned: [],
          blocked: [],
          failed: [],
        };
      }
      return null;
    });

    const view = mount(
      <ReconcileImpactModal
        open={true}
        targetId="shared:user_agents"
        initialPruneExtras={true}
        onClose={onClose}
        onReconciled={onReconciled}
      />
    );
    await flush();

    // Exactly 1 preview call on open with pruneExtras: true (no double fetch)
    const previewCalls = invoke.mock.calls.filter(([cmd]) => cmd === "preview_target_preset_reconcile");
    expect(previewCalls).toHaveLength(1);
    expect(previewCalls[0][1]).toEqual({
      targetId: "shared:user_agents",
      pruneExtras: true,
      includeSurfaceImpact: true,
    });

    // Check discard edits, then click confirm -> partial result reloads preview without duplicating blocked row
    const discardBox = view.querySelector<HTMLInputElement>(
      '[data-testid="impact-discard-copy-edits"]'
    )!;
    await act(async () => discardBox.click());
    expect(discardBox.checked).toBe(true);

    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-confirm-btn"]')!.click();
    });
    await flush();

    expect(onClose).not.toHaveBeenCalled();
    expect(view.querySelectorAll('[data-testid="impact-blocked-section"] li')).toHaveLength(1);

    // Switching mode Additive <-> Prune resets allowDiscardCopyEdits and clears stale status reason
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-mode-additive"]')!.click();
    });
    await flush();
    expect(view.querySelector('[data-testid="impact-reconcile-status-reason"]')).toBeNull();
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-mode-prune"]')!.click();
    });
    await flush();
    expect(
      view.querySelector<HTMLInputElement>('[data-testid="impact-discard-copy-edits"]')!.checked
    ).toBe(false);

    // Confirming when target_offline returns ok:false keeps modal open and surfaces status_reason
    reconcileMode = "offline";
    toast.success.mockClear();
    await act(async () => {
      view.querySelector<HTMLButtonElement>('[data-testid="impact-confirm-btn"]')!.click();
    });
    await flush();
    expect(onClose).not.toHaveBeenCalled();
    expect(toast.success).not.toHaveBeenCalled();
    expect(view.querySelector('[data-testid="impact-reconcile-status-reason"]')?.textContent).toContain(
      "Target went offline"
    );
  });
});
