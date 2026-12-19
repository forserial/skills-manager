// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import type { Project } from "../lib/tauri";
import type {
  AgentSurfaceSpec,
  EffectiveLoadReportDto,
} from "../lib/effectiveLoadApi";
import { EffectiveLoadView } from "./EffectiveLoadView";

const { invoke, toast, openSkillDetailById, refreshManagedSkills } = vi.hoisted(
  () => ({
    invoke: vi.fn(),
    toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
    openSkillDetailById: vi.fn(),
    refreshManagedSkills: vi.fn(async () => {}),
  })
);

const MOCK_PROJECTS: Project[] = [
  {
    id: "proj-lingotorte",
    name: "lingotorte",
    path: "C:\\Users\\dev\\git\\lingotorte",
    workspace_type: "project",
    linked_agent_name: null,
    linked_agent_key: null,
    supports_skill_toggle: true,
    sort_order: 0,
    skill_count: 4,
    sync_health: {
      in_sync: 4,
      project_newer: 0,
      center_newer: 0,
      diverged: 0,
      project_only: 0,
    },
    created_at: 1,
    updated_at: 1,
  },
  {
    id: "proj-c557",
    name: "C557711DataService",
    path: "C:\\Users\\dev\\git\\C557711DataService",
    workspace_type: "project",
    linked_agent_name: null,
    linked_agent_key: null,
    supports_skill_toggle: true,
    sort_order: 1,
    skill_count: 6,
    sync_health: {
      in_sync: 6,
      project_newer: 0,
      center_newer: 0,
      diverged: 0,
      project_only: 0,
    },
    created_at: 1,
    updated_at: 1,
  },
];

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("sonner", () => ({ toast }));
vi.mock("../context/AppContext", () => ({
  useApp: () => ({
    projects: MOCK_PROJECTS,
    tools: [],
    openSkillDetailById,
    refreshManagedSkills,
  }),
  useOptionalApp: () => ({ tools: [] }),
}));
vi.mock("react-i18next", () => {
  const t = (key: string, options?: Record<string, unknown>) => {
    const raw =
      typeof options?.defaultValue === "string" ? options.defaultValue : key;
    if (!options) return raw;
    return raw.replace(/\{\{(\w+)\}\}/g, (_, token: string) =>
      String(options[token] ?? "")
    );
  };
  return { useTranslation: () => ({ t }) };
});

const SURFACES: AgentSurfaceSpec[] = [
  {
    surface_id: "antigravity_cli",
    display_name: "Antigravity CLI",
    primary_agent_key: "antigravity",
    instance_target_id: null,
    read_roots: [
      {
        label: "Gemini Global",
        root: { kind: "global_agent_dir", agent_key: "gemini_cli", recursive: false },
        is_vendor_tier: false,
        resolved_path: "C:\\Users\\dev\\.gemini\\skills",
        target_id: "global:gemini_cli",
      },
      {
        label: "Shared (~/.agents/skills)",
        root: { kind: "shared_user_dir" },
        is_vendor_tier: false,
        resolved_path: "C:\\Users\\dev\\.agents\\skills",
        target_id: "shared:user_agents",
      },
    ],
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    token_budget: {
      ceiling_tokens: 20000,
      shared_budget_note: "Shared with built-ins, rules, workflows, and MCP tools.",
    },
    hidden: false,
    is_builtin: true,
  },
  {
    surface_id: "codex",
    display_name: "Codex CLI",
    primary_agent_key: "codex",
    instance_target_id: null,
    read_roots: [
      {
        label: "Codex Global",
        root: { kind: "global_agent_dir", agent_key: "codex", recursive: true },
        is_vendor_tier: false,
        resolved_path: "C:\\Users\\dev\\.codex\\skills",
        target_id: "global:codex",
      },
    ],
    collision_policy: "loads_all_duplicates",
    prompt_format: "compact_name_path",
    honors_disable_model_invocation: true,
    token_budget: null,
    hidden: false,
    is_builtin: true,
  },
  {
    surface_id: "hermes:profile:acumatica-dev",
    display_name: "Hermes · acumatica-dev",
    primary_agent_key: "hermes",
    instance_target_id: "instance:hermes:profile:acumatica-dev",
    read_roots: [
      {
        label: "Hermes · acumatica-dev",
        root: {
          kind: "instance_target_dir",
          target_id: "instance:hermes:profile:acumatica-dev",
          recursive: true,
        },
        is_vendor_tier: false,
        resolved_path: "\\\\wsl.localhost\\hermes\\home\\dev\\.hermes\\skills",
        target_id: "instance:hermes:profile:acumatica-dev",
      },
    ],
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    token_budget: null,
    hidden: false,
    is_builtin: false,
  },
];

