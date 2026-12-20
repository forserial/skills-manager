//! Wave 2 CLI tests for composable presets (`B-4`), target bindings/exclusions/
//! drift/sync/suggest (`B-5`), `--target` deploy/undeploy/status, deprecated
//! `presets current/apply/deactivate`, and zero-footprint read-only / `--dry-run`
//! store routing (`uses_read_only_cli_store`).

use super::*;
use app_lib::core::skill_store::{ScenarioRecord, SkillRecord};
use app_lib::core::target_registry::{self, DeploymentTargetRecord, TargetKind};
use std::fs;
use std::sync::{Mutex, MutexGuard, OnceLock};
use tempfile::TempDir;

static CLI_PRESETS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct CliTestOverridesGuard {
    _lock: MutexGuard<'static, ()>,
}

impl CliTestOverridesGuard {
    fn acquire() -> Self {
        let lock = CLI_PRESETS_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Self { _lock: lock }
    }
}

impl Drop for CliTestOverridesGuard {
    fn drop(&mut self) {
        central_repo::set_runtime_base_dir_override(None);
        central_repo::set_runtime_home_dir_override(None);
        central_repo::set_runtime_skills_dir_override(None);
    }
}

struct CliPresetsFixture {
    store: SkillStore,
    tmp: TempDir,
    _guard: CliTestOverridesGuard,
}

impl CliPresetsFixture {
    fn new() -> Self {
        let guard = CliTestOverridesGuard::acquire();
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
