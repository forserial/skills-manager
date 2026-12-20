// @vitest-environment jsdom
import { act } from "react";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import { onSyncInboxChanged } from "../components/sync-inbox/inboxEvents";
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
          case "relink_tracked_deployment":
            return { ok: true, dry_run: false, changed: true };
          case "compare_effective_skill_paths":
            return {
              left_path: String(args?.leftPath ?? ""),
              right_path: String(args?.rightPath ?? ""),
              left_exists: true,
              right_exists: true,
              identical_content: false,
              left_bytes: 120,
              right_bytes: 98,
              left_name: "readable-code",
              right_name: "readable-code",
              left_excerpt: "---\nname: readable-code\n---\nWinner version",
              right_excerpt: "---\nname: readable-code\n---\nOther copy",
              warning: null,
            };
          case "forget_deployment_db_only":
            return { ok: true };
          case "remove_broken_link_entry":
            return { ok: true, removed_from_disk: true, db_entry_removed: true };
          case "scan_deployment_target":
            return {
              target_id: args?.targetId,
              display_name: "Gemini Global",
              complete: true,
              skipped_offline: false,
              skip_reason: null,
            };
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
      requireMissingOnDisk: false,
    });

    // 4. Relink Deployment
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="action-relink-orca-cli"]')!
        .click();
    });
    expect(invoke).toHaveBeenCalledWith("relink_tracked_deployment", {
      deploymentId: "dep-orca",
      expectedLinkTarget: "C:\\Users\\dev\\.agents\\skills\\orca-cli",
      expectBrokenLink: false,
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
  }, 15_000);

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
      checkExpectedRaw: true,
      expectedRawJson: JSON.stringify({ antigravity_ide: { hidden: true } }),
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

  // ── Wave 3 Round 1 Regression Tests (Lane 3A) ──

  it("never renders stale surface report/actions while loading, on rejection, after out-of-order remediation, or when hiding the last surface (CODEX-W8-W3-2)", async () => {
    let rejectCodex: ((err: Error) => void) | null = null;
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (
        cmd === "evaluate_effective_load_surface" &&
        args?.surfaceId === "codex"
      ) {
        return new Promise<EffectiveLoadReportDto>((_resolve, reject) => {
          rejectCodex = reject;
        });
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    expect(
      node.querySelector('[data-testid="action-forget-db-orca-cli"]')
    ).not.toBeNull();

    // Switch to Codex while Codex evaluation is pending -> Antigravity report & actions must vanish immediately.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="surface-tab-codex"]')!
        .click();
    });
    expect(
      node.querySelector('[data-testid="action-forget-db-orca-cli"]')
    ).toBeNull();
    expect(
      node.querySelector('[data-testid="budget-gauge"]')
    ).toBeNull();

    // Reject Codex evaluation -> error banner appears, still ZERO Antigravity rows or Forget buttons!
    await act(async () => {
      rejectCodex?.(new Error("codex evaluation failed"));
    });
    expect(
      node.querySelector('[data-testid="effective-load-error"]')
    ).not.toBeNull();
    expect(
      node.querySelector('[data-testid="action-forget-db-orca-cli"]')
    ).toBeNull();

    // Now test out-of-order post-remediation refresh: start Forget on Antigravity,
    // switch to Codex while Forget is pending, then resolve Forget -> Codex must stay rendered!
    let resolveForget: (() => void) | null = null;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "forget_deployment_db_only") {
        return new Promise((resolve) => {
          resolveForget = () => resolve({ ok: true });
        });
      }
      return baseImpl(cmd, args);
    });

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="surface-tab-antigravity_cli"]'
        )!
        .click();
    });
    await act(async () => {});
    expect(
      node.querySelector('[data-testid="action-forget-db-orca-cli"]')
    ).not.toBeNull();

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-forget-db-orca-cli"]'
        )!
        .click();
    });
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="surface-tab-codex"]')!
        .click();
    });
    await act(async () => {});
    expect(node.querySelector('[data-testid="budget-breakdown"]')).not.toBeNull();

    // Resolve older Antigravity Forget -> must refresh Codex, NOT restore Antigravity's gauge!
    await act(async () => {
      resolveForget?.();
    });
    await act(async () => {});
    expect(node.querySelector('[data-testid="budget-breakdown"]')).not.toBeNull();
    expect(node.querySelector('[data-testid="budget-gauge"]')).toBeNull();

    // Hiding the last visible surface clears report and invalidates any in-flight evaluation.
    let resolveInflight: ((r: EffectiveLoadReportDto) => void) | null = null;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_effective_load_surfaces" && !args?.includeHidden) {
        return Promise.resolve([]);
      }
      if (cmd === "evaluate_effective_load_surface") {
        return new Promise<EffectiveLoadReportDto>((resolve) => {
          resolveInflight = resolve;
        });
      }
      return baseImpl(cmd, args);
    });
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="configure-surfaces-btn"]'
        )!
        .click();
    });
    await act(async () => {});
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="save-surface-overrides-btn"]'
        )!
        .click();
    });
    await act(async () => {});
    await act(async () => {
      resolveInflight?.(makeCodexReport());
    });
    expect(node.querySelector('[data-testid="budget-breakdown"]')).toBeNull();
    expect(node.querySelector('[data-testid="budget-gauge"]')).toBeNull();
  });

  it("blocks destructive save in SurfaceOverridesModal on settings error/malformed JSON and resets custom-root drafts on surface switch (CODEX-W8-W3-4, AGY-W8-W3-4)", async () => {
    const baseImpl = invoke.getMockImplementation()!;
    let settingsShouldFail = true;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_settings") {
        if (settingsShouldFail) {
          return Promise.reject(new Error("sqlite busy"));
        }
        return Promise.resolve(
          JSON.stringify({
            antigravity_ide: { hidden: true },
            unlisted_custom: { ceiling_tokens_override: 9000 },
          })
        );
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="configure-surfaces-btn"]'
        )!
        .click();
    });
    await act(async () => {});

    expect(
      node.querySelector('[data-testid="surface-overrides-load-error"]')
    ).not.toBeNull();
    const saveBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="save-surface-overrides-btn"]'
    )!;
    expect(saveBtn.disabled).toBe(true);

    // Retry succeeds -> Save becomes enabled and preserves unloaded surface keys.
    settingsShouldFail = false;
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="retry-load-overrides-btn"]'
        )!
        .click();
    });
    await act(async () => {});
    expect(
      node.querySelector('[data-testid="surface-overrides-load-error"]')
    ).toBeNull();
    expect(saveBtn.disabled).toBe(false);

    // Type an unsaved custom root label/path, then switch surface -> draft inputs must clear!
    const modal = node.querySelector('[data-testid="surface-overrides-modal"]')!;
    const textInputs = modal.querySelectorAll<HTMLInputElement>('input[type="text"]');
    await act(async () => {
      setInputValue(textInputs[0], "Draft Label");
      setInputValue(textInputs[1], "~/draft/path");
    });
    expect(textInputs[0].value).toBe("Draft Label");

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="override-select-codex"]')!
        .click();
    });
    const textInputsAfterSwitch = modal.querySelectorAll<HTMLInputElement>(
      'input[type="text"]'
    );
    expect(textInputsAfterSwitch[0].value).toBe("");
    expect(textInputsAfterSwitch[1].value).toBe("");

    // Saving preserves `unlisted_custom` from stored overrides!
    await act(async () => {
      saveBtn.click();
    });
    expect(invoke).toHaveBeenCalledWith("save_surface_readset_overrides", {
      overrides: {
        antigravity_ide: { hidden: true },
        unlisted_custom: { ceiling_tokens_override: 9000 },
      },
      checkExpectedRaw: true,
      expectedRawJson: JSON.stringify({
        antigravity_ide: { hidden: true },
        unlisted_custom: { ceiling_tokens_override: 9000 },
      }),
    });
  });

  it("renders live owner_hint + Stale DB Record badge on foreign_replaced entries instead of Managed, and locks conflicting verbs per deployment (AGY-W8-W3-2, CODEX-W8-W3-16, CODEX-W8-W3-9)", async () => {
    let resolveForget: (() => void) | null = null;
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "forget_deployment_db_only") {
        return new Promise((resolve) => {
          resolveForget = () => resolve({ ok: true });
        });
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    const orcaRow = node.querySelector('[data-testid^="entry-row-orca-cli-"]')!;
    expect(orcaRow.textContent).toContain("Orca");
    expect(orcaRow.textContent).toContain("Stale DB Record");
    expect(orcaRow.textContent).not.toContain("Managed");

    // Clicking Forget DB locks BOTH Forget DB and Re-link on dep-orca until completion.
    const forgetBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="action-forget-db-orca-cli"]'
    )!;
    const relinkBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="action-relink-orca-cli"]'
    )!;
    await act(async () => {
      forgetBtn.click();
    });
    expect(forgetBtn.disabled).toBe(true);
    expect(relinkBtn.disabled).toBe(true);

    // Attempting to click Re-link while Forget DB is in flight must not dispatch!
    await act(async () => {
      relinkBtn.click();
    });
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "relink_tracked_deployment")
    ).toHaveLength(0);

    await act(async () => {
      resolveForget?.();
    });
    await act(async () => {});
  });

  it("labels Codex duplicate_loaded accurately, compares SKILL.md in modal, and matches Name Collisions pill count to rows (CODEX-W8-W3-12, CODEX-W8-W3-13)", async () => {
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (
        cmd === "evaluate_effective_load_surface" &&
        args?.surfaceId === "codex"
      ) {
        return Promise.resolve(
          makeCodexReport({
            collision_policy: "loads_all_duplicates",
            counts: {
              active_visible: 1,
              hidden_dmi: 0,
              shadowed: 0,
              duplicate_loaded: 1,
              name_collisions: 1,
              broken_links: 0,
              foreign_replaced: 0,
              vendor_tier_entries: 0,
            },
            entries: [
              {
                frontmatter_name: "handoff",
                normalized_key: "handoff",
                slug: "handoff",
                relative_path: "handoff",
                source_root_rank: 1,
                source_root_label: "Codex Global",
                source_root_kind: {
                  kind: "global_agent_dir",
                  agent_key: "codex",
                  recursive: true,
                },
                target_id: "global:codex",
                deployment_id: "dep-1",
                skill_id: "sk-1",
                target_entry_id: null,
                path: "C:\\Users\\dev\\.codex\\skills\\handoff",
                link_target: null,
                status: "active",
                shadowed_by_path: null,
                ownership_class: null,
                owner_hint: null,
                description_len: 40,
                disable_model_invocation: false,
                estimated_tokens: 20,
                is_vendor_tier: false,
                is_foreign_replaced: false,
                has_name_collision: true,
                remediations: [],
              },
              {
                frontmatter_name: "handoff",
                normalized_key: "handoff",
                slug: "handoff-dup",
                relative_path: "handoff-dup",
                source_root_rank: 2,
                source_root_label: "Shared (~/.agents/skills)",
                source_root_kind: { kind: "shared_user_dir" },
                target_id: "shared:user_agents",
                deployment_id: "dep-2",
                skill_id: "sk-2",
                target_entry_id: null,
                path: "C:\\Users\\dev\\.agents\\skills\\handoff-dup",
                link_target: null,
                status: "duplicate_loaded",
                shadowed_by_path: "C:\\Users\\dev\\.codex\\skills\\handoff",
                ownership_class: null,
                owner_hint: null,
                description_len: 40,
                disable_model_invocation: false,
                estimated_tokens: 20,
                is_vendor_tier: false,
                is_foreign_replaced: false,
                has_name_collision: true,
                remediations: [
                  {
                    action: "inspect_shadow_diff",
                    winner_path: "C:\\Users\\dev\\.codex\\skills\\handoff",
                    shadowed_path: "C:\\Users\\dev\\.agents\\skills\\handoff-dup",
                  },
                ],
              },
            ],
          })
        );
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load?surface=codex");

    // Name Collisions pill badge must match the exact 2 rows shown when clicked!
    const collisionPill = node.querySelector<HTMLButtonElement>(
      '[data-testid="filter-pill-name_collisions"]'
    )!;
    expect(collisionPill.textContent).toContain("2");
    await act(async () => {
      collisionPill.click();
    });
    expect(
      node.querySelector('[data-testid="filtered-entries-summary"]')?.textContent
    ).toContain("Showing 2 of 2");

    // Duplicate row says "Also loaded from", NEVER "Shadowed by"!
    const dupRow = node.querySelector('[data-testid="entry-row-handoff-2"]')!;
    expect(dupRow.textContent).toContain("Also loaded from");
    expect(dupRow.textContent).not.toContain("Shadowed by");

    // Opening Compare invokes compare_effective_skill_paths and displays "Both Copies Loaded" + excerpts.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-inspect-diff-handoff"]'
        )!
        .click();
    });
    await act(async () => {});
    const modal = node.querySelector('[data-testid="shadow-diff-modal"]')!;
    expect(modal.textContent).toContain("Both Copies Loaded");
    expect(modal.textContent).toContain("First Loaded Copy");
    expect(modal.textContent).toContain("Also Loaded Copy");
    expect(modal.textContent).toContain("Different SKILL.md content");
    expect(
      modal.querySelector('[data-testid="shadow-left-excerpt"]')?.textContent
    ).toContain("Winner version");
  });

  it("warns on incomplete/offline scan and partial reconcile and broadcasts Sync Inbox invalidation (CODEX-W8-W3-14, CODEX-W8-W3-20)", async () => {
    const inboxEvents: number[] = [];
    const unsubscribe = onSyncInboxChanged(() => {
      inboxEvents.push(Date.now());
    });

    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "scan_deployment_target") {
        return Promise.resolve({
          target_id: args?.targetId,
          display_name: "Gemini Global",
          complete: false,
          skipped_offline: true,
          skip_reason: "WSL distro stopped",
        });
      }
      if (cmd === "reconcile_global_deployment_pointers") {
        return Promise.resolve({
          dry_run: false,
          targets_checked: 2,
          deployments_checked: 10,
          updated_count: 1,
          ok_count: 9,
          foreign_replaced_count: 0,
          missing_count: 0,
          broken_link_count: 0,
          skipped_targets: [
            {
              target_id: "instance:hermes:wsl",
              display_name: "Hermes WSL",
              reason: "wsl_distro_stopped",
            },
          ],
          unverified_warnings: ["Unverified symlink loop on Claude"],
          items: [],
        });
      }
      return baseImpl(cmd, args);
    });

    try {
      const node = await renderView("/effective-load");

      // Offline scan -> warning toast (never unqualified success) + inbox event.
      await act(async () => {
        node
          .querySelector<HTMLButtonElement>(
            '[data-testid="action-scan-target-dead-link"]'
          )!
          .click();
      });
      expect(toast.warning).toHaveBeenCalledWith(
        expect.stringContaining("Gemini Global")
      );
      expect(toast.success).not.toHaveBeenCalled();

      // Reconcile with skipped_targets + unverified_warnings -> warning toast + inbox event.
      await act(async () => {
        node
          .querySelector<HTMLButtonElement>(
            '[data-testid="reconcile-pointers-btn"]'
          )!
          .click();
      });
      expect(toast.warning).toHaveBeenCalledWith(
        expect.stringContaining("Hermes WSL")
      );
      expect(toast.success).not.toHaveBeenCalled();

      // Remove broken link -> emits inbox event.
      await act(async () => {
        node
          .querySelector<HTMLButtonElement>(
            '[data-testid="action-remove-broken-dead-link"]'
          )!
          .click();
      });

      expect(inboxEvents.length).toBeGreaterThanOrEqual(3);
    } finally {
      unsubscribe();
    }
  });

  it("rejects stale SurfaceOverridesModal save on concurrent write, preserves persisted 9000 and drafts, and offers Reload Latest (CODEX-W8-W3-4)", async () => {
    let persistedRaw = JSON.stringify({
      codex: { ceiling_tokens_override: 1000 },
    });
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_settings") {
        return Promise.resolve(persistedRaw);
      }
      if (cmd === "save_surface_readset_overrides") {
        if (args?.checkExpectedRaw && (args?.expectedRawJson ?? null) !== persistedRaw) {
          return Promise.reject(
            new Error(
              "Surface overrides were modified concurrently; reload latest settings before saving"
            )
          );
        }
        persistedRaw = JSON.stringify(args?.overrides ?? {});
        return Promise.resolve([...SURFACES, HIDDEN_SURFACE]);
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    // Select Codex surface (loaded at ceiling 1000) and edit draft to 2500
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="override-select-codex"]')!
        .click();
    });
    const ceilingInput = node.querySelector<HTMLInputElement>(
      '[data-testid="override-ceiling-input"]'
    )!;
    expect(ceilingInput.value).toBe("1000");

    // Another writer updates persisted Codex ceiling to 9000 while modal is open!
    persistedRaw = JSON.stringify({
      codex: { ceiling_tokens_override: 9000 },
    });

    await act(async () => {
      setInputValue(ceilingInput, "2500");
    });

    const saveBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="save-surface-overrides-btn"]'
    )!;
    await act(async () => {
      saveBtn.click();
    });
    await act(async () => {});

    // Save rejected: persisted 9000 is preserved, modal stays open with draft 2500 intact,
    // and Reload Latest is offered!
    expect(JSON.parse(persistedRaw)).toEqual({
      codex: { ceiling_tokens_override: 9000 },
    });
    expect(node.querySelector('[data-testid="surface-overrides-modal"]')).not.toBeNull();
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="override-ceiling-input"]')!.value
    ).toBe("2500");
    expect(
      node.querySelector('[data-testid="surface-overrides-validation-error"]')?.textContent
    ).toContain("modified concurrently");

    const reloadLatestBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="reload-latest-overrides-btn"]'
    )!;
    expect(reloadLatestBtn).not.toBeNull();

    await act(async () => {
      reloadLatestBtn.click();
    });
    await act(async () => {});
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="override-select-codex"]')!
        .click();
    });
    expect(
      node.querySelector<HTMLInputElement>('[data-testid="override-ceiling-input"]')!.value
    ).toBe("9000");
  });

  it("renders neutral incomplete comparison notice instead of Different for truncated 257 KiB SKILL.md files (CODEX-W8-W3-12)", async () => {
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "compare_effective_skill_paths") {
        return Promise.resolve({
          left_path: String(args?.leftPath ?? ""),
          right_path: String(args?.rightPath ?? ""),
          left_exists: true,
          right_exists: true,
          identical_content: false,
          comparison_status: "incomplete",
          left_bytes: 263168,
          right_bytes: 263168,
          left_name: "readable-code",
          right_name: "readable-code",
          left_excerpt: "---\nname: readable-code\n---\nLarge identical guide...",
          right_excerpt: "---\nname: readable-code\n---\nLarge identical guide...",
          warning: "SKILL.md exceeded 256 KB and was truncated for comparison",
        });
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="action-inspect-diff-readable-code-shadow"]'
        )!
        .click();
    });
    await act(async () => {});

    const verdict = node.querySelector<HTMLElement>('[data-testid="shadow-compare-verdict"]')!;
    expect(verdict.getAttribute("data-status")).toBe("incomplete");
    expect(verdict.textContent).toContain(
      "Comparison incomplete (file unavailable or exceeds 256 KB preview limit)"
    );
    expect(verdict.textContent).not.toContain("Different SKILL.md content");
  });

  it("suppresses post-unmount toasts and surface re-evaluation when EffectiveLoadView unmounts mid-remediation while still emitting inbox invalidation (CODEX-W8-W3-20)", async () => {
    const inboxEvents: number[] = [];
    const unsubscribe = onSyncInboxChanged(() => {
      inboxEvents.push(Date.now());
    });

    let resolveRemoveBroken!: (value: unknown) => void;
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "remove_broken_link_entry") {
        return new Promise((resolve) => {
          resolveRemoveBroken = resolve;
        });
      }
      return baseImpl(cmd, args);
    });

    try {
      const node = await renderView("/effective-load");
      const evalCountBefore = invoke.mock.calls.filter(
        ([cmd]) => cmd === "evaluate_effective_load_surface"
      ).length;

      await act(async () => {
        node
          .querySelector<HTMLButtonElement>('[data-testid="action-remove-broken-dead-link"]')!
          .click();
      });

      // Unmount view while remove_broken_link_entry is still pending!
      cleanup();

      // Now resolve the IPC call.
      await act(async () => {
        resolveRemoveBroken({ ok: true, removed_from_disk: true, db_entry_removed: true });
      });
      await act(async () => {});

      const evalCountAfter = invoke.mock.calls.filter(
        ([cmd]) => cmd === "evaluate_effective_load_surface"
      ).length;
      expect(inboxEvents.length).toBe(1);
      expect(toast.success).not.toHaveBeenCalled();
      expect(toast.warning).not.toHaveBeenCalled();
      expect(toast.error).not.toHaveBeenCalled();
      expect(evalCountAfter).toBe(evalCountBefore);
    } finally {
      unsubscribe();
    }
  });

  it("derives SurfaceOverridesModal hidden draft exclusively from getSettings snapshot and default_hidden so stale surface list never re-hides Codex on Save (CODEX-W8-W3-4)", async () => {
    let persistedRaw = "{}";
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_effective_load_surfaces" && args?.includeHidden) {
        // Stale split read: Codex was hidden just before another writer cleared it,
        // while its unoverridden base visibility (`default_hidden`) remains false.
        return Promise.resolve(
          [...SURFACES, HIDDEN_SURFACE].map((s) =>
            s.surface_id === "codex"
              ? { ...s, default_hidden: false, hidden: true }
              : { ...s, default_hidden: false }
          )
        );
      }
      if (cmd === "get_settings") {
        // Authoritative snapshot after the concurrent writer cleared all overrides.
        return Promise.resolve(persistedRaw);
      }
      if (cmd === "save_surface_readset_overrides") {
        if (args?.checkExpectedRaw && (args?.expectedRawJson ?? null) !== persistedRaw) {
          return Promise.reject(
            new Error(
              "Surface overrides were modified concurrently; reload latest settings before saving"
            )
          );
        }
        persistedRaw = JSON.stringify(args?.overrides ?? {});
        return Promise.resolve([...SURFACES, HIDDEN_SURFACE]);
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    // Selecting Codex confirms the switch reflects unoverridden default_hidden=false.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="override-select-codex"]')!
        .click();
    });
    const codexSwitch = node.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Hide surface from tab bar"]'
    )!;
    expect(codexSwitch.getAttribute("aria-checked")).toBe("false");

    // Switch back to Antigravity CLI, edit an unrelated surface's ceiling, and click Save.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="override-select-antigravity_cli"]')!
        .click();
    });
    const ceilingInput = node.querySelector<HTMLInputElement>(
      '[data-testid="override-ceiling-input"]'
    )!;
    await act(async () => {
      setInputValue(ceilingInput, "20000");
    });

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="save-surface-overrides-btn"]')!
        .click();
    });
    await act(async () => {});

    const saved = JSON.parse(persistedRaw) as Record<
      string,
      { hidden?: boolean; ceiling_tokens_override?: number }
    >;
    expect(saved.codex?.hidden).toBeFalsy();
    expect(saved.codex).toBeUndefined();
    expect(saved.antigravity_cli?.ceiling_tokens_override).toBe(20000);
  });

  it("displays target-hidden Hermes profile as Hidden by default, keeps untouched visibility implicit on Save, and writes hidden: false when toggled visible (CODEX-W8-W3-4)", async () => {
    const targetHiddenHermes: AgentSurfaceSpec = {
      surface_id: "hermes:profile:bot-hidden",
      display_name: "Hermes · bot-hidden",
      primary_agent_key: "hermes",
      instance_target_id: "instance:hermes:profile:bot-hidden",
      read_roots: [
        {
          label: "Hermes · bot-hidden",
          root: {
            kind: "instance_target_dir",
            target_id: "instance:hermes:profile:bot-hidden",
            recursive: true,
          },
          is_vendor_tier: false,
          resolved_path: "C:\\Users\\dev\\.hermes\\profiles\\bot-hidden\\skills",
          target_id: "instance:hermes:profile:bot-hidden",
        },
      ],
      collision_policy: "first_wins_by_name",
      prompt_format: "name_desc_path",
      honors_disable_model_invocation: false,
      token_budget: null,
      default_hidden: true,
      hidden: true,
      is_builtin: false,
    };

    let persistedRaw = "{}";
    const savedPayloads: Array<Record<string, { hidden?: boolean }>> = [];
    const baseImpl = invoke.getMockImplementation()!;
    invoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_effective_load_surfaces") {
        const all = [
          ...SURFACES.map((s) => ({ ...s, default_hidden: false })),
          targetHiddenHermes,
        ];
        if (args?.includeHidden) {
          return Promise.resolve(all);
        }
        return Promise.resolve(all.filter((s) => !s.hidden));
      }
      if (cmd === "get_settings") {
        return Promise.resolve(persistedRaw);
      }
      if (cmd === "save_surface_readset_overrides") {
        const overrides = (args?.overrides ?? {}) as Record<string, { hidden?: boolean }>;
        savedPayloads.push(overrides);
        persistedRaw = JSON.stringify(overrides);
        return Promise.resolve([
          ...SURFACES.map((s) => ({ ...s, default_hidden: false })),
          {
            ...targetHiddenHermes,
            hidden:
              overrides[targetHiddenHermes.surface_id]?.hidden !== undefined
                ? Boolean(overrides[targetHiddenHermes.surface_id]?.hidden)
                : targetHiddenHermes.default_hidden,
          },
        ]);
      }
      return baseImpl(cmd, args);
    });

    const node = await renderView("/effective-load");

    // 1. Open Configure Surfaces and select the target-hidden Hermes profile.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    const profileBtn = node.querySelector<HTMLButtonElement>(
      '[data-testid="override-select-hermes:profile:bot-hidden"]'
    )!;
    expect(profileBtn.textContent).toContain("Hidden");

    await act(async () => {
      profileBtn.click();
    });

    const hideSwitch = node.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Hide surface from tab bar"]'
    )!;
    expect(hideSwitch.getAttribute("aria-checked")).toBe("true");

    // 2. Save without toggling -> inherited visibility remains implicit (no hidden: true written).
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="save-surface-overrides-btn"]')!
        .click();
    });
    await act(async () => {});

    expect(savedPayloads).toHaveLength(1);
    expect(savedPayloads[0]["hermes:profile:bot-hidden"]).toBeUndefined();

    // 3. Re-open, toggle the switch once to unhide, and save -> writes explicit hidden: false.
    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="configure-surfaces-btn"]')!
        .click();
    });
    await act(async () => {});

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>(
          '[data-testid="override-select-hermes:profile:bot-hidden"]'
        )!
        .click();
    });

    const hideSwitchReopened = node.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="Hide surface from tab bar"]'
    )!;
    expect(hideSwitchReopened.getAttribute("aria-checked")).toBe("true");

    await act(async () => {
      hideSwitchReopened.click();
    });
    expect(hideSwitchReopened.getAttribute("aria-checked")).toBe("false");

    await act(async () => {
      node
        .querySelector<HTMLButtonElement>('[data-testid="save-surface-overrides-btn"]')!
        .click();
    });
    await act(async () => {});

    expect(savedPayloads).toHaveLength(2);
    expect(savedPayloads[1]["hermes:profile:bot-hidden"]).toEqual({ hidden: false });
  });

  it("renders preset provenance chips and neutral Ad-hoc badge in EffectiveLoadEntriesTable", async () => {
    const provenanceReport: EffectiveLoadReportDto = {
      surface_id: "codex",
      display_name: "Codex CLI",
      primary_agent_key: "codex",
      collision_policy: "loads_all_duplicates",
      prompt_format: "compact_name_path",
      honors_disable_model_invocation: true,
      include_vendor_tiers: true,
      evaluated_at: 100,
      roots: [],
      incomplete_roots: [],
      budget: {
        ceiling_tokens: null,
        user_roots_tokens: 120,
        vendor_tiers_tokens: 0,
        total_tokens: 120,
        utilization_pct: null,
        format: "compact_name_path",
        is_estimate: true,
        note: "",
      },
      counts: {
        active_visible: 2,
        hidden_dmi: 0,
        shadowed: 0,
        duplicate_loaded: 0,
        name_collisions: 0,
        broken_links: 0,
        foreign_replaced: 0,
        vendor_tier_entries: 0,
      },
      entries: [
        {
          frontmatter_name: "preset-skill",
          normalized_key: "preset-skill",
          slug: "preset-skill",
          relative_path: "preset-skill",
          source_root_rank: 1,
          source_root_label: "Codex Global",
          source_root_kind: { kind: "global_agent_dir", agent_key: "codex", recursive: true },
          target_id: "global:codex",
          deployment_id: "dep-1",
          skill_id: "s-1",
          path: "/codex/preset-skill",
          status: "active",
          ownership_class: "library_match",
          description_len: 40,
          disable_model_invocation: false,
          estimated_tokens: 60,
          is_vendor_tier: false,
          is_foreign_replaced: false,
          has_name_collision: false,
          preset_provenance: ["Work → Core"],
          bound_preset_ids: ["p-work"],
          is_ad_hoc_on_bound_target: false,
          remediations: [],
        },
        {
          frontmatter_name: "adhoc-skill",
          normalized_key: "adhoc-skill",
          slug: "adhoc-skill",
          relative_path: "adhoc-skill",
          source_root_rank: 1,
          source_root_label: "Codex Global",
          source_root_kind: { kind: "global_agent_dir", agent_key: "codex", recursive: true },
          target_id: "global:codex",
          deployment_id: "dep-2",
          skill_id: "s-2",
          path: "/codex/adhoc-skill",
          status: "active",
          ownership_class: "library_match",
          description_len: 40,
          disable_model_invocation: false,
          estimated_tokens: 60,
          is_vendor_tier: false,
          is_foreign_replaced: false,
          has_name_collision: false,
          preset_provenance: [],
          bound_preset_ids: [],
          is_ad_hoc_on_bound_target: true,
          remediations: [],
        },
      ],
    };

    invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "list_effective_load_surfaces") return SURFACES;
      if (cmd === "evaluate_effective_load_surface") return provenanceReport;
      return null;
    });

    const node = mount(
      <MemoryRouter initialEntries={["/effective-load?surface=codex"]}>
        <Routes>
          <Route path="/effective-load" element={<EffectiveLoadView />} />
        </Routes>
      </MemoryRouter>
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(
      node.querySelector('[data-testid="preset-provenance-chip-preset-skill-0"]')?.textContent
    ).toContain("Work → Core");
    expect(node.querySelector('[data-testid="ad-hoc-badge-preset-skill"]')).toBeNull();
    expect(
      node.querySelector('[data-testid="ad-hoc-badge-adhoc-skill"]')?.textContent
    ).toContain("Ad-hoc");
  });
});