const HIDDEN_SURFACE: AgentSurfaceSpec = {
  ...SURFACES[0],
  surface_id: "antigravity_ide",
  display_name: "Antigravity IDE",
  hidden: true,
};

function makeAntigravityReport(
  overrides: Partial<EffectiveLoadReportDto> = {}
): EffectiveLoadReportDto {
  return {
    surface_id: "antigravity_cli",
    display_name: "Antigravity CLI",
    primary_agent_key: "antigravity",
    collision_policy: "first_wins_by_name",
    prompt_format: "name_desc_path",
    honors_disable_model_invocation: false,
    include_vendor_tiers: true,
    project_id: null,
    project_name: null,
    project_root_path: null,
    evaluated_at: 1700000000,
    roots: [
      {
        rank: 1,
        label: "Gemini Global",
        kind: { kind: "global_agent_dir", agent_key: "gemini_cli", recursive: false },
        path: "C:\\Users\\dev\\.gemini\\skills",
        target_id: "global:gemini_cli",
        is_vendor_tier: false,
        available: true,
        skip_reason: null,
        total_entries: 2,
        active_count: 1,
        shadowed_count: 0,
        duplicate_count: 0,
        hidden_dmi_count: 0,
        broken_count: 1,
        estimated_tokens: 12000,
      },
      {
        rank: 2,
        label: "Shared (~/.agents/skills)",
        kind: { kind: "shared_user_dir" },
        path: "C:\\Users\\dev\\.agents\\skills",
        target_id: "shared:user_agents",
        is_vendor_tier: false,
        available: true,
        skip_reason: null,
        total_entries: 2,
        active_count: 0,
        shadowed_count: 1,
        duplicate_count: 0,
        hidden_dmi_count: 0,
        broken_count: 0,
        estimated_tokens: 0,
      },
      {
        rank: 3,
        label: "Antigravity Plugins",
        kind: { kind: "vendor_antigravity_plugins" },
        path: "C:\\Users\\dev\\.gemini\\config\\plugins",
        target_id: null,
        is_vendor_tier: true,
        available: true,
        skip_reason: null,
        total_entries: 1,
        active_count: 1,
        shadowed_count: 0,
        duplicate_count: 0,
        hidden_dmi_count: 0,
        broken_count: 0,
        estimated_tokens: 4200,
      },
    ],
    incomplete_roots: [
      {
        root_label: "WSL Hermes",
        path: "\\\\wsl.localhost\\hermes\\home\\dev\\.hermes\\skills",
        kind: "wsl_stopped",
        message: "WSL distro 'hermes' is stopped; skipped without waking.",
      },
    ],
    budget: {
      ceiling_tokens: 20000,
      user_roots_tokens: 12000,
      vendor_tiers_tokens: 4200,
      total_tokens: 16200,
      utilization_pct: 81.0,
      format: "name_desc_path",
      is_estimate: true,
      note: "Shared with built-ins, rules, workflows, and MCP tools.",
    },
    counts: {
      active_visible: 2,
      hidden_dmi: 0,
      shadowed: 1,
      duplicate_loaded: 0,
      name_collisions: 1,
      broken_links: 1,
      foreign_replaced: 1,
      vendor_tier_entries: 1,
    },
    entries: [
      {
        frontmatter_name: "readable-code",
        normalized_key: "readable-code",
        slug: "readable-code",
        relative_path: "readable-code",
        source_root_rank: 1,
        source_root_label: "Gemini Global",
        source_root_kind: {
          kind: "global_agent_dir",
          agent_key: "gemini_cli",
          recursive: false,
        },
        target_id: "global:gemini_cli",
        deployment_id: "dep-readable",
        skill_id: "sk-readable",
        target_entry_id: null,
        path: "C:\\Users\\dev\\.gemini\\skills\\readable-code",
        link_target: null,
        status: "active",
        shadowed_by_path: null,
        ownership_class: null,
        owner_hint: null,
        description_len: 120,
        disable_model_invocation: false,
        estimated_tokens: 12000,
        is_vendor_tier: false,
        is_foreign_replaced: false,
        has_name_collision: true,
        remediations: [{ action: "open_skill_detail", skill_id: "sk-readable" }],
      },
      {
        frontmatter_name: "readable-code",
        normalized_key: "readable-code-shadow",
        slug: "readable-code-dev",
        relative_path: "readable-code-dev",
        source_root_rank: 2,
        source_root_label: "Shared (~/.agents/skills)",
        source_root_kind: { kind: "shared_user_dir" },
        target_id: "shared:user_agents",
        deployment_id: "dep-shadow",
        skill_id: "sk-readable-2",
        target_entry_id: null,
        path: "C:\\Users\\dev\\.agents\\skills\\readable-code-dev",
        link_target: "C:\\Users\\dev\\git\\readable-code",
        status: "shadowed",
        shadowed_by_path: "C:\\Users\\dev\\.gemini\\skills\\readable-code",
        ownership_class: "third_party",
        owner_hint: "dev_override",
        description_len: 100,
        disable_model_invocation: false,
        estimated_tokens: 45,
        is_vendor_tier: false,
        is_foreign_replaced: false,
        has_name_collision: false,
        remediations: [
          {
            action: "undeploy_from_target",
            skill_id: "sk-readable-2",
            target_id: "shared:user_agents",
            target_label: "Shared (~/.agents/skills)",
          },
          {
            action: "inspect_shadow_diff",
            winner_path: "C:\\Users\\dev\\.gemini\\skills\\readable-code",
            shadowed_path: "C:\\Users\\dev\\.agents\\skills\\readable-code-dev",
          },
        ],
      },
      {
        frontmatter_name: "orca-cli",
        normalized_key: "orca-cli",
        slug: "orca-cli",
        relative_path: "orca-cli",
        source_root_rank: 2,
        source_root_label: "Shared (~/.agents/skills)",
        source_root_kind: { kind: "shared_user_dir" },
        target_id: "global:claude_code",
        deployment_id: "dep-orca",
        skill_id: "sk-orca",
        target_entry_id: null,
        path: "C:\\Users\\dev\\.claude\\skills\\orca-cli",
        link_target: "C:\\Users\\dev\\.agents\\skills\\orca-cli",
        status: "foreign_replaced",
        shadowed_by_path: null,
        ownership_class: "third_party",
        owner_hint: "orca",
        description_len: 80,
        disable_model_invocation: false,
        estimated_tokens: 30,
        is_vendor_tier: false,
        is_foreign_replaced: true,
        has_name_collision: false,
        remediations: [
          {
            action: "forget_deployment_db_only",
            deployment_id: "dep-orca",
            target_id: "global:claude_code",
          },
          {
            action: "relink_deployment",
            deployment_id: "dep-orca",
            skill_id: "sk-orca",
            target_id: "global:claude_code",
          },
        ],
      },
      {
        frontmatter_name: "dead-link",
        normalized_key: "dead-link",
        slug: "dead-link",
        relative_path: "dead-link",
        source_root_rank: 1,
        source_root_label: "Gemini Global",
        source_root_kind: {
          kind: "global_agent_dir",
          agent_key: "gemini_cli",
          recursive: false,
        },
        target_id: "global:gemini_cli",
        deployment_id: null,
        skill_id: null,
        target_entry_id: "te-broken-1",
        path: "C:\\Users\\dev\\.gemini\\skills\\dead-link",
        link_target: "C:\\missing\\target",
        status: "broken_link",
        shadowed_by_path: null,
        ownership_class: "broken_link",
        owner_hint: "broken_link",
        description_len: 0,
        disable_model_invocation: false,
        estimated_tokens: 0,
        is_vendor_tier: false,
        is_foreign_replaced: false,
        has_name_collision: false,
        remediations: [
          {
            action: "remove_broken_link",
            target_id: "global:gemini_cli",
            entry_id: "te-broken-1",
            path: "C:\\Users\\dev\\.gemini\\skills\\dead-link",
          },
          {
            action: "scan_target",
            target_id: "global:gemini_cli",
            target_label: "Gemini Global",
          },
        ],
      },
      {
        frontmatter_name: "acumatica-dev",
        normalized_key: "acumatica-dev",
        slug: "acumatica-dev",
        relative_path: "acumatica-dev",
        source_root_rank: 3,
        source_root_label: "Antigravity Plugins",
        source_root_kind: { kind: "vendor_antigravity_plugins" },
        target_id: null,
        deployment_id: null,
        skill_id: null,
        target_entry_id: null,
        path: "C:\\Users\\dev\\.gemini\\config\\plugins\\acumatica\\skills\\acumatica-dev",
        link_target: null,
        status: "active",
        shadowed_by_path: null,
        ownership_class: "third_party",
        owner_hint: "antigravity_plugin",
        description_len: 300,
        disable_model_invocation: false,
        estimated_tokens: 4200,
        is_vendor_tier: true,
        is_foreign_replaced: false,
        has_name_collision: false,
        remediations: [],
      },
    ],
    remediations: [],
    ...overrides,
  };
}

