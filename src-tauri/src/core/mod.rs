pub mod agent_runner;
pub mod agent_surfaces;
pub mod app_state;
pub mod audit_log;
pub mod audit_policy;
pub mod auto_backup;
pub mod auto_round_state; // sm-2eo.3
pub(crate) mod backup_commit; // sm-m4g
pub mod backup_health;
pub mod backup_identity; // sm-2eo.6
pub mod baseline;
pub mod central_repo;
pub mod change_notes;
pub mod cli_bridge;
pub mod clone_metadata_carry;
pub mod content_hash;
pub mod copy_journal;
pub mod crypto;
pub mod curation_notes;
pub mod deployment_diagnostics;
pub mod effective_load;
pub mod error;
pub mod evaluation;
pub mod evaluation_incoming;
pub(crate) mod fail_points; // sm-69q.20
pub mod file_manager;
pub mod fork_files;
pub mod folder_retire; // sm-69q.21
pub mod fork_schema;
pub mod file_watcher;
pub mod git2_engine;
pub mod git_backup;
mod git_command;
pub mod git_credentials;
pub mod git_fetcher;
pub mod github_api;
pub mod health_report; // sm-2eo.7
pub mod install_cancel;
pub mod installer;
pub(crate) mod local_only_files; // sm-tw2
pub mod local_only; // sm-2eo.7
pub mod log_sanitize;
pub mod merge;
pub mod migrations;
pub mod orphaned_folders; // sm-69q.16
pub mod ownership_classifier;
pub mod packs;
pub mod panic_log;
pub mod path_guard;
pub mod pinning;
pub mod preset_bindings;
pub mod preset_composition;
pub mod process;
pub mod project_scanner;
pub mod reindex_guard; // sm-69q.18 / sm-69q.22
pub mod remote_contacts; // sm-2eo.7
pub mod removals;
pub mod repo_lock;
pub mod scanner;
pub mod scenario_service;
pub mod skill_auto_updater;
pub mod skill_identity;
pub mod skill_metadata;
pub(crate) mod skill_placement; // sm-69q.19 / sm-69q.20
pub mod skill_store;
pub mod skill_update_merge;
pub mod skillssh_api;
pub mod source_state; // sm-2eo.4
pub mod sync_engine;
pub(crate) mod startup_preset; // sm-m4g
pub mod swap_leftovers; // sm-69q.23
pub mod sync_metadata;
pub mod tag_facets;
pub mod target_deploy;
pub mod target_registry;
pub use target_registry::hermes_profiles;
pub mod target_sync;
pub mod timing;
pub mod tool_adapters;
pub mod tool_service;
pub mod update_outcome;
pub mod usage_signals;
pub mod watched_upstreams;
pub mod well_known;
#[cfg(test)]
mod write_order_tests; // sm-69q.19 / sm-69q.20
pub mod wsl_discovery;
