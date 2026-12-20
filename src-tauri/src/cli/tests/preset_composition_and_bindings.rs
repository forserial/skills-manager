//! Wave 2 CLI tests for composable presets (`B-4`), target bindings/exclusions/
//! drift/sync/suggest (`B-5`), `--target` deploy/undeploy/status, deprecated
//! `presets current/apply/deactivate`, and zero-footprint read-only / `--dry-run`
//! store routing (`uses_read_only_cli_store`).

use super::*;
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord};
use app_lib::core::target_registry::{self, DeploymentTargetRecord, TargetKind};
use std::fs;
use tempfile::TempDir;

struct CliPresetsFixture {
    store: SkillStore,
    tmp: TempDir,
    _guard: crate::CliRuntimeOverrideGuard,
}

impl CliPresetsFixture {
    fn new() -> Self {
        let guard = crate::CliRuntimeOverrideGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("library");
        let skills = base.join("skills");
        central_repo::set_runtime_home_dir_override(Some(tmp.path().join("home")));
        central_repo::set_runtime_base_dir_override(Some(base));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&skills).unwrap();
        let store = SkillStore::new(&central_repo::db_path()).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();
        Self {
            store,
            tmp,
            _guard: guard,
        }
    }

    fn add_skill(&self, id: &str) {
        let dir = central_repo::skills_dir().join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {id}\ndescription: Skill {id}\n---\n"),
        )
        .unwrap();
        let hash = app_lib::core::content_hash::hash_directory(&dir).ok();
        self.store
            .insert_skill(&SkillRecord {
                id: id.into(),
                name: id.into(),
                description: Some(format!("Skill {id}")),
                source_type: "local".into(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: hash,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".into(),
                update_status: "local_only".into(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
    }

    fn add_preset(&self, id: &str, name: &str, skills: &[&str]) {
        self.store
            .insert_scenario(&ScenarioRecord {
                id: id.into(),
                name: name.into(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        for s in skills {
            self.store.add_skill_to_scenario(id, s).unwrap();
        }
    }

    fn register_target(&self, key: &str) -> (DeploymentTargetRecord, PathBuf) {
        let dir = self.tmp.path().join("targets").join(key);
        fs::create_dir_all(&dir).unwrap();
        let mut customs: Vec<app_lib::core::tool_adapters::CustomToolDef> = self
            .store
            .get_setting("custom_tools")
            .unwrap()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        customs.push(app_lib::core::tool_adapters::CustomToolDef {
            key: key.into(),
            display_name: format!("{key} Agent"),
            skills_dir: dir.to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: Default::default(),
            icon: None,
        });
        self.store
            .set_setting("custom_tools", &serde_json::to_string(&customs).unwrap())
            .unwrap();
        let rec = DeploymentTargetRecord {
            id: target_registry::global_target_id(key),
            kind: TargetKind::GlobalAgent,
            agent_key: key.into(),
            instance_key: None,
            project_id: None,
            display_name: format!("{key} Agent"),
            skills_dir: dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".into()),
            auto_link_identical: false,
            discovery_source: "manual".into(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        self.store.upsert_deployment_target(&rec).unwrap();
        (rec, dir)
    }
}

#[test]
fn w2_uses_read_only_cli_store_covers_all_read_only_and_dry_run_preset_verbs() {
    let read_only_cases: &[&[&str]] = &[
        &["skills-manager-cli", "presets", "list"],
        &["skills-manager-cli", "presets", "current"],
        &["skills-manager-cli", "presets", "show", "Default"],
        &["skills-manager-cli", "presets", "tree"],
        &["skills-manager-cli", "presets", "tree", "Default"],
        &["skills-manager-cli", "presets", "status", "Default"],
        &["skills-manager-cli", "presets", "preview", "Default"],
        &["skills-manager-cli", "presets", "drift"],
        &["skills-manager-cli", "presets", "drift", "--preset", "Default"],
        &["skills-manager-cli", "presets", "suggest-bindings"],
        &["skills-manager-cli", "presets", "suggest-bindings", "--apply", "--dry-run"],
        &["skills-manager-cli", "presets", "delete", "Old", "--dry-run"],
        &["skills-manager-cli", "presets", "include", "A", "B", "--dry-run"],
        &["skills-manager-cli", "presets", "uninclude", "A", "B", "--dry-run"],
        &["skills-manager-cli", "presets", "extract-core", "Core", "--from", "A", "B", "--dry-run"],
        &["skills-manager-cli", "presets", "bind", "A", "--target", "global:codex", "--dry-run"],
        &["skills-manager-cli", "presets", "unbind", "A", "--target", "global:codex", "--dry-run"],
        &["skills-manager-cli", "presets", "exclude", "s1", "--target", "global:codex", "--dry-run"],
        &["skills-manager-cli", "presets", "unexclude", "s1", "--target", "global:codex", "--dry-run"],
        &["skills-manager-cli", "presets", "sync", "--dry-run"],
        &["skills-manager-cli", "presets", "deploy", "A", "--target", "global:codex", "--dry-run"],
        &["skills-manager-cli", "presets", "undeploy", "A", "--target", "global:codex", "--dry-run"],
    ];

    for argv in read_only_cases {
        let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("parse {argv:?}: {e}"));
        assert!(
            uses_read_only_cli_store(&cli.command),
            "expected read-only store routing for {argv:?}"
        );
    }

    let mutating_cases: &[&[&str]] = &[
        &["skills-manager-cli", "presets", "create", "New"],
        &["skills-manager-cli", "presets", "delete", "Old", "--force"],
        &["skills-manager-cli", "presets", "include", "A", "B"],
        &["skills-manager-cli", "presets", "uninclude", "A", "B"],
        &["skills-manager-cli", "presets", "extract-core", "Core", "--from", "A", "B"],
        &["skills-manager-cli", "presets", "bind", "A", "--target", "global:codex"],
        &["skills-manager-cli", "presets", "unbind", "A", "--target", "global:codex"],
        &["skills-manager-cli", "presets", "exclude", "s1", "--target", "global:codex"],
        &["skills-manager-cli", "presets", "unexclude", "s1", "--target", "global:codex"],
        &["skills-manager-cli", "presets", "sync"],
        &["skills-manager-cli", "presets", "suggest-bindings", "--apply"],
    ];

    for argv in mutating_cases {
        let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("parse {argv:?}: {e}"));
        assert!(
            !uses_read_only_cli_store(&cli.command),
            "expected read-write store routing for mutating {argv:?}"
        );
    }
}

#[test]
fn w2_cli_presets_composition_bindings_sync_and_zero_footprint_read_only_round_trip() {
    let fx = CliPresetsFixture::new();
    for s in ["s-shared", "s-a", "s-b", "s-extra"] {
        fx.add_skill(s);
    }
    fx.add_preset("p-a", "Persona A", &["s-shared", "s-a"]);
    fx.add_preset("p-b", "Persona B", &["s-shared", "s-b"]);
    let (target, dir) = fx.register_target("cli_w2_agent");

    // 1. Extract shared core via CLI (dry-run first, then live).
    let cli_dry_extract = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "extract-core",
        "Core",
        "--from",
        "Persona A",
        "Persona B",
        "--dry-run",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_dry_extract.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 2);

    let cli_extract = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "extract-core",
        "Core",
        "--from",
        "Persona A",
        "Persona B",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_extract.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert_eq!(fx.store.get_all_scenarios().unwrap().len(), 3);

    // 2. Tree & Show reflect composed graph accurately.
    let show = preset_bindings_cli::build_preset_show_report(&fx.store, "Persona A").unwrap();
    assert_eq!(show.direct_skill_count, 1);
    assert_eq!(show.effective_skill_count, 2);
    assert_eq!(show.included_presets.len(), 1);
    assert_eq!(show.included_presets[0].name, "Core");

    let tree = preset_bindings_cli::build_preset_tree_report(&fx.store, Some("Persona A")).unwrap();
    assert_eq!(tree.roots.len(), 1);
    assert_eq!(tree.roots[0].children.len(), 1);
    assert_eq!(tree.roots[0].children[0].name, "Core");

    // 3. Bind Persona A to target with --sync -> deploys BOTH direct (`s-a`) and inherited (`s-shared`).
    let cli_bind = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "bind",
        "Persona A",
        "--target",
        &target.id,
        "--sync",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_bind.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(dir.join("s-a/SKILL.md").is_file());
    assert!(dir.join("s-shared/SKILL.md").is_file());

    // 4. Deploy an ad-hoc extra skill, exclude `s-shared` with --sync -> additive sync removes
    //    `s-shared`, keeps `s-a`, and preserves `s-extra`!
    app_lib::core::target_deploy::deploy_skill_to_target(
        &fx.store,
        "s-extra",
        &target.id,
        TargetDeployOptions::default(),
    )
    .unwrap();
    let cli_excl = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "exclude",
        "s-shared",
        "--target",
        &target.id,
        "--reason",
        "too verbose",
        "--sync",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_excl.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(!dir.join("s-shared").exists());
    assert!(dir.join("s-a/SKILL.md").is_file());
    assert!(dir.join("s-extra/SKILL.md").is_file());

    // 5. Verify read-only store zero-footprint execution for tree/show/drift/sync --dry-run/delete --dry-run.
    let lock_path = central_repo::base_dir().join(".skills-manager.lock");
    if lock_path.exists() {
        fs::remove_file(&lock_path).unwrap();
    }
    let db_path = central_repo::db_path();
    let db_bytes_before = fs::read(&db_path).unwrap();
    let ro_store = SkillStore::open_read_only(&db_path).unwrap();

    for argv in [
        vec!["skills-manager-cli", "--json", "presets", "list"],
        vec!["skills-manager-cli", "--json", "presets", "current"],
        vec!["skills-manager-cli", "--json", "presets", "show", "Persona A"],
        vec!["skills-manager-cli", "--json", "presets", "tree"],
        vec!["skills-manager-cli", "--json", "presets", "drift"],
        vec!["skills-manager-cli", "--json", "presets", "sync", "--impact", "--dry-run"],
        vec!["skills-manager-cli", "--json", "presets", "delete", "Core", "--dry-run"],
        vec!["skills-manager-cli", "--json", "presets", "suggest-bindings"],
        vec!["skills-manager-cli", "--json", "presets", "status", "Persona A", "--target", &target.id],
        vec!["skills-manager-cli", "--json", "presets", "preview", "Persona A"],
        vec!["skills-manager-cli", "--json", "presets", "bind", "Persona B", "--target", &target.id, "--sync", "--dry-run"],
        vec!["skills-manager-cli", "--json", "presets", "exclude", "s-a", "--target", &target.id, "--sync", "--dry-run"],
        vec!["skills-manager-cli", "--json", "presets", "unexclude", "s-shared", "--target", &target.id, "--sync", "--dry-run"],
    ] {
        let cli = Cli::try_parse_from(argv).unwrap();
        if let Commands::Presets(args) = cli.command {
            run_presets(args, &ro_store, true).unwrap();
        }
    }
    assert!(
        !lock_path.exists(),
        "read-only/dry-run CLI preset commands must NEVER create .skills-manager.lock"
    );
    assert_eq!(
        fs::read(&db_path).unwrap(),
        db_bytes_before,
        "read-only/dry-run CLI preset commands must leave SQLite file byte-identical"
    );

    // 6. Unbind Persona A (without --keep-deployed) removes `s-a`, preserves `s-extra`.
    let cli_unbind = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "unbind",
        "Persona A",
        "--target",
        &target.id,
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_unbind.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(!dir.join("s-a").exists());
    assert!(dir.join("s-extra/SKILL.md").is_file());

    // 7. One-shot `presets deploy --target` deploys effective composed skills (`s-b` + inherited `s-shared`).
    let cli_dep = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "deploy",
        "Persona B",
        "--target",
        &target.id,
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_dep.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(dir.join("s-b/SKILL.md").is_file());
    assert!(dir.join("s-shared/SKILL.md").is_file());

    // 8. `presets undeploy --target` removes `s-b` and `s-shared`, keeping `s-extra`.
    let cli_undep = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "undeploy",
        "Persona B",
        "--target",
        &target.id,
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_undep.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(!dir.join("s-b").exists());
    assert!(!dir.join("s-shared").exists());
    assert!(dir.join("s-extra/SKILL.md").is_file());
}

#[test]
fn w2_r1_selector_conflicts_and_multi_target_parsing() {
    // Conflicting selector combinations must be rejected at clap parse time (`AGY-W9-W2-6`, `CODEX-W9-W2-11`).
    for bad in [
        &["skills-manager-cli", "presets", "sync", "--target", "global:codex", "--preset", "Default"][..],
        &["skills-manager-cli", "presets", "sync", "--target", "global:codex", "--all"][..],
        &["skills-manager-cli", "presets", "sync", "--preset", "Default", "--all"][..],
        &["skills-manager-cli", "presets", "drift", "--target", "global:codex", "--preset", "Default"][..],
    ] {
        assert!(
            Cli::try_parse_from(bad).is_err(),
            "expected conflicting flags to fail parse: {bad:?}"
        );
    }

    // Space-separated AND repeated `--target` values work on deploy/undeploy/status,
    // while legacy `--agent` invocations remain intact.
    for good in [
        &["skills-manager-cli", "presets", "deploy", "P", "--target", "t1", "t2"][..],
        &["skills-manager-cli", "presets", "deploy", "P", "--target", "t1", "--target", "t2"][..],
        &["skills-manager-cli", "presets", "undeploy", "P", "--target", "t1", "t2"][..],
        &["skills-manager-cli", "presets", "status", "P", "--target", "t1", "t2"][..],
        &["skills-manager-cli", "presets", "deploy", "P", "--agent", "codex", "--agent", "claude_code"][..],
        &["skills-manager-cli", "presets", "deploy", "--agent", "codex", "P"][..],
    ] {
        assert!(
            Cli::try_parse_from(good).is_ok(),
            "expected valid CLI invocation to parse: {good:?}"
        );
    }
}

#[test]
fn w2_r1_codex4_presets_tree_bounds_20_layer_diamond_and_300_deep_chain() {
    let fx = CliPresetsFixture::new();
    fx.add_skill("s-leaf");

    // 1. 20-layer diamond DAG (`2^20 = 1,048,576` paths!) must build and render
    //    linearly in `O(|V| + |E|)` without exponential tree blowup!
    fx.add_preset("d-top", "D Top", &[]);
    fx.add_preset("d-bottom", "D Bottom", &["s-leaf"]);
    let mut prev_layer = vec!["d-top".to_string()];
    for layer in 1..=20 {
        let a = format!("d-{layer:02}-a");
        let b = format!("d-{layer:02}-b");
        fx.add_preset(&a, &format!("D {layer:02} A"), &[]);
        fx.add_preset(&b, &format!("D {layer:02} B"), &[]);
        for p in &prev_layer {
            app_lib::core::preset_composition::set_preset_includes(
                &fx.store,
                p,
                &[a.clone(), b.clone()],
            )
            .unwrap();
        }
        prev_layer = vec![a, b];
    }
    for p in &prev_layer {
        app_lib::core::preset_composition::set_preset_includes(
            &fx.store,
            p,
            &["d-bottom".to_string()],
        )
        .unwrap();
    }

    let diamond_report =
        preset_bindings_cli::build_preset_tree_report(&fx.store, Some("d-top")).unwrap();
    fn count_nodes_iter(roots: &[preset_bindings_cli::PresetTreeNode]) -> (usize, usize) {
        let mut stack: Vec<&preset_bindings_cli::PresetTreeNode> = roots.iter().collect();
        let mut total = 0usize;
        let mut shared_refs = 0usize;
        while let Some(node) = stack.pop() {
            total += 1;
            if node.already_expanded {
                shared_refs += 1;
            }
            stack.extend(node.children.iter());
        }
        (total, shared_refs)
    }
    let (diamond_nodes, diamond_shared_refs) = count_nodes_iter(&diamond_report.roots);
    assert!(
        diamond_nodes <= 120,
        "20-layer diamond tree must stay bounded linearly, got {diamond_nodes} nodes"
    );
    assert!(
        diamond_shared_refs >= 20,
        "diamond tree must emit compact already_expanded references, got {diamond_shared_refs}"
    );
    let diamond_text = preset_bindings_cli::render_preset_tree_text(&diamond_report);
    assert!(diamond_text.contains("(shared, already expanded)"));
    let diamond_json = serde_json::to_string_pretty(&diamond_report).unwrap();
    assert!(diamond_json.contains("\"already_expanded\": true"));

    // 2. 300-node deep linear chain with 1 distinct direct skill per preset must
    //    compute exact counts (300 down to 1) with linear working memory,
    //    serialize via `serde_json::to_string_pretty` (below serde_json's 128-level
    //    recursion ceiling), keep text size strictly linear `O(N)`, represent all
    //    300 nodes across `roots` + `continuations`, and drop cleanly (`CODEX-W9-W2-4`).
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..300 {
            let id = format!("chain-{i:03}");
            let sid = format!("chain-skill-{i:03}");
            tx.execute(
                "INSERT INTO skills (id, name, source_type, central_path, enabled, created_at, updated_at, status, update_status)
                 VALUES (?1, ?1, 'local', ?2, 1, 1, 1, 'ok', 'local_only')",
                rusqlite::params![sid, format!("skills/{sid}")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO scenarios (id, name, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, 1)",
                rusqlite::params![id, format!("Chain {i:03}"), i as i32],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO scenario_skills (scenario_id, skill_id, sort_order, added_at)
                 VALUES (?1, ?2, 0, 1)",
                rusqlite::params![id, sid],
            )
            .unwrap();
        }
        for i in 0..299 {
            tx.execute(
                "INSERT INTO preset_includes (preset_id, included_preset_id, sort_order, created_at)
                 VALUES (?1, ?2, 0, 1)",
                rusqlite::params![format!("chain-{i:03}"), format!("chain-{:03}", i + 1)],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let chain_report =
        preset_bindings_cli::build_preset_tree_report(&fx.store, Some("chain-000")).unwrap();
    assert_eq!(chain_report.roots[0].direct_skill_count, 1);
    assert_eq!(chain_report.roots[0].effective_skill_count, 300);
    fn max_inline_depth(roots: &[preset_bindings_cli::PresetTreeNode]) -> usize {
        let mut stack: Vec<(&preset_bindings_cli::PresetTreeNode, usize)> =
            roots.iter().map(|n| (n, 0usize)).collect();
        let mut max_d = 0usize;
        while let Some((n, d)) = stack.pop() {
            max_d = max_d.max(d);
            for c in &n.children {
                stack.push((c, d + 1));
            }
        }
        max_d
    }
    let (root_nodes, _) = count_nodes_iter(&chain_report.roots);
    let (cont_nodes, _) = count_nodes_iter(&chain_report.continuations);
    assert_eq!(
        root_nodes + cont_nodes,
        300,
        "all 300 chain presets must be represented across roots + continuations"
    );
    assert!(
        !chain_report.continuations.is_empty(),
        "300-node chain must split into bounded depth continuations"
    );
    assert!(
        max_inline_depth(&chain_report.roots) <= preset_bindings_cli::MAX_TREE_INLINE_DEPTH
            && max_inline_depth(&chain_report.continuations)
                <= preset_bindings_cli::MAX_TREE_INLINE_DEPTH,
        "inline nesting depth must stay <= MAX_TREE_INLINE_DEPTH"
    );

    // Pretty JSON serialization must succeed well below serde_json's 128 recursion limit!
    let chain_json = serde_json::to_string_pretty(&chain_report)
        .expect("300-node chain must serialize via serde_json::to_string_pretty");
    assert!(chain_json.contains("\"chain-299\""));
    assert!(chain_json.contains("\"depth_truncated\": true"));

    let chain_text = preset_bindings_cli::render_preset_tree_text(&chain_report);
    assert!(chain_text.contains("Chain 299"));
    assert!(chain_text.contains("[depth=299]"));
    assert!(
        chain_text.len() < 40_000,
        "300-node chain text output must stay linear O(N), got {} bytes",
        chain_text.len()
    );
    drop(chain_report);
}

#[test]
fn w2_r1_cli_nonzero_exit_on_failures_non_aborting_undeploy_and_mixed_agent_target() {
    let fx = CliPresetsFixture::new();
    fx.add_skill("s-1");
    fx.add_skill("s-2");
    fx.add_preset("p-one", "Preset One", &["s-1"]);

    let (t_ok, dir_ok) = fx.register_target("cli_ok_agent");
    let (mut t_dis, _dir_dis) = fx.register_target("cli_disabled_agent");
    t_dis.enabled = false;
    fx.store.upsert_deployment_target(&t_dis).unwrap();

    // 1. `presets bind --sync` on disabled target returns Err (non-zero exit).
    let cli_bind_fail = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "bind",
        "Preset One",
        "--target",
        &t_dis.id,
        "--sync",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_bind_fail.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }

    // Bind `t_ok` too, then run `presets sync` in BOTH orders (`[ok, dis]` and `[dis, ok]`):
    // must return Err AND still reconcile `t_ok`!
    app_lib::core::preset_bindings::bind_preset_to_target(&fx.store, &t_ok.id, "p-one").unwrap();
    for pair in [
        [t_ok.id.as_str(), t_dis.id.as_str()],
        [t_dis.id.as_str(), t_ok.id.as_str()],
    ] {
        let cli_sync = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "presets",
            "sync",
            "--target",
            pair[0],
            pair[1],
        ])
        .unwrap();
        if let Commands::Presets(args) = cli_sync.command {
            assert!(
                run_presets(args, &fx.store, true).is_err(),
                "mixed ok+disabled sync must exit non-zero for order {pair:?}"
            );
        }
        assert!(dir_ok.join("s-1/SKILL.md").is_file());
    }

    // 2. `presets unbind` on disabled target (`keep_deployed = false`) retains binding and returns Err.
    let cli_unbind_fail = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "unbind",
        "Preset One",
        "--target",
        &t_dis.id,
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_unbind_fail.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }
    assert_eq!(
        app_lib::core::preset_bindings::list_target_preset_bindings(
            &fx.store,
            Some(&t_dis.id),
            Some("p-one")
        )
        .unwrap()
        .len(),
        1
    );

    // 3. `presets exclude --sync` on disabled target returns Err.
    let cli_excl_fail = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "exclude",
        "s-1",
        "--target",
        &t_dis.id,
        "--sync",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_excl_fail.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }

    // 4. Multi-target `presets undeploy` with one clean target (`t_clean`) and one
    //    copy-edited conflicting target (`t_edited`): in BOTH orders, preserves BOTH
    //    receipts (clean target undeployed, edited target preserved + recorded in `failed`)
    //    and returns Err!
    let (t_clean, dir_clean) = fx.register_target("cli_clean_undep");
    let (t_edited, dir_edited) = fx.register_target("cli_edited_undep");
    // Deploy `s-1` to `t_edited` once and apply an unpushed local copy edit
    // that stays preserved across both target orderings.
    app_lib::core::target_deploy::deploy_skill_to_target(
        &fx.store,
        "s-1",
        &t_edited.id,
        TargetDeployOptions::default(),
    )
    .unwrap();
    fs::write(dir_edited.join("s-1/SKILL.md"), "---\nname: s-1\n---\nLOCAL EDIT\n").unwrap();

    for pair in [
        [t_clean.id.as_str(), t_edited.id.as_str()],
        [t_edited.id.as_str(), t_clean.id.as_str()],
    ] {
        app_lib::core::target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-1",
            &t_clean.id,
            TargetDeployOptions::default(),
        )
        .unwrap();

        let preset = preset_bindings_cli::resolve_preset_ref(&fx.store, "Preset One").unwrap();
        let targets = preset_bindings_cli::resolve_target_refs(
            &fx.store,
            &[pair[0].to_string(), pair[1].to_string()],
            false,
        )
        .unwrap();
        let report = preset_bindings_cli::execute_preset_deploy_to_resolved_targets(
            &fx.store,
            &preset,
            &["s-1".to_string()],
            targets,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(!report.ok);
        assert_eq!(report.targets.len(), 2, "must preserve receipts for BOTH targets");
        let clean_item = report
            .targets
            .iter()
            .find(|t| t.target_id == t_clean.id)
            .unwrap();
        let edited_item = report
            .targets
            .iter()
            .find(|t| t.target_id == t_edited.id)
            .unwrap();
        assert!(clean_item.ok && clean_item.undeploy.len() == 1);
        assert!(!edited_item.ok && edited_item.failed.len() == 1);
        assert!(!dir_clean.join("s-1").exists());
        assert!(dir_edited.join("s-1/SKILL.md").is_file());

        // Re-verify through `run_presets` returns Err!
        app_lib::core::target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-1",
            &t_clean.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
        let cli_undep = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "presets",
            "undeploy",
            "Preset One",
            "--target",
            pair[0],
            pair[1],
        ])
        .unwrap();
        if let Commands::Presets(args) = cli_undep.command {
            assert!(run_presets(args, &fx.store, true).is_err());
        }
        assert!(!dir_clean.join("s-1").exists());
        assert!(dir_edited.join("s-1/SKILL.md").is_file());
    }

    // 5. Mixed `--agent` (including `global:` prefix + overlap deduplication +
    //    unseeded custom agent) + `--target` deploys cleanly without double-prefixing!
    let unseeded_dir = fx.tmp.path().join("targets/unseeded_mixed");
    fs::create_dir_all(&unseeded_dir).unwrap();
    let mut customs: Vec<app_lib::core::tool_adapters::CustomToolDef> = fx
        .store
        .get_setting("custom_tools")
        .unwrap()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    customs.push(app_lib::core::tool_adapters::CustomToolDef {
        key: "unseeded_mixed".into(),
        display_name: "Unseeded Mixed".into(),
        skills_dir: unseeded_dir.to_string_lossy().to_string(),
        project_relative_skills_dir: None,
        category: Default::default(),
        icon: None,
    });
    fx.store
        .set_setting("custom_tools", &serde_json::to_string(&customs).unwrap())
        .unwrap();

    let cli_mixed = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "deploy",
        "Preset One",
        "--target",
        &t_clean.id,
        "--agent",
        &format!("global:{}", t_clean.agent_key),
        "--agent",
        "unseeded_mixed",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_mixed.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert!(dir_clean.join("s-1/SKILL.md").is_file());
    assert!(unseeded_dir.join("s-1/SKILL.md").is_file());
}