function makeCodexReport(
  overrides: Partial<EffectiveLoadReportDto> = {}
): EffectiveLoadReportDto {
  return {
    surface_id: "codex",
    display_name: "Codex CLI",
    primary_agent_key: "codex",
    collision_policy: "loads_all_duplicates",
    prompt_format: "compact_name_path",
    honors_disable_model_invocation: true,
    include_vendor_tiers: true,
    project_id: null,
    project_name: null,
    project_root_path: null,
    evaluated_at: 1700000001,
    roots: [
      {
        rank: 1,
        label: "Codex Global",
        kind: { kind: "global_agent_dir", agent_key: "codex", recursive: true },
        path: "C:\\Users\\dev\\.codex\\skills",
        target_id: "global:codex",
        is_vendor_tier: false,
        available: true,
        skip_reason: null,
        total_entries: 2,
        active_count: 1,
        shadowed_count: 0,
        duplicate_count: 1,
        hidden_dmi_count: 1,
        broken_count: 0,
        estimated_tokens: 1550,
      },
    ],
    incomplete_roots: [],
    budget: {
      ceiling_tokens: null,
      user_roots_tokens: 1100,
      vendor_tiers_tokens: 450,
      total_tokens: 1550,
      utilization_pct: null,
      format: "compact_name_path",
      is_estimate: true,
      note: "Compact name + path format (no descriptions).",
    },
    counts: {
      active_visible: 1,
      hidden_dmi: 1,
      shadowed: 0,
      duplicate_loaded: 1,
      name_collisions: 0,
      broken_links: 0,
      foreign_replaced: 0,
      vendor_tier_entries: 0,
    },
    entries: [
      {
        frontmatter_name: "beads",
        normalized_key: "beads",
        slug: "beads",
        relative_path: "beads",
        source_root_rank: 1,
        source_root_label: "Codex Global",
        source_root_kind: {
          kind: "global_agent_dir",
          agent_key: "codex",
          recursive: true,
        },
        target_id: "global:codex",
        deployment_id: "dep-beads",
        skill_id: "sk-beads",
        target_entry_id: null,
        path: "C:\\Users\\dev\\.codex\\skills\\beads",
        link_target: null,
        status: "duplicate_loaded",
        shadowed_by_path: null,
        ownership_class: null,
        owner_hint: null,
        description_len: 50,
        disable_model_invocation: false,
        estimated_tokens: 20,
        is_vendor_tier: false,
        is_foreign_replaced: false,
        has_name_collision: false,
        remediations: [],
      },
      {
        frontmatter_name: "coordinator-mode",
        normalized_key: "coordinator-mode",
        slug: "coordinator-mode",
        relative_path: "coordinator-mode",
        source_root_rank: 1,
        source_root_label: "Codex Global",
        source_root_kind: {
          kind: "global_agent_dir",
          agent_key: "codex",
          recursive: true,
        },
        target_id: "global:codex",
        deployment_id: null,
        skill_id: null,
        target_entry_id: null,
        path: "C:\\Users\\dev\\.codex\\skills\\coordinator-mode",
        link_target: null,
        status: "hidden_dmi",
        shadowed_by_path: null,
        ownership_class: "third_party",
        owner_hint: "codex_system",
        description_len: 40,
        disable_model_invocation: true,
        estimated_tokens: 0,
        is_vendor_tier: false,
        is_foreign_replaced: false,
        has_name_collision: false,
        remediations: [],
      },
    ],
    remediations: [],
    ...overrides,
  };
}

function LocationProbe() {
  const loc = useLocation();
  return <output data-testid="location-probe">{`${loc.pathname}${loc.search}`}</output>;
}

async function renderView(initialEntry = "/effective-load") {
  const node = mount(
    <MemoryRouter initialEntries={[initialEntry]}>
      <Routes>
        <Route
          path="/effective-load"
          element={
            <>
              <EffectiveLoadView />
              <LocationProbe />
            </>
          }
        />
        <Route path="/my-skills" element={<LocationProbe />} />
      </Routes>
    </MemoryRouter>
  );
  await act(async () => {});
  await act(async () => {});
  return node;
}

function setInputValue(input: HTMLInputElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(
    input,
    value
  );
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function setSelectValue(select: HTMLSelectElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!.set!.call(
    select,
    value
  );
  select.dispatchEvent(new Event("change", { bubbles: true }));
}

describe("EffectiveLoadView", () => {
  beforeEach(() => {
    invoke.mockReset();
    toast.success.mockReset();
    toast.warning.mockReset();
    toast.error.mockReset();
    openSkillDetailById.mockReset();
    refreshManagedSkills.mockReset();

    invoke.mockImplementation(
      async (cmd: string, args?: Record<string, unknown>) => {
        switch (cmd) {
          case "list_effective_load_surfaces":
            return args?.includeHidden
              ? [...SURFACES, HIDDEN_SURFACE]
              : [...SURFACES];
          case "evaluate_effective_load_surface": {
            const surfaceId = String(args?.surfaceId ?? "");
            const projectId = (args?.projectId as string | null) ?? null;
            const includeVendorTiers =
              args?.includeVendorTiers === undefined
                ? true
                : Boolean(args.includeVendorTiers);
            const projectName =
              MOCK_PROJECTS.find((p) => p.id === projectId)?.name ?? null;
            if (surfaceId === "codex") {
              return makeCodexReport({
                project_id: projectId,
                project_name: projectName,
                include_vendor_tiers: includeVendorTiers,
              });
            }
            if (surfaceId === "hermes:profile:acumatica-dev") {
              return makeCodexReport({
                surface_id: "hermes:profile:acumatica-dev",
                display_name: "Hermes · acumatica-dev",
                primary_agent_key: "hermes",
                project_id: projectId,
                project_name: projectName,
                include_vendor_tiers: includeVendorTiers,
              });
            }
            return makeAntigravityReport({
              project_id: projectId,
              project_name: projectName,
              include_vendor_tiers: includeVendorTiers,
            });
          }
          case "get_settings":
            return JSON.stringify({ antigravity_ide: { hidden: true } });
          case "save_surface_readset_overrides":
            return [...SURFACES, HIDDEN_SURFACE];
          case "reset_surface_readset_override":
            return [...SURFACES, { ...HIDDEN_SURFACE, hidden: false }];
          case "undeploy_skill_from_target":
            return { ok: true, dry_run: false, changed: true };
          case "deploy_skill_to_target":
            return { ok: true, dry_run: false, changed: true };
          case "forget_deployment_db_only":
            return { ok: true };
          case "remove_broken_link_entry":
            return { ok: true, removed_from_disk: true, db_entry_removed: true };
          case "scan_deployment_target":
            return { target_id: args?.targetId, complete: true };
          case "reconcile_global_deployment_pointers":
            return {
              dry_run: false,
              targets_checked: 4,
              deployments_checked: 120,
              updated_count: 3,
              ok_count: 117,
              foreign_replaced_count: 3,
              missing_count: 0,
              broken_link_count: 0,
              skipped_targets: [],
              items: [],
            };
          default:
            return null;
        }
      }
    );
  });

  afterEach(cleanup);

  it("renders default surface with budget gauge, incomplete-roots banner, precedence stack, and grouped entries", async () => {
    const node = await renderView("/effective-load");

    expect(
      node.querySelector('[data-testid="surface-tab-antigravity_cli"]')?.getAttribute(
        "aria-selected"
      )
    ).toBe("true");
    expect(node.querySelector('[data-testid="budget-gauge"]')).not.toBeNull();
    expect(
      node.querySelector('[data-testid="budget-utilization-pct"]')?.textContent
    ).toBe("81%");
    expect(
      node.querySelector('[data-testid="incomplete-roots-banner"]')?.textContent
    ).toContain("wsl_stopped");
    expect(
      node.querySelector('[data-testid="precedence-root-1"]')?.textContent
    ).toContain("Gemini Global");
    expect(
      node.querySelector('[data-testid="entries-group-user"]')
    ).not.toBeNull();
    expect(
      node.querySelector('[data-testid="entries-group-vendor"]')
    ).not.toBeNull();
  });

  it("honors ?surface, ?target, ?agent, and ?project deep-link query params", async () => {
    // 1. ?target picks the exact instance surface
    const nodeTarget = await renderView(
      "/effective-load?target=instance:hermes:profile:acumatica-dev"
    );
    expect(
      nodeTarget
        .querySelector('[data-testid="surface-tab-hermes:profile:acumatica-dev"]')
        ?.getAttribute("aria-selected")
    ).toBe("true");
    cleanup();

    // 2. ?agent + ?project picks agent surface and project overlay
    const nodeAgent = await renderView(
      "/effective-load?agent=codex&project=proj-lingotorte"
    );
    expect(
      nodeAgent
        .querySelector('[data-testid="surface-tab-codex"]')
        ?.getAttribute("aria-selected")
    ).toBe("true");
    expect(
      nodeAgent.querySelector('[data-testid="budget-breakdown"]')
    ).not.toBeNull();
    expect(
      nodeAgent.querySelector('[data-testid="surface-dmi-badge"]')
    ).not.toBeNull();
    expect(
      nodeAgent.querySelector('[data-testid="active-project-badge"]')?.textContent
    ).toContain("lingotorte");
    expect(invoke).toHaveBeenCalledWith("evaluate_effective_load_surface", {
      surfaceId: "codex",
      projectId: "proj-lingotorte",
      includeVendorTiers: true,
    });
  });

  it("switches surfaces, switches + Project context, toggles vendor tiers, and syncs URL params", async () => {
    const node = await renderView("/effective-load");

    // Switch to Codex CLI tab
    const codexTab = node.querySelector<HTMLButtonElement>(
      '[data-testid="surface-tab-codex"]'
    )!;
    await act(async () => {
      codexTab.click();
    });
    expect(
      node.querySelector('[data-testid="location-probe"]')?.textContent
    ).toBe("/effective-load?surface=codex");
    expect(
      node.querySelector('[data-testid="budget-breakdown"]')
    ).not.toBeNull();

    // Select a project context
    const projectSelect = node.querySelector<HTMLSelectElement>(
      '[data-testid="project-context-select"]'
    )!;
    await act(async () => {
      setSelectValue(projectSelect, "proj-c557");
    });
    expect(
      node.querySelector('[data-testid="location-probe"]')?.textContent
    ).toBe("/effective-load?surface=codex&project=proj-c557");
    expect(invoke).toHaveBeenCalledWith("evaluate_effective_load_surface", {
      surfaceId: "codex",
      projectId: "proj-c557",
      includeVendorTiers: true,
    });

    // Toggle vendor tiers off (defaults to true)
    const vendorSwitch = node.querySelector<HTMLButtonElement>('button[role="switch"]')!;
    expect(vendorSwitch.getAttribute("aria-checked")).toBe("true");
    await act(async () => {
      vendorSwitch.click();
    });
    expect(vendorSwitch.getAttribute("aria-checked")).toBe("false");
    expect(invoke).toHaveBeenCalledWith("evaluate_effective_load_surface", {
      surfaceId: "codex",
      projectId: "proj-c557",
      includeVendorTiers: false,
    });
  });

  it("filters entries via interactive filter pills, search box, and collapses precedence stack", async () => {
    const node = await renderView("/effective-load");

    // Collapse precedence stack
    const toggleStack = node.querySelector<HTMLButtonElement>(
      '[data-testid="precedence-stack-toggle"]'
    )!;
    expect(node.querySelector('[data-testid="precedence-stack-list"]')).not.toBeNull();
    await act(async () => {
      toggleStack.click();
    });
    expect(node.querySelector('[data-testid="precedence-stack-list"]')).toBeNull();

    // Filter to Link Issues (foreign_replaced + broken_link = 2)
    const linkIssuesPill = node.querySelector<HTMLButtonElement>(
      '[data-testid="filter-pill-link_issues"]'
    )!;
    await act(async () => {
      linkIssuesPill.click();
    });
    expect(
      node.querySelector('[data-testid="filtered-entries-summary"]')?.textContent
    ).toBe("Showing 2 of 5");

    // Further narrow by search query
    const searchInput = node.querySelector<HTMLInputElement>(
      '[data-testid="effective-load-search"]'
    )!;
    await act(async () => {
      setInputValue(searchInput, "orca");
    });
    expect(
      node.querySelector('[data-testid="filtered-entries-summary"]')?.textContent
    ).toBe("Showing 1 of 5");
  });

  it("wires all 1-click remediation actions, shadow diff modal, and open skill navigation", async () => {
    const node = await renderView("/effective-load");

    // 1. Inspect Shadow Diff opens modal with winner + shadowed paths
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-inspect-diff-readable-code-shadow"]'
        )!
        .click();
    });
    expect(node.querySelector('[data-testid="shadow-diff-modal"]')).not.toBeNull();
    expect(
      node.querySelector('[data-testid="shadow-winner-path"]')?.textContent
    ).toContain(".gemini\\skills\\readable-code");

    // 2. Undeploy from target
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-undeploy-readable-code-shadow"]'
        )!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("undeploy_skill_from_target", {
      skillId: "sk-readable-2",
      targetId: "shared:user_agents",
      discardUnpushedCopyEdits: false,
      dryRun: false,
    });
    expect(refreshManagedSkills).toHaveBeenCalled();

    // 3. Forget Deployment DB-only
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="action-forget-db-orca-cli"]')!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("forget_deployment_db_only", {
      deploymentId: "dep-orca",
      markExternalOwned: true,
    });

    // 4. Relink Deployment
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="action-relink-orca-cli"]')!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("deploy_skill_to_target", {
      skillId: "sk-orca",
      targetId: "global:claude_code",
      modeOverride: null,
      categoryRelDir: null,
      forceOverwriteDiverged: false,
      dryRun: false,
    });

    // 5. Remove Broken Link
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-remove-broken-dead-link"]'
        )!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("remove_broken_link_entry", {
      entryId: "te-broken-1",
      dryRun: false,
    });

    // 6. Scan Target
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-scan-target-dead-link"]'
        )!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("scan_deployment_target", {
      targetId: "global:gemini_cli",
    });

    // 7. Reconcile Pointers button
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="reconcile-pointers-btn"]')!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("reconcile_global_deployment_pointers", {
      targetId: null,
      dryRun: false,
    });

    // 8. Open Skill Detail navigates to /my-skills
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-open-skill-readable-code"]'
        )!
        .click();
    });
    expect(openSkillDetailById).toHaveBeenCalledWith("sk-readable");
    expect(
      node.querySelector('[data-testid="location-probe"]')?.textContent
    ).toBe("/my-skills");
  });

  it("opens Configure Surfaces modal and saves/resets surface overrides", async () => {
    const node = await renderView("/effective-load");

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    expect(
      node.querySelector('[data-testid="surface-overrides-modal"]')
    ).not.toBeNull();

    // Update ceiling for active surface and save
    const ceilingInput = node.querySelector<HTMLInputElement>(
      '[data-testid="override-ceiling-input"]'
    )!;
    await act(async () => {
      setInputValue(ceilingInput, "18000");
    });

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="save-surface-overrides-btn"]'
        )!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("save_surface_readset_overrides", {
      overrides: {
        antigravity_cli: { ceiling_tokens_override: 18000 },
        antigravity_ide: { hidden: true },
      },
    });
  });

  it("ignores stale evaluation responses when switching surfaces rapidly", async () => {
    const resolvers = new Map<string, (report: EffectiveLoadReportDto) => void>();
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "evaluate_effective_load_surface") {
        const sid = String(args?.surfaceId ?? "");
        return new Promise<EffectiveLoadReportDto>((resolve) => {
          resolvers.set(sid, resolve);
        });
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    expect(resolvers.has("antigravity_cli")).toBe(true);

    // Rapidly switch to Codex before Antigravity responds
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="surface-tab-codex"]')!
        .click();
    });
    expect(resolvers.has("codex")).toBe(true);

    // Newer Codex request resolves FIRST
    await act(async () => {
      resolvers.get("codex")!(makeCodexReport());
    });
    expect(node.querySelector('[data-testid="budget-breakdown"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="budget-gauge"]')).toBeNull();

    // Older Antigravity request resolves SECOND — must be ignored!
    await act(async () => {
      resolvers.get("antigravity_cli")!(makeAntigravityReport());
    });
    expect(node.querySelector('[data-testid="budget-breakdown"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="budget-gauge"]')).toBeNull();
  });

  it("prevents duplicate remediation IPC calls on rapid double-clicks and supports override reset", async () => {
    let resolveUndeploy: (() => void) | null = null;
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "undeploy_skill_from_target") {
        return new Promise((resolve) => {
          resolveUndeploy = () => resolve({ ok: true, dry_run: false, changed: true });
        });
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    const undeployBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="action-undeploy-readable-code-shadow"]'
    )!;

    // Fire two clicks back-to-back before the first resolves
    await act(async () => {
      undeployBtn.click();
      undeployBtn.click();
    });

    const undeployCalls = invoke.mock.calls.filter(
      ([cmd]) => cmd === "undeploy_skill_from_target"
    );
    expect(undeployCalls).toHaveLength(1);
    expect(undeployBtn.disabled).toBe(true);

    await act(async () => {
      resolveUndeploy?.();
    });
    expect(undeployBtn.disabled).toBe(false);

    // Open Configure Surfaces modal and reset a single surface override
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="reset-single-surface-btn"]')!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("reset_surface_readset_override", {
      surfaceId: "antigravity_cli",
    });
  });
});