#[test]
fn w2_r1_codex10_bind_exclude_unexclude_sync_dry_run_projects_reconcile_and_atomic_suggest() {
    let fx = CliPresetsFixture::new();
    for sid in ["s-1", "s-2", "s-3", "s-4", "s-5"] {
        fx.add_skill(sid);
    }
    fx.add_preset("p-proj", "Projected", &["s-1", "s-2"]);
    let (target, dir) = fx.register_target("cli_proj_agent");

    // Seed a disabled row for `s-2` so projected bind --sync --dry-run sees
    // `s-1` as deployed and `s-2` as `blocked_disabled`!
    let now = chrono::Utc::now().timestamp_millis();
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute(
            "INSERT INTO deployments (id, skill_id, target_id, relative_path, target_path, mode, status, enabled, synced_at)
             VALUES ('dep-dis-s2', 's-2', ?1, 's-2', ?2, 'copy', 'ok', 0, ?3)",
            rusqlite::params![
                target.id,
                dir.join("s-2").to_string_lossy().to_string(),
                now
            ],
        )
        .unwrap();
    }

    // Projected bind --sync --dry-run produces exact reconcile preview with zero DB/disk mutation.
    let projected_bind =
        app_lib::core::preset_bindings::preview_reconcile_target_with_projected_policy(
            &fx.store,
            &target.id,
            &["p-proj".to_string()],
            &[],
            app_lib::core::preset_bindings::TargetReconcileOptions::default(),
        )
        .unwrap();
    assert_eq!(projected_bind.deployed.len(), 1);
    assert_eq!(projected_bind.deployed[0].skill_id, "s-1");
    assert_eq!(projected_bind.blocked.len(), 1);
    assert_eq!(projected_bind.blocked[0].skill_id, "s-2");
    assert!(!dir.join("s-1").exists());
    assert!(
        app_lib::core::preset_bindings::list_target_preset_bindings(
            &fx.store,
            Some(&target.id),
            None
        )
        .unwrap()
        .is_empty()
    );

    // Live bind + reconcile matches: deploys `s-1`, blocks `s-2`.
    app_lib::core::preset_bindings::bind_preset_to_target(&fx.store, &target.id, "p-proj").unwrap();
    let live_bind = app_lib::core::preset_bindings::reconcile_target_presets(
        &fx.store,
        &target.id,
        app_lib::core::preset_bindings::TargetReconcileOptions::default(),
    )
    .unwrap();
    assert_eq!(live_bind.deployed.len(), 1);
    assert_eq!(live_bind.deployed[0].skill_id, "s-1");
    assert_eq!(live_bind.blocked.len(), 1);
    assert_eq!(live_bind.blocked[0].skill_id, "s-2");

    // Projected exclude --sync --dry-run predicts removing `s-1` without touching disk!
    let projected_excl =
        app_lib::core::preset_bindings::preview_reconcile_target_with_projected_policy(
            &fx.store,
            &target.id,
            &["p-proj".to_string()],
            &[("s-1".to_string(), Some("test".to_string()))],
            app_lib::core::preset_bindings::TargetReconcileOptions::default(),
        )
        .unwrap();
    assert_eq!(projected_excl.undeployed.len(), 1);
    assert_eq!(projected_excl.undeployed[0].skill_id, "s-1");
    assert!(dir.join("s-1/SKILL.md").is_file());

    // Apply exclusion, then projected unexclude --sync --dry-run predicts re-deploying `s-1`!
    app_lib::core::preset_bindings::set_target_skill_exclusion(
        &fx.store,
        &target.id,
        "s-1",
        true,
        Some("test"),
    )
    .unwrap();
    let _ = app_lib::core::preset_bindings::reconcile_target_presets(
        &fx.store,
        &target.id,
        app_lib::core::preset_bindings::TargetReconcileOptions::default(),
    )
    .unwrap();
    assert!(!dir.join("s-1").exists());
    let projected_unexcl =
        app_lib::core::preset_bindings::preview_reconcile_target_with_projected_policy(
            &fx.store,
            &target.id,
            &["p-proj".to_string()],
            &[],
            app_lib::core::preset_bindings::TargetReconcileOptions::default(),
        )
        .unwrap();
    assert_eq!(projected_unexcl.deployed.len(), 1);
    assert_eq!(projected_unexcl.deployed[0].skill_id, "s-1");

    // CLI atomic `suggest-bindings --apply` rollback on exclusion failure + retry convergence (`CODEX-W9-W2-2`).
    fx.add_preset("p-sug", "Suggest Five", &["s-1", "s-2", "s-3", "s-4", "s-5"]);
    let (t_sug, _) = fx.register_target("cli_atomic_sug_agent");
    for sid in ["s-1", "s-2", "s-3", "s-4"] {
        app_lib::core::target_deploy::deploy_skill_to_target(
            &fx.store,
            sid,
            &t_sug.id,
            TargetDeployOptions::default(),
        )
        .unwrap();
    }
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_cli_sug_excl
             BEFORE INSERT ON target_preset_exclusions
             BEGIN
                 SELECT RAISE(ABORT, 'cli simulated exclusion failure');
             END;",
        )
        .unwrap();
    }
    let cli_sug_fail = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "suggest-bindings",
        "--target",
        &t_sug.id,
        "--apply",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_sug_fail.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }
    assert!(
        app_lib::core::preset_bindings::list_target_preset_bindings(
            &fx.store,
            Some(&t_sug.id),
            None
        )
        .unwrap()
        .is_empty(),
        "CLI suggest-bindings --apply must roll back binding on exclusion failure"
    );

    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch("DROP TRIGGER fail_cli_sug_excl;")
            .unwrap();
    }
    let cli_sug_ok = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "suggest-bindings",
        "--target",
        &t_sug.id,
        "--apply",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_sug_ok.command {
        run_presets(args, &fx.store, true).unwrap();
    }
    assert_eq!(
        app_lib::core::preset_bindings::list_target_preset_bindings(
            &fx.store,
            Some(&t_sug.id),
            None
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        app_lib::core::preset_bindings::list_target_preset_exclusions(&fx.store, Some(&t_sug.id))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn w2_r2_codex3_multi_target_hard_errors_preserve_receipts_and_continue_in_both_orders() {
    let fx = CliPresetsFixture::new();
    fx.add_skill("s-1");
    fx.add_preset("p-batch", "Batch Preset", &["s-1"]);

    let (t_a, dir_a) = fx.register_target("batch_a");
    let (t_b, dir_b) = fx.register_target("batch_b");
    let (t_c, dir_c) = fx.register_target("batch_c");

    // 1. Target-scoped SQLite trigger aborting ONLY target `B` on `target_preset_bindings`
    //    insert: in BOTH `[A, B, C]` and `[B, A, C]` orders, `bind` must commit A & C,
    //    record `ok: false, policy_written: false, error: Some(...)` for B, emit all 3
    //    receipts, and exit non-zero!
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER abort_bind_b
             BEFORE INSERT ON target_preset_bindings
             WHEN NEW.target_id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'target B bind aborted');
             END;",
            t_b.id
        ))
        .unwrap();
    }

    for order in [
        vec![t_a.id.clone(), t_b.id.clone(), t_c.id.clone()],
        vec![t_b.id.clone(), t_a.id.clone(), t_c.id.clone()],
    ] {
        // Clear any prior bindings on A and C before each order check.
        for tid in [&t_a.id, &t_c.id] {
            let _ = app_lib::core::preset_bindings::unbind_preset_from_target(
                &fx.store, tid, "p-batch", true, false, false,
            );
        }
        let report =
            preset_bindings_cli::execute_presets_bind(&fx.store, "Batch Preset", &order, false, false)
                .unwrap();
        assert_eq!(report.len(), 3, "must return receipts for all 3 targets");
        let rec_a = report.iter().find(|r| r.target_id == t_a.id).unwrap();
        let rec_b = report.iter().find(|r| r.target_id == t_b.id).unwrap();
        let rec_c = report.iter().find(|r| r.target_id == t_c.id).unwrap();
        assert!(rec_a.ok && rec_a.policy_written && rec_a.error.is_none());
        assert!(
            !rec_b.ok
                && !rec_b.policy_written
                && rec_b
                    .error
                    .as_deref()
                    .is_some_and(|m| m.contains("target B bind aborted"))
        );
        assert!(rec_c.ok && rec_c.policy_written && rec_c.error.is_none());

        // Stored DB reflects A & C bound, B unbound.
        assert_eq!(
            app_lib::core::preset_bindings::list_target_preset_bindings(&fx.store, Some(&t_a.id), None)
                .unwrap()
                .len(),
            1
        );
        assert!(
            app_lib::core::preset_bindings::list_target_preset_bindings(&fx.store, Some(&t_b.id), None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            app_lib::core::preset_bindings::list_target_preset_bindings(&fx.store, Some(&t_c.id), None)
                .unwrap()
                .len(),
            1
        );

        // CLI runner emits JSON and returns non-zero Err!
        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "presets",
            "bind",
            "Batch Preset",
            "--target",
            &order[0],
            &order[1],
            &order[2],
        ])
        .unwrap();
        if let Commands::Presets(args) = cli.command {
            assert!(run_presets(args, &fx.store, true).is_err());
        }
    }

    // 2. Policy-write succeeds, then requested `--sync` reconcile hits a hard SQLite
    //    error on target B (trigger on `deployments` insert for B): receipt for B must
    //    record `policy_written: true`, `ok: false`, `error: Some(...)`, while A & C
    //    finish binding + deploying on disk!
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch(&format!(
            "DROP TRIGGER abort_bind_b;
             CREATE TRIGGER abort_deploy_b
             BEFORE INSERT ON deployments
             WHEN NEW.target_id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'target B deploy aborted');
             END;",
            t_b.id
        ))
        .unwrap();
    }

    let sync_bind_report = preset_bindings_cli::execute_presets_bind(
        &fx.store,
        "Batch Preset",
        &[t_a.id.clone(), t_b.id.clone(), t_c.id.clone()],
        true,
        false,
    )
    .unwrap();
    assert_eq!(sync_bind_report.len(), 3);
    let sb_a = sync_bind_report.iter().find(|r| r.target_id == t_a.id).unwrap();
    let sb_b = sync_bind_report.iter().find(|r| r.target_id == t_b.id).unwrap();
    let sb_c = sync_bind_report.iter().find(|r| r.target_id == t_c.id).unwrap();
    assert!(sb_a.ok && sb_a.policy_written && dir_a.join("s-1/SKILL.md").is_file());
    assert!(
        sb_b.policy_written && !sb_b.ok,
        "target B must show policy_written=true and ok=false when reconcile fails: {sb_b:?}"
    );
    assert!(sb_c.ok && sb_c.policy_written && dir_c.join("s-1/SKILL.md").is_file());

    // 3. Target-scoped SQLite trigger aborting `target_preset_exclusions` on B in
    //    `presets exclude --target A B C`: A & C persist exclusions, B records error,
    //    all 3 receipts returned, and CLI exits non-zero.
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch(&format!(
            "DROP TRIGGER abort_deploy_b;
             CREATE TRIGGER abort_excl_b
             BEFORE INSERT ON target_preset_exclusions
             WHEN NEW.target_id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'target B exclude aborted');
             END;",
            t_b.id
        ))
        .unwrap();
    }
    let excl_report = preset_bindings_cli::execute_presets_exclude(
        &fx.store,
        "s-1",
        &[t_a.id.clone(), t_b.id.clone(), t_c.id.clone()],
        true,
        Some("test"),
        false,
        false,
    )
    .unwrap();
    assert_eq!(excl_report.len(), 3);
    assert!(excl_report[0].ok && excl_report[0].policy_written);
    assert!(!excl_report[1].ok && !excl_report[1].policy_written && excl_report[1].error.is_some());
    assert!(excl_report[2].ok && excl_report[2].policy_written);

    // 4. Target-scoped SQLite trigger aborting `DELETE ON target_preset_bindings` on B
    //    in `presets unbind --target A B C --keep-deployed`: A & C unbind, B records
    //    `status: "error", binding_retained: true`, all 3 receipts emitted, and CLI exits non-zero.
    {
        let conn = rusqlite::Connection::open(central_repo::db_path()).unwrap();
        conn.execute_batch(&format!(
            "DROP TRIGGER abort_excl_b;
             CREATE TRIGGER abort_unbind_b
             BEFORE DELETE ON target_preset_bindings
             WHEN OLD.target_id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'target B unbind aborted');
             END;",
            t_b.id
        ))
        .unwrap();
    }
    let unbind_report = preset_bindings_cli::execute_presets_unbind(
        &fx.store,
        "Batch Preset",
        &[t_a.id.clone(), t_b.id.clone(), t_c.id.clone()],
        true,
        false,
        false,
    )
    .unwrap();
    assert_eq!(unbind_report.len(), 3);
    assert!(unbind_report[0].ok && !unbind_report[0].binding_retained);
    assert!(!unbind_report[1].ok && unbind_report[1].binding_retained && unbind_report[1].status == "error");
    assert!(unbind_report[2].ok && !unbind_report[2].binding_retained);
    let cli_unbind = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "unbind",
        "Batch Preset",
        "--target",
        &t_b.id,
        "--keep-deployed",
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_unbind.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }

    // 5. Smart unbind (`keep_deployed = false`) across `[A, B, C]` where B has 1
    //    exclusive deployed skill on disk AND `abort_unbind_b` fails the final
    //    binding DELETE on B: B's receipt MUST preserve `undeployed_skill_ids: ["s-1"]`
    //    and `undeployed_paths` alongside `binding_retained: true`, `status: "error"`,
    //    and error message, while A & C complete unbinding + undeploying and CLI exits non-zero!
    for (tid, dir) in [(&t_a.id, &dir_a), (&t_b.id, &dir_b), (&t_c.id, &dir_c)] {
        app_lib::core::preset_bindings::bind_preset_to_target(&fx.store, tid, "p-batch").unwrap();
        let _ = app_lib::core::preset_bindings::set_target_skill_exclusion(
            &fx.store, tid, "s-1", false, None,
        );
        app_lib::core::target_deploy::deploy_skill_to_target(
            &fx.store,
            "s-1",
            tid,
            TargetDeployOptions::default(),
        )
        .unwrap();
        assert!(dir.join("s-1/SKILL.md").is_file());
    }

    let smart_unbind = preset_bindings_cli::execute_presets_unbind(
        &fx.store,
        "Batch Preset",
        &[t_a.id.clone(), t_b.id.clone(), t_c.id.clone()],
        false,
        false,
        false,
    )
    .unwrap();
    assert_eq!(smart_unbind.len(), 3);
    assert!(smart_unbind[0].ok && !smart_unbind[0].binding_retained);
    assert_eq!(smart_unbind[0].undeployed_skill_ids, vec!["s-1"]);
    assert!(!dir_a.join("s-1").exists());

    // Target B: exclusive skill WAS undeployed on disk and MUST appear in receipt
    // alongside `binding_retained: true`, `status: "error"`, and DB error message!
    assert!(!smart_unbind[1].ok);
    assert!(smart_unbind[1].binding_retained);
    assert_eq!(smart_unbind[1].status, "error");
    assert!(smart_unbind[1]
        .status_reason
        .as_deref()
        .is_some_and(|m| m.contains("target B unbind aborted")));
    assert_eq!(smart_unbind[1].undeployed_skill_ids, vec!["s-1"]);
    assert_eq!(smart_unbind[1].undeployed_paths.len(), 1);
    assert!(!dir_b.join("s-1").exists());
    assert_eq!(
        app_lib::core::preset_bindings::list_target_preset_bindings(&fx.store, Some(&t_b.id), None)
            .unwrap()
            .len(),
        1,
        "binding row on B must remain retained in SQLite"
    );

    // Target C still completed both undeploy and unbind!
    assert!(smart_unbind[2].ok && !smart_unbind[2].binding_retained);
    assert_eq!(smart_unbind[2].undeployed_skill_ids, vec!["s-1"]);
    assert!(!dir_c.join("s-1").exists());
    assert!(
        app_lib::core::preset_bindings::list_target_preset_bindings(&fx.store, Some(&t_c.id), None)
            .unwrap()
            .is_empty()
    );

    // Verify CLI smart-unbind exits non-zero when B fails binding delete!
    let cli_smart_unbind = Cli::try_parse_from([
        "skills-manager-cli",
        "--json",
        "presets",
        "unbind",
        "Batch Preset",
        "--target",
        &t_b.id,
    ])
    .unwrap();
    if let Commands::Presets(args) = cli_smart_unbind.command {
        assert!(run_presets(args, &fx.store, true).is_err());
    }
}
