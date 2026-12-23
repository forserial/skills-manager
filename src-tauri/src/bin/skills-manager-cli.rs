use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use app_lib::commands::{
    git_backup as git_cmd, inbox as inbox_cmd, pinning as pin_cmd, presets as preset_cmd,
    projects as project_cmd, skill_update_merge as merge_cmd, skills as cmd,
    target_deploy as target_deploy_cmd, tools as tool_cmd,
};
use app_lib::core::{
    agent_runner, app_state, audit_log::AuditDraft, central_repo, error::AppError, evaluation,
    git_backup, git_fetcher, installer, repo_lock::RepoLock, scenario_service,
    skill_identity::IdentityCollisionWarningDto, skill_metadata, skill_store::SkillStore,
    skillssh_api, sync_engine, sync_metadata,
    target_deploy::{
        BatchTargetDeployOutcome, TargetDeployOptions, TargetUndeployOptions,
        TargetUndeployOutcome,
    },
    tool_adapters, tool_service, well_known,
};
use app_lib::core::watched_upstreams;
use app_lib::core::reindex_guard; // sm-69q.18
#[path = "../cli/backup_status.rs"]
mod backup_status;
#[path = "../cli/health.rs"]
mod health_cli; // sm-2eo.7
use app_lib::core::health_report;
// sm-69q.16: `skills orphans`. CLI-only modules live in src/cli/, not in a
// folder under src/bin/: Tauri's bundler treats every src/bin/ subfolder as
// a binary to package, and the release build fails looking for it.
#[path = "../cli/orphans.rs"]
mod orphans_cli;
use orphans_cli::{run_orphans, OrphansArgs};
#[path = "../cli/checkpoints.rs"]
mod checkpoints_cli;
use checkpoints_cli::{run_checkpoint, run_revert, CheckpointArgs, RevertArgs};
#[path = "../cli/targets.rs"]
mod targets_cli;
use targets_cli::{run_targets, TargetsArgs};
#[path = "../cli/effective_load.rs"]
mod effective_load_cli;
#[path = "../cli/identity.rs"]
mod identity_cli;
#[path = "../cli/inbox.rs"]
mod inbox_cli;
use inbox_cli::{run_inbox, InboxArgs};
#[path = "../cli/sync_targets.rs"]
mod sync_targets_cli;
use sync_targets_cli::{run_sync_targets, SyncTargetsArgs};
#[path = "../cli/preset_bindings.rs"]
mod preset_bindings_cli;
#[path = "../cli/curation.rs"]
mod curation_cli;
use app_lib::core::pinning;
use app_lib::core::source_state; // sm-2eo.4
use app_lib::core::update_outcome::UpdateOutcome;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(name = "skills-manager-cli")]
#[command(about = "Shared-core CLI for skills-manager", version)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true)]
    skills_root: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    Repo(RepoArgs),
    #[command(name = "agents", visible_alias = "tools")]
    Tools(ToolsArgs),
    Skills(SkillsArgs),
    #[command(alias = "scenarios")]
    Presets(PresetArgs),
    Git(GitArgs),
    Projects(ProjectsArgs),
    /// Manage unified deployment targets (global agents, Hermes profiles/WSL, projects) (`sm-w5y.6`)
    Targets(TargetsArgs),
    /// Review, adopt, or ignore unmanaged skills discovered inside deployment targets (`sm-w5y.6`)
    Inbox(InboxArgs),
    /// Two-way copy sync & 3-way merge across copy-mode deployments (`sm-w5y.6`)
    Sync(SyncTargetsArgs),
    /// Inspect, deploy, and clean up canonical skill packs (`B-9`, `sm-9ts.2`)
    Packs(curation_cli::PacksArgs),
    /// Read and manage portable curation notes across skills, packs, and presets (`B-14`, `sm-9ts.2`)
    Notes(curation_cli::NotesArgs),
    /// Whether anything needs the owner: updates, backup, remotes and
    /// automatic rounds, from recorded state (sm-2eo.7)
    Health(HealthArgs),
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum SkillScopeArg {
    All,
    Global,
    Instance,
    Project,
}

#[derive(Args, Debug)]
struct HealthArgs {
    /// Check the skill sources and the backup remote first (network)
    #[arg(long)]
    check: bool,
}

#[derive(Args, Debug)]
struct RepoArgs {
    #[command(subcommand)]
    command: RepoCommand,
}

#[derive(Subcommand, Debug)]
enum RepoCommand {
    Status,
    SetPath { path: String },
    ResetPath,
}

#[derive(Args, Debug)]
struct ToolsArgs {
    #[command(subcommand)]
    command: ToolsCommand,
}

#[derive(Subcommand, Debug)]
enum ToolsCommand {
    List,
    Enable {
        #[arg(required = true)]
        agents: Vec<String>,
    },
    Disable {
        #[arg(required = true)]
        agents: Vec<String>,
    },
    /// Add a custom agent: a skills folder this app does not know by default
    AddCustom {
        /// Unique agent key, e.g. `hermes-work`
        key: String,
        /// Agent skills folder, e.g. `~/.hermes/profiles/work/skills`
        #[arg(long)]
        path: String,
        /// Display name (defaults to the key)
        #[arg(long)]
        name: Option<String>,
        /// Project-relative skills folder, e.g. `.hermes/skills`
        #[arg(long)]
        project_path: Option<String>,
    },
}

#[derive(Args, Debug)]
struct SkillsArgs {
    #[command(subcommand)]
    command: SkillsCommand,
}

#[derive(Subcommand, Debug)]
enum SkillsCommand {
    List {
        #[arg(long)]
        query: Option<String>,
        #[arg(long = "tag", conflicts_with = "untagged")]
        tags: Vec<String>,
        #[arg(long)]
        preset: Option<String>,
        #[arg(long, value_name = "AGENT")]
        deployed_to: Option<String>,
        #[arg(long)]
        untagged: bool,
        #[arg(long)]
        no_preset: bool,
        #[arg(long)]
        source: Option<String>,
        /// Only skills with local changes against their baseline (sm-69q.3)
        #[arg(long)]
        modified: bool,
        /// Only pinned skills
        #[arg(long)]
        pinned: bool,
        /// Filter to skills with an active deployment in this scope (`all`, `global`, `instance`, `project`)
        #[arg(long, value_enum, default_value_t = SkillScopeArg::All)]
        scope: SkillScopeArg,
        /// Only `local`/`import` skills that are unseeded or have uncheckpointed edits
        #[arg(long)]
        uncheckpointed: bool,
        /// Only truly dormant skills (`0` active deployments across all target kinds AND `0` presets)
        #[arg(long)]
        dormant: bool,
        /// Filter to skills belonging to one canonical source pack (`pack_key` or unique label)
        #[arg(long, value_name = "PACK_KEY")]
        pack: Option<String>,
        /// Filter by latest evaluation grade (`A`, `B`, `C`, `D`, `F`, `ungraded`, or `stale`)
        #[arg(long, value_name = "GRADE")]
        grade: Option<String>,
        /// Only skills with at least one watched upstream (`fork-watch.<id>.json`)
        #[arg(long)]
        watched: bool,
        /// Only skills with at least one watched upstream whose remote moved
        #[arg(long)]
        watched_moved: bool,
        /// Filter by tag facet (`domain`, `workflow`, `origin`, `custom`, `unfaceted`, or `facet:value`)
        #[arg(long, value_name = "FACET")]
        facet: Option<String>,
        /// Sort results (`name`, `updated`, `grade`, `hermes-used`, or `dormant`)
        #[arg(long, value_enum)]
        sort: Option<curation_cli::SkillListSortArg>,
    },
    Show {
        reference: String,
    },
    Export {
        reference: String,
        #[arg(long)]
        dest: PathBuf,
        /// Overwrite the destination if it already exists. Without this, an
        /// existing destination is left untouched and the command fails.
        #[arg(long)]
        force: bool,
    },
    Install {
        /// Ref: local path, git URL, or owner/repo[@skill] / owner/repo/skill
        reference: String,
        #[arg(long, conflicts_with_all = ["git", "skillssh"])]
        local: bool,
        #[arg(long, conflicts_with_all = ["local", "skillssh"])]
        git: bool,
        #[arg(long, conflicts_with_all = ["local", "git"])]
        skillssh: bool,
        #[arg(long)]
        name: Option<String>,
        /// Add to the active preset and sync agents; fails when no preset is active
        #[arg(long, conflicts_with = "sync_preset")]
        sync: bool,
        /// Add to given preset (by id or name) and sync agents
        #[arg(long, alias = "sync-scenario", value_name = "REF")]
        sync_preset: Option<String>,
    },
    Update {
        /// Skill ref (id / name / dir basename / central path). Omit for --all.
        reference: Option<String>,
        #[arg(long)]
        all: bool,
    },
    Check {
        reference: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        force: bool,
    },
    Remove {
        references: Vec<String>,
        #[arg(long, short)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Deprecated compatibility command: use skills deploy.
    Enable {
        references: Vec<String>,
    },
    /// Deprecated compatibility command: use skills undeploy.
    Disable {
        references: Vec<String>,
    },
    /// Deploy library skills to global agents (`--agent`) and/or unified deployment targets (`--target`).
    Deploy {
        #[arg(required = true)]
        references: Vec<String>,
        #[arg(
            long = "agent",
            alias = "to",
            value_name = "AGENT",
            required_unless_present = "targets"
        )]
        agents: Vec<String>,
        /// Unified deployment target ref(s): `global:*`, `shared:user_agents`, `shared`, `instance:*`, `project:*`, `<agent>:<instance>`, or unique display name.
        #[arg(
            long = "target",
            value_name = "TARGET",
            required_unless_present = "agents"
        )]
        targets: Vec<String>,
        /// Optional POSIX category subdirectory inside recursive `--target` roots (e.g. `mlops/evaluation`).
        #[arg(long, value_name = "REL_DIR")]
        category: Option<String>,
        /// Explicit deployment mode override for `--target` (`copy` or `symlink`).
        #[arg(long, value_name = "MODE")]
        mode: Option<String>,
        /// Overwrite an existing copy deployment on `--target` even when it has unpushed target edits.
        #[arg(long)]
        force_overwrite_diverged: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove managed deployments from global agents (`--agent`) and/or unified deployment targets (`--target`).
    Undeploy {
        #[arg(required = true)]
        references: Vec<String>,
        #[arg(
            long = "agent",
            alias = "from",
            value_name = "AGENT",
            required_unless_present = "targets"
        )]
        agents: Vec<String>,
        /// Unified deployment target ref(s): `global:*`, `shared:user_agents`, `shared`, `instance:*`, `project:*`, `<agent>:<instance>`, or unique display name.
        #[arg(
            long = "target",
            value_name = "TARGET",
            required_unless_present = "agents"
        )]
        targets: Vec<String>,
        /// Allow removing a managed copy deployment on `--target` that has unpushed local target edits.
        #[arg(long)]
        discard_unpushed_copy_edits: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Audit library-wide frontmatter `name:` collisions and folder-slug mismatches (B-11).
    Identity(identity_cli::IdentityArgs),
    /// Show preset membership and actual per-agent deployment state.
    Status {
        reference: String,
        /// Include all 57+ known agents instead of only deployed or installed-and-enabled agents.
        #[arg(long)]
        all_agents: bool,
    },
    Sync {
        /// Preset id or name (default = current active preset)
        #[arg(long, alias = "scenario")]
        preset: Option<String>,
        /// Tool key (default = all enabled tools)
        #[arg(long)]
        tool: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    Search {
        query: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Git locations a skill borrowed from: checked for movement, never merged.
    Watch(WatchArgs),
    /// Copy a library skill to a new local skill that watches the original's
    /// git source at its current revision. The original is not touched.
    Fork {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// Name of the new skill. Refused when a skill of that name exists.
        #[arg(long = "as", value_name = "NEW_NAME")]
        new_name: String,
    },
    /// Re-point an installed skill at a git source in place, keeping its id,
    /// tags, preset membership and deployments. With --local, keep its library
    /// copy as a local skill instead.
    SetSource {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// Git URL or owner/repo, optionally a GitHub tree URL encoding branch and subpath
        #[arg(long = "git-url", required_unless_present = "local")]
        git_url: Option<String>,
        /// Subpath inside the repo. Pass "" if the skill is at the repo root.
        /// Overrides a subpath encoded in the URL.
        #[arg(long)]
        subpath: Option<String>,
        /// Branch to track. Overrides a branch encoded in the URL.
        #[arg(long)]
        branch: Option<String>,
        /// Overwrite the central copy when the new source's content differs.
        /// Without this, a content difference is refused.
        #[arg(long)]
        force: bool,
        /// Keep the library copy as a local skill: forget the git source, its
        /// revisions, baseline, pin and any held merge. Files, deployments,
        /// presets, tags, notes and watched upstreams stay.
        #[arg(long, conflicts_with_all = ["git_url", "subpath", "branch", "force"])]
        local: bool,
        /// Resolve and compare without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    Adopt {
        /// Agent skill dirs to scan (e.g. ~/.claude/skills), or a single skill dir
        paths: Vec<PathBuf>,
        /// If set, adopt as git source (only with single adoptable skill)
        #[arg(long)]
        git_url: Option<String>,
        /// Subpath inside the git repo where the adopted skill lives. Required
        /// with --git-url when the URL itself does not encode a subpath. Pass
        /// "" if the skill is at the repo root.
        #[arg(long)]
        git_subpath: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    Tag(TagArgs),
    /// Baselines: what upstream shipped at the revision a git skill came from.
    Baseline(BaselineArgs),
    /// Accept in-place edits of a local/import skill as a new checkpoint baseline,
    /// or seed initial checkpoint baselines for legacy untracked local/import skills.
    Checkpoint(CheckpointArgs),
    /// Revert a skill (or selected relative paths) back to its recorded baseline.
    Revert(RevertArgs),
    /// Hold a git skill at its current revision: no update path moves it
    /// until it is unpinned. `skills check` still reports what upstream has.
    Pin {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// Why it is pinned
        #[arg(long)]
        note: Option<String>,
    },
    /// Release a pin, so updates apply again.
    Unpin {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
    },
    /// Review a skill against its source. With no flag, `--upstream`.
    Diff {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// The library copy against its baseline: the files changed locally
        #[arg(long, conflicts_with_all = ["upstream", "commits"])]
        local: bool,
        /// The library copy against the latest source (the app's diff view)
        #[arg(long, conflicts_with_all = ["local", "commits"])]
        upstream: bool,
        /// Upstream commits since the baseline revision that touch the skill
        #[arg(long, conflicts_with_all = ["local", "upstream"])]
        commits: bool,
    },
    /// Local changes with their notes (`changes <skill>`), set a changed
    /// file's note (`changes note`), or export them as a patch
    /// (`changes export`).
    Changes(ChangesArgs),
    /// A merge held over conflicts (sm-69q.6): see it (`merge status`),
    /// choose a version per file (`merge resolve`), finish the update
    /// (`merge apply`) or drop it (`merge abort`).
    Merge(MergeArgs),
    /// Evaluate a library skill with an evaluator skill run by an agent CLI.
    /// Progress goes to stderr; the stored evaluation is printed on success.
    Evaluate {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// Agent key (default: the eval_agent setting, else claude_code)
        #[arg(long)]
        agent: Option<String>,
        /// Evaluator skill name (default: the eval_evaluator setting, else skill-judge)
        #[arg(long)]
        evaluator: Option<String>,
        /// Model passed to the agent (default: the eval_model setting, else the agent's own)
        #[arg(long)]
        model: Option<String>,
        /// Evaluate the version an update would install (upstream's head, with local
        /// changes merged), staged outside the library; the library is not changed.
        /// Prints the run with `incoming` details and the latest library run.
        #[arg(long)]
        incoming: bool,
    },
    /// List a skill's stored evaluations, newest first, each with a stale flag
    /// and the upstream revision each run judged.
    Evaluations {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
    },
    /// Library folders no skill record points at (sm-69q.16): list them, or
    /// `orphans adopt` one back in place as a new local skill.
    Orphans(OrphansArgs),
}

#[derive(Args, Debug)]
struct BaselineArgs {
    #[command(subcommand)]
    command: BaselineCommand,
}

#[derive(Subcommand, Debug)]
enum BaselineCommand {
    /// Rebuild baselines by fetching each skill's recorded source revision.
    /// Unreachable revisions are reported and write nothing; the exit code
    /// stays zero.
    Rebuild {
        /// Skill ref (id / name / dir basename / central path)
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        reference: Option<String>,
        /// Every git and skills.sh skill that has no baseline yet
        #[arg(long)]
        all: bool,
        /// With --all, also rebuild skills that already have a baseline
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct ChangesArgs {
    #[command(subcommand)]
    command: Option<ChangesCommand>,
    /// Skill ref (id / name / dir basename / central path): list its
    /// changed files with state and note
    #[arg(required = true)]
    reference: Option<String>,
}

#[derive(Subcommand, Debug)]
enum ChangesCommand {
    /// Set the one-line reason for a changed file, or clear it. A note is
    /// dropped by itself once the file no longer differs from the baseline.
    Note {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// File path relative to the skill directory
        path: String,
        /// The reason, one line
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        note: Option<String>,
        /// Remove the file's note
        #[arg(long)]
        clear: bool,
    },
    /// A unified diff of the library copy against the baseline, each note a
    /// comment line above its file. Paths start at the upstream repository
    /// root: `git apply` it at the root of a checkout of the baseline
    /// revision. Without --output the patch goes to stdout.
    Export {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// Write the patch here and print a summary instead
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
struct MergeArgs {
    #[command(subcommand)]
    command: MergeCommand,
}

#[derive(Subcommand, Debug)]
enum MergeCommand {
    /// The pending merge: target revision, files merged automatically, and
    /// each conflict with its choice and the folder holding both versions.
    Status {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
    },
    /// Choose a version for one conflicted file, or supply resolved content.
    Resolve {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
        /// File path relative to the skill directory
        path: String,
        /// Keep the library's copy (local) or take upstream's (upstream)
        #[arg(long, value_enum, required_unless_present = "file", conflicts_with = "file")]
        take: Option<MergeTakeArg>,
        /// Use this file's content (refused while it has conflict markers)
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Finish the held update with the choices made. Holds again if a
    /// conflict still has no choice, or if upstream or the library changed
    /// the question.
    Apply {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
    },
    /// Drop the pending merge. The library was never touched by it.
    Abort {
        /// Skill ref (id / name / dir basename / central path)
        reference: String,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum MergeTakeArg {
    Local,
    Upstream,
}

#[derive(Args, Debug)]
struct TagArgs {
    #[command(subcommand)]
    command: TagCommand,
}

#[derive(Subcommand, Debug)]
enum TagCommand {
    Add {
        reference: String,
        tags: Vec<String>,
    },
    Remove {
        reference: String,
        tags: Vec<String>,
    },
    Set {
        reference: String,
        tags: Vec<String>,
    },
    Rename {
        old_name: String,
        new_name: String,
    },
    Delete {
        name: String,
        #[arg(long, short)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    List {
        reference: Option<String>,
    },
    /// Migrate flat tags to structured `facet:value` tags and drop redundant source-pack tags (`B-10`).
    MigrateFacets {
        /// Also drop legacy `profile-*` tags instead of migrating them to `origin:profile-*`.
        #[arg(long)]
        drop_profile_tags: bool,
        /// Preview migration actions without writing to SQLite or `.skills-manager/`.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
struct WatchArgs {
    #[command(subcommand)]
    command: WatchCommand,
}

#[derive(Subcommand, Debug)]
enum WatchCommand {
    /// Watch a git location. Without --revision, its current head counts as seen.
    Add {
        reference: String,
        /// Git URL, owner/repo, a GitHub tree URL, file:// URL or local repository path
        #[arg(long = "git-url")]
        git_url: String,
        /// Directory inside the repository. Only commits that change it count.
        #[arg(long)]
        subpath: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        /// Commit to treat as already seen. An abbreviated id must name the head
        /// of a branch or tag; pass an older commit's full id.
        #[arg(long)]
        revision: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// List watched upstreams with `moved` per entry (as last checked).
    /// Pass `<reference>` for one skill, or omit / pass `--all` for all watched skills.
    List {
        #[arg(conflicts_with = "all")]
        reference: Option<String>,
        /// List watched upstreams across all watched skills in the library.
        #[arg(long)]
        all: bool,
        /// Show only watched upstreams that have moved upstream.
        #[arg(long)]
        moved: bool,
        /// Resolve every upstream now before listing.
        #[arg(long)]
        check: bool,
    },
    Remove {
        reference: String,
        id: String,
    },
    /// "I have looked": the upstream's current revision becomes the seen one.
    Seen {
        reference: String,
        id: String,
    },
}

#[derive(Args, Debug)]
struct PresetArgs {
    #[command(subcommand)]
    command: PresetCommand,
}

#[derive(Subcommand, Debug)]
enum PresetCommand {
    List,
    /// Deprecated in v12: returns null active preset and points to `presets drift`.
    Current,
    Show {
        reference: String,
    },
    /// Show the preset composition DAG (`direct` + `effective` skill counts and bound targets).
    Tree {
        reference: Option<String>,
    },
    /// Include one or more child presets in `<preset>` (monotonic union, cycle-checked).
    Include {
        preset: String,
        #[arg(required = true)]
        children: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one or more child presets from `<preset>`'s includes.
    Uninclude {
        preset: String,
        #[arg(required = true)]
        children: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Extract overlapping skills from `--from` presets into a new shared core preset.
    ExtractCore {
        name: String,
        #[arg(long = "from", value_name = "PRESET", num_args = 1.., required = true)]
        from: Vec<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        icon: Option<String>,
        #[arg(long)]
        min_overlap: Option<usize>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Bind `<preset>` declaratively to one or more deployment targets (device-local).
    Bind {
        preset: String,
        #[arg(long = "target", value_name = "TARGET", num_args = 1.., required = true)]
        targets: Vec<String>,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Unbind `<preset>` from one or more deployment targets.
    Unbind {
        preset: String,
        #[arg(long = "target", value_name = "TARGET", num_args = 1.., required = true)]
        targets: Vec<String>,
        #[arg(long)]
        keep_deployed: bool,
        #[arg(long)]
        allow_discard_copy_edits: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Exclude `<skill>` from bound-preset sync on one or more deployment targets.
    Exclude {
        skill: String,
        #[arg(long = "target", value_name = "TARGET", num_args = 1.., required = true)]
        targets: Vec<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Clear a per-target skill exclusion for `<skill>` on one or more deployment targets.
    Unexclude {
        skill: String,
        #[arg(long = "target", value_name = "TARGET", num_args = 1.., required = true)]
        targets: Vec<String>,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Reconcile bound presets and per-target exclusions (additive by default).
    Sync {
        #[arg(
            long = "target",
            value_name = "TARGET",
            num_args = 1..,
            conflicts_with_all = ["preset", "all"]
        )]
        targets: Vec<String>,
        #[arg(
            long = "preset",
            value_name = "PRESET",
            conflicts_with_all = ["targets", "all"]
        )]
        preset: Option<String>,
        #[arg(long, conflicts_with_all = ["targets", "preset"])]
        all: bool,
        #[arg(long)]
        prune_extras: bool,
        #[arg(long)]
        allow_discard_copy_edits: bool,
        #[arg(long)]
        impact: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show live drift between bound presets/exclusions and deployed skills on targets.
    Drift {
        #[arg(
            long = "target",
            value_name = "TARGET",
            num_args = 1..,
            conflicts_with = "preset"
        )]
        targets: Vec<String>,
        #[arg(long = "preset", value_name = "PRESET", conflicts_with = "targets")]
        preset: Option<String>,
    },
    /// Suggest preset bindings & exclusions matching current deployments on unbound targets.
    SuggestBindings {
        #[arg(long = "target", value_name = "TARGET", num_args = 1..)]
        targets: Vec<String>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Create {
        name: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        icon: Option<String>,
    },
    Update {
        reference: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        icon: Option<String>,
    },
    Delete {
        reference: String,
        #[arg(long, short, alias = "force")]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Preview {
        reference: String,
    },
    /// Legacy exclusive switch (deprecated in v12; prefer `presets bind --sync`).
    Apply {
        reference: String,
    },
    /// Legacy exclusive close (deprecated in v12; prefer `presets unbind`).
    Deactivate {
        reference: String,
    },
    /// Additively deploy this preset's effective (composed) skills without removing other presets.
    #[command(alias = "activate", alias = "enable", alias = "start", alias = "open")]
    Deploy {
        reference: String,
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        #[arg(long = "target", value_name = "TARGET", num_args = 1..)]
        targets: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove this preset's effective (composed) deployed skills without changing its membership.
    #[command(alias = "disable", alias = "stop", alias = "close", alias = "off")]
    Undeploy {
        reference: String,
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        #[arg(long = "target", value_name = "TARGET", num_args = 1..)]
        targets: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    Status {
        reference: String,
        #[arg(long = "agent", value_name = "AGENT")]
        agents: Vec<String>,
        #[arg(long = "target", value_name = "TARGET", num_args = 1..)]
        targets: Vec<String>,
    },
    AddSkill {
        preset: String,
        #[arg(required = true)]
        skills: Vec<String>,
    },
    RemoveSkill {
        preset: String,
        #[arg(required = true)]
        skills: Vec<String>,
    },
}

#[derive(Args, Debug)]
struct ProjectsArgs {
    #[command(subcommand)]
    command: ProjectsCommand,
}

/// `<project>` is a project id, its path (any spelling of it, `.` included)
/// or its exact name.
#[derive(Subcommand, Debug)]
enum ProjectsCommand {
    /// List registered project workspaces.
    List,
    /// Show a project's agent directories and the skills found in them.
    Show {
        project: String,
        /// Only list skills in this agent's project directory.
        #[arg(long = "agent", value_name = "AGENT")]
        agent: Option<String>,
    },
    /// Register a project directory. Creates .claude/skills and
    /// .claude/skills-disabled inside it, as the app does.
    Add {
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// Unregister a project. Its files are not touched.
    Remove {
        project: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Deploy library skills (or a preset's current skills) into a project.
    /// Refuses the whole batch if any target holds something else.
    #[command(group(clap::ArgGroup::new("what").required(true).args(["skills", "preset"])))]
    Deploy {
        project: String,
        skills: Vec<String>,
        /// Deploy every skill the preset holds now. No lasting link is made.
        #[arg(long, conflicts_with = "skills")]
        preset: Option<String>,
        #[arg(long = "agent", alias = "to", value_name = "AGENT", required = true)]
        agents: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a library skill's copies from a project. Without --agent, from
    /// every agent directory of the project. Refuses copies that may hold
    /// content not in the library unless --force.
    #[command(group(clap::ArgGroup::new("what").required(true).args(["skills", "preset"])))]
    Undeploy {
        project: String,
        skills: Vec<String>,
        #[arg(long, conflicts_with = "skills")]
        preset: Option<String>,
        #[arg(long = "agent", alias = "from", value_name = "AGENT")]
        agents: Vec<String>,
        /// Also remove copies that are not in sync with the library.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy a skill from a project into the library. Refuses to overwrite a
    /// differing library copy unless --force.
    Import {
        project: String,
        /// Path under the agent's project skills directory, as `projects show`
        /// reports it in `relative_path`.
        relative_path: String,
        #[arg(long = "agent", value_name = "AGENT", required = true)]
        agent: String,
        /// Overwrite the library copy when its content differs.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
struct GitArgs {
    #[command(subcommand)]
    command: GitCommand,
}

#[derive(Subcommand, Debug)]
enum GitCommand {
    Status,
    Init,
    Clone {
        url: String,
    },
    SetRemote {
        url: String,
    },
    Pull,
    Push,
    Commit {
        #[arg(short, long)]
        message: String,
    },
    Versions {
        #[arg(long)]
        limit: Option<usize>,
    },
    Restore {
        tag: String,
    },
    /// Remove refs/skills-manager/* that a `git push --mirror`/--all style
    /// operation uploaded to the backup remote. Local sync refs are kept.
    PruneSyncRefs,
}

#[derive(Debug, Serialize)]
struct RepoStatus {
    base_dir: String,
    skills_dir: String,
    db_path: String,
    metadata_dir: String,
    skill_count: usize,
    preset_count: usize,
    active_preset_id: Option<String>,
    /// Set while a move to another location waits for the app to restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_base_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct SkillSummary {
    id: String,
    name: String,
    description: Option<String>,
    path: String,
    enabled: bool,
    tags: Vec<String>,
    source_type: String,
    source_ref: Option<String>,
    preset_ids: Vec<String>,
    presets: Vec<String>,
    deployed_to: Vec<String>,
}

#[derive(Debug, Serialize)]
struct AgentMutationReport {
    agent: String,
    enabled: bool,
    changed: bool,
}

#[derive(Debug, Serialize)]
struct SkillAgentStatus {
    key: String,
    display_name: String,
    installed: bool,
    globally_enabled: bool,
    deployed: bool,
    target_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SkillStatusIdentityWarning {
    kind: String,
    frontmatter_name: String,
    folder_slug: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    colliding_skill_ids: Vec<String>,
    message: String,
}

#[derive(Debug, Serialize)]
struct SkillStatusReport {
    #[serde(flatten)]
    skill: SkillSummary,
    agents: Vec<SkillAgentStatus>,
    /// Number of inactive/uninstalled agents omitted in compact default mode (`F25`).
    agents_omitted_count: usize,
    /// Unified deployments across global agents, agent instances, project
    /// directories, and linked workspaces (F7).
    deployments: Vec<cmd::SkillDeploymentDto>,
    baseline: Option<app_lib::core::baseline::BaselineSummary>,
    /// Files changed against the baseline (sm-69q.3); null when they could
    /// not be read.
    local_changes: Option<app_lib::core::baseline::LocalChanges>,
    /// Set while the skill is pinned (sm-69q.5).
    pin: Option<pinning::PinState>,
    /// Frontmatter slug-mismatch or duplicate-name warnings for this skill (B-11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    identity_warnings: Vec<SkillStatusIdentityWarning>,
    /// Live pointer drift observations (e.g. `foreign_replaced` link target / owner hint, A-5/F5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pointer_issues: Vec<inbox_cmd::PointerReconcileItemDto>,
    /// Canonical source pack metadata (`B-9`).
    pack_key: String,
    pack_label: String,
    pack_kind: String,
    /// True Dormant (`0` active deployments across all target kinds AND `!in_any_preset`, `F19`).
    dormant: bool,
    /// True when the skill belongs to at least one valid preset (direct or inherited).
    in_any_preset: bool,
    /// Portable skill curation note (`B-14`).
    curation_note: Option<String>,
    /// Latest stored evaluation summary (`F24`).
    evaluation_summary: Option<curation_cli::ListedEvaluationSummary>,
    /// Watched upstream summary (`F24`).
    watch: Option<curation_cli::ListedWatchSummary>,
    /// Non-waking read-only Hermes usage metrics (`F19`).
    hermes_usage: Option<app_lib::core::usage_signals::HermesUsageSummary>,
}

#[derive(Debug, Serialize)]
struct SkillTargetDeploymentReport {
    ok: bool,
    action: String,
    dry_run: bool,
    skill_count: usize,
    skills: Vec<String>,
    targets: Vec<String>,
    changed_count: usize,
    failed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_report: Option<SkillDeploymentReport>,
    target_results: Vec<BatchTargetDeployOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    identity_warnings: Vec<IdentityCollisionWarningDto>,
}

#[derive(Debug, Serialize)]
struct SkillTargetUndeployFailure {
    skill_id: String,
    target_id: String,
    message: String,
}

#[derive(Debug, Serialize)]
struct SkillTargetUndeployReport {
    ok: bool,
    action: String,
    dry_run: bool,
    skill_count: usize,
    skills: Vec<String>,
    targets: Vec<String>,
    changed_count: usize,
    failed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_report: Option<SkillDeploymentReport>,
    undeployed: Vec<TargetUndeployOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    failed: Vec<SkillTargetUndeployFailure>,
}

#[derive(Debug, Serialize)]
struct SkillDeploymentReport {
    ok: bool,
    action: String,
    agents: Vec<String>,
    dry_run: bool,
    skill_count: usize,
    pair_count: usize,
    changed_pairs: usize,
    skills: Vec<String>,
    /// Paths left in place because they no longer match the deployment we
    /// recorded — someone else's content now lives there (#363).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    preserved: Vec<String>,
    /// Deployed pairs this deploy rewrites for their mode alone, the same rule
    /// the conversion at app start applies (#653, #654). Counted in
    /// `changed_pairs`; listed so a dry run names them before anything changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conversions: Vec<DeploymentConversion>,
}

#[derive(Debug, Serialize)]
struct DeploymentConversion {
    skill: String,
    agent: String,
    target_path: String,
    recorded_mode: String,
    reason: scenario_service::OffModeReason,
}

struct DeploymentVerification {
    succeeded: std::collections::HashSet<(String, String)>,
    failures: Vec<String>,
    preserved: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SkillDetail {
    #[serde(flatten)]
    summary: SkillSummary,
    /// Unified deployments across global agents, agent instances, project
    /// directories, and linked workspaces (F7).
    deployments: Vec<cmd::SkillDeploymentDto>,
    skill_file: String,
    files: Vec<String>,
    markdown: String,
    baseline: Option<app_lib::core::baseline::BaselineSummary>,
    /// Frontmatter slug-mismatch or duplicate-name warnings for this skill (B-11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    identity_warnings: Vec<SkillStatusIdentityWarning>,
    /// Live pointer drift observations (e.g. `foreign_replaced` link target / owner hint, A-5/F5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pointer_issues: Vec<inbox_cmd::PointerReconcileItemDto>,
}

#[derive(Debug, Serialize)]
struct PresetInfo {
    id: String,
    name: String,
    description: Option<String>,
    icon: Option<String>,
    sort_order: i32,
    skill_count: usize,
    direct_skill_count: usize,
    effective_skill_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    included_preset_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    included_by_preset_ids: Vec<String>,
    bound_target_count: usize,
    active: bool,
}

#[derive(Debug, Serialize)]
struct PresetAgentStatus {
    key: String,
    display_name: String,
    deployed: usize,
    total: usize,
    status: String,
}

#[derive(Debug, Serialize)]
struct PresetStatusReport {
    preset: PresetInfo,
    agents: Vec<PresetAgentStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    targets: Vec<preset_bindings_cli::PresetTargetStatusItem>,
}

#[derive(Debug, Serialize)]
struct PresetDeploymentReport {
    ok: bool,
    action: String,
    preset_id: String,
    preset_name: String,
    agents: Vec<String>,
    dry_run: bool,
    skill_count: usize,
    pair_count: usize,
    changed_pairs: usize,
    /// See [`SkillDeploymentReport::preserved`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    preserved: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PresetDeleteReport {
    ok: bool,
    preset_id: String,
    preset_name: String,
    dry_run: bool,
    deleted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parent_presets: Vec<app_lib::core::preset_composition::PresetSummaryRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bound_targets: Vec<app_lib::core::preset_composition::BoundTargetSummaryRef>,
}

#[derive(Debug, Serialize)]
struct InstallReport {
    ok: bool,
    skill_id: String,
    name: String,
    central_path: String,
    source_type: String,
    synced: bool,
    preset_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct UpdateReport {
    skill_id: String,
    name: String,
    source_type: String,
    outcome: UpdateOutcome,
    refreshed: bool,
    /// For `source_unreachable`, what the repository answered (sm-2eo.4).
    error: Option<String>,
    /// `--all` passes over an unrefreshable source such as a website snapshot,
    /// and over a skill in a source state (sm-2eo.4).
    skipped: bool,
    /// The skill's `update_status` once the attempt is over, so a pinned
    /// skill whose source is gone shows both (sm-2eo.4).
    update_status: String,
    /// For a skill whose source is gone, the watched upstreams it could be
    /// pointed at with `skills set-source` (sm-2eo.4).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    suggested_sources: Vec<app_lib::core::source_state::SourceSuggestion>,
    /// Present when the update was held back because it would have removed
    /// these paths (#256). Nothing changed, and the CLI offers no way to
    /// accept: approving means seeing the list, which needs a person, so it
    /// only exists in the app. A bare `refreshed: false` would read as
    /// "already up to date".
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    held_back_removals: Vec<String>,
    /// Skipped by `--all` because the skill is pinned (sm-69q.5).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pinned: bool,
    #[serde(flatten)]
    overwrites: HeldOverwrites,
}

/// Locally changed files an update was held back over (sm-69q.4). Like
/// `held_back_removals`, nothing changed and the CLI offers no way to accept.
#[derive(Debug, Default, Serialize)]
struct HeldOverwrites {
    /// `library: <path>` for each file whose local edit would be replaced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    held_back_overwrites: Vec<String>,
    /// local_changes, or baseline_not_backfilled / baseline_unrecoverable /
    /// baseline_suspect when the baseline could not tell which files changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    held_back_reason: Option<app_lib::core::baseline::OverwriteReason>,
    /// Files merged automatically with local changes (sm-69q.6).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    merged: Vec<String>,
    /// Files a merge could not settle. Non-empty means the update was held
    /// and nothing changed: see `skills merge status`, choose with
    /// `skills merge resolve`, finish with `skills merge apply`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    merge_conflicts: Vec<app_lib::core::skill_update_merge::MergeConflict>,
}

impl HeldOverwrites {
    fn of(result: &cmd::UpdateSkillResult) -> Self {
        Self {
            held_back_overwrites: result
                .pending_overwrites
                .iter()
                .map(|o| format!("{}: {}", o.location, o.path))
                .collect(),
            held_back_reason: result.overwrite_reason,
            merged: result.merge.iter().flat_map(|m| m.merged.clone()).collect(),
            merge_conflicts: result.merge.iter().flat_map(|m| m.conflicts.clone()).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
struct CheckReport {
    skill_id: String,
    name: String,
    source_type: String,
    update_status: String,
    last_check_error: Option<String>,
    skipped: bool,
    /// The skill is pinned: an available update will not be applied (sm-69q.5).
    pinned: bool,
    #[serde(flatten)]
    watched: WatchedCheck,
}

/// Watched upstreams in `skills check` output (sm-69q.7).
#[derive(Debug, Default, Serialize)]
struct WatchedCheck {
    watched_moved: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    watched: Vec<watched_upstreams::WatchedUpstream>,
}

#[derive(Debug, Serialize)]
struct RemoveReport {
    ok: bool,
    deleted: usize,
    failed: Vec<String>,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct DeprecatedEnableReport {
    skill_id: String,
    name: String,
    enabled: bool,
    changed: bool,
    deprecated: bool,
    message: String,
}

#[derive(Debug, Serialize)]
struct SyncReport {
    ok: bool,
    preset_id: String,
    preset_name: String,
    tool: Option<String>,
    dry_run: bool,
    targets: Vec<scenario_service::SyncPreviewTarget>,
}

#[derive(Debug, Serialize)]
struct PresetDeactivateReport {
    ok: bool,
    preset_id: String,
    preset_name: String,
    removed_target_count: usize,
    active_preset_id: Option<String>,
    active_preset_name: Option<String>,
}

#[derive(Debug, Serialize)]
struct SearchHit {
    install_ref: String,
    name: String,
    source: String,
    skill_id: String,
    installs: u64,
    skills_sh_url: String,
}

#[derive(Debug, Serialize)]
struct AdoptCandidate {
    path: String,
    name: String,
    reason: String,
}

#[derive(Debug, Serialize)]
struct AdoptReport {
    ok: bool,
    dry_run: bool,
    adopted: Vec<InstallReport>,
    candidates: Vec<AdoptCandidate>,
    skipped: Vec<AdoptCandidate>,
}

#[derive(Debug, Serialize)]
struct TagReport {
    skill_id: String,
    name: String,
    tags: Vec<String>,
}

#[derive(Debug, Serialize)]
struct GlobalTagReport {
    ok: bool,
    tag: String,
    renamed_to: Option<String>,
    affected_skills: usize,
    dry_run: bool,
    deleted: bool,
}

#[derive(Debug, Serialize)]
struct PresetMembershipReport {
    preset_id: String,
    preset_name: String,
    added: Vec<String>,
    removed: Vec<String>,
    missing: Vec<String>,
}

enum InstallKind {
    Local,
    Git,
    Skillssh { source: String, skill_id: String },
    WellKnown,
}

enum SyncTarget {
    None,
    Active,
    Specific(String),
}

fn main() {
    let json = std::env::args()
        .skip(1)
        .take_while(|a| a != "--")
        .any(|a| a == "--json" || a.starts_with("--json="));

    finish_cli(Cli::try_parse(), json, run);
}

fn finish_cli(
    parsed: Result<Cli, clap::Error>,
    json: bool,
    execute: impl FnOnce(Cli) -> anyhow::Result<()>,
) {
    let cli = match parsed {
        Ok(c) => c,
        Err(e) => {
            if !e.use_stderr() {
                e.exit();
            }
            if json {
                let message = e.to_string();
                let envelope = serde_json::json!({
                    "ok": false,
                    "code": "INVALID_ARGUMENT",
                    "message": message,
                    "error": message,
                });
                eprintln!("{}", serde_json::to_string(&envelope).unwrap());
                std::process::exit(2);
            }
            e.exit();
        }
    };

    if let Err(err) = execute(cli) {
        if json {
            eprintln!("{}", serde_json::to_string(&error_envelope(&err)).unwrap());
        } else {
            eprintln!("error: {err:#}");
        }
        std::process::exit(if err.is::<UpdatesNeedOwner>() { 3 } else { health_cli::exit_code_for(&err) });
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    reject_skills_root_for_projects(&cli)?;

    if let Commands::Repo(RepoArgs {
        command: command @ (RepoCommand::SetPath { .. } | RepoCommand::ResetPath),
    }) = &cli.command
    {
        // `--skills-root` points this run at an external checkout; recording
        // that as the app library's move source would move the wrong thing.
        if cli.skills_root.is_some() {
            anyhow::bail!("repo set-path / reset-path cannot be combined with --skills-root");
        }
        let path = match command {
            RepoCommand::SetPath { path } => Some(path.clone()),
            _ => None,
        };
        central_repo::set_base_dir_override(path)?;
        let store = app_state::initialize_cli_store_moving_repo()?;
        print_json(&repo_status(&store), cli.json);
        return Ok(());
    }

    let store = if uses_read_only_cli_store(&cli.command) {
        app_state::initialize_cli_store_dry_run(cli.skills_root.as_deref())?
    } else {
        match &cli.skills_root {
            Some(root) => app_state::initialize_external_cli_store(root)?,
            None => app_state::initialize_cli_store()?,
        }
    };

    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| match cli.command {
        Commands::Repo(args) => run_repo(args, &store, cli.json),
        Commands::Tools(args) => run_tools(args, &store, cli.json),
        Commands::Skills(args) => run_skills(args, &store, cli.json),
        Commands::Presets(args) => run_presets(args, &store, cli.json),
        Commands::Git(args) => run_git(args, &store, cli.skills_root.is_some(), cli.json),
        Commands::Projects(args) => run_projects(args, &store, cli.json),
        Commands::Targets(args) => run_targets(args, &store, cli.json),
        Commands::Inbox(args) => run_inbox(args, &store, cli.json),
        Commands::Sync(args) => run_sync_targets(args, &store, cli.json),
        Commands::Packs(args) => curation_cli::run_packs(args, &store, cli.json),
        Commands::Notes(args) => curation_cli::run_notes(args, &store, cli.json),
        Commands::Health(args) => run_health(args, &store, cli.json),
    })
}

fn uses_read_only_cli_store(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Targets(TargetsArgs {
            command: targets_cli::TargetsCommand::Scan { dry_run: true, .. }
                | targets_cli::TargetsCommand::AddInstance { dry_run: true, .. }
                | targets_cli::TargetsCommand::AutoLink { dry_run: true, .. }
                | targets_cli::TargetsCommand::LinkIdentical { dry_run: true, .. }
                | targets_cli::TargetsCommand::ConvertToSymlink { dry_run: true, .. }
                | targets_cli::TargetsCommand::ForgetDeployment { dry_run: true, .. }
                | targets_cli::TargetsCommand::EffectiveLoad(_)
                | targets_cli::TargetsCommand::Discover { dry_run: true, .. }
                | targets_cli::TargetsCommand::Reconcile { dry_run: true, .. }
                | targets_cli::TargetsCommand::CleanBroken { dry_run: true, .. }
        }) | Commands::Skills(SkillsArgs {
            command: SkillsCommand::List { .. }
                | SkillsCommand::Identity(_)
                | SkillsCommand::Status { .. }
                | SkillsCommand::Show { .. }
                | SkillsCommand::Deploy { dry_run: true, .. }
                | SkillsCommand::Undeploy { dry_run: true, .. }
                | SkillsCommand::Watch(WatchArgs {
                    command: WatchCommand::List { check: false, .. }
                })
                | SkillsCommand::Tag(TagArgs {
                    command: TagCommand::List { .. }
                        | TagCommand::Delete { dry_run: true, .. }
                        | TagCommand::MigrateFacets { dry_run: true, .. }
                })
        }) | Commands::Packs(curation_cli::PacksArgs {
            command: curation_cli::PacksCommand::List { .. }
                | curation_cli::PacksCommand::Show { .. }
                | curation_cli::PacksCommand::Deploy { dry_run: true, .. }
                | curation_cli::PacksCommand::RemoveDormant { dry_run: true, .. }
        }) | Commands::Notes(curation_cli::NotesArgs {
            command: curation_cli::NotesCommand::List { .. }
                | curation_cli::NotesCommand::Get { .. }
                | curation_cli::NotesCommand::Set { dry_run: true, .. }
                | curation_cli::NotesCommand::Clear { dry_run: true, .. }
                | curation_cli::NotesCommand::PrunePacks { dry_run: true, .. }
        }) | Commands::Health(HealthArgs { check: false })
            | Commands::Inbox(InboxArgs {
                command: inbox_cli::InboxCommand::Adopt { dry_run: true, .. }
                    | inbox_cli::InboxCommand::Ignore { dry_run: true, .. }
            })
            | Commands::Sync(SyncTargetsArgs {
                command: sync_targets_cli::SyncTargetsCommand::Pull { dry_run: true, .. }
                    | sync_targets_cli::SyncTargetsCommand::Push { dry_run: true, .. }
                    | sync_targets_cli::SyncTargetsCommand::Merge { dry_run: true, .. }
            })
            | Commands::Presets(PresetArgs {
                command: PresetCommand::List
                    | PresetCommand::Current
                    | PresetCommand::Show { .. }
                    | PresetCommand::Tree { .. }
                    | PresetCommand::Status { .. }
                    | PresetCommand::Preview { .. }
                    | PresetCommand::Drift { .. }
                    | PresetCommand::SuggestBindings { apply: false, .. }
                    | PresetCommand::SuggestBindings { dry_run: true, .. }
                    | PresetCommand::Delete { dry_run: true, .. }
                    | PresetCommand::Include { dry_run: true, .. }
                    | PresetCommand::Uninclude { dry_run: true, .. }
                    | PresetCommand::ExtractCore { dry_run: true, .. }
                    | PresetCommand::Bind { dry_run: true, .. }
                    | PresetCommand::Unbind { dry_run: true, .. }
                    | PresetCommand::Exclude { dry_run: true, .. }
                    | PresetCommand::Unexclude { dry_run: true, .. }
                    | PresetCommand::Sync { dry_run: true, .. }
                    | PresetCommand::Deploy { dry_run: true, .. }
                    | PresetCommand::Undeploy { dry_run: true, .. }
            })
    )
}

/// `health` (sm-2eo.7): the report is printed before the exit code says
/// whether anything needs the owner.
fn run_health(args: HealthArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    let rendered = health_cli::run(store, args.check, json)?;
    println!("{}", rendered.output);
    rendered.finish()
}

// ── repo ──────────────────────────────────────────────────────────────────

fn run_repo(args: RepoArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        RepoCommand::Status => print_json(&repo_status(store), json),
        RepoCommand::SetPath { .. } | RepoCommand::ResetPath => {
            unreachable!("handled in run() before the store is opened")
        }
    }
    Ok(())
}

fn repo_status(store: &SkillStore) -> RepoStatus {
    RepoStatus {
        base_dir: central_repo::base_dir().to_string_lossy().to_string(),
        skills_dir: central_repo::skills_dir().to_string_lossy().to_string(),
        db_path: central_repo::db_path().to_string_lossy().to_string(),
        metadata_dir: sync_metadata::metadata_dir().to_string_lossy().to_string(),
        skill_count: store.get_all_skills().unwrap_or_default().len(),
        preset_count: store.get_all_scenarios().unwrap_or_default().len(),
        active_preset_id: current_preset(store).ok().flatten().map(|preset| preset.id),
        pending_base_dir: central_repo::pending_base_dir()
            .map(|path| path.to_string_lossy().to_string()),
    }
}

// ── tools ─────────────────────────────────────────────────────────────────

fn run_tools(args: ToolsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        ToolsCommand::List => print_json(&tool_service::list_tool_info(store), json),
        ToolsCommand::Enable { agents } => {
            print_json(&run_set_agents_enabled(store, &agents, true)?, json)
        }
        ToolsCommand::Disable { agents } => {
            print_json(&run_set_agents_enabled(store, &agents, false)?, json)
        }
        ToolsCommand::AddCustom {
            key,
            path,
            name,
            project_path,
        } => {
            tool_cmd::add_custom_tool_internal(
                store,
                &key,
                name.as_deref().unwrap_or(&key),
                &path,
                project_path.as_deref(),
                None,
            )
            .map_err(map_app_err)?;
            store.log_audit(AuditDraft::new("add_custom_agent").tool(key.clone()).ok());
            let info = tool_service::list_tool_info(store)
                .into_iter()
                .find(|info| info.key == key.trim())
                .ok_or_else(|| anyhow!("agent {key} was not saved"))?;
            print_json(&info, json)
        }
    }
    Ok(())
}

fn run_set_agents_enabled(
    store: &SkillStore,
    agents: &[String],
    enabled: bool,
) -> anyhow::Result<Vec<AgentMutationReport>> {
    if agents.is_empty() {
        bail!("no agent key provided");
    }
    let infos = tool_service::list_tool_info(store);
    let mut resolved = Vec::new();
    for key in agents {
        let info = infos
            .iter()
            .find(|info| info.key == *key)
            .ok_or_else(|| anyhow!("unknown agent: {key}"))?;
        if !resolved
            .iter()
            .any(|existing: &String| existing == &info.key)
        {
            resolved.push(info.key.clone());
        }
    }

    let mut reports = Vec::new();
    for key in resolved {
        let before = infos.iter().find(|info| info.key == key).unwrap().enabled;
        tool_cmd::set_tool_enabled_internal(store, &key, enabled).map_err(map_app_err)?;
        store.log_audit(
            AuditDraft::new(if enabled {
                "enable_agent"
            } else {
                "disable_agent"
            })
            .tool(key.clone())
            .ok(),
        );
        reports.push(AgentMutationReport {
            agent: key,
            enabled,
            changed: before != enabled,
        });
    }
    Ok(reports)
}

// ── skills ────────────────────────────────────────────────────────────────

fn run_skills(args: SkillsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        SkillsCommand::List {
            query,
            tags,
            preset,
            deployed_to,
            untagged,
            no_preset,
            source,
            modified,
            pinned,
            scope,
            uncheckpointed,
            dormant,
            pack,
            grade,
            watched,
            watched_moved,
            facet,
            sort,
        } => {
            let grade_filter = grade
                .as_deref()
                .map(curation_cli::validate_grade_filter)
                .transpose()?;
            let facet_filter = facet
                .as_deref()
                .map(curation_cli::validate_facet_filter)
                .transpose()?;
            let all_records = store.get_all_skills()?;
            let proj_report = project_cmd::load_authoritative_deployment_projections_read_only(
                store,
                &all_records,
            )
            .map_err(map_app_err)?;
            let pack_filter = pack
                .as_deref()
                .map(|raw| curation_cli::resolve_pack_filter_key(&all_records, raw))
                .transpose()?;

            let summaries: Vec<SkillSummary> = list_skills_filtered_with_scope_and_snapshot(
                store,
                &all_records,
                &proj_report.projections,
                query.as_deref(),
                &tags,
                preset.as_deref(),
                deployed_to.as_deref(),
                scope,
                untagged,
                no_preset,
                source.as_deref(),
            )?
            .into_iter()
            .filter(|skill| !pinned || pinning::holds_for(&skill.id, &skill.source_type))
            .collect();
            let listed = list_with_local_changes_from_records(
                store,
                summaries,
                &all_records,
                modified,
                uncheckpointed,
            )?;
            let enriched = enrich_filter_and_sort_listed_skills_with_projections(
                store,
                listed,
                &all_records,
                &proj_report.projections,
                dormant,
                pack_filter.as_deref(),
                grade_filter.as_deref(),
                watched,
                watched_moved,
                facet_filter.as_ref(),
                sort,
            )?;
            print_json(&enriched, json)
        }
        SkillsCommand::Show { reference } => print_json(&show_skill(store, &reference)?, json),
        SkillsCommand::Export {
            reference,
            dest,
            force,
        } => {
            let result = export_skill(store, &reference, &dest, force)?;
            print_json(
                &serde_json::json!({"ok": true, "destination": result}),
                json,
            );
        }
        SkillsCommand::Install {
            reference,
            local,
            git,
            skillssh,
            name,
            sync,
            sync_preset,
        } => {
            let kind = classify_ref(&reference, local, git, skillssh)?;
            let sync_target = if let Some(ref s) = sync_preset {
                SyncTarget::Specific(s.clone())
            } else if sync {
                SyncTarget::Active
            } else {
                SyncTarget::None
            };
            let report = run_install(store, &reference, name.as_deref(), kind, sync_target)?;
            print_json(&report, json);
        }
        SkillsCommand::Update { reference, all } => {
            let reports = run_update(store, reference.as_deref(), all)?;
            print_json(&reports, json);
            let count = reports.iter().filter(|r| r.outcome.needs_owner()).count();
            if count > 0 {
                bail!(UpdatesNeedOwner {
                    count,
                    total: reports.len(),
                });
            }
        }
        SkillsCommand::Check {
            reference,
            all,
            force,
        } => {
            let reports = run_check(store, reference.as_deref(), all, force)?;
            print_json(&reports, json);
        }
        SkillsCommand::Remove {
            references,
            yes,
            dry_run,
        } => {
            let report = run_remove(store, &references, yes, dry_run)?;
            print_json(&report, json);
        }
        SkillsCommand::Enable { references } => {
            let reports = run_deprecated_set_enabled(store, &references, true)?;
            print_json(&reports, json);
        }
        SkillsCommand::Disable { references } => {
            let reports = run_deprecated_set_enabled(store, &references, false)?;
            print_json(&reports, json);
        }
        SkillsCommand::Deploy {
            references,
            agents,
            targets,
            category,
            mode,
            force_overwrite_diverged,
            dry_run,
        } => {
            if targets.is_empty() {
                if category.is_some() || mode.is_some() || force_overwrite_diverged {
                    return Err(map_app_err(AppError::invalid_input(
                        "`--category`, `--mode`, and `--force-overwrite-diverged` require `--target`",
                    )));
                }
                let report = run_skill_deployment(store, &references, &agents, true, dry_run)?;
                print_json(&report, json);
            } else {
                let report = run_skill_target_deployment(
                    store,
                    &references,
                    &agents,
                    &targets,
                    TargetDeployOptions {
                        category_rel_dir: category,
                        mode_override: mode,
                        dry_run,
                        force_overwrite_diverged,
                    },
                )?;
                print_skill_target_deploy_report(&report, json);
                if report.failed_count > 0 {
                    bail!(
                        "target deploy failed for {} item(s); see report above for details",
                        report.failed_count
                    );
                }
            }
        }
        SkillsCommand::Undeploy {
            references,
            agents,
            targets,
            discard_unpushed_copy_edits,
            dry_run,
        } => {
            if targets.is_empty() {
                if discard_unpushed_copy_edits {
                    return Err(map_app_err(AppError::invalid_input(
                        "`--discard-unpushed-copy-edits` requires `--target`",
                    )));
                }
                let report = run_skill_deployment(store, &references, &agents, false, dry_run)?;
                print_json(&report, json);
            } else {
                let report = run_skill_target_undeploy(
                    store,
                    &references,
                    &agents,
                    &targets,
                    TargetUndeployOptions {
                        dry_run,
                        allow_discard_unpushed_copy_edits: discard_unpushed_copy_edits,
                    },
                )?;
                print_skill_target_undeploy_report(&report, json);
                if report.failed_count > 0 {
                    bail!(
                        "target undeploy failed for {} item(s); see report above for details",
                        report.failed_count
                    );
                }
            }
        }
        SkillsCommand::Identity(args) => {
            identity_cli::run_skills_identity(args, store, json)?;
        }
        SkillsCommand::Status {
            reference,
            all_agents,
        } => {
            print_json(&skill_status_with_options(store, &reference, all_agents)?, json);
        }
        SkillsCommand::Sync {
            preset,
            tool,
            dry_run,
        } => {
            let report = run_sync(store, preset.as_deref(), tool.as_deref(), dry_run)?;
            print_json(&report, json);
        }
        SkillsCommand::Search { query, limit } => {
            let hits = run_search(store, &query, limit)?;
            print_json(&hits, json);
        }
        SkillsCommand::Watch(args) => run_watch(args, store, json)?,
        SkillsCommand::Pin { reference, note } => {
            let skill = resolve_skill(store, &reference)?;
            let pin = pin_cmd::pin_skill_internal(store, &skill.id, note.as_deref()).map_err(map_app_err)?;
            print_json(&PinReport::new(&skill, pin), json);
        }
        SkillsCommand::Unpin { reference } => {
            let skill = resolve_skill(store, &reference)?;
            let pin = pin_cmd::unpin_skill_internal(store, &skill.id).map_err(map_app_err)?;
            print_json(&PinReport::new(&skill, pin), json);
        }
        SkillsCommand::Diff {
            reference,
            local,
            upstream,
            commits,
        } => run_diff(store, &reference, local, upstream, commits, json)?,
        SkillsCommand::Changes(args) => run_changes(store, args, json)?,
        SkillsCommand::Merge(args) => run_merge(store, args, json)?,
        SkillsCommand::Fork {
            reference,
            new_name,
        } => {
            let skill = resolve_skill(store, &reference)?;
            let result =
                watched_upstreams::fork_skill(store, &skill.id, &new_name).map_err(map_app_err)?;
            print_json(&result, json);
        }
        SkillsCommand::SetSource {
            reference,
            git_url,
            subpath,
            branch,
            force,
            local,
            dry_run,
        } => {
            let skill = resolve_skill(store, &reference)?;
            if local {
                let report = cmd::keep_skill_as_local_internal(store, &skill.id, dry_run)
                    .map_err(map_app_err)?;
                print_json(&report, json);
                return Ok(());
            }
            let Some(git_url) = git_url else {
                bail!("pass --git-url, or --local to keep the skill as a local skill");
            };
            let report = cmd::set_git_source_internal(
                store,
                &skill.id,
                &git_url,
                subpath.as_deref(),
                branch.as_deref(),
                store.proxy_url().as_deref(),
                force,
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&report, json);
        }
        SkillsCommand::Adopt {
            paths,
            git_url,
            git_subpath,
            dry_run,
        } => {
            let report = run_adopt(
                store,
                &paths,
                git_url.as_deref(),
                git_subpath.as_deref(),
                dry_run,
            )?;
            print_json(&report, json);
        }
        SkillsCommand::Tag(args) => run_tag(args, store, json)?,
        SkillsCommand::Baseline(BaselineArgs {
            command: BaselineCommand::Rebuild { reference, all, force },
        }) => {
            if force && !all {
                bail!("--force only applies with --all");
            }
            let ids = match reference {
                Some(reference) => vec![resolve_skill(store, &reference)?.id],
                None => Vec::new(),
            };
            let proxy = store.proxy_url();
            let report = app_lib::core::baseline::rebuild(store, &ids, all, force, proxy.as_deref())?;
            print_json(&report, json);
        }
        SkillsCommand::Checkpoint(args) => run_checkpoint(store, args, json)?,
        SkillsCommand::Revert(args) => run_revert(store, args, json)?,
        SkillsCommand::Evaluate {
            reference,
            agent,
            evaluator,
            model,
            incoming,
        } => {
            let skill = resolve_skill(store, &reference)?;
            let opts = evaluation::EvaluateOptions {
                agent,
                evaluator,
                model,
                ..Default::default()
            };
            if incoming {
                // sm-69q.10
                let run = app_lib::core::evaluation_incoming::evaluate_incoming(
                    store,
                    &skill.id,
                    &opts,
                    &Arc::new(AtomicBool::new(false)),
                    &mut print_run_event,
                )
                .map_err(map_app_err)?;
                print_json(&run, json);
                return Ok(());
            }
            let record = evaluation::evaluate_skill(
                store,
                &skill.id,
                &opts,
                &Arc::new(AtomicBool::new(false)),
                &mut print_run_event,
            )
            .map_err(map_app_err)?;
            print_json(&record, json);
        }
        SkillsCommand::Evaluations { reference } => {
            let skill = resolve_skill(store, &reference)?;
            print_json(&store.list_evaluations(&skill.id)?, json);
        }
        SkillsCommand::Orphans(args) => run_orphans(args, store, json)?,
    }
    Ok(())
}

/// Evaluation progress, on stderr so `--json` stdout stays one JSON value.
/// The outcome itself is reported by the caller, not here.
fn print_run_event(event: agent_runner::RunEvent) {
    use agent_runner::RunEvent;
    match event {
        RunEvent::Started { command } => eprintln!("evaluate: starting {command}"),
        RunEvent::Progress { text } => eprintln!("evaluate: {text}"),
        RunEvent::Finished { usage, .. } => match usage.total_cost_usd {
            Some(cost) => eprintln!("evaluate: agent finished (cost ${cost:.2})"),
            None => eprintln!("evaluate: agent finished"),
        },
        RunEvent::Failed { .. } => {}
    }
}

// ── watched upstreams and fork (sm-69q.7) ────────────────────────────────

fn run_watch(args: WatchArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    let proxy_url = store.proxy_url();
    match args.command {
        WatchCommand::Add {
            reference,
            git_url,
            subpath,
            branch,
            revision,
            note,
        } => {
            let skill = resolve_skill(store, &reference)?;
            let input = watched_upstreams::NewWatch {
                git_url,
                subpath,
                branch,
                revision,
                note,
            };
            let added = watched_upstreams::add(store, &skill.id, input, proxy_url.as_deref())
                .map_err(map_app_err)?;
            print_json(&added, json);
        }
        WatchCommand::List {
            reference,
            all,
            moved,
            check,
        } => {
            if let Some(reference) = reference.filter(|_| !all) {
                let skill = resolve_skill(store, &reference)?;
                let mut list = if check {
                    watched_upstreams::check(&skill.id, proxy_url.as_deref())
                } else {
                    watched_upstreams::list(&skill.id)
                }
                .map_err(map_app_err)?;
                if moved {
                    list.retain(|w| w.moved);
                }
                print_json(&list, json);
            } else {
                let rows = curation_cli::collect_library_watched_skills(
                    store,
                    moved,
                    check,
                    proxy_url.as_deref(),
                )?;
                print_json(&rows, json);
            }
        }
        WatchCommand::Remove { reference, id } => {
            let skill = resolve_skill(store, &reference)?;
            let removed =
                watched_upstreams::remove(store, &skill.id, &id).map_err(map_app_err)?;
            print_json(&serde_json::json!({"ok": true, "removed": removed}), json);
        }
        WatchCommand::Seen { reference, id } => {
            let skill = resolve_skill(store, &reference)?;
            let seen = watched_upstreams::mark_seen(store, &skill.id, &id, proxy_url.as_deref())
                .map_err(map_app_err)?;
            print_json(&seen, json);
        }
    }
    Ok(())
}

/// One skill's watched upstreams for `skills check`. A skill without any
/// reports `watched_moved: false` and no list; a store read failure is
/// reported the same way rather than failing the whole check.
fn watched_check(skill_id: &str, proxy_url: Option<&str>) -> WatchedCheck {
    match watched_upstreams::check(skill_id, proxy_url) {
        Ok(watched) => WatchedCheck {
            watched_moved: watched_upstreams::any_moved(&watched),
            watched,
        },
        Err(err) => {
            eprintln!("check: watched upstreams of {skill_id}: {err}");
            WatchedCheck::default()
        }
    }
}

fn list_skills_from_records(
    store: &SkillStore,
    skills: &[app_lib::core::skill_store::SkillRecord],
) -> anyhow::Result<Vec<SkillSummary>> {
    let tags_map = store.get_tags_map()?;
    let targets = store.get_all_targets()?;
    let scenarios = store.get_all_scenarios()?;
    let scenario_lookup: std::collections::HashMap<String, String> =
        scenarios.into_iter().map(|s| (s.id, s.name)).collect();

    let mut items = Vec::with_capacity(skills.len());
    for skill in skills {
        let preset_ids = store.get_scenarios_for_skill(&skill.id)?;
        let preset_names = preset_ids
            .iter()
            .filter_map(|id| scenario_lookup.get(id).cloned())
            .collect();
        let mut deployed_to: Vec<String> = targets
            .iter()
            .filter(|target| target.skill_id == skill.id && target.status == "ok")
            .map(|target| target.tool.clone())
            .collect();
        deployed_to.sort();
        deployed_to.dedup();
        items.push(SkillSummary {
            id: skill.id.clone(),
            name: skill.name.clone(),
            description: skill.description.clone(),
            path: skill.central_path.clone(),
            enabled: skill.enabled,
            tags: tags_map.get(&skill.id).cloned().unwrap_or_default(),
            source_type: skill.source_type.clone(),
            source_ref: skill.source_ref.clone(),
            preset_ids,
            presets: preset_names,
            deployed_to,
        });
    }
    Ok(items)
}

#[cfg(test)]
fn list_skills(store: &SkillStore) -> anyhow::Result<Vec<SkillSummary>> {
    let skills = store.get_all_skills()?;
    list_skills_from_records(store, &skills)
}

enum DeployedToFilter {
    Adapter {
        adapter: tool_adapters::ToolAdapter,
        reads_shared_user_agents: bool,
        user_read_root_keys: std::collections::HashSet<String>,
        user_read_root_paths: Vec<PathBuf>,
    },
    TargetId(String),
    AgentKey(String),
    ProjectId(String),
}

fn build_adapter_deployed_filter(
    store: &SkillStore,
    adapter: tool_adapters::ToolAdapter,
) -> anyhow::Result<DeployedToFilter> {
    use app_lib::core::agent_surfaces::{
        list_agent_surfaces, resolve_surface_root_path, SurfaceRootKind,
    };
    use app_lib::core::skill_identity::{
        is_offline_or_stopped_wsl_path, same_physical_dir_root_non_waking,
    };
    use app_lib::core::target_registry::normalize_platform_dir_key;

    let shared_dir_path = resolve_surface_root_path(store, &SurfaceRootKind::SharedUserDir, None);
    let shared_dir_key = shared_dir_path
        .as_deref()
        .map(|p| normalize_platform_dir_key(&p.to_string_lossy()))
        .unwrap_or_default();

    let all_surfaces = list_agent_surfaces(store, true)?;
    let matching_all: Vec<_> = all_surfaces
        .iter()
        .filter(|s| s.primary_agent_key == adapter.key && s.instance_target_id.is_none())
        .collect();
    let matching_visible: Vec<_> = matching_all.iter().copied().filter(|s| !s.hidden).collect();

    let mut reads_shared_user_agents = false;
    let mut user_read_root_keys = std::collections::HashSet::new();
    let mut user_read_root_paths: Vec<PathBuf> = Vec::new();

    let register_user_root = |resolved: &str,
                              reads_shared: &mut bool,
                              keys: &mut std::collections::HashSet<String>,
                              paths: &mut Vec<PathBuf>| {
        if resolved.trim().is_empty() || is_offline_or_stopped_wsl_path(resolved).is_some() {
            return;
        }
        let key = normalize_platform_dir_key(resolved);
        let root_path = Path::new(resolved);
        if !key.is_empty() {
            if (!shared_dir_key.is_empty() && key == shared_dir_key)
                || shared_dir_path
                    .as_deref()
                    .is_some_and(|shared| same_physical_dir_root_non_waking(root_path, shared))
            {
                *reads_shared = true;
            }
            keys.insert(key);
        }
        paths.push(root_path.to_path_buf());
    };

    if !matching_visible.is_empty() {
        for surface in matching_visible {
            for read_root in &surface.read_roots {
                if matches!(read_root.root, SurfaceRootKind::ProjectRelative { .. }) {
                    continue;
                }
                if matches!(read_root.root, SurfaceRootKind::SharedUserDir) {
                    reads_shared_user_agents = true;
                }
                if let Some(resolved) = read_root.resolved_path.as_deref() {
                    register_user_root(
                        resolved,
                        &mut reads_shared_user_agents,
                        &mut user_read_root_keys,
                        &mut user_read_root_paths,
                    );
                }
            }
        }
    } else if matching_all.is_empty() {
        // Adapter was not projected into `agent_surfaces` (for example an
        // uninstalled built-in like `cline`/`warp` or a newly configured custom
        // tool with no enabled target row yet): inspect only its USER-scope
        // roots, never `project_relative_skills_dir`.
        let global_dir = resolve_surface_root_path(
            store,
            &SurfaceRootKind::GlobalAgentDir {
                agent_key: adapter.key.clone(),
                recursive: adapter.recursive_scan,
            },
            None,
        )
        .unwrap_or_else(|| adapter.skills_dir());
        let global_str = global_dir.to_string_lossy().to_string();
        register_user_root(
            &global_str,
            &mut reads_shared_user_agents,
            &mut user_read_root_keys,
            &mut user_read_root_paths,
        );
        if adapter
            .additional_scan_dirs
            .iter()
            .any(|dir| dir.replace('\\', "/").trim_matches('/') == ".agents/skills")
        {
            reads_shared_user_agents = true;
            if let Some(ref shared) = shared_dir_path {
                if !shared_dir_key.is_empty() {
                    user_read_root_keys.insert(shared_dir_key.clone());
                }
                user_read_root_paths.push(shared.clone());
            }
        }
    }

    Ok(DeployedToFilter::Adapter {
        adapter,
        reads_shared_user_agents,
        user_read_root_keys,
        user_read_root_paths,
    })
}

fn resolve_deployed_to_filter(
    store: &SkillStore,
    raw_agent: &str,
) -> anyhow::Result<DeployedToFilter> {
    if let Some(adapter) = tool_adapters::find_adapter_with_store(store, raw_agent) {
        return build_adapter_deployed_filter(store, adapter);
    }

    let trimmed = raw_agent.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("unknown agent: {raw_agent}"));
    }

    let targets = store.list_deployment_targets()?;

    // 1. Exact `deployment_targets.id` (`instance:hermes:profile:dev`, `global:hermes`, `project:...`).
    if let Some(exact) = targets.iter().find(|t| t.id == trimmed) {
        return Ok(DeployedToFilter::TargetId(exact.id.clone()));
    }

    // 2. Documented profile/instance alias (`hermes:profile:<name>` -> `instance:hermes:profile:<name>`
    //    or case-insensitive `<agent_key>:<instance_key>`).
    let instance_id = format!("instance:{trimmed}");
    if let Some(inst) = targets.iter().find(|t| t.id == instance_id) {
        return Ok(DeployedToFilter::TargetId(inst.id.clone()));
    }
    let agent_instance_matches: Vec<&app_lib::core::target_registry::DeploymentTargetRecord> =
        targets
            .iter()
            .filter(|t| {
                t.instance_key
                    .as_deref()
                    .is_some_and(|inst| format!("{}:{inst}", t.agent_key).eq_ignore_ascii_case(trimmed))
            })
            .collect();
    match agent_instance_matches.as_slice() {
        [one] => return Ok(DeployedToFilter::TargetId(one.id.clone())),
        [] => {}
        many => {
            bail!(
                "deployment target selector '{trimmed}' is ambiguous; use an exact target id. Candidates: {}",
                many.iter()
                    .map(|t| format!("{} ({})", t.id, t.display_name))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    // 3. Registered project by exact `id` or unambiguous case-insensitive `name` (`CODEX-W2-25`).
    let projects = store.get_all_projects()?;
    if let Some(proj) = projects.iter().find(|p| p.id == trimmed) {
        return Ok(DeployedToFilter::ProjectId(proj.id.clone()));
    }
    let project_name_matches: Vec<_> = projects
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(trimmed))
        .collect();
    match project_name_matches.as_slice() {
        [one] => return Ok(DeployedToFilter::ProjectId(one.id.clone())),
        [] => {}
        many => {
            bail!(
                "project selector '{trimmed}' is ambiguous; use an exact project id. Candidates: {}",
                many.iter()
                    .map(|p| format!("{} ({})", p.id, p.path))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    // 4. Registered target agent key (for targets whose agent isn't a built-in adapter).
    if targets
        .iter()
        .any(|target| target.agent_key.eq_ignore_ascii_case(trimmed))
    {
        return Ok(DeployedToFilter::AgentKey(trimmed.to_string()));
    }

    // 5. Fallback to shared unique target resolver (`profile:<name>`, display name, etc.).
    if let Ok(resolved) = targets_cli::resolve_target_ref_in_list(&targets, trimmed) {
        return Ok(DeployedToFilter::TargetId(resolved.id));
    }

    Err(anyhow!("unknown agent, target, or project: {raw_agent}"))
}

fn deployment_matches_filter(
    proj: &app_lib::core::target_registry::SkillDeploymentProjection,
    filter: &DeployedToFilter,
) -> bool {
    use app_lib::core::target_registry::TargetKind;
    if !proj.is_effectively_enabled() || proj.status != "ok" {
        return false;
    }
    match filter {
        DeployedToFilter::Adapter {
            adapter,
            reads_shared_user_agents,
            user_read_root_keys,
            user_read_root_paths,
        } => match proj.target_kind {
            TargetKind::GlobalAgent | TargetKind::AgentInstance | TargetKind::LinkedWorkspace => {
                proj.agent_key == adapter.key
            }
            TargetKind::SharedDir => {
                let target_dir = proj.target_skills_dir.trim();
                proj.agent_key == adapter.key
                    || (proj.target_id
                        == app_lib::core::target_registry::SHARED_USER_AGENTS_TARGET_ID
                        && *reads_shared_user_agents)
                    || (!target_dir.is_empty()
                        && (user_read_root_keys.contains(
                            &app_lib::core::target_registry::normalize_platform_dir_key(target_dir),
                        ) || (app_lib::core::skill_identity::is_offline_or_stopped_wsl_path(
                            target_dir,
                        )
                        .is_none()
                            && user_read_root_paths.iter().any(|root| {
                                app_lib::core::skill_identity::same_physical_dir_root_non_waking(
                                    root,
                                    Path::new(target_dir),
                                )
                            }))))
            }
            TargetKind::ProjectDir => {
                proj.agent_key == adapter.key
                    || proj
                        .instance_key
                        .as_deref()
                        .is_some_and(|rel_dir| adapter.reads_project_relative_dir(rel_dir))
            }
        },
        DeployedToFilter::TargetId(id) => proj.target_id == *id,
        DeployedToFilter::AgentKey(agent) => proj.agent_key.eq_ignore_ascii_case(agent),
        DeployedToFilter::ProjectId(project_id) => {
            proj.project_id.as_deref() == Some(project_id.as_str())
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn list_skills_filtered(
    store: &SkillStore,
    query: Option<&str>,
    tags: &[String],
    preset_ref: Option<&str>,
    deployed_to: Option<&str>,
    untagged: bool,
    no_preset: bool,
    source: Option<&str>,
) -> anyhow::Result<Vec<SkillSummary>> {
    list_skills_filtered_with_scope(
        store,
        query,
        tags,
        preset_ref,
        deployed_to,
        SkillScopeArg::All,
        untagged,
        no_preset,
        source,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn list_skills_filtered_with_scope(
    store: &SkillStore,
    query: Option<&str>,
    tags: &[String],
    preset_ref: Option<&str>,
    deployed_to: Option<&str>,
    scope: SkillScopeArg,
    untagged: bool,
    no_preset: bool,
    source: Option<&str>,
) -> anyhow::Result<Vec<SkillSummary>> {
    let all_records = store.get_all_skills()?;
    let projections = if deployed_to.is_some() || scope != SkillScopeArg::All {
        project_cmd::load_authoritative_deployment_projections_read_only(store, &all_records)
            .map_err(map_app_err)?
            .projections
    } else {
        Vec::new()
    };
    list_skills_filtered_with_scope_and_snapshot(
        store,
        &all_records,
        &projections,
        query,
        tags,
        preset_ref,
        deployed_to,
        scope,
        untagged,
        no_preset,
        source,
    )
}

#[allow(clippy::too_many_arguments)]
fn list_skills_filtered_with_scope_and_snapshot(
    store: &SkillStore,
    all_records: &[app_lib::core::skill_store::SkillRecord],
    projections: &[app_lib::core::target_registry::SkillDeploymentProjection],
    query: Option<&str>,
    tags: &[String],
    preset_ref: Option<&str>,
    deployed_to: Option<&str>,
    scope: SkillScopeArg,
    untagged: bool,
    no_preset: bool,
    source: Option<&str>,
) -> anyhow::Result<Vec<SkillSummary>> {
    use app_lib::core::target_registry::TargetKind;

    let preset_id = preset_ref
        .map(|reference| resolve_scenario(store, reference).map(|preset| preset.id))
        .transpose()?;
    let deployed_filter = deployed_to
        .map(|agent| resolve_deployed_to_filter(store, agent))
        .transpose()?;
    let unified_deployed_skill_ids: Option<std::collections::HashSet<String>> =
        deployed_filter.as_ref().map(|filter| {
            projections
                .iter()
                .filter(|proj| deployment_matches_filter(proj, filter))
                .map(|proj| proj.skill_id.clone())
                .collect()
        });
    let scoped_skill_ids: Option<std::collections::HashSet<String>> =
        if scope == SkillScopeArg::All {
            None
        } else {
            Some(
                projections
                    .iter()
                    .filter(|proj| proj.is_effectively_enabled() && proj.status == "ok")
                    .filter(|proj| match scope {
                        SkillScopeArg::All => true,
                        SkillScopeArg::Global => proj.target_kind == TargetKind::GlobalAgent,
                        SkillScopeArg::Instance => proj.target_kind == TargetKind::AgentInstance,
                        SkillScopeArg::Project => matches!(
                            proj.target_kind,
                            TargetKind::ProjectDir | TargetKind::LinkedWorkspace
                        ),
                    })
                    .map(|proj| proj.skill_id.clone())
                    .collect(),
            )
        };
    let query = query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let source = source
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let wanted_tags: Vec<String> = tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();

    Ok(list_skills_from_records(store, all_records)?
        .into_iter()
        .filter(|skill| {
            query.as_ref().map_or(true, |needle| {
                skill.name.to_lowercase().contains(needle)
                    || skill
                        .description
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(needle)
            })
        })
        .filter(|skill| wanted_tags.iter().all(|tag| skill.tags.contains(tag)))
        .filter(|skill| !untagged || skill.tags.is_empty())
        .filter(|skill| !no_preset || skill.preset_ids.is_empty())
        .filter(|skill| {
            preset_id
                .as_ref()
                .map_or(true, |id| skill.preset_ids.contains(id))
        })
        .filter(|skill| {
            unified_deployed_skill_ids
                .as_ref()
                .map_or(true, |ids| ids.contains(&skill.id))
        })
        .filter(|skill| {
            scoped_skill_ids
                .as_ref()
                .map_or(true, |ids| ids.contains(&skill.id))
        })
        .filter(|skill| {
            source.as_ref().map_or(true, |needle| {
                skill.source_type.to_lowercase().contains(needle)
                    || skill
                        .source_ref
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(needle)
            })
        })
        .collect())
}

fn collect_skill_identity_warnings(
    store: &SkillStore,
    skill_id: &str,
) -> Vec<SkillStatusIdentityWarning> {
    let Ok(audit) = target_deploy_cmd::audit_library_skill_identity_internal(store) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    for mismatch in audit
        .slug_name_mismatches
        .into_iter()
        .filter(|m| m.skill_id == skill_id)
    {
        warnings.push(SkillStatusIdentityWarning {
            kind: "slug_name_mismatch".to_string(),
            frontmatter_name: mismatch.frontmatter_name.clone(),
            folder_slug: mismatch.folder_slug.clone(),
            colliding_skill_ids: mismatch.collides_with_skill_ids.clone(),
            message: format!(
                "Folder slug '{}' differs from SKILL.md frontmatter name '{}'",
                mismatch.folder_slug, mismatch.frontmatter_name
            ),
        });
    }
    for group in audit.duplicate_frontmatter_groups {
        let Some(me) = group.members.iter().find(|m| m.skill_id == skill_id) else {
            continue;
        };
        let siblings: Vec<String> = group
            .members
            .iter()
            .filter(|m| m.skill_id != skill_id)
            .map(|m| m.skill_id.clone())
            .collect();
        let sibling_slugs: Vec<String> = group
            .members
            .iter()
            .filter(|m| m.skill_id != skill_id)
            .map(|m| m.folder_slug.clone())
            .collect();
        warnings.push(SkillStatusIdentityWarning {
            kind: "duplicate_frontmatter_name".to_string(),
            frontmatter_name: group.frontmatter_name.clone(),
            folder_slug: me.folder_slug.clone(),
            colliding_skill_ids: siblings,
            message: format!(
                "Frontmatter name '{}' collides with library sibling(s): {}",
                group.frontmatter_name,
                sibling_slugs.join(", ")
            ),
        });
    }
    warnings
}

fn collect_skill_pointer_issues(
    store: &SkillStore,
    skill_id: &str,
) -> Vec<inbox_cmd::PointerReconcileItemDto> {
    let Ok(report) = inbox_cmd::reconcile_global_deployment_pointers_internal(store, None, true)
    else {
        return Vec::new();
    };
    report
        .items
        .into_iter()
        .filter(|item| {
            item.skill_id == skill_id && (item.observed_status != "ok" || item.is_broken_link)
        })
        .collect()
}

fn build_skill_summary_read_only(
    store: &SkillStore,
    skill: &app_lib::core::skill_store::SkillRecord,
) -> anyhow::Result<SkillSummary> {
    let tags_map = store.get_tags_map()?;
    let targets = store.get_targets_for_skill(&skill.id)?;
    let scenarios = store.get_all_scenarios()?;
    let scenario_lookup: std::collections::HashMap<String, String> =
        scenarios.into_iter().map(|s| (s.id, s.name)).collect();
    let preset_ids = store.get_scenarios_for_skill(&skill.id)?;
    let preset_names = preset_ids
        .iter()
        .filter_map(|id| scenario_lookup.get(id).cloned())
        .collect();
    let mut deployed_to: Vec<String> = targets
        .into_iter()
        .filter(|target| target.status == "ok")
        .map(|target| target.tool)
        .collect();
    deployed_to.sort();
    deployed_to.dedup();
    Ok(SkillSummary {
        id: skill.id.clone(),
        name: skill.name.clone(),
        description: skill.description.clone(),
        path: skill.central_path.clone(),
        enabled: skill.enabled,
        tags: tags_map.get(&skill.id).cloned().unwrap_or_default(),
        source_type: skill.source_type.clone(),
        source_ref: skill.source_ref.clone(),
        preset_ids,
        presets: preset_names,
        deployed_to,
    })
}

/// Strictly non-mutating deployment projection view for passive `skills show`
/// and `skills status`, backed by the single authoritative read-only projection
/// builder (`CODEX-W8-W2-12`, `CODEX-W10-W2-4`, `CODEX-W10-W2-5`).
fn list_skill_deployments_read_only(
    store: &SkillStore,
    skill: &app_lib::core::skill_store::SkillRecord,
) -> anyhow::Result<Vec<cmd::SkillDeploymentDto>> {
    let reconciled = store
        .get_setting("projects_v10_reconciled")
        .ok()
        .flatten()
        .as_deref()
        == Some("1");
    if reconciled {
        return Ok(store
            .list_skill_deployment_projections_for_skill(&skill.id)?
            .into_iter()
            .map(cmd::SkillDeploymentDto::from)
            .collect());
    }
    let all_skills = store.get_all_skills()?;
    let report =
        project_cmd::load_authoritative_deployment_projections_read_only(store, &all_skills)
            .map_err(map_app_err)?;
    Ok(report
        .projections
        .into_iter()
        .filter(|proj| proj.skill_id == skill.id)
        .map(cmd::SkillDeploymentDto::from)
        .collect())
}

fn show_skill(store: &SkillStore, reference: &str) -> anyhow::Result<SkillDetail> {
    let skill = resolve_skill(store, reference)?;
    let summary = build_skill_summary_read_only(store, &skill)?;

    let skill_dir = PathBuf::from(&skill.central_path);
    let skill_file = [skill_dir.join("SKILL.md"), skill_dir.join("skill.md")]
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| anyhow!("no SKILL.md found for {}", skill.name))?;
    let markdown = std::fs::read_to_string(&skill_file)?;

    let deployments = list_skill_deployments_read_only(store, &skill)?;
    let identity_warnings = collect_skill_identity_warnings(store, &skill.id);
    let pointer_issues = collect_skill_pointer_issues(store, &skill.id);

    Ok(SkillDetail {
        summary,
        deployments,
        skill_file: skill_file.to_string_lossy().to_string(),
        files: collect_files(&skill_dir)?,
        markdown,
        // Upstream baselines belong to git/skillssh skills; checkpoint baselines
        // belong to local/import skills. A leftover upstream baseline on a local
        // skill (sm-2eo.4) is ignored.
        baseline: app_lib::core::baseline::summary_for_skill(&skill),
        identity_warnings,
        pointer_issues,
    })
}

#[cfg(test)]
fn skill_status(store: &SkillStore, reference: &str) -> anyhow::Result<SkillStatusReport> {
    skill_status_with_options(store, reference, false)
}

fn skill_status_with_options(
    store: &SkillStore,
    reference: &str,
    all_agents: bool,
) -> anyhow::Result<SkillStatusReport> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        skill_status_with_options_in_pass(store, reference, all_agents)
    })
}

fn skill_status_with_options_in_pass(
    store: &SkillStore,
    reference: &str,
    all_agents: bool,
) -> anyhow::Result<SkillStatusReport> {
    let skill = resolve_skill(store, reference)?;
    let summary = build_skill_summary_read_only(store, &skill)?;
    let targets = store.get_targets_for_skill(&skill.id)?;
    let mut agents: Vec<SkillAgentStatus> = tool_service::list_tool_info(store)
        .into_iter()
        .map(|agent| {
            let target = targets.iter().find(|target| target.tool == agent.key);
            SkillAgentStatus {
                key: agent.key,
                display_name: agent.display_name,
                installed: agent.installed,
                globally_enabled: agent.enabled,
                deployed: target.is_some_and(|target| target.status == "ok"),
                target_path: target.map(|target| target.target_path.clone()),
            }
        })
        .collect();
    let mut unregistered_targets: Vec<_> = targets
        .iter()
        .filter(|target| !agents.iter().any(|agent| agent.key == target.tool))
        .collect();
    unregistered_targets.sort_by(|left, right| left.tool.cmp(&right.tool));
    for target in unregistered_targets {
        agents.push(SkillAgentStatus {
            key: target.tool.clone(),
            display_name: target.tool.clone(),
            installed: false,
            globally_enabled: false,
            deployed: target.status == "ok",
            target_path: Some(target.target_path.clone()),
        });
    }
    let agents_omitted_count = if all_agents {
        0
    } else {
        let total = agents.len();
        agents.retain(|a| a.deployed || (a.installed && a.globally_enabled));
        total.saturating_sub(agents.len())
    };
    let deployments = list_skill_deployments_read_only(store, &skill)?;
    let identity_warnings = collect_skill_identity_warnings(store, &skill.id);
    let pointer_issues = collect_skill_pointer_issues(store, &skill.id);

    let pack = app_lib::core::packs::derive_skill_pack(&skill);
    let is_deployed = deployments
        .iter()
        .any(|d| d.effectively_enabled && d.status == "ok");
    let in_any_preset = app_lib::core::packs::compute_skills_in_any_preset(store)?
        .contains(&skill.id);
    let dormant = app_lib::core::packs::is_skill_truly_dormant(is_deployed, in_any_preset);
    let curation_note = match app_lib::core::curation_notes::get_curation_note(
        app_lib::core::curation_notes::CurationNoteScope::Skill,
        &skill.id,
    ) {
        Ok(Some(rec)) => Some(rec.note),
        Ok(None) => None,
        Err(err) => {
            eprintln!("warning: curation note of {}: {err:#}", skill.id);
            None
        }
    };
    let evaluation_summary = curation_cli::load_listed_evaluation_for_skill(store, &skill.id)
        .ok()
        .flatten();
    let watch = curation_cli::build_watch_summary(&skill.id);
    let hermes_usage =
        app_lib::core::usage_signals::collect_hermes_usage_for_skills(store, std::slice::from_ref(&skill))
            .remove(&skill.id);

    Ok(SkillStatusReport {
        skill: summary,
        agents,
        agents_omitted_count,
        deployments,
        // Upstream baselines belong to git/skillssh skills; checkpoint baselines
        // belong to local/import skills. A leftover upstream baseline on a local
        // skill (sm-2eo.4) is ignored.
        baseline: app_lib::core::baseline::summary_for_skill(&skill),
        local_changes: local_changes_report(store, &skill),
        pin: pinning::active_for(&skill.id, &skill.source_type),
        identity_warnings,
        pointer_issues,
        pack_key: pack.pack_key,
        pack_label: pack.pack_label,
        pack_kind: pack.pack_kind.as_str().to_string(),
        dormant,
        in_any_preset,
        curation_note,
        evaluation_summary,
        watch,
        hermes_usage,
    })
}

// ── local changes against the baseline (sm-69q.3) ──

/// One row of `skills list`: the summary plus where it stands against its
/// baseline and curation workbench metadata (`sm-9ts.2`).
#[derive(Debug, Serialize)]
struct ListedSkill {
    #[serde(flatten)]
    skill: SkillSummary,
    /// Files changed against the baseline; null when the baseline is not known.
    local_change_count: Option<usize>,
    /// False for local skills, git skills with no baseline yet, and skills
    /// pending in a library sync conflict (baseline suspect).
    baseline_known: bool,
    /// clean | changed | baseline_unknown | baseline_suspect | untracked;
    /// null when the library copy could not be read.
    local_state: Option<app_lib::core::baseline::LocalState>,
    pack_key: String,
    pack_label: String,
    pack_kind: String,
    dormant: bool,
    in_any_preset: bool,
    curation_note: Option<String>,
    evaluation: Option<curation_cli::ListedEvaluationSummary>,
    watch: Option<curation_cli::ListedWatchSummary>,
    hermes_usage: Option<app_lib::core::usage_signals::HermesUsageSummary>,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn enrich_filter_and_sort_listed_skills(
    store: &SkillStore,
    listed: Vec<ListedSkill>,
    all_records: &[app_lib::core::skill_store::SkillRecord],
    dormant_only: bool,
    pack_filter: Option<&str>,
    grade_filter: Option<&str>,
    watched_only: bool,
    watched_moved_only: bool,
    facet_filter: Option<&curation_cli::FacetFilter>,
    sort: Option<curation_cli::SkillListSortArg>,
) -> anyhow::Result<Vec<ListedSkill>> {
    let projections =
        project_cmd::load_authoritative_deployment_projections_read_only(store, all_records)
            .map_err(map_app_err)?
            .projections;
    enrich_filter_and_sort_listed_skills_with_projections(
        store,
        listed,
        all_records,
        &projections,
        dormant_only,
        pack_filter,
        grade_filter,
        watched_only,
        watched_moved_only,
        facet_filter,
        sort,
    )
}

#[allow(clippy::too_many_arguments)]
fn enrich_filter_and_sort_listed_skills_with_projections(
    store: &SkillStore,
    listed: Vec<ListedSkill>,
    all_records: &[app_lib::core::skill_store::SkillRecord],
    projections: &[app_lib::core::target_registry::SkillDeploymentProjection],
    dormant_only: bool,
    pack_filter: Option<&str>,
    grade_filter: Option<&str>,
    watched_only: bool,
    watched_moved_only: bool,
    facet_filter: Option<&curation_cli::FacetFilter>,
    sort: Option<curation_cli::SkillListSortArg>,
) -> anyhow::Result<Vec<ListedSkill>> {
    use app_lib::core::packs;
    use std::collections::HashMap;

    let records_by_id: HashMap<&str, &app_lib::core::skill_store::SkillRecord> =
        all_records.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut deployments_by_skill: HashMap<
        String,
        Vec<app_lib::core::target_registry::SkillDeploymentProjection>,
    > = HashMap::new();
    for proj in projections {
        deployments_by_skill
            .entry(proj.skill_id.clone())
            .or_default()
            .push(proj.clone());
    }
    let in_any_preset_ids = packs::compute_skills_in_any_preset(store)?;
    let mut eval_map = curation_cli::load_listed_evaluations(store)?;
    let skill_notes = curation_cli::load_skill_curation_notes_map();
    let mut usage_map =
        app_lib::core::usage_signals::collect_hermes_usage_for_skills(store, all_records);

    let mut out: Vec<ListedSkill> = listed
        .into_iter()
        .filter_map(|mut item| {
            let record = records_by_id.get(item.skill.id.as_str()).copied();
            let pack = record.map(packs::derive_skill_pack).unwrap_or(packs::PackIdentity {
                pack_key: "unknown".to_string(),
                pack_label: "Unknown".to_string(),
                pack_kind: packs::PackKind::Unknown,
                host: None,
                owner_repo: None,
            });
            let deps = deployments_by_skill
                .get(&item.skill.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let is_deployed = packs::is_skill_deployed(deps);
            let in_any_preset = in_any_preset_ids.contains(&item.skill.id);
            let dormant = packs::is_skill_truly_dormant(is_deployed, in_any_preset);

            item.pack_key = pack.pack_key;
            item.pack_label = pack.pack_label;
            item.pack_kind = pack.pack_kind.as_str().to_string();
            item.dormant = dormant;
            item.in_any_preset = in_any_preset;
            item.curation_note = skill_notes.get(&item.skill.id).cloned();
            item.evaluation = eval_map.remove(&item.skill.id);
            item.watch = curation_cli::build_watch_summary(&item.skill.id);
            item.hermes_usage = usage_map.remove(&item.skill.id);

            if dormant_only && !item.dormant {
                return None;
            }
            if let Some(want_pack) = pack_filter {
                if item.pack_key != want_pack {
                    return None;
                }
            }
            if let Some(want_grade) = grade_filter {
                if !curation_cli::matches_grade_filter(item.evaluation.as_ref(), want_grade) {
                    return None;
                }
            }
            if watched_only && item.watch.is_none() {
                return None;
            }
            if watched_moved_only && !item.watch.as_ref().is_some_and(|w| w.moved) {
                return None;
            }
            if let Some(ff) = facet_filter {
                if !ff.matches(&item.skill.tags) {
                    return None;
                }
            }
            Some(item)
        })
        .collect();

    if let Some(sort_mode) = sort {
        out.sort_by(|a, b| {
            let tie_break = || {
                a.skill
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.skill.name.to_ascii_lowercase())
                    .then_with(|| a.skill.id.cmp(&b.skill.id))
            };
            match sort_mode {
                curation_cli::SkillListSortArg::Name => tie_break(),
                curation_cli::SkillListSortArg::Updated => {
                    let a_upd = records_by_id
                        .get(a.skill.id.as_str())
                        .map(|r| r.updated_at)
                        .unwrap_or(0);
                    let b_upd = records_by_id
                        .get(b.skill.id.as_str())
                        .map(|r| r.updated_at)
                        .unwrap_or(0);
                    b_upd.cmp(&a_upd).then_with(tie_break)
                }
                curation_cli::SkillListSortArg::Grade => {
                    let a_rank = curation_cli::grade_sort_rank(
                        a.evaluation.as_ref().and_then(|e| e.grade.as_deref()),
                    );
                    let b_rank = curation_cli::grade_sort_rank(
                        b.evaluation.as_ref().and_then(|e| e.grade.as_deref()),
                    );
                    a_rank.cmp(&b_rank).then_with(tie_break)
                }
                curation_cli::SkillListSortArg::HermesUsed => {
                    let a_use = a.hermes_usage.as_ref().map(|u| (u.use_count, u.view_count)).unwrap_or((0, 0));
                    let b_use = b.hermes_usage.as_ref().map(|u| (u.use_count, u.view_count)).unwrap_or((0, 0));
                    b_use.cmp(&a_use).then_with(tie_break)
                }
                curation_cli::SkillListSortArg::Dormant => {
                    b.dormant.cmp(&a.dormant).then_with(tie_break)
                }
            }
        });
    }

    Ok(out)
}

#[cfg(test)]
fn list_with_local_changes(
    store: &SkillStore,
    summaries: Vec<SkillSummary>,
    modified_only: bool,
    uncheckpointed_only: bool,
) -> anyhow::Result<Vec<ListedSkill>> {
    let all_records = store.get_all_skills()?;
    list_with_local_changes_from_records(
        store,
        summaries,
        &all_records,
        modified_only,
        uncheckpointed_only,
    )
}

fn list_with_local_changes_from_records(
    store: &SkillStore,
    summaries: Vec<SkillSummary>,
    all_records: &[app_lib::core::skill_store::SkillRecord],
    modified_only: bool,
    uncheckpointed_only: bool,
) -> anyhow::Result<Vec<ListedSkill>> {
    let wanted: std::collections::HashSet<&str> =
        summaries.iter().map(|s| s.id.as_str()).collect();
    let records: Vec<_> = all_records
        .iter()
        .filter(|skill| wanted.contains(skill.id.as_str()))
        .cloned()
        .collect();
    let changes = app_lib::core::baseline::local_changes_for(store, &records)?;
    Ok(join_local_changes_filtered(
        summaries,
        &changes,
        modified_only,
        uncheckpointed_only,
    ))
}

#[cfg(test)]
fn join_local_changes(
    summaries: Vec<SkillSummary>,
    changes: &std::collections::HashMap<String, app_lib::core::baseline::LocalChanges>,
    modified_only: bool,
) -> Vec<ListedSkill> {
    join_local_changes_filtered(summaries, changes, modified_only, false)
}

fn join_local_changes_filtered(
    summaries: Vec<SkillSummary>,
    changes: &std::collections::HashMap<String, app_lib::core::baseline::LocalChanges>,
    modified_only: bool,
    uncheckpointed_only: bool,
) -> Vec<ListedSkill> {
    use app_lib::core::baseline::{is_checkpoint_source, LocalState};

    summaries
        .into_iter()
        .filter_map(|skill| {
            let found = changes.get(&skill.id);
            if modified_only && !found.is_some_and(|c| c.is_changed()) {
                return None;
            }
            if uncheckpointed_only {
                let needs_checkpoint = is_checkpoint_source(&skill.source_type)
                    && found.is_some_and(|c| {
                        matches!(c.state, LocalState::Untracked | LocalState::Changed)
                    });
                if !needs_checkpoint {
                    return None;
                }
            }
            Some(ListedSkill {
                local_change_count: found.and_then(|c| c.change_count()),
                baseline_known: found.is_some_and(|c| c.baseline_known()),
                local_state: found.map(|c| c.state),
                pack_key: "unknown".to_string(),
                pack_label: "Unknown".to_string(),
                pack_kind: "unknown".to_string(),
                dormant: false,
                in_any_preset: false,
                curation_note: None,
                evaluation: None,
                watch: None,
                hermes_usage: None,
                skill,
            })
        })
        .collect()
}

fn local_changes_report(
    store: &SkillStore,
    skill: &app_lib::core::skill_store::SkillRecord,
) -> Option<app_lib::core::baseline::LocalChanges> {
    match app_lib::core::baseline::local_changes(store, skill) {
        Ok(changes) => Some(changes),
        Err(err) => {
            eprintln!("status: local changes of {}: {err:#}", skill.id);
            None
        }
    }
}

/// `skills diff <skill> --local`: the library copy against its baseline.
fn run_diff_local(store: &SkillStore, reference: &str, json: bool) -> anyhow::Result<()> {
    let skill = resolve_skill(store, reference)?;
    let proxy = store.proxy_url();
    let diff = app_lib::core::baseline::local_diff(store, &skill, proxy.as_deref())?;
    print_json(&diff, json);
    Ok(())
}

// ── change notes and patch export (sm-69q.8) ──

/// `skills changes export` summary; `patch` only when it went to no file.
#[derive(Serialize)]
struct ChangesExportReport {
    #[serde(flatten)]
    export: app_lib::core::change_notes::PatchExport,
    output: Option<String>,
    patch: Option<String>,
}

fn run_changes(store: &SkillStore, args: ChangesArgs, json: bool) -> anyhow::Result<()> {
    use app_lib::core::change_notes;
    match args.command {
        None => {
            let reference = args.reference.context("a skill reference is required")?;
            let skill = resolve_skill(store, &reference)?;
            print_json(&change_notes::changes_report(store, &skill)?, json);
        }
        Some(ChangesCommand::Note {
            reference,
            path,
            note,
            clear,
        }) => {
            let skill = resolve_skill(store, &reference)?;
            let report = match note.filter(|_| !clear) {
                Some(note) => change_notes::set_note(store, &skill, &path, &note)?,
                None => change_notes::clear_note(store, &skill, &path)?,
            };
            print_json(&report, json);
        }
        Some(ChangesCommand::Export { reference, output }) => {
            let skill = resolve_skill(store, &reference)?;
            let proxy = store.proxy_url();
            let export = change_notes::export_patch(store, &skill, proxy.as_deref())?;
            match output {
                Some(path) => {
                    std::fs::write(&path, &export.patch)
                        .with_context(|| format!("failed to write {}", path.display()))?;
                    let report = ChangesExportReport {
                        export,
                        output: Some(path.display().to_string()),
                        patch: None,
                    };
                    print_json(&report, json);
                }
                None if json => {
                    let patch = Some(export.text());
                    let report = ChangesExportReport {
                        export,
                        output: None,
                        patch,
                    };
                    print_json(&report, json);
                }
                None => {
                    use std::io::Write;
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&export.patch)?;
                    stdout.flush()?;
                }
            }
        }
    }
    Ok(())
}

// ── merge on update (sm-69q.6) ──

fn run_merge(store: &SkillStore, args: MergeArgs, json: bool) -> anyhow::Result<()> {
    use app_lib::core::skill_update_merge::{self as merge, Take};
    match args.command {
        MergeCommand::Status { reference } => {
            print_json(&merge::status(&resolve_skill(store, &reference)?)?, json);
        }
        MergeCommand::Resolve {
            reference,
            path,
            take,
            file,
        } => {
            let skill = resolve_skill(store, &reference)?;
            let take = match take {
                Some(MergeTakeArg::Local) => Take::Local,
                Some(MergeTakeArg::Upstream) => Take::Upstream,
                None => Take::File,
            };
            print_json(&merge::resolve(&skill, &path, take, file.as_deref())?, json);
        }
        MergeCommand::Apply { reference } => {
            merge::require_pending(&resolve_skill(store, &reference)?)?;
            print_json(&run_update(store, Some(&reference), false)?, json);
        }
        MergeCommand::Abort { reference } => {
            let skill = resolve_skill(store, &reference)?;
            print_json(&merge_cmd::abort_merge(store, &skill).map_err(map_app_err)?, json);
        }
    }
    Ok(())
}

#[cfg(test)]
mod merge_cli_tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<SkillsCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "skills"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Skills(SkillsArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn parses_the_merge_commands() {
        assert!(matches!(
            parse(&["merge", "status", "demo"]).unwrap(),
            SkillsCommand::Merge(MergeArgs { command: MergeCommand::Status { reference } }) if reference == "demo"
        ));
        assert!(matches!(
            parse(&["merge", "resolve", "demo", "SKILL.md", "--take", "local"]).unwrap(),
            SkillsCommand::Merge(MergeArgs {
                command: MergeCommand::Resolve { take: Some(MergeTakeArg::Local), file: None, .. }
            })
        ));
        assert!(matches!(
            parse(&["merge", "resolve", "demo", "SKILL.md", "--take", "upstream"]).unwrap(),
            SkillsCommand::Merge(MergeArgs {
                command: MergeCommand::Resolve { take: Some(MergeTakeArg::Upstream), .. }
            })
        ));
        assert!(matches!(
            parse(&["merge", "resolve", "demo", "SKILL.md", "--file", "fixed.md"]).unwrap(),
            SkillsCommand::Merge(MergeArgs {
                command: MergeCommand::Resolve { take: None, file: Some(f), .. }
            }) if f == PathBuf::from("fixed.md")
        ));
        assert!(parse(&["merge", "resolve", "demo", "SKILL.md"]).is_err());
        assert!(parse(&["merge", "resolve", "demo", "SKILL.md", "--take", "local", "--file", "x"]).is_err());
        assert!(parse(&["merge", "resolve", "demo", "SKILL.md", "--take", "theirs"]).is_err());
        assert!(matches!(
            parse(&["merge", "apply", "demo"]).unwrap(),
            SkillsCommand::Merge(MergeArgs { command: MergeCommand::Apply { .. } })
        ));
        assert!(matches!(
            parse(&["merge", "abort", "demo"]).unwrap(),
            SkillsCommand::Merge(MergeArgs { command: MergeCommand::Abort { .. } })
        ));
        assert!(parse(&["merge"]).is_err());
    }
}

#[cfg(test)]
mod change_notes_tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<SkillsCommand, clap::Error> {
        let mut full = vec!["skills-manager-cli", "skills"];
        full.extend_from_slice(args);
        match Cli::try_parse_from(full).map(|cli| cli.command) {
            Ok(Commands::Skills(SkillsArgs { command })) => Ok(command),
            Ok(other) => panic!("unexpected command {other:?}"),
            Err(err) => Err(err),
        }
    }

    #[test]
    fn parses_the_changes_commands() {
        assert!(matches!(
            parse(&["changes", "browser"]).unwrap(),
            SkillsCommand::Changes(ChangesArgs { command: None, reference: Some(r) }) if r == "browser"
        ));
        assert!(matches!(
            parse(&["changes", "note", "browser", "SKILL.md", "Windows paths"]).unwrap(),
            SkillsCommand::Changes(ChangesArgs {
                command: Some(ChangesCommand::Note { reference, path, note: Some(note), clear: false }),
                ..
            }) if reference == "browser" && path == "SKILL.md" && note == "Windows paths"
        ));
        assert!(matches!(
            parse(&["changes", "note", "browser", "SKILL.md", "--clear"]).unwrap(),
            SkillsCommand::Changes(ChangesArgs {
                command: Some(ChangesCommand::Note { note: None, clear: true, .. }),
                ..
            })
        ));
        assert!(parse(&["changes", "note", "browser", "SKILL.md"]).is_err());
        assert!(parse(&["changes", "note", "browser", "SKILL.md", "x", "--clear"]).is_err());
        assert!(matches!(
            parse(&["changes", "export", "browser", "--output", "out.patch"]).unwrap(),
            SkillsCommand::Changes(ChangesArgs {
                command: Some(ChangesCommand::Export { reference, output: Some(out) }),
                ..
            }) if reference == "browser" && out == PathBuf::from("out.patch")
        ));
        assert!(matches!(
            parse(&["changes", "export", "browser"]).unwrap(),
            SkillsCommand::Changes(ChangesArgs {
                command: Some(ChangesCommand::Export { output: None, .. }),
                ..
            })
        ));
        assert!(parse(&["changes"]).is_err());
    }
}

#[cfg(test)]
mod local_changes_tests {
    use super::*;
    use app_lib::core::baseline::{FileChangeState, LocalChanges, LocalFileChange, LocalState};

    fn summary(id: &str) -> SkillSummary {
        SkillSummary {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            path: format!("/lib/{id}"),
            enabled: true,
            tags: Vec::new(),
            source_type: "git".to_string(),
            source_ref: None,
            preset_ids: Vec::new(),
            presets: Vec::new(),
            deployed_to: Vec::new(),
        }
    }

    fn changes(id: &str, state: LocalState) -> (String, LocalChanges) {
        let files = if state == LocalState::Changed {
            vec![LocalFileChange {
                path: "SKILL.md".to_string(),
                state: FileChangeState::Modified,
            }]
        } else {
            Vec::new()
        };
        let changes = LocalChanges {
            skill_id: id.to_string(),
            state,
            baseline_revision: None,
            baseline_recorded_at: None,
            checkpoint_note: None,
            files,
        };
        (id.to_string(), changes)
    }

    #[test]
    fn list_modified_keeps_exactly_the_changed_skills() {
        let map: std::collections::HashMap<_, _> = [
            changes("clean", LocalState::Clean),
            changes("changed", LocalState::Changed),
            changes("unknown", LocalState::BaselineUnknown),
            changes("suspect", LocalState::BaselineSuspect),
            changes("local", LocalState::Untracked),
        ]
        .into_iter()
        .collect();
        let ids = ["clean", "changed", "unknown", "suspect", "local", "unreadable"];
        let all = join_local_changes(ids.iter().map(|id| summary(id)).collect(), &map, false);
        assert_eq!(all.len(), 6);
        let row = |id: &str| all.iter().find(|r| r.skill.id == id).unwrap();
        assert_eq!(row("changed").local_change_count, Some(1));
        assert!(row("changed").baseline_known);
        assert_eq!(row("clean").local_change_count, Some(0));
        for id in ["unknown", "suspect", "local", "unreadable"] {
            assert_eq!(row(id).local_change_count, None, "{id}");
            assert!(!row(id).baseline_known, "{id}");
        }
        let json = serde_json::to_value(row("suspect")).unwrap();
        assert_eq!(json["local_state"], "baseline_suspect");
        assert_eq!(json["name"], "suspect");

        let modified = join_local_changes(ids.iter().map(|id| summary(id)).collect(), &map, true);
        let ids: Vec<_> = modified.iter().map(|r| r.skill.id.as_str()).collect();
        assert_eq!(ids, vec!["changed"]);
    }

    #[test]
    fn parses_diff_local_and_list_modified() {
        let cli = Cli::try_parse_from(["skills-manager-cli", "skills", "diff", "demo", "--local"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Diff { reference, local: true, upstream: false, commits: false }
            }) if reference == "demo"
        ));
        assert!(Cli::try_parse_from(["skills-manager-cli", "skills", "diff", "demo", "--local", "--commits"]).is_err());
        let cli = Cli::try_parse_from(["skills-manager-cli", "skills", "list", "--modified"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::List { modified: true, .. }
            })
        ));
    }
}

fn resolve_skill_references(
    store: &SkillStore,
    references: &[String],
) -> anyhow::Result<Vec<app_lib::core::skill_store::SkillRecord>> {
    if references.is_empty() {
        bail!("no skill ref provided");
    }
    let mut skills = Vec::new();
    for reference in references {
        let skill = resolve_skill(store, reference)?;
        if !skills
            .iter()
            .any(|existing: &app_lib::core::skill_store::SkillRecord| existing.id == skill.id)
        {
            skills.push(skill);
        }
    }
    Ok(skills)
}

fn run_skill_deployment(
    store: &SkillStore,
    references: &[String],
    requested_agents: &[String],
    deploy: bool,
    dry_run: bool,
) -> anyhow::Result<SkillDeploymentReport> {
    let skills = resolve_skill_references(store, references)?;
    if requested_agents.is_empty() {
        bail!("no agent key provided");
    }
    let existing_targets = store.get_all_targets()?;
    let skill_ids: Vec<String> = skills.iter().map(|skill| skill.id.clone()).collect();
    let agent_keys = if deploy {
        select_preset_agents(store, requested_agents, true)?
            .into_iter()
            .map(|agent| agent.key)
            .collect()
    } else {
        select_agent_keys_for_removal(store, requested_agents, &skill_ids, &existing_targets)?
    };
    let pair_count = skills.len() * agent_keys.len();
    // A deployed pair still changes when its recorded mode is not what the
    // `sync_mode` setting asks for now, or when it is a junction an agent
    // reading it skips: the deployment rewrites it, so it has to be counted
    // and audited (#654, #653). So does another agent's pair on a directory it
    // rewrites. A requested deployment that cannot be inspected stops the
    // command: it is neither counted as deployed nor rewritten blind.
    let mode_conversions = if deploy {
        scenario_service::mode_conversions(store, &skill_ids, &agent_keys, !dry_run)
            .map_err(map_app_err)?
    } else {
        Vec::new()
    };
    let off_mode_pairs: std::collections::HashSet<(String, String)> = mode_conversions
        .iter()
        .map(|conversion| (conversion.skill_id.clone(), conversion.tool.clone()))
        .collect();
    let conversions: Vec<DeploymentConversion> = mode_conversions
        .into_iter()
        .filter_map(|conversion| {
            let skill = skills
                .iter()
                .find(|skill| skill.id == conversion.skill_id)?;
            Some(DeploymentConversion {
                skill: skill.name.clone(),
                agent: conversion.tool,
                target_path: conversion.target_path,
                recorded_mode: conversion.recorded_mode,
                reason: conversion.reason,
            })
        })
        .collect();
    let existing: std::collections::HashSet<(String, String)> = existing_targets
        .iter()
        .filter(|target| !deploy || target.status == "ok")
        .map(|target| (target.skill_id.clone(), target.tool.clone()))
        .filter(|pair| !off_mode_pairs.contains(pair))
        .collect();
    let changed: std::collections::HashSet<(String, String)> = skills
        .iter()
        .flat_map(|skill| {
            agent_keys
                .iter()
                .map(move |agent| (skill.id.clone(), agent.clone()))
        })
        .filter(|pair| {
            let present = existing.contains(pair);
            if deploy {
                !present
            } else {
                present
            }
        })
        .chain(off_mode_pairs.iter().cloned())
        .collect();
    let changed_pairs = changed.len();

    let mut preserved: Vec<String> = Vec::new();
    if dry_run && deploy {
        scenario_service::preflight_add_skills_to_tools(store, &skill_ids, &agent_keys)
            .map_err(map_app_err)?;
    } else if !dry_run {
        let written = if deploy {
            scenario_service::add_skills_to_tools(store, &skill_ids, &agent_keys)
                .map_err(map_app_err)?
        } else {
            scenario_service::apply_skills_to_tools(
                store,
                &skill_ids,
                &agent_keys,
                scenario_service::BatchApplyMode::Remove,
            )
            .map_err(map_app_err)?;
            std::collections::HashSet::new()
        };
        let mut verification =
            verify_deployment_state(store, &skill_ids, &agent_keys, deploy, &existing_targets)?;
        verify_mode_conversions(store, &off_mode_pairs, &written, &mut verification)?;
        let mut audited: Vec<&(String, String)> = changed
            .iter()
            .filter(|pair| verification.succeeded.contains(*pair))
            .collect();
        audited.sort();
        for (skill_id, agent) in audited {
            let Some(skill) = skills.iter().find(|skill| skill.id == *skill_id) else {
                continue;
            };
            store.log_audit(
                AuditDraft::new(if deploy { "deploy" } else { "undeploy" })
                    .skill(skill.id.clone(), skill.name.clone())
                    .tool(agent.clone())
                    .ok(),
            );
        }
        preserved = verification.preserved.clone();
        if !verification.failures.is_empty() {
            bail!(
                "deployment incomplete: {} pair(s) verified, {} verification issue(s): {}",
                verification.succeeded.len(),
                verification.failures.len(),
                verification.failures.join("; ")
            );
        }
    }

    Ok(SkillDeploymentReport {
        ok: true,
        action: if deploy { "deploy" } else { "undeploy" }.to_string(),
        agents: agent_keys,
        dry_run,
        skill_count: skills.len(),
        pair_count,
        changed_pairs,
        skills: skills.into_iter().map(|skill| skill.name).collect(),
        preserved,
        conversions,
    })
}

fn preflight_shared_target_deploy_options(opts: &TargetDeployOptions) -> anyhow::Result<()> {
    if let Some(ref mode) = opts.mode_override {
        let trimmed = mode.trim();
        if !trimmed.eq_ignore_ascii_case("copy") && !trimmed.eq_ignore_ascii_case("symlink") {
            return Err(map_app_err(AppError::invalid_input(format!(
                "Invalid --mode '{}': expected 'copy' or 'symlink'",
                mode
            ))));
        }
    }
    if let Some(ref cat) = opts.category_rel_dir {
        let trimmed = cat.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || trimmed.chars().any(char::is_control)
            || trimmed.contains(':')
            || trimmed
                .replace('\\', "/")
                .split('/')
                .any(|seg| seg == ".." || seg == ".")
        {
            return Err(map_app_err(AppError::invalid_input(format!(
                "Invalid --category '{}': must be a clean relative subdirectory path",
                cat
            ))));
        }
    }
    Ok(())
}

fn effective_agent_skills_dir(store: &SkillStore, agent_key: &str) -> Option<String> {
    let custom_paths = tool_adapters::custom_tool_paths(store);
    if let Some(custom) = custom_paths
        .get(agent_key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return Some(custom.to_string());
    }
    tool_adapters::all_tool_adapters(store)
        .into_iter()
        .find(|a| a.key == agent_key)
        .map(|a| a.skills_dir().to_string_lossy().to_string())
}

fn resolve_unique_deploy_targets(
    store: &SkillStore,
    raw_targets: &[String],
) -> anyhow::Result<Vec<(app_lib::core::target_registry::DeploymentTargetRecord, String)>> {
    use app_lib::core::skill_identity;

    let mut resolved: Vec<(app_lib::core::target_registry::DeploymentTargetRecord, String)> =
        Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    for raw in raw_targets {
        let target = targets_cli::resolve_deploy_target_ref(store, raw)?;
        if !seen_ids.insert(target.id.clone()) {
            continue;
        }
        let eff_dir = skill_identity::effective_target_skills_dir(store, &target);
        let duplicate_physical = resolved.iter().any(|(_, existing_dir)| {
            !eff_dir.trim().is_empty()
                && !existing_dir.trim().is_empty()
                && skill_identity::same_physical_dir_root_non_waking(
                    Path::new(existing_dir),
                    Path::new(&eff_dir),
                )
        });
        if duplicate_physical {
            continue;
        }
        resolved.push((target, eff_dir));
    }
    Ok(resolved)
}

fn filter_agents_not_covered_by_targets(
    store: &SkillStore,
    agent_keys: Vec<String>,
    resolved_targets: &[(app_lib::core::target_registry::DeploymentTargetRecord, String)],
) -> Vec<String> {
    use app_lib::core::{skill_identity, target_registry};

    let mut remaining = Vec::new();
    let mut seen_agent_dirs: Vec<String> = Vec::new();

    for key in agent_keys {
        let global_id = target_registry::global_target_id(&key);
        let agent_dir = effective_agent_skills_dir(store, &key);
        let covered_by_target = resolved_targets.iter().any(|(target, target_dir)| {
            target.id == global_id
                || agent_dir.as_deref().is_some_and(|adir| {
                    !adir.trim().is_empty()
                        && !target_dir.trim().is_empty()
                        && skill_identity::same_physical_dir_root_non_waking(
                            Path::new(target_dir),
                            Path::new(adir),
                        )
                })
        });
        if covered_by_target {
            continue;
        }
        if let Some(ref adir) = agent_dir {
            let duplicate_agent = seen_agent_dirs.iter().any(|existing| {
                !adir.trim().is_empty()
                    && !existing.trim().is_empty()
                    && skill_identity::same_physical_dir_root_non_waking(
                        Path::new(existing),
                        Path::new(adir),
                    )
            });
            if duplicate_agent {
                continue;
            }
            seen_agent_dirs.push(adir.clone());
        }
        remaining.push(key);
    }

    remaining
}

fn app_error_kind_label(kind: &app_lib::core::error::ErrorKind) -> &'static str {
    use app_lib::core::error::ErrorKind;
    match kind {
        ErrorKind::Database => "database",
        ErrorKind::Io => "io",
        ErrorKind::Network => "network",
        ErrorKind::Git => "git",
        ErrorKind::NotFound => "not_found",
        ErrorKind::InvalidInput | ErrorKind::SkillPinned => "invalid_input",
        ErrorKind::Cancelled => "cancelled",
        ErrorKind::Internal => "internal",
        ErrorKind::TargetConflict => "target_conflict",
        ErrorKind::Agent => "agent",
    }
}

fn run_skill_target_deployment(
    store: &SkillStore,
    references: &[String],
    requested_agents: &[String],
    requested_targets: &[String],
    opts: TargetDeployOptions,
) -> anyhow::Result<SkillTargetDeploymentReport> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        run_skill_target_deployment_in_pass(
            store,
            references,
            requested_agents,
            requested_targets,
            opts,
        )
    })
}

fn run_skill_target_deployment_in_pass(
    store: &SkillStore,
    references: &[String],
    requested_agents: &[String],
    requested_targets: &[String],
    opts: TargetDeployOptions,
) -> anyhow::Result<SkillTargetDeploymentReport> {
    // Preflight ALL shared options, skills, targets, and agents BEFORE mutating
    // any destination (`CODEX-W8-W2-16`).
    preflight_shared_target_deploy_options(&opts)?;
    let skills = resolve_skill_references(store, references)?;
    let skill_ids: Vec<String> = skills.iter().map(|skill| skill.id.clone()).collect();
    let resolved_targets = resolve_unique_deploy_targets(store, requested_targets)?;
    let preflight_agents = if requested_agents.is_empty() {
        Vec::new()
    } else {
        select_preset_agents(store, requested_agents, true)?
            .into_iter()
            .map(|agent| agent.key)
            .collect()
    };
    let remaining_agents =
        filter_agents_not_covered_by_targets(store, preflight_agents, &resolved_targets);

    let mut target_results = Vec::with_capacity(resolved_targets.len());
    let mut identity_warnings = Vec::new();
    let mut changed_count = 0usize;
    let mut failed_count = 0usize;

    // Execute every resolved target uniformly, capturing target-level preflight
    // or runtime errors into `target_results` rather than aborting mid-loop and
    // discarding earlier target receipts (`CODEX-W8-W2-16`).
    for (target, _) in &resolved_targets {
        match target_deploy_cmd::batch_deploy_to_target_internal(
            store,
            &skill_ids,
            &target.id,
            opts.clone(),
        ) {
            Ok(batch) => {
                for outcome in &batch.deployed {
                    if outcome.changed {
                        changed_count += 1;
                        if !opts.dry_run {
                            store.log_audit(
                                AuditDraft::new("deploy")
                                    .skill(outcome.skill_id.clone(), outcome.skill_name.clone())
                                    .tool(outcome.target_id.clone())
                                    .ok(),
                            );
                        }
                    }
                    for warning in &outcome.identity_warnings {
                        if !identity_warnings.contains(warning) {
                            identity_warnings.push(warning.clone());
                        }
                    }
                }
                failed_count += batch.failed.len();
                target_results.push(batch);
            }
            Err(app_err) => {
                let err_kind = app_error_kind_label(&app_err.kind).to_string();
                let err_msg = app_err.to_string();
                let failures: Vec<app_lib::core::target_deploy::BatchTargetDeployFailure> =
                    skill_ids
                        .iter()
                        .map(|sid| app_lib::core::target_deploy::BatchTargetDeployFailure {
                            skill_id: sid.clone(),
                            error_kind: err_kind.clone(),
                            message: err_msg.clone(),
                        })
                        .collect();
                failed_count += failures.len();
                target_results.push(BatchTargetDeployOutcome {
                    ok: false,
                    dry_run: opts.dry_run,
                    target_id: target.id.clone(),
                    deployed: Vec::new(),
                    failed: failures,
                });
            }
        }
    }

    // Execute remaining `--agent` destinations per `(agent, skill)` pair so
    // partial successes inside a mixed `--target` + `--agent` batch are
    // accurately credited in `target_results`, `changed_count`, and
    // `agent_report` instead of marking every pair failed (`CODEX-W8-W2-16`).
    let agent_report = if remaining_agents.is_empty() {
        None
    } else {
        let mut agent_changed_pairs = 0usize;
        let mut agent_failed_pairs = 0usize;
        let mut agent_preserved = Vec::new();
        let mut agent_conversions = Vec::new();
        let adapters_by_key: std::collections::HashMap<
            String,
            app_lib::core::tool_adapters::ToolAdapter,
        > = app_lib::core::tool_adapters::all_tool_adapters(store)
            .into_iter()
            .map(|a| (a.key.clone(), a))
            .collect();
        let sync_mode_setting = store
            .get_setting("sync_mode")
            .ok()
            .flatten()
            .unwrap_or_else(|| "auto".to_string());

        for agent_key in &remaining_agents {
            let target_id = app_lib::core::target_registry::global_target_id(agent_key);
            let adapter = adapters_by_key.get(agent_key);
            let target_display_name = adapter
                .map(|a| a.display_name.clone())
                .unwrap_or_else(|| agent_key.clone());
            let mut batch_deployed = Vec::new();
            let mut batch_failed = Vec::new();

            for skill in &skills {
                match run_skill_deployment(
                    store,
                    std::slice::from_ref(&skill.id),
                    std::slice::from_ref(agent_key),
                    true,
                    opts.dry_run,
                ) {
                    Ok(pair_report) => {
                        let pair_changed = pair_report.changed_pairs > 0;
                        agent_changed_pairs += pair_report.changed_pairs;
                        changed_count += pair_report.changed_pairs;
                        agent_preserved.extend(pair_report.preserved);
                        agent_conversions.extend(pair_report.conversions);

                        let saved_target = store
                            .get_targets_for_skill(&skill.id)
                            .ok()
                            .and_then(|rows| rows.into_iter().find(|row| row.tool == *agent_key));
                        let slug = app_lib::core::skill_identity::folder_slug_from_path(
                            &skill.central_path,
                            &skill.name,
                        );
                        let (target_path, mode) = match saved_target {
                            Some(row) => (row.target_path, row.mode),
                            None => {
                                let predicted_path = adapter
                                    .map(|a| a.skills_dir().join(&slug).to_string_lossy().to_string())
                                    .unwrap_or_else(|| slug.clone());
                                (predicted_path, sync_mode_setting.clone())
                            }
                        };
                        batch_deployed.push(
                            app_lib::core::target_deploy::TargetDeployOutcome {
                                ok: true,
                                dry_run: opts.dry_run,
                                changed: pair_changed,
                                skill_id: skill.id.clone(),
                                skill_name: skill.name.clone(),
                                target_id: target_id.clone(),
                                target_display_name: target_display_name.clone(),
                                target_kind: app_lib::core::target_registry::TargetKind::GlobalAgent,
                                deployment_id: None,
                                relative_path: slug,
                                target_path,
                                mode,
                                deployed_tree_oid: None,
                                identity_warnings: Vec::new(),
                            },
                        );
                    }
                    Err(err) => {
                        agent_failed_pairs += 1;
                        failed_count += 1;
                        batch_failed.push(
                            app_lib::core::target_deploy::BatchTargetDeployFailure {
                                skill_id: skill.id.clone(),
                                error_kind: "agent".to_string(),
                                message: err.to_string(),
                            },
                        );
                    }
                }
            }

            target_results.push(BatchTargetDeployOutcome {
                ok: batch_failed.is_empty(),
                dry_run: opts.dry_run,
                target_id,
                deployed: batch_deployed,
                failed: batch_failed,
            });
        }

        Some(SkillDeploymentReport {
            ok: agent_failed_pairs == 0,
            action: "deploy".to_string(),
            agents: remaining_agents.clone(),
            dry_run: opts.dry_run,
            skill_count: skills.len(),
            pair_count: skills.len() * remaining_agents.len(),
            changed_pairs: agent_changed_pairs,
            skills: skills.iter().map(|s| s.name.clone()).collect(),
            preserved: agent_preserved,
            conversions: agent_conversions,
        })
    };

    Ok(SkillTargetDeploymentReport {
        ok: failed_count == 0,
        action: "deploy".to_string(),
        dry_run: opts.dry_run,
        skill_count: skills.len(),
        skills: skills.into_iter().map(|s| s.name).collect(),
        targets: resolved_targets.into_iter().map(|(t, _)| t.id).collect(),
        changed_count,
        failed_count,
        agent_report,
        target_results,
        identity_warnings,
    })
}

fn print_skill_target_deploy_report(report: &SkillTargetDeploymentReport, json: bool) {
    if json {
        print_json(report, true);
        return;
    }

    let mode_tag = if report.dry_run { " [dry-run]" } else { "" };
    println!(
        "Deploy{mode_tag}: {} skill(s) -> {} target(s) ({} changed, {} failed)",
        report.skill_count,
        report.targets.len(),
        report.changed_count,
        report.failed_count
    );
    if let Some(ref agent_rep) = report.agent_report {
        println!(
            "  Global agents: {} ({} changed)",
            agent_rep.agents.join(", "),
            agent_rep.changed_pairs
        );
    }
    for batch in &report.target_results {
        println!("  Target {}:", batch.target_id);
        for item in &batch.deployed {
            let state = if item.changed { "deploy" } else { "unchanged" };
            println!(
                "    - {} -> {} [{} · {}]",
                item.skill_name, item.target_path, item.mode, state
            );
        }
        for failure in &batch.failed {
            println!(
                "    ! {} failed ({}): {}",
                failure.skill_id, failure.error_kind, failure.message
            );
        }
    }
    if !report.identity_warnings.is_empty() {
        println!(
            "  Identity warnings ({}):",
            report.identity_warnings.len()
        );
        for warning in &report.identity_warnings {
            println!(
                "    ! [{}] {} ({} collides with {})",
                warning.target_id,
                warning.message,
                warning.candidate_relative_path,
                warning.colliding_relative_path
            );
            eprintln!("warning: [{}] {}", warning.target_id, warning.message);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonWakingSlotPresence {
    Present,
    Absent,
    Unverified,
}

#[cfg(test)]
std::thread_local! {
    static CLI_TEST_OFFLINE_ROOTS: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static CLI_TEST_FS_ACCESS_LOG: std::cell::RefCell<Option<Vec<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct CliOfflineRootGuard {
    prev: Vec<PathBuf>,
}

#[cfg(test)]
fn canonicalize_cli_offline_root(root: &Path) -> Option<PathBuf> {
    let raw_str = root.to_string_lossy();
    if app_lib::core::target_registry::is_wsl_unc_path(&raw_str) {
        return None;
    }
    if let Ok(canon) = dunce::canonicalize(root) {
        return Some(canon);
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = root;
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if let Ok(mut base) = dunce::canonicalize(cursor) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return Some(base);
        }
    }
    None
}

#[cfg(test)]
impl CliOfflineRootGuard {
    pub(crate) fn new(roots: Vec<PathBuf>) -> Self {
        let mut expanded = Vec::with_capacity(roots.len() * 2);
        for root in roots {
            let canon = canonicalize_cli_offline_root(&root);
            let root_str = root.to_string_lossy().to_string();
            expanded.push(root);
            if let Some(canon_path) = canon {
                let canon_str = canon_path.to_string_lossy();
                if !app_lib::core::target_registry::same_platform_path(&root_str, &canon_str) {
                    expanded.push(canon_path);
                }
            }
        }
        let prev = CLI_TEST_OFFLINE_ROOTS
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), expanded));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for CliOfflineRootGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.prev);
        CLI_TEST_OFFLINE_ROOTS.with(|slot| *slot.borrow_mut() = prev);
    }
}

#[cfg(test)]
pub(crate) struct CliFsAccessLogGuard {
    prev: Option<Vec<PathBuf>>,
}

#[cfg(test)]
impl CliFsAccessLogGuard {
    pub(crate) fn start() -> Self {
        let prev = CLI_TEST_FS_ACCESS_LOG
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Some(Vec::new())));
        Self { prev }
    }

    pub(crate) fn snapshot(&self) -> Vec<PathBuf> {
        CLI_TEST_FS_ACCESS_LOG.with(|slot| slot.borrow().clone().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for CliFsAccessLogGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        CLI_TEST_FS_ACCESS_LOG.with(|slot| *slot.borrow_mut() = prev);
    }
}

#[inline]
fn record_cli_fs_access(path: &Path) {
    #[cfg(test)]
    CLI_TEST_FS_ACCESS_LOG.with(|slot| {
        if let Some(ref mut log) = *slot.borrow_mut() {
            log.push(path.to_path_buf());
        }
    });
    #[cfg(not(test))]
    let _ = path;
}

/// Strip Windows NT/device path prefixes (`\\?\UNC\`, `\??\UNC\`, `\\?\`, `\??\`)
/// directly on native UTF-16 code units without trimming whitespace or doing a
/// lossy UTF-8 round-trip, so relative targets like `" storage"` and non-UTF-8
/// OS path bytes stay intact.
fn strip_device_prefix_preserve_native_path(raw_target: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let wide: Vec<u16> = raw_target.as_os_str().encode_wide().collect();
        let matches_ascii_prefix = |prefix: &[u8]| -> bool {
            wide.len() >= prefix.len()
                && wide[..prefix.len()]
                    .iter()
                    .zip(prefix.iter())
                    .all(|(&w, &b)| w <= 0x7f && (w as u8).eq_ignore_ascii_case(&b))
        };

        for prefix in [br"\\?\unc\" as &[u8], br"\??\unc\" as &[u8]] {
            if matches_ascii_prefix(prefix) {
                let mut stripped = Vec::with_capacity(2 + wide.len() - prefix.len());
                stripped.push(b'\\' as u16);
                stripped.push(b'\\' as u16);
                stripped.extend_from_slice(&wide[prefix.len()..]);
                return PathBuf::from(OsString::from_wide(&stripped));
            }
        }
        for prefix in [br"\\?\" as &[u8], br"\??\" as &[u8]] {
            if matches_ascii_prefix(prefix) {
                return PathBuf::from(OsString::from_wide(&wide[prefix.len()..]));
            }
        }
        raw_target.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        raw_target.to_path_buf()
    }
}

fn is_cli_offline_or_stopped_wsl_path(path: &Path) -> bool {
    let raw_str = path.to_string_lossy();
    let stripped = strip_device_prefix_preserve_native_path(path);
    let stripped_str = stripped.to_string_lossy();
    if app_lib::core::skill_identity::is_offline_or_stopped_wsl_path(&raw_str).is_some()
        || (stripped_str != raw_str
            && app_lib::core::skill_identity::is_offline_or_stopped_wsl_path(&stripped_str)
                .is_some())
    {
        return true;
    }

    #[cfg(test)]
    {
        let matched = CLI_TEST_OFFLINE_ROOTS.with(|slot| {
            let roots = slot.borrow();
            if roots.is_empty() {
                return false;
            }
            let matches_key = |candidate_key: &str| -> bool {
                roots.iter().any(|root| {
                    let root_stripped = strip_device_prefix_preserve_native_path(root);
                    let root_key = app_lib::core::target_registry::normalize_platform_dir_key(
                        &root_stripped.to_string_lossy(),
                    );
                    !root_key.is_empty()
                        && (candidate_key == root_key
                            || candidate_key
                                .strip_prefix(&root_key)
                                .is_some_and(|rest| rest.starts_with('/')))
                })
            };
            let matches_path = |candidate: &Path| -> bool {
                let s = strip_device_prefix_preserve_native_path(candidate);
                let key = app_lib::core::target_registry::normalize_platform_dir_key(
                    &s.to_string_lossy(),
                );
                matches_key(&key)
            };
            let check_wsl_policy_lexical = |path_str: &str| -> Option<bool> {
                if app_lib::core::target_registry::is_wsl_unc_path(path_str)
                    || app_lib::core::skill_identity::is_any_wsl_path_lexical(path_str).is_some()
                {
                    return Some(
                        app_lib::core::target_registry::hermes_profiles::ensure_wsl_path_running(
                            path_str,
                        )
                        .is_err(),
                    );
                }
                None
            };
            if matches_path(&stripped) {
                return true;
            }
            if let Some(wsl_offline) = check_wsl_policy_lexical(&stripped_str) {
                return wsl_offline;
            }

            // Bounded non-leaf ancestor alias check (max 4 hops, never following
            // the leaf symlink or probing an offline root or WSL UNC path itself;
            // `CODEX-W8-W3-17`).
            const MAX_GUARD_ALIAS_HOPS: usize = 4;
            let mut current = stripped.clone();
            let mut hops = 0usize;
            loop {
                if matches_path(&current) {
                    return true;
                }
                let current_str = current.to_string_lossy();
                if let Some(wsl_offline) = check_wsl_policy_lexical(&current_str) {
                    return wsl_offline;
                }

                let components: Vec<std::path::Component<'_>> = current.components().collect();
                let Some(last_normal_idx) = components
                    .iter()
                    .rposition(|c| matches!(c, std::path::Component::Normal(_)))
                else {
                    return false;
                };
                let mut resolved = PathBuf::new();
                let mut expanded: Option<PathBuf> = None;
                for (idx, comp) in components.iter().enumerate() {
                    match comp {
                        std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                            resolved.push(comp);
                        }
                        std::path::Component::CurDir => {}
                        std::path::Component::ParentDir => {
                            if !resolved.pop() {
                                resolved.push(comp);
                            }
                        }
                        std::path::Component::Normal(seg) => {
                            let parent = resolved.clone();
                            resolved.push(seg);
                            if matches_path(&resolved) {
                                return true;
                            }
                            let resolved_str = resolved.to_string_lossy();
                            if let Some(wsl_offline) = check_wsl_policy_lexical(&resolved_str) {
                                return wsl_offline;
                            }
                            let is_last = idx == last_normal_idx
                                && components[idx + 1..]
                                    .iter()
                                    .all(|c| matches!(c, std::path::Component::CurDir));
                            let build_canon =
                                |base_parent: &Path, tail: &[std::path::Component<'_>]| {
                                    let base_str = base_parent.to_string_lossy();
                                    let mut base = if base_parent.as_os_str().is_empty()
                                        || app_lib::core::target_registry::is_wsl_unc_path(&base_str)
                                        || app_lib::core::skill_identity::is_any_wsl_path_lexical(
                                            &base_str,
                                        )
                                        .is_some()
                                    {
                                        base_parent.to_path_buf()
                                    } else {
                                        record_cli_fs_access(base_parent);
                                        dunce::canonicalize(base_parent)
                                            .unwrap_or_else(|_| base_parent.to_path_buf())
                                    };
                                    for c in tail {
                                        if !matches!(c, std::path::Component::CurDir) {
                                            base.push(c);
                                        }
                                    }
                                    base
                                };
                            if is_last {
                                return matches_path(&build_canon(&parent, &components[idx..]));
                            }
                            if matches_path(&build_canon(
                                &parent,
                                &[std::path::Component::Normal(seg)],
                            )) {
                                return true;
                            }
                            record_cli_fs_access(&resolved);
                            match std::fs::symlink_metadata(&resolved) {
                                Ok(meta) => {
                                    let is_link = meta.file_type().is_symlink() || {
                                        #[cfg(windows)]
                                        {
                                            use std::os::windows::fs::MetadataExt;
                                            (meta.file_attributes() & 0x0400) != 0
                                        }
                                        #[cfg(not(windows))]
                                        {
                                            false
                                        }
                                    };
                                    if is_link {
                                        record_cli_fs_access(&resolved);
                                        if let Ok(raw_target) = std::fs::read_link(&resolved) {
                                            hops += 1;
                                            if hops > MAX_GUARD_ALIAS_HOPS {
                                                return false;
                                            }
                                            let cleaned =
                                                strip_device_prefix_preserve_native_path(&raw_target);
                                            let mut rebuilt = if cleaned.is_absolute() {
                                                cleaned
                                            } else {
                                                parent.join(cleaned)
                                            };
                                            for tail_comp in &components[idx + 1..] {
                                                if !matches!(tail_comp, std::path::Component::CurDir)
                                                {
                                                    rebuilt.push(tail_comp);
                                                }
                                            }
                                            if matches_path(&rebuilt) {
                                                return true;
                                            }
                                            let rebuilt_str = rebuilt.to_string_lossy();
                                            if let Some(wsl_offline) =
                                                check_wsl_policy_lexical(&rebuilt_str)
                                            {
                                                return wsl_offline;
                                            }
                                            expanded = Some(rebuilt);
                                            break;
                                        }
                                    }
                                }
                                Err(_) => {
                                    return matches_path(&build_canon(&parent, &components[idx..]));
                                }
                            }
                        }
                    }
                }
                match expanded {
                    Some(next) => {
                        if matches_path(&next) {
                            return true;
                        }
                        let next_str = next.to_string_lossy();
                        if let Some(wsl_offline) = check_wsl_policy_lexical(&next_str) {
                            return wsl_offline;
                        }
                        current = next;
                    }
                    None => return false,
                }
            }
        });
        if matched {
            return true;
        }
    }

    false
}

fn is_slot_absent_io_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_FILE_NOT_FOUND (2), ERROR_PATH_NOT_FOUND (3), ERROR_DIRECTORY (267).
        matches!(err.raw_os_error(), Some(2 | 3 | 267))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn resolve_cli_link_target_lexical(link_path: &Path, raw_target: &Path) -> PathBuf {
    use std::path::Component;

    let native_target = strip_device_prefix_preserve_native_path(raw_target);
    let joined = if native_target.is_absolute() {
        native_target
    } else if let Some(parent) = link_path.parent() {
        parent.join(native_target)
    } else {
        native_target
    };

    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Component-aware non-waking slot presence probe for legacy undeploy receipts.
/// Validates each intermediate ancestor hop before calling `symlink_metadata`
/// so intermediate symlinks/junctions into offline or stopped WSL roots are
/// never traversed, keeps the leaf unfollowed so dangling links report
/// `Present` before removal and `Absent` after, and keeps offline/loop/I/O
/// errors distinct as `Unverified`.
fn probe_slot_presence_non_waking(path: &Path) -> NonWakingSlotPresence {
    use std::collections::HashSet;
    use std::path::Component;

    const MAX_LINK_HOPS: usize = 16;

    if is_cli_offline_or_stopped_wsl_path(path) {
        return NonWakingSlotPresence::Unverified;
    }

    let mut current = path.to_path_buf();
    let mut hops_used = 0usize;
    let mut visited_expansions: HashSet<String> = HashSet::new();

    loop {
        if is_cli_offline_or_stopped_wsl_path(&current) {
            return NonWakingSlotPresence::Unverified;
        }

        let components: Vec<Component<'_>> = current.components().collect();
        let Some(last_normal_idx) = components
            .iter()
            .rposition(|c| matches!(c, Component::Normal(_)))
        else {
            record_cli_fs_access(&current);
            return match std::fs::symlink_metadata(&current) {
                Ok(_) => NonWakingSlotPresence::Present,
                Err(err) if is_slot_absent_io_error(&err) => NonWakingSlotPresence::Absent,
                Err(_) => NonWakingSlotPresence::Unverified,
            };
        };

        let mut resolved = PathBuf::new();
        let mut expanded_next: Option<PathBuf> = None;

        for (idx, comp) in components.iter().enumerate() {
            match comp {
                Component::Prefix(_) | Component::RootDir => resolved.push(comp),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !resolved.pop() {
                        resolved.push(comp);
                    }
                }
                Component::Normal(seg) => {
                    resolved.push(seg);
                    if is_cli_offline_or_stopped_wsl_path(&resolved) {
                        return NonWakingSlotPresence::Unverified;
                    }

                    let is_last = idx == last_normal_idx
                        && components[idx + 1..]
                            .iter()
                            .all(|c| matches!(c, Component::CurDir));

                    record_cli_fs_access(&resolved);
                    let meta = match std::fs::symlink_metadata(&resolved) {
                        Ok(meta) => meta,
                        Err(err) if is_slot_absent_io_error(&err) => {
                            return NonWakingSlotPresence::Absent;
                        }
                        Err(_) => return NonWakingSlotPresence::Unverified,
                    };

                    if is_last {
                        return NonWakingSlotPresence::Present;
                    }

                    #[cfg(windows)]
                    let is_link = {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                            match sync_engine::entry_kind(&resolved) {
                                Ok(
                                    sync_engine::EntryKind::Symlink
                                    | sync_engine::EntryKind::Junction,
                                ) => true,
                                Ok(_) => false,
                                Err(_) => return NonWakingSlotPresence::Unverified,
                            }
                        } else {
                            false
                        }
                    };
                    #[cfg(not(windows))]
                    let is_link = meta.file_type().is_symlink();

                    if is_link {
                        let mut tail = PathBuf::new();
                        for tail_comp in &components[idx + 1..] {
                            tail.push(tail_comp);
                        }
                        let visit_key = format!(
                            "{}\0{}",
                            app_lib::core::target_registry::normalize_platform_dir_key(
                                &resolved.to_string_lossy()
                            ),
                            tail.to_string_lossy()
                        );
                        hops_used += 1;
                        if hops_used > MAX_LINK_HOPS || !visited_expansions.insert(visit_key) {
                            return NonWakingSlotPresence::Unverified;
                        }

                        record_cli_fs_access(&resolved);
                        let raw_target = match std::fs::read_link(&resolved) {
                            Ok(t) => t,
                            Err(err) if is_slot_absent_io_error(&err) => {
                                return NonWakingSlotPresence::Absent;
                            }
                            Err(_) => return NonWakingSlotPresence::Unverified,
                        };
                        if is_cli_offline_or_stopped_wsl_path(&raw_target) {
                            return NonWakingSlotPresence::Unverified;
                        }

                        let mut rebuilt = resolve_cli_link_target_lexical(&resolved, &raw_target);
                        if is_cli_offline_or_stopped_wsl_path(&rebuilt) {
                            return NonWakingSlotPresence::Unverified;
                        }
                        rebuilt.push(&tail);
                        if is_cli_offline_or_stopped_wsl_path(&rebuilt) {
                            return NonWakingSlotPresence::Unverified;
                        }
                        expanded_next = Some(rebuilt);
                        break;
                    }

                    if !meta.file_type().is_dir() {
                        return NonWakingSlotPresence::Absent;
                    }
                }
            }
        }

        match expanded_next {
            Some(next) => current = next,
            None => return NonWakingSlotPresence::Unverified,
        }
    }
}

fn run_skill_target_undeploy(
    store: &SkillStore,
    references: &[String],
    requested_agents: &[String],
    requested_targets: &[String],
    opts: TargetUndeployOptions,
) -> anyhow::Result<SkillTargetUndeployReport> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        run_skill_target_undeploy_in_pass(
            store,
            references,
            requested_agents,
            requested_targets,
            opts,
        )
    })
}

fn run_skill_target_undeploy_in_pass(
    store: &SkillStore,
    references: &[String],
    requested_agents: &[String],
    requested_targets: &[String],
    opts: TargetUndeployOptions,
) -> anyhow::Result<SkillTargetUndeployReport> {
    let skills = resolve_skill_references(store, references)?;
    let skill_ids: Vec<String> = skills.iter().map(|skill| skill.id.clone()).collect();
    let resolved_targets = resolve_unique_deploy_targets(store, requested_targets)?;
    let preflight_agents = if requested_agents.is_empty() {
        Vec::new()
    } else {
        let existing_targets = store.get_all_targets()?;
        select_agent_keys_for_removal(store, requested_agents, &skill_ids, &existing_targets)?
    };
    let remaining_agents =
        filter_agents_not_covered_by_targets(store, preflight_agents, &resolved_targets);

    let mut undeployed = Vec::new();
    let mut failed = Vec::new();
    let mut changed_count = 0usize;

    // Share one read-only physical-path cache across unified-target dry-run
    // planning, or one continuous `RepoLock` + fresh post-lock cache per target
    // batch in live mode, dropping both before any legacy `--agent` work
    // (`CODEX-SMD1J-1`, `CODEX-SMD1J-4`, `AGY-SMD1J-2`).
    let run_target_skills = |target_id: &str,
                             undeployed: &mut Vec<app_lib::core::target_deploy::TargetUndeployOutcome>,
                             failed: &mut Vec<SkillTargetUndeployFailure>,
                             changed_count: &mut usize| {
        for skill in &skills {
            match target_deploy_cmd::undeploy_skill_from_target_internal(
                store,
                &skill.id,
                target_id,
                opts.clone(),
            ) {
                Ok(outcome) => {
                    if outcome.changed {
                        *changed_count += 1;
                        if !opts.dry_run {
                            store.log_audit(
                                AuditDraft::new("undeploy")
                                    .skill(outcome.skill_id.clone(), outcome.skill_name.clone())
                                    .tool(outcome.target_id.clone())
                                    .ok(),
                            );
                        }
                    }
                    undeployed.push(outcome);
                }
                Err(err) => {
                    failed.push(SkillTargetUndeployFailure {
                        skill_id: skill.id.clone(),
                        target_id: target_id.to_string(),
                        message: err.to_string(),
                    });
                }
            }
        }
    };

    if !resolved_targets.is_empty() && !skills.is_empty() {
        if opts.dry_run {
            let _ = app_lib::core::target_deploy::with_target_undeploy_batch_scope(
                true,
                "undeploy skills from target",
                || {
                    for (target, _) in &resolved_targets {
                        run_target_skills(&target.id, &mut undeployed, &mut failed, &mut changed_count);
                    }
                },
            );
        } else {
            for (target, _) in &resolved_targets {
                if let Err(err) = app_lib::core::target_deploy::with_target_undeploy_batch_scope(
                    false,
                    "undeploy skills from target",
                    || {
                        run_target_skills(
                            &target.id,
                            &mut undeployed,
                            &mut failed,
                            &mut changed_count,
                        )
                    },
                ) {
                    for skill in &skills {
                        failed.push(SkillTargetUndeployFailure {
                            skill_id: skill.id.clone(),
                            target_id: target.id.clone(),
                            message: err.to_string(),
                        });
                    }
                }
            }
        }
    }

    // Execute remaining `--agent` destinations per `(agent, skill)` pair so
    // partial undeploy successes inside a mixed `--target` + `--agent` batch
    // are accurately recorded in `undeployed`, `changed_count`, and
    // `agent_report` (`CODEX-W8-W2-16`).
    let agent_report = if remaining_agents.is_empty() {
        None
    } else {
        let mut agent_changed_pairs = 0usize;
        let mut agent_failed_pairs = 0usize;
        let mut agent_preserved = Vec::new();
        let mut agent_conversions = Vec::new();
        let adapters_by_key: std::collections::HashMap<
            String,
            app_lib::core::tool_adapters::ToolAdapter,
        > = app_lib::core::tool_adapters::all_tool_adapters(store)
            .into_iter()
            .map(|a| (a.key.clone(), a))
            .collect();

        for agent_key in &remaining_agents {
            let target_id = app_lib::core::target_registry::global_target_id(agent_key);
            let target_display_name = adapters_by_key
                .get(agent_key)
                .map(|a| a.display_name.clone())
                .unwrap_or_else(|| agent_key.clone());

            for skill in &skills {
                let existing_rows: Vec<_> = store
                    .get_targets_for_skill(&skill.id)
                    .ok()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| row.tool == *agent_key)
                    .collect();
                let existing_row = existing_rows.first().cloned();
                let slug = app_lib::core::skill_identity::folder_slug_from_path(
                    &skill.central_path,
                    &skill.name,
                );

                // Skip disk presence probes in dry-run previews so legacy rows
                // never stat placements or follow intermediate directory links
                // during preview (`CODEX-W8-W2-16`).
                let (had_db_record_before, pre_presence) = if opts.dry_run {
                    (false, Vec::new())
                } else {
                    let presence: Vec<(String, NonWakingSlotPresence)> = existing_rows
                        .iter()
                        .map(|row| {
                            (
                                row.target_path.clone(),
                                probe_slot_presence_non_waking(Path::new(&row.target_path)),
                            )
                        })
                        .collect();
                    (!existing_rows.is_empty(), presence)
                };

                match run_skill_deployment(
                    store,
                    std::slice::from_ref(&skill.id),
                    std::slice::from_ref(agent_key),
                    false,
                    opts.dry_run,
                ) {
                    Ok(pair_report) => {
                        let (removed_from_disk, removed_db_record, pair_changed) = if opts.dry_run {
                            (false, false, pair_report.changed_pairs > 0)
                        } else {
                            let has_db_record_after = store
                                .get_targets_for_skill(&skill.id)
                                .ok()
                                .is_some_and(|rows| rows.iter().any(|row| row.tool == *agent_key));
                            let removed_db = had_db_record_before && !has_db_record_after;
                            let removed_disk = had_db_record_before
                                && pre_presence
                                    .iter()
                                    .any(|(_, status)| *status == NonWakingSlotPresence::Present)
                                && pre_presence.iter().all(|(path, status)| {
                                    *status != NonWakingSlotPresence::Present
                                        || probe_slot_presence_non_waking(Path::new(path))
                                            == NonWakingSlotPresence::Absent
                                });
                            let changed = removed_disk || removed_db;
                            (removed_disk, removed_db, changed)
                        };
                        let pair_delta = usize::from(pair_changed);
                        agent_changed_pairs += pair_delta;
                        changed_count += pair_delta;
                        agent_preserved.extend(pair_report.preserved);
                        agent_conversions.extend(pair_report.conversions);

                        undeployed.push(app_lib::core::target_deploy::TargetUndeployOutcome {
                            ok: true,
                            dry_run: opts.dry_run,
                            changed: pair_changed,
                            removed_from_disk,
                            removed_db_record,
                            skill_id: skill.id.clone(),
                            skill_name: skill.name.clone(),
                            target_id: target_id.clone(),
                            target_display_name: target_display_name.clone(),
                            target_kind: app_lib::core::target_registry::TargetKind::GlobalAgent,
                            deployment_id: None,
                            relative_path: existing_row.as_ref().map(|_| slug),
                            target_path: existing_row.map(|row| row.target_path),
                        });
                    }
                    Err(err) => {
                        agent_failed_pairs += 1;
                        failed.push(SkillTargetUndeployFailure {
                            skill_id: skill.id.clone(),
                            target_id: target_id.clone(),
                            message: err.to_string(),
                        });
                    }
                }
            }
        }

        Some(SkillDeploymentReport {
            ok: agent_failed_pairs == 0,
            action: "undeploy".to_string(),
            agents: remaining_agents.clone(),
            dry_run: opts.dry_run,
            skill_count: skills.len(),
            pair_count: skills.len() * remaining_agents.len(),
            changed_pairs: agent_changed_pairs,
            skills: skills.iter().map(|s| s.name.clone()).collect(),
            preserved: agent_preserved,
            conversions: agent_conversions,
        })
    };

    let failed_count = failed.len();
    Ok(SkillTargetUndeployReport {
        ok: failed_count == 0,
        action: "undeploy".to_string(),
        dry_run: opts.dry_run,
        skill_count: skills.len(),
        skills: skills.into_iter().map(|s| s.name).collect(),
        targets: resolved_targets.into_iter().map(|(t, _)| t.id).collect(),
        changed_count,
        failed_count,
        agent_report,
        undeployed,
        failed,
    })
}

fn print_skill_target_undeploy_report(report: &SkillTargetUndeployReport, json: bool) {
    if json {
        print_json(report, true);
        return;
    }

    let mode_tag = if report.dry_run { " [dry-run]" } else { "" };
    println!(
        "Undeploy{mode_tag}: {} skill(s) from {} target(s) ({} changed, {} failed)",
        report.skill_count,
        report.targets.len(),
        report.changed_count,
        report.failed_count
    );
    if let Some(ref agent_rep) = report.agent_report {
        println!(
            "  Global agents: {} ({} changed)",
            agent_rep.agents.join(", "),
            agent_rep.changed_pairs
        );
    }
    for item in &report.undeployed {
        let state = if item.changed { "undeploy" } else { "unchanged" };
        let path = item.target_path.as_deref().unwrap_or("(not deployed)");
        println!(
            "  - [{}] {} ({}) -> {}",
            item.target_id, item.skill_name, state, path
        );
    }
    for failure in &report.failed {
        println!(
            "  ! [{}] {} failed: {}",
            failure.target_id, failure.skill_id, failure.message
        );
    }
}

/// A pair rewritten for its mode alone succeeded only if its write returned
/// and its row and the disk now show the new mode: an `ok` row over the link
/// it had before proves nothing (#654). The rest stay on the old mode and are
/// reported, never counted or audited.
fn verify_mode_conversions(
    store: &SkillStore,
    off_mode_pairs: &std::collections::HashSet<(String, String)>,
    written: &std::collections::HashSet<(String, String)>,
    verification: &mut DeploymentVerification,
) -> anyhow::Result<()> {
    if off_mode_pairs.is_empty() {
        return Ok(());
    }
    let mut judge = scenario_service::OffModeJudge::new(store).map_err(map_app_err)?;
    let mut pairs: Vec<&(String, String)> = off_mode_pairs.iter().collect();
    pairs.sort();
    for pair in pairs {
        let (skill_id, agent) = pair;
        if written.contains(pair)
            && scenario_service::deployment_verified(store, &mut judge, skill_id, agent)
        {
            verification.succeeded.insert(pair.clone());
        } else {
            verification.succeeded.remove(pair);
            verification
                .failures
                .push(format!("{skill_id}@{agent}: still on the old mode"));
        }
    }
    Ok(())
}

fn verify_deployment_state(
    store: &SkillStore,
    skill_ids: &[String],
    agent_keys: &[String],
    deployed: bool,
    previous_targets: &[app_lib::core::skill_store::SkillTargetRecord],
) -> anyhow::Result<DeploymentVerification> {
    let current_targets = store.get_all_targets()?;
    let mut failures = Vec::new();
    let mut preserved = Vec::new();
    let mut succeeded = std::collections::HashSet::new();

    for skill_id in skill_ids {
        for agent_key in agent_keys {
            let current = current_targets
                .iter()
                .find(|target| target.skill_id == *skill_id && target.tool == *agent_key);
            if deployed {
                match current.filter(|target| target.status == "ok") {
                    Some(target) => {
                        if let Err(error) = std::fs::symlink_metadata(&target.target_path) {
                            failures.push(format!(
                                "{skill_id}@{agent_key}: target is missing ({error})"
                            ));
                        } else {
                            succeeded.insert((skill_id.clone(), agent_key.clone()));
                        }
                    }
                    None => {
                        failures.push(format!("{skill_id}@{agent_key}: target was not created"))
                    }
                }
                continue;
            }

            if current.is_some() {
                failures.push(format!(
                    "{skill_id}@{agent_key}: target record still exists"
                ));
                continue;
            }

            let mut pair_succeeded = true;
            for previous in previous_targets
                .iter()
                .filter(|target| target.skill_id == *skill_id && target.tool == *agent_key)
            {
                let still_referenced = current_targets
                    .iter()
                    .any(|target| target.target_path == previous.target_path);
                if !still_referenced {
                    match std::fs::symlink_metadata(&previous.target_path) {
                        Ok(_) => {
                            // A path that survived undeploy is a failure only
                            // if it is still our deployment. If something else
                            // took it over, keeping it was the correct call and
                            // reporting it as a failure would train users to
                            // ignore the warning (#363).
                            let preserved_deliberately = !sync_engine::matches_recorded_deployment(
                                Path::new(&previous.target_path),
                                &previous.mode,
                            )
                            .unwrap_or(true);
                            if preserved_deliberately {
                                preserved.push(previous.target_path.clone());
                            } else {
                                pair_succeeded = false;
                                failures.push(format!(
                                    "{skill_id}@{agent_key}: target path still exists"
                                ));
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            pair_succeeded = false;
                            failures.push(format!(
                                "{skill_id}@{agent_key}: cannot verify removal ({error})"
                            ));
                        }
                    }
                }
            }
            if pair_succeeded {
                succeeded.insert((skill_id.clone(), agent_key.clone()));
            }
        }
    }

    Ok(DeploymentVerification {
        succeeded,
        failures,
        preserved,
    })
}

fn export_skill(
    store: &SkillStore,
    reference: &str,
    dest: &Path,
    force: bool,
) -> anyhow::Result<String> {
    let skill = resolve_skill(store, reference)?;
    let source = PathBuf::from(&skill.central_path);

    // `dest` is an arbitrary user-supplied path, so an unguarded export is a
    // recursive delete of whatever they typed (#363) — `--dest ~/Documents`
    // used to wipe it and leave a SKILL.md. Nothing at an export destination
    // is ever "ours", so overwriting has to be asked for explicitly.
    if !force {
        let state = sync_engine::classify_target(dest, Some(&source))
            .with_context(|| format!("Cannot inspect export destination {}", dest.display()))?;
        if state != sync_engine::TargetState::Absent {
            bail!(
                "Export destination {} already exists; refusing to overwrite it. \
                 Choose a path that does not exist, or pass --force to replace it.",
                dest.display()
            );
        }
    }

    let policy = if force {
        sync_engine::ReplacePolicy::UserConfirmed
    } else {
        sync_engine::ReplacePolicy::NoClobber
    };
    sync_engine::sync_skill(&source, dest, sync_engine::SyncMode::Copy, policy)?;
    Ok(dest.to_string_lossy().to_string())
}

fn resolve_skill(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<app_lib::core::skill_store::SkillRecord> {
    let matches: Vec<_> = store
        .get_all_skills()?
        .into_iter()
        .filter(|skill| {
            skill.id == reference
                || skill.name == reference
                || skill.central_path == reference
                || Path::new(&skill.central_path)
                    .file_name()
                    .and_then(|v| v.to_str())
                    == Some(reference)
        })
        .collect();

    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        0 => Err(anyhow!("skill not found: {reference}")),
        _ => Err(anyhow!("skill reference is ambiguous: {reference}")),
    }
}

fn collect_files(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    collect_files_inner(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_files_inner(root: &Path, current: &Path, out: &mut Vec<String>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files_inner(root, &path, out)?;
        } else {
            out.push(path.strip_prefix(root)?.to_string_lossy().to_string());
        }
    }
    Ok(())
}

// ── pin and diff (sm-69q.5) ───────────────────────────────────────────────

#[derive(Debug, Serialize)]
struct PinReport {
    ok: bool,
    skill_id: String,
    name: String,
    #[serde(flatten)]
    pin: pinning::PinState,
}

impl PinReport {
    fn new(skill: &app_lib::core::skill_store::SkillRecord, pin: pinning::PinState) -> Self {
        Self {
            ok: true,
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            pin,
        }
    }
}

impl UpdateReport {
    /// Only batch pins set the legacy flag. A named pin carries its refusal message.
    fn pinned(skill: &app_lib::core::skill_store::SkillRecord, refusal: Option<String>) -> Self {
        Self {
            pinned: refusal.is_none(),
            error: refusal,
            ..Self::new(skill, UpdateOutcome::Pinned)
        }
    }

    fn new(skill: &app_lib::core::skill_store::SkillRecord, outcome: UpdateOutcome) -> Self {
        Self {
            skill_id: skill.id.clone(),
            name: skill.name.clone(),
            source_type: skill.source_type.clone(),
            outcome,
            refreshed: false,
            error: None,
            skipped: outcome == UpdateOutcome::Skipped,
            update_status: skill.update_status.clone(),
            suggested_sources: Vec::new(),
            held_back_removals: Vec::new(),
            pinned: false,
            overwrites: HeldOverwrites::default(),
        }
    }

    /// `--all` passes over a skill in a source state: only the owner's own
    /// act ends one (sm-2eo.4).
    fn passed_over(skill: &app_lib::core::skill_store::SkillRecord, state: UpdateOutcome) -> Self {
        Self {
            skipped: true,
            error: skill.last_check_error.clone(),
            ..Self::new(skill, state)
        }
    }

    /// Completes the report from the skill as the attempt left it.
    fn with_source_state(mut self, store: &SkillStore) -> Self {
        let Ok(Some(skill)) = store.get_skill_by_id(&self.skill_id) else {
            return self;
        };
        if self.outcome == UpdateOutcome::SourceUnreachable && self.error.is_none() {
            self.error = skill.last_check_error.clone();
        }
        self.suggested_sources = app_lib::core::source_state::switch_suggestions(&skill);
        self.update_status = skill.update_status;
        self
    }
}

#[derive(Debug)]
struct UpdatesNeedOwner {
    count: usize,
    total: usize,
}

impl std::fmt::Display for UpdatesNeedOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Owner action required for {} of {} requested skills. See the per-skill reports.",
            self.count, self.total
        )
    }
}

/// `skills diff`: one subcommand, one flag per view. No flag means
/// `--upstream`.
fn run_diff(
    store: &SkillStore,
    reference: &str,
    local: bool,
    _upstream: bool,
    commits: bool,
    json: bool,
) -> anyhow::Result<()> {
    if local {
        run_diff_local(store, reference, json)
    } else if commits {
        run_diff_commits(store, reference, json)
    } else {
        run_diff_upstream(store, reference, json)
    }
}

/// The library copy against the latest source: the same entries as the app's
/// source-diff view, from the same function.
fn run_diff_upstream(store: &SkillStore, reference: &str, json: bool) -> anyhow::Result<()> {
    let skill = resolve_skill(store, reference)?;
    let diff = cmd::skill_source_diff_internal(store, skill.id, store.proxy_url().as_deref())
        .map_err(map_app_err)?;
    print_json(&diff, json);
    Ok(())
}

/// Upstream commits between the baseline revision and the remote head that
/// touch the skill's directory.
fn run_diff_commits(store: &SkillStore, reference: &str, json: bool) -> anyhow::Result<()> {
    let skill = resolve_skill(store, reference)?;
    let commits = pinning::upstream_commits(store, &skill.id, store.proxy_url().as_deref())
        .map_err(map_app_err)?;
    print_json(&commits, json);
    Ok(())
}

// ── install ───────────────────────────────────────────────────────────────

fn classify_ref(
    reference: &str,
    force_local: bool,
    force_git: bool,
    force_skillssh: bool,
) -> anyhow::Result<InstallKind> {
    if force_local {
        return Ok(InstallKind::Local);
    }
    if force_git {
        return Ok(InstallKind::Git);
    }
    if force_skillssh {
        return parse_skillssh_shorthand(reference);
    }

    if well_known::classify_site_ref(reference)?.is_some() {
        return Ok(InstallKind::WellKnown);
    }

    if reference.starts_with("./")
        || reference.starts_with("../")
        || reference.starts_with('/')
        || reference.starts_with("~/")
    {
        return Ok(InstallKind::Local);
    }

    if reference.contains("://") || reference.starts_with("git@") {
        return Ok(InstallKind::Git);
    }

    if let Some((owner, rest)) = reference.split_once('/') {
        let repo = rest.split(['/', '@']).next().unwrap_or_default();
        let repo_chars = |s: &str| {
            !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
        };
        if repo_chars(owner) && repo_chars(repo) && (repo != rest || !repo.ends_with(".git")) {
            return parse_skillssh_shorthand(reference);
        }
    }
    if reference.ends_with(".git") {
        return Ok(InstallKind::Git);
    }

    bail!(
        "ambiguous ref '{}'; pass --local, --git, or --skillssh to disambiguate",
        reference
    )
}

/// The preset an install adds the skill to, if any. An explicit `--sync` with
/// no preset active is refused before anything is installed: an install that
/// reported success but synced nothing would read as deployed (sm-7ez).
fn resolve_sync_target(store: &SkillStore, target: &SyncTarget) -> anyhow::Result<Option<String>> {
    match target {
        SyncTarget::None => Ok(None),
        SyncTarget::Active => {
            let active = current_preset(store)?.ok_or_else(|| {
                anyhow!("no active preset; pass --sync-preset <preset> instead of --sync")
            })?;
            Ok(Some(active.id))
        }
        SyncTarget::Specific(ref_) => {
            let scenario = resolve_scenario(store, ref_)?;
            Ok(Some(scenario.id))
        }
    }
}

fn run_install(
    store: &SkillStore,
    reference: &str,
    name: Option<&str>,
    kind: InstallKind,
    sync: SyncTarget,
) -> anyhow::Result<InstallReport> {
    let preset_id = resolve_sync_target(store, &sync)?;
    let synced = preset_id.is_some();

    let (skill_id, install_name, central_path, source_type) = match kind {
        InstallKind::Local => install_local_action(store, reference, name, preset_id.as_deref())?,
        InstallKind::Git => install_git_action(store, reference, name, preset_id.as_deref())?,
        InstallKind::Skillssh { source, skill_id } => {
            install_skillssh_action(store, &source, &skill_id, preset_id.as_deref())?
        }
        InstallKind::WellKnown => {
            install_well_known_action(store, reference, name, preset_id.as_deref())?
        }
    };

    Ok(InstallReport {
        ok: true,
        skill_id,
        name: install_name,
        central_path,
        source_type,
        synced,
        preset_id,
    })
}

/// A source with no skill, or several, where `skills install` takes exactly
/// one. It has its own envelope codes so an agent can tell "pick one of these"
/// from a failed command, and the candidates ride along in `details` (24f74cd).
#[derive(Debug)]
struct SkillSelectionError {
    code: &'static str,
    message: String,
    candidates: Vec<SkillCandidate>,
}

#[derive(Debug, Serialize)]
struct SkillCandidate {
    /// The skill's folder relative to the repository root (or the given
    /// folder), with `/` separators; `.` when that root is the skill.
    path: String,
    name: String,
}

impl std::fmt::Display for SkillSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SkillSelectionError {}

/// The one skill folder at `dir`: `dir` itself when it holds a SKILL.md,
/// otherwise its single nested skill. Installing anything else would copy a
/// container of skills into the library as one broken skill. `root` bounds the
/// search and is what reported paths are relative to.
fn single_skill_dir(root: &Path, dir: &Path) -> anyhow::Result<PathBuf> {
    let mut found = installer::source_skill_dirs(root, dir);
    if found.len() == 1 {
        return Ok(found.remove(0));
    }
    if found.is_empty() {
        return Err(SkillSelectionError {
            code: "SKILL_NOT_FOUND",
            message: "no skill found: the source has no folder containing a SKILL.md".to_string(),
            candidates: Vec::new(),
        }
        .into());
    }

    let candidates: Vec<SkillCandidate> = found
        .iter()
        .map(|path| SkillCandidate {
            path: git_fetcher::relative_subpath(root, path)
                .map(|p| p.replace('\\', "/"))
                .unwrap_or_else(|| ".".to_string()),
            name: skill_metadata::parse_skill_md(path).name.unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            }),
        })
        .collect();
    let listed: Vec<&str> = candidates.iter().map(|c| c.path.as_str()).collect();
    Err(SkillSelectionError {
        code: "MULTIPLE_SKILLS_FOUND",
        message: format!(
            "the source holds {} skills; install one at a time by pointing at its folder \
             (on GitHub: https://github.com/<owner>/<repo>/tree/<branch>/<path>): {}",
            candidates.len(),
            listed.join(", ")
        ),
        candidates,
    }
    .into())
}

/// The one skill in the archive at `archive`, extracted into a staging
/// folder that is removed when the returned guard is dropped. An archive
/// holds exactly one skill, as a folder must, with the same refusals and
/// candidate paths relative to its root (sm-1pg.3 A8).
fn single_archive_skill(archive: &Path) -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
    let staging = tempfile::tempdir().context("failed to create a folder to extract the archive in")?;
    installer::extract_archive(archive, staging.path())
        .with_context(|| format!("failed to extract {}", archive.display()))?;
    let skill_dir = single_skill_dir(staging.path(), staging.path())?;
    Ok((staging, skill_dir))
}

fn install_local_action(
    store: &SkillStore,
    reference: &str,
    name: Option<&str>,
    active_scenario: Option<&str>,
) -> anyhow::Result<(String, String, String, String)> {
    let path = expand_path(reference)?;
    if !path.exists() {
        bail!("local path does not exist: {}", path.display());
    }
    // A folder or an archive must be one skill. The skill's record names the
    // folder chosen, or the archive (its staging folder goes when this does).
    let mut _staging = None;
    let (skill_dir, source) = if path.is_file() && installer::is_skill_archive_path(&path) {
        let (staging, skill_dir) = single_archive_skill(&path)?;
        _staging = Some(staging);
        (skill_dir, path)
    } else if path.is_dir() {
        let skill_dir = single_skill_dir(&path, &path)?;
        (skill_dir.clone(), skill_dir)
    } else {
        (path.clone(), path)
    };

    let _lock = RepoLock::acquire_foreground("cli install local")?;
    let result = installer::install_from_local(&skill_dir, name)?;
    let metadata = cmd::InstallSourceMetadata {
        source_type: "local".to_string(),
        source_ref: Some(source.to_string_lossy().to_string()),
        source_ref_resolved: None,
        source_subpath: None,
        source_branch: None,
        source_revision: None,
        remote_revision: None,
        update_status: "local_only".to_string(),
    };
    let central_path = result.central_path.to_string_lossy().to_string();
    let install_name = result.name.clone();
    let skill_id = cmd::store_installed_skill_unlocked(store, &result, &metadata, active_scenario)
        .map_err(map_app_err)?;
    Ok((skill_id, install_name, central_path, "local".to_string()))
}

fn install_git_action(
    store: &SkillStore,
    repo_url: &str,
    name: Option<&str>,
    active_scenario: Option<&str>,
) -> anyhow::Result<(String, String, String, String)> {
    git_fetcher::validate_git_url(repo_url)?;
    let proxy_url = store.proxy_url();
    let parsed = git_fetcher::parse_git_source_resolved(repo_url, proxy_url.as_deref());
    let cancel = Arc::new(AtomicBool::new(false));
    let temp_dir = git_fetcher::clone_repo_ref_scoped(
        &parsed.clone_url,
        parsed.branch.as_deref(),
        parsed.subpath.as_deref(),
        Some(&cancel),
        proxy_url.as_deref(),
        None,
    )?;
    let result = (|| -> anyhow::Result<(String, String, String)> {
        let _lock = RepoLock::acquire_foreground("cli install git")?;
        let resolved = cmd::resolve_skill_dir(&temp_dir, parsed.subpath.as_deref(), None)
            .map_err(map_app_err)?;
        let skill_dir = single_skill_dir(&temp_dir, &resolved)?;
        let revision = git_fetcher::get_head_revision(&temp_dir)?;
        let install_result = installer::install_from_git_dir(&skill_dir, name)?;
        let metadata = cmd::InstallSourceMetadata {
            source_type: "git".to_string(),
            source_ref: Some(parsed.original_url.clone()),
            source_ref_resolved: Some(parsed.clone_url.clone()),
            source_subpath: git_fetcher::relative_subpath(&temp_dir, &skill_dir),
            source_branch: parsed.branch.clone(),
            source_revision: Some(revision.clone()),
            remote_revision: Some(revision),
            update_status: "up_to_date".to_string(),
        };
        let central_path = install_result.central_path.to_string_lossy().to_string();
        let install_name = install_result.name.clone();
        let skill_id =
            cmd::store_installed_skill_unlocked(store, &install_result, &metadata, active_scenario)
                .map_err(map_app_err)?;
        Ok((skill_id, install_name, central_path))
    })();
    git_fetcher::cleanup_temp(&temp_dir);
    let (skill_id, install_name, central_path) = result?;
    Ok((skill_id, install_name, central_path, "git".to_string()))
}

fn install_skillssh_action(
    store: &SkillStore,
    source: &str,
    skill_id_field: &str,
    active_scenario: Option<&str>,
) -> anyhow::Result<(String, String, String, String)> {
    let proxy_url = store.proxy_url();
    let repo_url = format!("https://github.com/{}.git", skillssh_api::encoded_repo_path(source)?);
    let cancel = Arc::new(AtomicBool::new(false));
    let temp_dir =
        git_fetcher::clone_repo_ref(&repo_url, None, Some(&cancel), proxy_url.as_deref())?;
    let result = (|| -> anyhow::Result<(String, String, String)> {
        let _lock = RepoLock::acquire_foreground("cli install skillssh")?;
        let skill_dir =
            cmd::resolve_skill_dir(&temp_dir, None, Some(skill_id_field)).map_err(map_app_err)?;
        let revision = git_fetcher::get_head_revision(&temp_dir)?;
        let source_ref = format!("{}/{}", source, skill_id_field);
        let (install_name, destination) =
            cmd::resolve_skillssh_install_target(store, &source_ref, skill_id_field)
                .map_err(map_app_err)?;
        let install_result =
            installer::install_skill_dir_to_destination(&skill_dir, &install_name, &destination)?;
        let metadata = cmd::InstallSourceMetadata {
            source_type: "skillssh".to_string(),
            source_ref: Some(source_ref),
            source_ref_resolved: Some(repo_url.clone()),
            source_subpath: git_fetcher::relative_subpath(&temp_dir, &skill_dir),
            source_branch: None,
            source_revision: Some(revision.clone()),
            remote_revision: Some(revision),
            update_status: "up_to_date".to_string(),
        };
        let central_path = install_result.central_path.to_string_lossy().to_string();
        let skill_id =
            cmd::store_installed_skill_unlocked(store, &install_result, &metadata, active_scenario)
                .map_err(map_app_err)?;
        Ok((skill_id, install_name, central_path))
    })();
    git_fetcher::cleanup_temp(&temp_dir);
    let (skill_id, install_name, central_path) = result?;
    Ok((skill_id, install_name, central_path, "skillssh".to_string()))
}

fn install_well_known_action(
    store: &SkillStore,
    site_url: &str,
    name: Option<&str>,
    active_scenario: Option<&str>,
) -> anyhow::Result<(String, String, String, String)> {
    let downloaded = well_known::download_site_skill(site_url, store.proxy_url().as_deref())?;
    let result = (|| -> anyhow::Result<(String, String, String)> {
        let _lock = RepoLock::acquire_foreground("cli install website skill")?;
        let (skill_id, install_result) = cmd::install_site_skill_dir(
            store,
            site_url,
            &downloaded.skill_dir,
            name,
            &downloaded.resolved_url,
            downloaded.revision.clone(),
            active_scenario,
        )
        .map_err(map_app_err)?;
        let central_path = install_result.central_path.to_string_lossy().to_string();
        Ok((skill_id, install_result.name, central_path))
    })();
    well_known::cleanup_temp(&downloaded.temp_dir);
    let (skill_id, install_name, central_path) = result?;
    Ok((
        skill_id,
        install_name,
        central_path,
        "well-known".to_string(),
    ))
}

/// Parse `owner/repo`, `owner/repo@skill`, or `owner/repo/skill` into
/// (source = "owner/repo", skill_id) — matching SkillsMP / install_from_skillssh.
fn parse_skillssh_shorthand(s: &str) -> anyhow::Result<InstallKind> {
    let (owner, rest) = s.split_once('/').context("Expected a skills.sh owner/repo")?;
    let (repo, skill_id) = rest.split_once(['/', '@']).unwrap_or((rest, rest));
    let source = format!("{owner}/{repo}");
    skillssh_api::encoded_repo_path(&source)?;
    skillssh_api::validate_install_id(skill_id)?;
    Ok(InstallKind::Skillssh { source, skill_id: skill_id.to_owned() })
}

#[cfg(test)]
mod marketplace_install_tests {
    use super::*;

    #[test]
    fn forced_and_inferred_installs_validate_the_original_id() {
        for forced in [false, true] {
            for raw in ["demo ", "demo\n", "CON", "a/b"] {
                assert!(classify_ref(&format!("o/r@{raw}"), false, false, forced).is_err());
            }
            for raw in ["é #50%2F@", "x@y", "skill.git"] {
                for separator in ['@', '/'] {
                    let kind = classify_ref(&format!("o/r{separator}{raw}"), false, false, forced).unwrap();
                    assert!(matches!(kind, InstallKind::Skillssh { source, skill_id } if source == "o/r" && skill_id == raw));
                }
            }
        }
        assert!(matches!(classify_ref("o/r.git", false, false, false).unwrap(), InstallKind::Git));
    }
}

fn expand_path(s: &str) -> anyhow::Result<PathBuf> {
    if let Some(rest) = s.strip_prefix("~/") {
        let home = dirs_home()?;
        return Ok(home.join(rest));
    }
    if s == "~" {
        return dirs_home();
    }
    Ok(PathBuf::from(s))
}

fn dirs_home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME env var not set"))
}

// ── update / check ────────────────────────────────────────────────────────

fn run_update(
    store: &SkillStore,
    reference: Option<&str>,
    all: bool,
) -> anyhow::Result<Vec<UpdateReport>> {
    use app_lib::core::skill_update_merge::MergeMode;
    let targets = select_skill_ids(store, reference, all)?;
    let proxy_url = store.proxy_url();
    // A named update may merge local changes. A batch cannot approve a merge.
    let merge = if all {
        MergeMode::Never
    } else {
        MergeMode::WhenLocallyChanged
    };
    let mut reports = Vec::new();

    for skill in targets {
        if all || matches!(skill.source_type.as_str(), "git" | "skillssh") {
            if let Err(refusal) = pinning::refuse_update_if_pinned(&skill) {
                let report = UpdateReport::pinned(&skill, (!all).then_some(refusal.message));
                reports.push(report.with_source_state(store));
                continue;
            }
        }
        if let Some(state) = UpdateOutcome::from_source_state(&skill.update_status).filter(|_| all) {
            reports.push(UpdateReport::passed_over(&skill, state).with_source_state(store));
            continue;
        }
        // A local skill with no source folder (kept as local, sm-2eo.4) has
        // nothing to refresh it from: skipped, not failed.
        if source_state::has_no_source(&skill) {
            let reason = format!("{} is a local skill with no source folder; there is nothing to update it from", skill.name);
            reports.push(UpdateReport {
                error: (!all).then_some(reason),
                ..UpdateReport::new(&skill, UpdateOutcome::Skipped)
            });
            continue;
        }

        let result = match skill.source_type.as_str() {
            "git" | "skillssh" => {
                #[cfg(test)]
                adapted_skills_tests::update_outcomes::pin_after_precheck(store, &skill.id);
                let outcome =
                    cmd::update_git_skill_with(store, &skill.id, proxy_url.as_deref(), None, None, merge);
                outcome.map(|r| UpdateReport {
                    refreshed: r.content_changed,
                    held_back_removals: removal_paths(&r.pending_removals),
                    overwrites: HeldOverwrites::of(&r),
                    ..UpdateReport::new(&skill, UpdateOutcome::from_git_update(&r))
                })
            }
            "local" | "import" => {
                let outcome = cmd::reimport_local_skill_internal(store, &skill.id, None);
                outcome.map(|r| UpdateReport {
                    refreshed: r.content_changed,
                    held_back_removals: removal_paths(&r.pending_removals),
                    ..UpdateReport::new(&skill, UpdateOutcome::from_reimport(&r))
                })
            }
            _ if all => Ok(UpdateReport::new(&skill, UpdateOutcome::Skipped)),
            other => Err(AppError::invalid_input(format!(
                "source type '{other}' cannot be refreshed"
            ))),
        };
        let report = match result {
            Ok(report) => report,
            Err(err) if err.kind == app_lib::core::error::ErrorKind::SkillPinned => {
                UpdateReport::pinned(&skill, (!all).then_some(err.message))
            }
            Err(err) => UpdateReport {
                error: Some(err.message),
                ..UpdateReport::new(&skill, UpdateOutcome::Failed)
            },
        };
        reports.push(report.with_source_state(store));
    }
    Ok(reports)
}

fn removal_paths(removals: &[cmd::PendingRemoval]) -> Vec<String> {
    removals
        .iter()
        .map(|p| format!("{}: {}", p.location, p.path))
        .collect()
}

fn run_check(
    store: &SkillStore,
    reference: Option<&str>,
    all: bool,
    force: bool,
) -> anyhow::Result<Vec<CheckReport>> {
    let targets = select_skill_ids(store, reference, all)?;
    let proxy_url = store.proxy_url();
    let mut reports = Vec::new();

    for skill in targets {
        // Local and import skills are compared with their source folder, as the
        // app does (#590). Website snapshots and local skills with no source
        // folder have nothing to compare against, and checks leave a source
        // state alone (sm-2eo.4).
        let checkable = matches!(
            skill.source_type.as_str(),
            "git" | "skillssh" | "local" | "import"
        ) && !source_state::has_no_source(&skill);
        if !checkable || source_state::is_source_state(&skill.update_status) {
            reports.push(CheckReport {
                skill_id: skill.id.clone(),
                name: skill.name.clone(),
                source_type: skill.source_type.clone(),
                update_status: skill.update_status.clone(),
                last_check_error: skill.last_check_error.clone(),
                skipped: true,
                pinned: false,
                watched: WatchedCheck::default(),
            });
            continue;
        }
        // A local check only reads the disk, so the cache that spares remote
        // round-trips must not answer for it.
        let force = force || matches!(skill.source_type.as_str(), "local" | "import");
        let report =
            match cmd::check_skill_update_internal(store, &skill.id, force, proxy_url.as_deref()) {
                Ok(dto) => CheckReport {
                    skill_id: dto.id,
                    name: dto.name,
                    source_type: dto.source_type,
                    update_status: dto.update_status,
                    last_check_error: dto.last_check_error,
                    skipped: false,
                    pinned: false,
                    watched: WatchedCheck::default(),
                },
                Err(e) => CheckReport {
                    skill_id: skill.id.clone(),
                    name: skill.name.clone(),
                    source_type: skill.source_type.clone(),
                    update_status: failed_check_status(store, &skill.id),
                    last_check_error: Some(e.message.clone()),
                    skipped: false,
                    pinned: false,
                    watched: WatchedCheck::default(),
                },
            };
        reports.push(report);
    }

    // Watched upstreams are checked for every skill, whatever its source type.
    for report in &mut reports {
        report.watched = watched_check(&report.skill_id, proxy_url.as_deref());
        report.pinned = pinning::holds_for(&report.skill_id, &report.source_type); // sm-69q.5
    }

    Ok(reports)
}

/// The status a failed check leaves: `source_unreachable` when it could not
/// reach the repository and recorded that, otherwise `error`.
fn failed_check_status(store: &SkillStore, skill_id: &str) -> String {
    store
        .get_skill_by_id(skill_id)
        .ok()
        .flatten()
        .map(|skill| skill.update_status)
        .filter(|status| source_state::is_source_state(status))
        .unwrap_or_else(|| "error".to_string())
}

fn select_skill_ids(
    store: &SkillStore,
    reference: Option<&str>,
    all: bool,
) -> anyhow::Result<Vec<app_lib::core::skill_store::SkillRecord>> {
    if let Some(r) = reference {
        if all {
            bail!("pass either a ref or --all, not both");
        }
        Ok(vec![resolve_skill(store, r)?])
    } else if all {
        Ok(store.get_all_skills()?)
    } else {
        bail!("pass a skill ref or --all")
    }
}

// ── remove ────────────────────────────────────────────────────────────────

fn run_remove(
    store: &SkillStore,
    references: &[String],
    yes: bool,
    dry_run: bool,
) -> anyhow::Result<RemoveReport> {
    if references.is_empty() {
        bail!("no skill ref provided");
    }
    let mut ids = Vec::new();
    let mut failed = Vec::new();
    for r in references {
        match resolve_skill(store, r) {
            Ok(skill) => match cmd::library_dir(&skill.central_path) {
                Ok(_) => ids.push(skill.id),
                Err(e) => failed.push(format!("{r}: {e}")),
            },
            Err(e) => failed.push(format!("{r}: {e}")),
        }
    }

    // Before the dry run returns: a preview must fail exactly where the real
    // run would (24f74cd), including for a skill recorded outside the
    // library, which the real run never deletes (sm-1pg.3 A7).
    if !failed.is_empty() {
        bail!("could not remove every skill: {}", failed.join("; "));
    }
    if dry_run {
        return Ok(RemoveReport {
            ok: true,
            deleted: ids.len(),
            failed,
            dry_run: true,
        });
    }
    if !yes {
        bail!("refusing to delete {} skill(s) without --yes", ids.len());
    }

    let result = cmd::delete_managed_skills_by_ids(store, &ids).map_err(map_app_err)?;
    for missing in result.failed {
        match result.failure_reasons.iter().find(|f| f.skill_id == missing) {
            Some(kept) => failed.push(format!("{missing}: {}", kept.reason)),
            None => failed.push(format!("{missing}: not found")),
        }
    }
    // sm-69q.21: a skill kept because its folder could not be moved is an error
    // (exit 1), not a quiet entry in an `ok: true` report.
    if !result.failure_reasons.is_empty() {
        bail!(
            "removed {}, kept {}: {}",
            result.deleted,
            result.failure_reasons.len(),
            failed.join("; ")
        );
    }
    Ok(RemoveReport {
        ok: true,
        deleted: result.deleted,
        failed,
        dry_run: false,
    })
}

// ── enable / disable ──────────────────────────────────────────────────────

fn run_deprecated_set_enabled(
    store: &SkillStore,
    references: &[String],
    requested_enabled: bool,
) -> anyhow::Result<Vec<DeprecatedEnableReport>> {
    if references.is_empty() {
        bail!("no skill ref provided");
    }
    let mut reports = Vec::new();
    for r in references {
        let skill = resolve_skill(store, r)?;
        // `skills enable` repairs legacy enabled=false rows; `skills disable`
        // is a true no-op. Flipping enabled to true on disable would be the
        // opposite of what the user asked for.
        let changed = if requested_enabled && !skill.enabled {
            store.update_skill_enabled(&skill.id, true)?;
            true
        } else {
            false
        };
        let enabled_after = if requested_enabled {
            true
        } else {
            skill.enabled
        };
        let message = if requested_enabled {
            "Deprecated compatibility command: use `skills deploy --agent <key>` to make a skill available to an agent."
        } else {
            "Deprecated compatibility command: use `skills undeploy --agent <key>` to remove a skill from an agent."
        };
        reports.push(DeprecatedEnableReport {
            skill_id: skill.id,
            name: skill.name,
            enabled: enabled_after,
            changed,
            deprecated: true,
            message: message.to_string(),
        });
    }
    if reports.iter().any(|report| report.changed) {
        sync_metadata::write_all_from_db(store)?;
    }
    Ok(reports)
}

// ── sync ──────────────────────────────────────────────────────────────────

fn run_sync(
    store: &SkillStore,
    preset_ref: Option<&str>,
    tool_key: Option<&str>,
    dry_run: bool,
) -> anyhow::Result<SyncReport> {
    let preset = match preset_ref {
        Some(s) => resolve_scenario(store, s)?,
        None => {
            let active = current_preset(store)?
                .ok_or_else(|| anyhow!("no active preset; pass --preset"))?;
            store
                .get_all_scenarios()?
                .into_iter()
                .find(|s| s.id == active.id)
                .ok_or_else(|| anyhow!("active preset not found"))?
        }
    };

    let preview =
        scenario_service::preview_scenario_sync(store, &preset.id).map_err(map_app_err)?;

    let filtered: Vec<_> = if let Some(t) = tool_key {
        preview.into_iter().filter(|p| p.tool == t).collect()
    } else {
        preview
    };

    if dry_run {
        let desired = scenario_service::collect_scenario_sync_targets(store, &preset.id)
            .map_err(map_app_err)?;
        let desired: Vec<_> = desired
            .into_iter()
            .filter(|target| tool_key.is_none_or(|tool| target.tool == tool))
            .collect();
        scenario_service::preflight_scenario_sync_targets(store, &desired).map_err(map_app_err)?;
        return Ok(SyncReport {
            ok: true,
            preset_id: preset.id,
            preset_name: preset.name,
            tool: tool_key.map(|s| s.to_string()),
            dry_run: true,
            targets: filtered,
        });
    }

    if let Some(t) = tool_key {
        // Explicit tool-filtered sync without populating retired `active_scenario`
        // (`CODEX-W9-W1-12`): serialize under RepoLock, resolve composed preset
        // skills, and sync ONLY the requested tool.
        let _lock = RepoLock::acquire_foreground("cli skills sync --tool")?;
        store.clear_active_scenario()?;
        let all_targets = scenario_service::collect_scenario_sync_targets(store, &preset.id)
            .map_err(map_app_err)?;
        let desired: Vec<_> = all_targets.into_iter().filter(|tg| tg.tool == t).collect();
        let refusals =
            scenario_service::sync_desired_targets(store, &desired).map_err(map_app_err)?;
        scenario_service::refusals_to_error(refusals).map_err(map_app_err)?;
    } else {
        let refusals =
            scenario_service::apply_scenario_to_default(store, &preset.id).map_err(map_app_err)?;
        scenario_service::refusals_to_error(refusals).map_err(map_app_err)?;
    }

    Ok(SyncReport {
        ok: true,
        preset_id: preset.id,
        preset_name: preset.name,
        tool: tool_key.map(|s| s.to_string()),
        dry_run: false,
        targets: filtered,
    })
}

// ── search ────────────────────────────────────────────────────────────────

fn run_search(
    store: &SkillStore,
    query: &str,
    limit: Option<usize>,
) -> anyhow::Result<Vec<SearchHit>> {
    let proxy_url = store.proxy_url();
    let bounded = limit.unwrap_or(60).clamp(1, 300);
    let hits = skillssh_api::search_skills(query, bounded, proxy_url.as_deref())?;
    Ok(hits
        .into_iter()
        .map(|s| {
            // A source with no `/` is a website, listed under /site/ on skills.sh;
            // that URL is also what `skills install` accepts for it.
            let install_ref = if s.source.contains('/') {
                s.id
            } else {
                s.skills_sh_url.clone()
            };
            SearchHit {
                install_ref,
                name: s.name,
                source: s.source,
                skill_id: s.skill_id,
                installs: s.installs,
                skills_sh_url: s.skills_sh_url,
            }
        })
        .collect())
}

// ── adopt ─────────────────────────────────────────────────────────────────

fn run_adopt(
    store: &SkillStore,
    paths: &[PathBuf],
    git_url: Option<&str>,
    git_subpath: Option<&str>,
    dry_run: bool,
) -> anyhow::Result<AdoptReport> {
    if paths.is_empty() {
        bail!("provide at least one path to scan");
    }
    if git_url.is_some() && paths.len() != 1 {
        bail!("--git-url requires exactly one path");
    }
    if git_subpath.is_some() && git_url.is_none() {
        bail!("--git-subpath requires --git-url");
    }

    // Resolve the source subpath for git-based adopts up front so we fail fast
    // before any filesystem work. parse_git_source pulls a subpath out of GitHub
    // /tree/branch/path URLs; --git-subpath is the explicit override (pass ""
    // to mean "skill lives at the repo root").
    let resolved_git: Option<(String, Option<String>, Option<String>, Option<String>)> =
        if let Some(url) = git_url {
            git_fetcher::validate_git_url(url)?;
            let parsed = git_fetcher::parse_git_source(url);
            let subpath = match git_subpath {
                Some(s) => {
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                }
                None => parsed.subpath.clone(),
            };
            if subpath.is_none() && git_subpath.is_none() {
                bail!(
                    "--git-url has no subpath and --git-subpath was not provided. \
                     Pass --git-subpath \"\" if the skill lives at the repo root, \
                     --git-subpath <path> for a subdirectory, or use a URL like \
                     https://github.com/owner/repo/tree/branch/path/to/skill"
                );
            }
            Some((
                parsed.clone_url,
                subpath,
                parsed.branch,
                Some(url.to_string()),
            ))
        } else {
            None
        };

    // Build exclusion set: existing central paths, sync target paths, canonicals
    let mut excluded: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for skill in store.get_all_skills()? {
        let p = PathBuf::from(&skill.central_path);
        excluded.insert(p.clone());
        if let Ok(c) = p.canonicalize() {
            excluded.insert(c);
        }
    }
    for target in store.get_all_targets()? {
        let p = PathBuf::from(&target.target_path);
        excluded.insert(p.clone());
        if let Ok(c) = p.canonicalize() {
            excluded.insert(c);
        }
    }
    let central_root = central_repo::skills_dir();
    let central_root_canonical = central_root.canonicalize().unwrap_or(central_root.clone());

    let mut candidates: Vec<AdoptCandidate> = Vec::new();
    let mut skipped: Vec<AdoptCandidate> = Vec::new();

    for path in paths {
        let path = expand_path(&path.to_string_lossy())?;
        if !path.is_dir() {
            skipped.push(AdoptCandidate {
                path: path.to_string_lossy().to_string(),
                name: String::new(),
                reason: "not a directory".to_string(),
            });
            continue;
        }

        // If the user pointed directly at a single skill dir, treat it as one
        // candidate rather than scanning its children (which would be the
        // skill's own files/references and miss the SKILL.md at the root).
        if skill_metadata::is_valid_skill_dir(&path) {
            classify_adopt_candidate(
                &path,
                false, // path itself can't be a symlink-into-central in this branch
                &excluded,
                &central_root_canonical,
                &mut candidates,
                &mut skipped,
            );
            continue;
        }

        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let is_symlink = entry.file_type()?.is_symlink();
            classify_adopt_candidate(
                &dir,
                is_symlink,
                &excluded,
                &central_root_canonical,
                &mut candidates,
                &mut skipped,
            );
        }
    }

    // Checked before the dry run returns, so a preview never promises an
    // adoption the real run would refuse (24f74cd).
    if git_url.is_some() && candidates.len() != 1 {
        bail!(
            "--git-url requires exactly one adoptable skill, found {}",
            candidates.len()
        );
    }

    if dry_run {
        return Ok(AdoptReport {
            ok: true,
            dry_run: true,
            adopted: Vec::new(),
            candidates,
            skipped,
        });
    }

    let mut adopted = Vec::new();
    for c in &candidates {
        let dir = PathBuf::from(&c.path);
        let _lock = RepoLock::acquire_foreground("cli adopt")?;
        let result = installer::install_from_local(&dir, None)?;
        let metadata = if let Some((clone_url, subpath, branch, original_url)) = &resolved_git {
            cmd::InstallSourceMetadata {
                source_type: "git".to_string(),
                source_ref: original_url.clone(),
                source_ref_resolved: Some(clone_url.clone()),
                source_subpath: subpath.clone(),
                source_branch: branch.clone(),
                source_revision: None,
                remote_revision: None,
                update_status: "unknown".to_string(),
            }
        } else {
            cmd::InstallSourceMetadata {
                source_type: "local".to_string(),
                source_ref: Some(dir.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                update_status: "local_only".to_string(),
            }
        };
        let central_path = result.central_path.to_string_lossy().to_string();
        let install_name = result.name.clone();
        let source_type = metadata.source_type.clone();
        let skill_id = cmd::store_installed_skill_unlocked(store, &result, &metadata, None)
            .map_err(map_app_err)?;
        adopted.push(InstallReport {
            ok: true,
            skill_id,
            name: install_name,
            central_path,
            source_type,
            synced: false,
            preset_id: None,
        });
    }

    Ok(AdoptReport {
        ok: true,
        dry_run: false,
        adopted,
        candidates: Vec::new(),
        skipped,
    })
}

fn classify_adopt_candidate(
    dir: &Path,
    is_symlink: bool,
    excluded: &std::collections::HashSet<PathBuf>,
    central_root_canonical: &Path,
    candidates: &mut Vec<AdoptCandidate>,
    skipped: &mut Vec<AdoptCandidate>,
) {
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    if excluded.contains(dir) || excluded.contains(&canonical) {
        skipped.push(AdoptCandidate {
            path: dir.to_string_lossy().to_string(),
            name,
            reason: "already managed (in DB or sync target)".to_string(),
        });
        return;
    }

    if is_symlink && canonical.starts_with(central_root_canonical) {
        skipped.push(AdoptCandidate {
            path: dir.to_string_lossy().to_string(),
            name,
            reason: "symlink into central repo (already managed)".to_string(),
        });
        return;
    }

    if !skill_metadata::is_valid_skill_dir(dir) {
        skipped.push(AdoptCandidate {
            path: dir.to_string_lossy().to_string(),
            name,
            reason: "no SKILL.md / skill.md".to_string(),
        });
        return;
    }

    candidates.push(AdoptCandidate {
        path: dir.to_string_lossy().to_string(),
        name,
        reason: "ready".to_string(),
    });
}

// ── tag ───────────────────────────────────────────────────────────────────

fn run_tag(args: TagArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        TagCommand::Add { reference, tags } => {
            let skill = resolve_skill(store, &reference)?;
            let mut current = store
                .get_tags_map()?
                .get(&skill.id)
                .cloned()
                .unwrap_or_default();
            for t in tags {
                let tag = t.trim();
                if !tag.is_empty() && !current.iter().any(|c| c == tag) {
                    current.push(tag.to_string());
                }
            }
            cmd::set_skill_tags_internal(store, &skill.id, &current).map_err(map_app_err)?;
            print_json(
                &TagReport {
                    skill_id: skill.id,
                    name: skill.name,
                    tags: current,
                },
                json,
            );
        }
        TagCommand::Remove { reference, tags } => {
            let skill = resolve_skill(store, &reference)?;
            let mut current = store
                .get_tags_map()?
                .get(&skill.id)
                .cloned()
                .unwrap_or_default();
            current.retain(|c| !tags.iter().any(|t| t.trim() == c));
            cmd::set_skill_tags_internal(store, &skill.id, &current).map_err(map_app_err)?;
            print_json(
                &TagReport {
                    skill_id: skill.id,
                    name: skill.name,
                    tags: current,
                },
                json,
            );
        }
        TagCommand::Set { reference, tags } => {
            let skill = resolve_skill(store, &reference)?;
            cmd::set_skill_tags_internal(store, &skill.id, &tags).map_err(map_app_err)?;
            let current = store
                .get_tags_map()?
                .get(&skill.id)
                .cloned()
                .unwrap_or_default();
            print_json(
                &TagReport {
                    skill_id: skill.id,
                    name: skill.name,
                    tags: current,
                },
                json,
            );
        }
        TagCommand::Rename { old_name, new_name } => {
            let old_name = old_name.trim().to_string();
            let new_name = new_name.trim().to_string();
            let affected =
                cmd::rename_tag_internal(store, &old_name, &new_name).map_err(map_app_err)?;
            print_json(
                &GlobalTagReport {
                    ok: true,
                    tag: old_name,
                    renamed_to: Some(new_name),
                    affected_skills: affected.len(),
                    dry_run: false,
                    deleted: false,
                },
                json,
            );
        }
        TagCommand::Delete { name, yes, dry_run } => {
            let name = name.trim().to_string();
            let affected_skills = store
                .get_tags_map()?
                .values()
                .filter(|tags| tags.iter().any(|tag| tag == &name))
                .count();
            if !dry_run && !yes {
                bail!("refusing to delete tag without --yes");
            }
            if !dry_run {
                cmd::delete_tag_internal(store, &name).map_err(map_app_err)?;
            }
            print_json(
                &GlobalTagReport {
                    ok: true,
                    tag: name,
                    renamed_to: None,
                    affected_skills,
                    dry_run,
                    deleted: !dry_run,
                },
                json,
            );
        }
        TagCommand::List { reference } => {
            if let Some(r) = reference {
                let skill = resolve_skill(store, &r)?;
                let tags = store
                    .get_tags_map()?
                    .get(&skill.id)
                    .cloned()
                    .unwrap_or_default();
                print_json(
                    &TagReport {
                        skill_id: skill.id,
                        name: skill.name,
                        tags,
                    },
                    json,
                );
            } else {
                print_json(&store.get_all_tags()?, json);
            }
        }
        TagCommand::MigrateFacets {
            drop_profile_tags,
            dry_run,
        } => {
            let report = app_lib::commands::curation::apply_tag_facet_migration_internal(
                store,
                None,
                drop_profile_tags,
                dry_run,
            )
            .map_err(map_app_err)?;
            print_json(&report, json);
        }
    }
    Ok(())
}

// ── presets ───────────────────────────────────────────────────────────────

fn run_presets(args: PresetArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        PresetCommand::List => {
            print_json(&list_presets(store)?, json);
            Ok(())
        }
        PresetCommand::Current => preset_bindings_cli::run_presets_current_compat(json),
        PresetCommand::Show { reference } => {
            preset_bindings_cli::run_presets_show(store, &reference, json)
        }
        PresetCommand::Tree { reference } => {
            preset_bindings_cli::run_presets_tree(store, reference.as_deref(), json)
        }
        PresetCommand::Include {
            preset,
            children,
            dry_run,
        } => preset_bindings_cli::run_presets_include(store, &preset, &children, true, dry_run, json),
        PresetCommand::Uninclude {
            preset,
            children,
            dry_run,
        } => {
            preset_bindings_cli::run_presets_include(store, &preset, &children, false, dry_run, json)
        }
        PresetCommand::ExtractCore {
            name,
            from,
            description,
            icon,
            min_overlap,
            dry_run,
        } => preset_bindings_cli::run_presets_extract_core(
            store,
            &name,
            &from,
            description.as_deref(),
            icon.as_deref(),
            min_overlap,
            dry_run,
            json,
        ),
        PresetCommand::Bind {
            preset,
            targets,
            sync,
            dry_run,
        } => preset_bindings_cli::run_presets_bind(store, &preset, &targets, sync, dry_run, json),
        PresetCommand::Unbind {
            preset,
            targets,
            keep_deployed,
            allow_discard_copy_edits,
            dry_run,
        } => preset_bindings_cli::run_presets_unbind(
            store,
            &preset,
            &targets,
            keep_deployed,
            allow_discard_copy_edits,
            dry_run,
            json,
        ),
        PresetCommand::Exclude {
            skill,
            targets,
            reason,
            sync,
            dry_run,
        } => preset_bindings_cli::run_presets_exclude(
            store,
            &skill,
            &targets,
            true,
            reason.as_deref(),
            sync,
            dry_run,
            json,
        ),
        PresetCommand::Unexclude {
            skill,
            targets,
            sync,
            dry_run,
        } => preset_bindings_cli::run_presets_exclude(
            store, &skill, &targets, false, None, sync, dry_run, json,
        ),
        PresetCommand::Sync {
            targets,
            preset,
            all,
            prune_extras,
            allow_discard_copy_edits,
            impact,
            dry_run,
        } => preset_bindings_cli::run_presets_sync(
            store,
            &targets,
            preset.as_deref(),
            all,
            prune_extras,
            allow_discard_copy_edits,
            impact,
            dry_run,
            json,
        ),
        PresetCommand::Drift { targets, preset } => {
            preset_bindings_cli::run_presets_drift(store, &targets, preset.as_deref(), json)
        }
        PresetCommand::SuggestBindings {
            targets,
            apply,
            dry_run,
        } => preset_bindings_cli::run_presets_suggest_bindings(store, &targets, apply, dry_run, json),
        PresetCommand::Create {
            name,
            description,
            icon,
        } => {
            let preset = preset_cmd::create_preset_internal(
                store,
                &name,
                description.as_deref(),
                icon.as_deref(),
            )
            .map_err(map_app_err)?;
            print_json(&preset_info_for(store, preset)?, json);
            Ok(())
        }
        PresetCommand::Update {
            reference,
            name,
            description,
            icon,
        } => {
            if name.is_none() && description.is_none() && icon.is_none() {
                bail!("pass at least one of --name, --description, or --icon");
            }
            let preset = resolve_scenario(store, &reference)?;
            let next_name = name.unwrap_or_else(|| preset.name.clone());
            let next_description = match description {
                Some(value) if value.trim().is_empty() => None,
                Some(value) => Some(value),
                None => preset.description.clone(),
            };
            let next_icon = match icon {
                Some(value) if value.trim().is_empty() => None,
                Some(value) => Some(value),
                None => preset.icon.clone(),
            };
            preset_cmd::update_preset_internal(
                store,
                &preset.id,
                &next_name,
                next_description.as_deref(),
                next_icon.as_deref(),
            )
            .map_err(map_app_err)?;
            let updated = resolve_scenario(store, &preset.id)?;
            print_json(&preset_info_for(store, updated)?, json);
            Ok(())
        }
        PresetCommand::Delete {
            reference,
            yes,
            dry_run,
        } => {
            let preset = resolve_scenario(store, &reference)?;
            let impact = preset_bindings_cli::preview_delete_impact(store, &preset.id)?;
            if !dry_run && !yes {
                bail!("refusing to delete preset without --yes");
            }
            if !dry_run {
                preset_cmd::delete_preset_internal(store, &preset.id).map_err(map_app_err)?;
            }
            print_json(
                &PresetDeleteReport {
                    ok: true,
                    preset_id: preset.id,
                    preset_name: preset.name,
                    dry_run,
                    deleted: !dry_run,
                    parent_presets: impact.parent_presets,
                    bound_targets: impact.bound_targets,
                },
                json,
            );
            Ok(())
        }
        PresetCommand::Preview { reference } => {
            let preset = resolve_scenario(store, &reference)?;
            let preview =
                scenario_service::preview_scenario_sync(store, &preset.id).map_err(map_app_err)?;
            print_json(&preview, json);
            Ok(())
        }
        PresetCommand::Apply { reference } => {
            eprintln!(
                "warning: `presets apply` is deprecated in v12; use `presets bind <preset> --target <target> --sync` instead."
            );
            let preset = resolve_scenario(store, &reference)?;
            let refusals = scenario_service::apply_scenario_to_default(store, &preset.id)
                .map_err(map_app_err)?;
            scenario_service::refusals_to_error(refusals).map_err(map_app_err)?;
            print_json(&current_preset(store)?, json);
            Ok(())
        }
        PresetCommand::Deactivate { reference } => {
            eprintln!(
                "warning: `presets deactivate` is deprecated in v12; use `presets unbind <preset> --target <target>` instead."
            );
            print_json(&deactivate_preset(store, &reference)?, json);
            Ok(())
        }
        PresetCommand::Deploy {
            reference,
            agents,
            targets,
            dry_run,
        } => {
            if !targets.is_empty() && agents.is_empty() {
                return preset_bindings_cli::run_preset_deploy_to_targets(
                    store, &reference, &targets, true, dry_run, json,
                );
            }
            if !targets.is_empty() {
                return run_preset_mixed_target_and_agent_deployment(
                    store, &reference, &agents, &targets, true, dry_run, json,
                );
            }
            let report = run_preset_deployment(store, &reference, &agents, true, dry_run)?;
            print_json(&report, json);
            Ok(())
        }
        PresetCommand::Undeploy {
            reference,
            agents,
            targets,
            dry_run,
        } => {
            if !targets.is_empty() && agents.is_empty() {
                return preset_bindings_cli::run_preset_deploy_to_targets(
                    store, &reference, &targets, false, dry_run, json,
                );
            }
            if !targets.is_empty() {
                return run_preset_mixed_target_and_agent_deployment(
                    store, &reference, &agents, &targets, false, dry_run, json,
                );
            }
            let report = run_preset_deployment(store, &reference, &agents, false, dry_run)?;
            print_json(&report, json);
            Ok(())
        }
        PresetCommand::Status {
            reference,
            agents,
            targets,
        } => {
            print_json(&preset_status(store, &reference, &agents, &targets)?, json);
            Ok(())
        }
        PresetCommand::AddSkill { preset, skills } => {
            let s = resolve_scenario(store, &preset)?;
            let resolved = resolve_skill_references(store, &skills)?;
            let ids: Vec<String> = resolved.iter().map(|skill| skill.id.clone()).collect();
            preset_cmd::set_preset_skills_internal(store, &s.id, &ids, true)
                .map_err(map_app_err)?;
            print_json(
                &PresetMembershipReport {
                    preset_id: s.id,
                    preset_name: s.name,
                    added: resolved.into_iter().map(|skill| skill.name).collect(),
                    removed: Vec::new(),
                    missing: Vec::new(),
                },
                json,
            );
            Ok(())
        }
        PresetCommand::RemoveSkill { preset, skills } => {
            let s = resolve_scenario(store, &preset)?;
            let resolved = resolve_skill_references(store, &skills)?;
            let ids: Vec<String> = resolved.iter().map(|skill| skill.id.clone()).collect();
            preset_cmd::set_preset_skills_internal(store, &s.id, &ids, false)
                .map_err(map_app_err)?;
            print_json(
                &PresetMembershipReport {
                    preset_id: s.id,
                    preset_name: s.name,
                    added: Vec::new(),
                    removed: resolved.into_iter().map(|skill| skill.name).collect(),
                    missing: Vec::new(),
                },
                json,
            );
            Ok(())
        }
    }
}

fn preset_info_for(
    store: &SkillStore,
    preset: app_lib::core::skill_store::ScenarioRecord,
) -> anyhow::Result<PresetInfo> {
    let active = store.get_active_scenario_id()?;
    let direct_count = store.get_skill_ids_for_scenario(&preset.id)?.len();
    let graph = app_lib::core::preset_composition::resolve_preset_graph(store, &preset.id).ok();
    let bound_target_count = app_lib::core::preset_bindings::list_target_preset_bindings(
        store,
        None,
        Some(&preset.id),
    )
    .map(|rows| rows.len())
    .unwrap_or(0);
    Ok(PresetInfo {
        skill_count: direct_count,
        direct_skill_count: direct_count,
        effective_skill_count: graph
            .as_ref()
            .map(|g| g.effective_skill_ids.len())
            .unwrap_or(direct_count),
        included_preset_ids: graph
            .as_ref()
            .map(|g| g.included_preset_ids.clone())
            .unwrap_or_default(),
        included_by_preset_ids: graph
            .as_ref()
            .map(|g| g.included_by_preset_ids.clone())
            .unwrap_or_default(),
        bound_target_count,
        active: active.as_deref() == Some(preset.id.as_str()),
        id: preset.id,
        name: preset.name,
        description: preset.description,
        icon: preset.icon,
        sort_order: preset.sort_order,
    })
}

fn select_preset_agents(
    store: &SkillStore,
    requested: &[String],
    require_available: bool,
) -> anyhow::Result<Vec<tool_service::ToolInfo>> {
    let infos = tool_service::list_tool_info(store);
    if requested.is_empty() {
        return Ok(infos
            .into_iter()
            .filter(|agent| {
                agent.installed
                    && agent.enabled
                    && matches!(agent.category, tool_adapters::ToolCategory::Coding)
            })
            .collect());
    }

    let mut selected = Vec::new();
    for key in requested {
        let agent = infos
            .iter()
            .find(|agent| agent.key == *key)
            .ok_or_else(|| anyhow!("unknown agent: {key}"))?;
        if require_available && !agent.installed {
            bail!("agent is not installed: {}", agent.display_name);
        }
        if require_available && !agent.enabled {
            bail!("agent is disabled: {}", agent.display_name);
        }
        if !selected
            .iter()
            .any(|existing: &tool_service::ToolInfo| existing.key == agent.key)
        {
            selected.push(agent.clone());
        }
    }
    Ok(selected)
}

fn select_agent_keys_for_removal(
    store: &SkillStore,
    requested: &[String],
    skill_ids: &[String],
    existing_targets: &[app_lib::core::skill_store::SkillTargetRecord],
) -> anyhow::Result<Vec<String>> {
    let deployed_keys: std::collections::HashSet<String> = existing_targets
        .iter()
        .filter(|target| skill_ids.contains(&target.skill_id))
        .map(|target| target.tool.clone())
        .collect();
    if requested.is_empty() {
        let mut keys: Vec<String> = deployed_keys.into_iter().collect();
        keys.sort();
        return Ok(keys);
    }

    let known_keys: std::collections::HashSet<String> = tool_service::list_tool_info(store)
        .into_iter()
        .map(|agent| agent.key)
        .collect();
    let mut selected = Vec::new();
    for key in requested {
        if !known_keys.contains(key) && !deployed_keys.contains(key) {
            bail!("unknown agent: {key}");
        }
        if !selected.contains(key) {
            selected.push(key.clone());
        }
    }
    Ok(selected)
}

fn preset_status(
    store: &SkillStore,
    reference: &str,
    requested_agents: &[String],
    requested_targets: &[String],
) -> anyhow::Result<PresetStatusReport> {
    let preset = resolve_scenario(store, reference)?;
    let preset_info = preset_info_for(store, preset.clone())?;
    let skill_ids =
        app_lib::core::preset_composition::resolve_preset_effective_skills(store, &preset.id)
            .map_err(map_app_err)?;
    let all_targets = store.get_all_targets()?;
    let targets: std::collections::HashSet<(String, String)> = all_targets
        .iter()
        .filter(|target| target.status == "ok")
        .map(|target| (target.skill_id.clone(), target.tool.clone()))
        .collect();
    let infos = tool_service::list_tool_info(store);
    let agent_keys = if requested_agents.is_empty() && !requested_targets.is_empty() {
        Vec::new()
    } else if requested_agents.is_empty() {
        let mut keys: Vec<String> = infos
            .iter()
            .filter(|agent| {
                agent.installed
                    && agent.enabled
                    && matches!(agent.category, tool_adapters::ToolCategory::Coding)
            })
            .map(|agent| agent.key.clone())
            .collect();
        for target in all_targets
            .iter()
            .filter(|target| target.status == "ok" && skill_ids.contains(&target.skill_id))
        {
            if !keys.contains(&target.tool) {
                keys.push(target.tool.clone());
            }
        }
        keys
    } else {
        select_agent_keys_for_removal(store, requested_agents, &skill_ids, &all_targets)?
    };
    let agents = agent_keys
        .into_iter()
        .map(|agent_key| {
            let deployed = skill_ids
                .iter()
                .filter(|skill_id| targets.contains(&((*skill_id).clone(), agent_key.clone())))
                .count();
            let total = skill_ids.len();
            let status = if total == 0 {
                "empty"
            } else if deployed == 0 {
                "inactive"
            } else if deployed == total {
                "active"
            } else {
                "partial"
            };
            let display_name = infos
                .iter()
                .find(|agent| agent.key == agent_key)
                .map(|agent| agent.display_name.clone())
                .unwrap_or_else(|| agent_key.clone());
            PresetAgentStatus {
                key: agent_key,
                display_name,
                deployed,
                total,
                status: status.to_string(),
            }
        })
        .collect();
    let target_statuses = preset_bindings_cli::collect_preset_target_statuses(
        store,
        &preset.id,
        &skill_ids,
        requested_targets,
    )?;
    Ok(PresetStatusReport {
        preset: preset_info,
        agents,
        targets: target_statuses,
    })
}

fn run_preset_deployment(
    store: &SkillStore,
    reference: &str,
    requested_agents: &[String],
    deploy: bool,
    dry_run: bool,
) -> anyhow::Result<PresetDeploymentReport> {
    let preset = resolve_scenario(store, reference)?;
    let skill_ids =
        app_lib::core::preset_composition::resolve_preset_effective_skills(store, &preset.id)
            .map_err(map_app_err)?;
    let existing_targets = store.get_all_targets()?;
    let agent_keys = if deploy {
        select_preset_agents(store, requested_agents, true)?
            .into_iter()
            .map(|agent| agent.key)
            .collect()
    } else {
        select_agent_keys_for_removal(store, requested_agents, &skill_ids, &existing_targets)?
    };
    if deploy && agent_keys.is_empty() {
        bail!("no enabled, installed coding agents found");
    }
    let pair_count = skill_ids.len() * agent_keys.len();
    let existing: std::collections::HashSet<(String, String)> = existing_targets
        .iter()
        .filter(|target| !deploy || target.status == "ok")
        .map(|target| (target.skill_id.clone(), target.tool.clone()))
        .collect();
    let changed: std::collections::HashSet<(String, String)> = skill_ids
        .iter()
        .flat_map(|skill_id| {
            agent_keys
                .iter()
                .map(move |agent| (skill_id.clone(), agent.clone()))
        })
        .filter(|pair| {
            let present = existing.contains(pair);
            if deploy {
                !present
            } else {
                present
            }
        })
        .collect();
    let changed_pairs = changed.len();

    let mut preserved: Vec<String> = Vec::new();
    if dry_run && deploy {
        scenario_service::preflight_add_skills_to_tools(store, &skill_ids, &agent_keys)
            .map_err(map_app_err)?;
    } else if !dry_run {
        scenario_service::apply_skills_to_tools(
            store,
            &skill_ids,
            &agent_keys,
            if deploy {
                scenario_service::BatchApplyMode::Add
            } else {
                scenario_service::BatchApplyMode::Remove
            },
        )
        .map_err(map_app_err)?;
        let verification =
            verify_deployment_state(store, &skill_ids, &agent_keys, deploy, &existing_targets)?;
        for skill_id in &skill_ids {
            let skill = store
                .get_skill_by_id(skill_id)?
                .ok_or_else(|| anyhow!("skill missing"))?;
            for agent in &agent_keys {
                if verification
                    .succeeded
                    .contains(&(skill.id.clone(), agent.clone()))
                    && changed.contains(&(skill.id.clone(), agent.clone()))
                {
                    store.log_audit(
                        AuditDraft::new(if deploy {
                            "deploy_preset"
                        } else {
                            "undeploy_preset"
                        })
                        .skill(skill.id.clone(), skill.name.clone())
                        .tool(agent.clone())
                        .detail(format!("preset={} ({})", preset.name, preset.id))
                        .ok(),
                    );
                }
            }
        }
        preserved = verification.preserved.clone();
        if !verification.failures.is_empty() {
            bail!(
                "deployment incomplete: {} pair(s) verified, {} verification issue(s): {}",
                verification.succeeded.len(),
                verification.failures.len(),
                verification.failures.join("; ")
            );
        }
    }

    Ok(PresetDeploymentReport {
        ok: true,
        action: if deploy { "deploy" } else { "undeploy" }.to_string(),
        preset_id: preset.id,
        preset_name: preset.name,
        agents: agent_keys,
        dry_run,
        skill_count: skill_ids.len(),
        pair_count,
        changed_pairs,
        preserved,
    })
}

/// Validate, deduplicate, and execute mixed `--target` + `--agent` preset
/// deployment/undeployment cleanly without naive `global:` double-prefixing or
/// failing on unseeded global agents (`AGY-W9-W2-4`, `CODEX-W9-W2-3`).
fn run_preset_mixed_target_and_agent_deployment(
    store: &SkillStore,
    reference: &str,
    requested_agents: &[String],
    requested_targets: &[String],
    deploy: bool,
    dry_run: bool,
    json: bool,
) -> anyhow::Result<()> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        run_preset_mixed_target_and_agent_deployment_in_pass(
            store,
            reference,
            requested_agents,
            requested_targets,
            deploy,
            dry_run,
            json,
        )
    })
}

fn run_preset_mixed_target_and_agent_deployment_in_pass(
    store: &SkillStore,
    reference: &str,
    requested_agents: &[String],
    requested_targets: &[String],
    deploy: bool,
    dry_run: bool,
    json: bool,
) -> anyhow::Result<()> {
    use app_lib::core::{skill_identity, target_registry};

    let preset = preset_bindings_cli::resolve_preset_ref(store, reference)?;
    let skill_ids =
        app_lib::core::preset_composition::resolve_preset_effective_skills(store, &preset.id)
            .map_err(map_app_err)?;
    let mut resolved_targets =
        preset_bindings_cli::resolve_target_refs(store, requested_targets, deploy)?;

    let normalized_agents: Vec<String> = requested_agents
        .iter()
        .map(|raw| {
            let trimmed = raw.trim();
            trimmed
                .strip_prefix("global:")
                .unwrap_or(trimmed)
                .to_string()
        })
        .collect();
    let validated_agents = select_preset_agents(store, &normalized_agents, deploy)?;

    let mut target_dirs: Vec<(String, String)> = resolved_targets
        .iter()
        .map(|t| (t.id.clone(), skill_identity::effective_target_skills_dir(store, t)))
        .collect();
    let mut fallback_agent_keys: Vec<String> = Vec::new();
    let mut seen_fallback: std::collections::HashSet<String> = std::collections::HashSet::new();

    for agent in validated_agents {
        let global_id = target_registry::global_target_id(&agent.key);
        let agent_dir = agent.skills_dir.clone();
        let covered = target_dirs.iter().any(|(tid, tdir)| {
            tid == &global_id
                || (!agent_dir.trim().is_empty()
                    && !tdir.trim().is_empty()
                    && skill_identity::same_physical_dir_root_non_waking(
                        Path::new(tdir),
                        Path::new(&agent_dir),
                    ))
        });
        if covered {
            continue;
        }
        if let Some(target_rec) = store.get_deployment_target(&global_id)? {
            let eff_dir = skill_identity::effective_target_skills_dir(store, &target_rec);
            target_dirs.push((target_rec.id.clone(), eff_dir));
            resolved_targets.push(target_rec);
        } else if seen_fallback.insert(agent.key.clone()) {
            fallback_agent_keys.push(agent.key);
        }
    }

    let fallback_agents = if fallback_agent_keys.is_empty() {
        None
    } else {
        match run_preset_deployment(store, &preset.id, &fallback_agent_keys, deploy, dry_run) {
            Ok(agent_report) => Some((serde_json::to_value(agent_report)?, true)),
            Err(err) => Some((
                serde_json::json!({
                    "ok": false,
                    "agents": fallback_agent_keys,
                    "error": format!("{err:#}")
                }),
                false,
            )),
        }
    };

    preset_bindings_cli::run_preset_deploy_to_resolved_targets(
        store,
        &preset,
        &skill_ids,
        resolved_targets,
        deploy,
        dry_run,
        fallback_agents,
        json,
    )
}

fn list_presets(store: &SkillStore) -> anyhow::Result<Vec<PresetInfo>> {
    // Load active marker, scenarios, direct/effective counts, edges, and target
    // binding counts in ONE atomic SQLite read transaction so concurrent preset
    // deletions never yield phantom zero-skill entries (`CODEX-W9-W2-8`).
    let items = app_lib::core::preset_composition::load_preset_list_snapshot(store)
        .map_err(map_app_err)?;
    Ok(items
        .into_iter()
        .map(|item| PresetInfo {
            skill_count: item.direct_skill_count,
            direct_skill_count: item.direct_skill_count,
            effective_skill_count: item.effective_skill_count,
            included_preset_ids: item.included_preset_ids,
            included_by_preset_ids: item.included_by_preset_ids,
            bound_target_count: item.bound_target_count,
            active: item.active,
            id: item.scenario.id,
            name: item.scenario.name,
            description: item.scenario.description,
            icon: item.scenario.icon,
            sort_order: item.scenario.sort_order,
        })
        .collect())
}

/// The active preset, and the one place every command asks for it (sm-7ez).
/// A mark naming a preset the library no longer has counts as none: only a
/// write made with foreign keys off, by another tool or an old version, leaves
/// one.
fn current_preset(store: &SkillStore) -> anyhow::Result<Option<PresetInfo>> {
    let scenarios = list_presets(store)?;
    Ok(scenarios.into_iter().find(|s| s.active))
}

fn count_synced_targets_for_preset(store: &SkillStore, preset_id: &str) -> anyhow::Result<usize> {
    let skill_ids = store.get_skill_ids_for_scenario(preset_id)?;
    let mut count = 0;
    for skill_id in skill_ids {
        count += store.get_targets_for_skill(&skill_id)?.len();
    }
    Ok(count)
}

/// `presets deactivate`: removes the preset's deployments. Closing the active
/// preset leaves no preset active; it used to apply the first other preset,
/// deploying skills nobody named (sm-sxw, owner decision 2026-12-17).
///
/// Which preset is active is read under the repo lock, so a preset another
/// client applied while this waited for it counts as the active one and is
/// re-synced, not closed.
fn deactivate_preset(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<PresetDeactivateReport> {
    let _lock = RepoLock::acquire_foreground("cli presets deactivate")?;
    let preset = resolve_scenario(store, reference)?;
    let active = current_preset(store)?.map(|active| active.id);
    let is_active = active.as_deref() == Some(preset.id.as_str());
    let count_before = count_synced_targets_for_preset(store, &preset.id)?;

    scenario_service::unsync_scenario_skills(store, &preset.id).map_err(map_app_err)?;
    if is_active {
        // The app applies a preset without the lock; one it set meanwhile stays.
        store.clear_active_scenario_if(&preset.id)?;
    } else if let Some(active_id) = active.as_deref() {
        // Unsyncing also removed the skills this preset shares with the
        // active one; re-syncing the active preset restores them. The close
        // already happened, so a refusal here is reported, not a failure.
        for refusal in
            scenario_service::sync_scenario_skills(store, active_id).map_err(map_app_err)?
        {
            eprintln!("warning: {refusal}");
        }
    }

    let count_after = count_synced_targets_for_preset(store, &preset.id)?;
    let active_after = current_preset(store)?;
    Ok(PresetDeactivateReport {
        ok: true,
        preset_id: preset.id,
        preset_name: preset.name,
        removed_target_count: count_before.saturating_sub(count_after),
        active_preset_id: active_after.as_ref().map(|active| active.id.clone()),
        active_preset_name: active_after.map(|active| active.name),
    })
}

fn resolve_scenario(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<app_lib::core::skill_store::ScenarioRecord> {
    let scenarios = store.get_all_scenarios()?;
    if reference == "current" {
        let active = current_preset(store)?.ok_or_else(|| anyhow!("no active preset"))?;
        return scenarios
            .into_iter()
            .find(|scenario| scenario.id == active.id)
            .ok_or_else(|| anyhow!("active preset not found"));
    }
    let matches: Vec<_> = scenarios
        .into_iter()
        .filter(|s| s.id == reference || s.name == reference)
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        0 => Err(anyhow!("preset not found: {reference}")),
        _ => Err(anyhow!("preset reference is ambiguous: {reference}")),
    }
}

// ── projects ──────────────────────────────────────────────────────────────

/// `--skills-root` opens a separate, namespaced library database, which has
/// no projects; running a project command there would report an empty list
/// or "not registered" for every real project.
fn reject_skills_root_for_projects(cli: &Cli) -> anyhow::Result<()> {
    if matches!(cli.command, Commands::Projects(_)) && cli.skills_root.is_some() {
        bail!(
            "projects commands cannot be combined with --skills-root: it opens a separate library database that has no projects"
        );
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ProjectListItem {
    #[serde(flatten)]
    project: project_cmd::ProjectDto,
    path_exists: bool,
}

#[derive(Debug, Serialize)]
struct ProjectShowAgent {
    key: String,
    display_name: String,
    shared_by: Vec<String>,
    skills_dir: String,
    installed: bool,
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct ProjectShowReport {
    project: ProjectListItem,
    agents: Vec<ProjectShowAgent>,
    skills: Vec<app_lib::core::project_scanner::ProjectSkillInfo>,
    /// Non-blocking global + project double-load diagnostics (F8).
    overlaps: Vec<app_lib::core::deployment_diagnostics::DeploymentOverlapDto>,
    /// Non-blocking duplicate frontmatter `name:` collision diagnostics (F8).
    name_collisions: Vec<app_lib::core::deployment_diagnostics::NameCollisionDto>,
}

#[derive(Debug, Serialize)]
struct ProjectAddReport {
    ok: bool,
    dry_run: bool,
    /// None on a dry run: nothing was registered.
    project_id: Option<String>,
    name: String,
    path: String,
    created_dirs: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProjectRemoveReport {
    ok: bool,
    dry_run: bool,
    project_id: String,
    name: String,
    path: String,
    removed: bool,
}

#[derive(Debug, Serialize)]
struct ProjectTargetReport {
    skill: String,
    agent: String,
    shared_by: Vec<String>,
    path: String,
    result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProjectDeploymentReport {
    ok: bool,
    action: String,
    dry_run: bool,
    project_id: String,
    project_path: String,
    agents: Vec<String>,
    preset: Option<String>,
    skill_count: usize,
    pair_count: usize,
    changed_pairs: usize,
    skills: Vec<String>,
    targets: Vec<ProjectTargetReport>,
    /// Undeploy only: requested skills with no copy in the selected directories.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_deployed: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProjectImportReport {
    ok: bool,
    dry_run: bool,
    #[serde(flatten)]
    result: project_cmd::ProjectImportResult,
}

fn run_projects(args: ProjectsArgs, store: &SkillStore, json: bool) -> anyhow::Result<()> {
    match args.command {
        ProjectsCommand::List => print_json(&list_projects(store)?, json),
        ProjectsCommand::Show { project, agent } => {
            print_json(&show_project(store, &project, agent.as_deref())?, json)
        }
        ProjectsCommand::Add { path, dry_run } => print_json(&add_project(store, &path, dry_run)?, json),
        ProjectsCommand::Remove { project, dry_run } => {
            let record = resolve_project(store, &project)?;
            if !dry_run {
                project_cmd::remove_project_internal(store, record.id.clone()).map_err(map_app_err)?;
            }
            print_json(
                &ProjectRemoveReport {
                    ok: true,
                    dry_run,
                    project_id: record.id,
                    name: record.name,
                    path: record.path,
                    removed: !dry_run,
                },
                json,
            );
        }
        ProjectsCommand::Deploy {
            project,
            skills,
            preset,
            agents,
            dry_run,
        } => print_json(
            &deploy_to_project(store, &project, &skills, preset.as_deref(), &agents, dry_run)?,
            json,
        ),
        ProjectsCommand::Undeploy {
            project,
            skills,
            preset,
            agents,
            force,
            dry_run,
        } => print_json(
            &undeploy_from_project(
                store,
                &project,
                &skills,
                preset.as_deref(),
                &agents,
                force,
                dry_run,
            )?,
            json,
        ),
        ProjectsCommand::Import {
            project,
            relative_path,
            agent,
            force,
            dry_run,
        } => print_json(
            &import_from_project(store, &project, &relative_path, &agent, force, dry_run)?,
            json,
        ),
    }
    Ok(())
}

fn list_projects(store: &SkillStore) -> anyhow::Result<Vec<ProjectListItem>> {
    Ok(project_cmd::get_projects_internal(store)
        .map_err(map_app_err)?
        .into_iter()
        .map(|project| ProjectListItem {
            path_exists: Path::new(&project.path).is_dir(),
            project,
        })
        .collect())
}

/// Resolve `<project>`: id, then path (compared canonicalized, so `.` and
/// trailing slashes work), then exact name. A path that is a directory but
/// not registered gets told how to register it.
fn resolve_project(
    store: &SkillStore,
    reference: &str,
) -> anyhow::Result<app_lib::core::skill_store::ProjectRecord> {
    let projects = store.get_all_projects()?;
    if let Some(project) = projects.iter().find(|project| project.id == reference) {
        return Ok(project.clone());
    }

    let canonical = dunce::canonicalize(reference).ok();
    if let Some(project) = projects.iter().find(|project| {
        project.path == reference
            || canonical.as_ref().is_some_and(|canonical| {
                dunce::canonicalize(&project.path).is_ok_and(|path| &path == canonical)
            })
    }) {
        return Ok(project.clone());
    }

    let by_name: Vec<_> = projects.iter().filter(|project| project.name == reference).collect();
    match by_name.as_slice() {
        [project] => Ok((*project).clone()),
        [] => match canonical.filter(|path| path.is_dir()) {
            Some(path) => bail!(
                "project not registered: {}; run `projects add {}` first",
                path.display(),
                path.display()
            ),
            None => bail!("project not found: {reference}; run `projects list` to see registered projects"),
        },
        candidates => bail!(
            "project name is ambiguous: {reference}; use an id or path. Candidates: {}",
            candidates
                .iter()
                .map(|project| format!("{} (id: {}, path: {})", project.name, project.id, project.path))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

fn show_project(
    store: &SkillStore,
    reference: &str,
    agent: Option<&str>,
) -> anyhow::Result<ProjectShowReport> {
    let record = resolve_project(store, reference)?;
    let agent_filter = match agent {
        Some(requested) => {
            let group = project_cmd::project_agent_group(store, &record, requested)
                .ok_or_else(|| anyhow!("unknown agent for this project: {requested}"))?;
            let adapter = if record.workspace_type == "linked" {
                None
            } else {
                tool_adapters::find_adapter_with_store(store, requested)
            };
            Some((requested.to_string(), group.key, adapter))
        }
        None => None,
    };
    let mut detail =
        project_cmd::get_project_detail_internal(store, &record.id).map_err(map_app_err)?;
    let groups = project_cmd::project_agent_groups(store, &record);
    let adapters = tool_adapters::all_tool_adapters(store);
    let agents = detail
        .agents
        .into_iter()
        .filter_map(|row| {
            let group = groups.iter().find(|group| group.key == row.key)?;
            Some(ProjectShowAgent {
                shared_by: group.shared_by.clone(),
                skills_dir: group.skills_root.clone(),
                key: row.key,
                display_name: row.display_name,
                installed: row.installed,
                enabled: row.enabled,
            })
        })
        .collect();
    let skills = detail
        .skills
        .into_iter()
        .filter(|skill| {
            let Some((ref requested, ref group_key, ref req_adapter)) = agent_filter else {
                return true;
            };
            if record.workspace_type == "linked" {
                return &skill.agent == requested || &skill.agent == group_key;
            }
            if let Some(adapter) = req_adapter {
                let rel_dir = adapters
                    .iter()
                    .find(|a| a.key == skill.agent)
                    .map(|a| a.project_relative_skills_dir())
                    .filter(|dir| !dir.is_empty());
                if let Some(rel_dir) = rel_dir {
                    return adapter.reads_project_relative_dir(rel_dir);
                }
            }
            &skill.agent == group_key
        })
        .collect();
    let overlaps: Vec<_> = detail
        .overlaps
        .into_iter()
        .filter(|overlap| {
            agent_filter
                .as_ref()
                .is_none_or(|(requested, _, _)| &overlap.agent_key == requested)
        })
        .collect();
    let name_collisions: Vec<_> = detail
        .name_collisions
        .into_iter()
        .filter(|collision| {
            agent_filter.as_ref().is_none_or(|(requested, _, _)| {
                collision.affected_agents.iter().any(|a| a == requested)
            })
        })
        .collect();
    // Keep nested `project.overlaps` and `project.name_collisions` consistent with
    // the top-level filtered diagnostics (`AGY-3`, `CODEX-18`).
    detail.project.overlaps = overlaps.clone();
    detail.project.name_collisions = name_collisions.clone();
    let project = ProjectListItem {
        path_exists: Path::new(&detail.project.path).is_dir(),
        project: detail.project,
    };
    Ok(ProjectShowReport {
        project,
        agents,
        skills,
        overlaps,
        name_collisions,
    })
}

fn add_project(store: &SkillStore, path: &Path, dry_run: bool) -> anyhow::Result<ProjectAddReport> {
    let record = project_cmd::prepare_project_record(store, path).map_err(map_app_err)?;
    // F10: registering a project creates no agent skill directories on disk;
    // directories are created lazily when deploying or disabling a skill.
    let created_dirs = Vec::new();
    let project_id = if dry_run {
        None
    } else {
        // Pass what the caller gave, not the stored spelling: preparing the
        // stored spelling again could resolve to a different directory on
        // Windows (`\\?\C:\repo.` and `C:\repo`).
        let dto = project_cmd::add_project_internal(store, path.to_string_lossy().to_string())
            .map_err(map_app_err)?;
        Some(dto.id)
    };
    Ok(ProjectAddReport {
        ok: true,
        dry_run,
        project_id,
        name: record.name,
        path: record.path,
        created_dirs,
    })
}

/// Library skill ids from explicit refs, or a preset's current members.
fn project_skill_selection(
    store: &SkillStore,
    references: &[String],
    preset: Option<&str>,
) -> anyhow::Result<(Vec<app_lib::core::skill_store::SkillRecord>, Option<String>)> {
    match preset {
        Some(preset) => {
            let scenario = resolve_scenario(store, preset)?;
            let skills = store.get_skills_for_scenario(&scenario.id)?;
            if skills.is_empty() {
                bail!("preset has no skills: {}", scenario.name);
            }
            Ok((skills, Some(scenario.name)))
        }
        None => Ok((resolve_skill_references(store, references)?, None)),
    }
}

fn dedup_keys(keys: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        if !out.contains(key) {
            out.push(key.clone());
        }
    }
    out
}

fn deploy_to_project(
    store: &SkillStore,
    reference: &str,
    references: &[String],
    preset: Option<&str>,
    agents: &[String],
    dry_run: bool,
) -> anyhow::Result<ProjectDeploymentReport> {
    let record = resolve_project(store, reference)?;
    let (skills, preset_name) = project_skill_selection(store, references, preset)?;
    let skill_ids: Vec<String> = skills.iter().map(|skill| skill.id.clone()).collect();
    let agents = dedup_keys(agents);

    let plan = project_cmd::plan_project_deploy(store, &record.id, &skill_ids, &agents)
        .map_err(map_app_err)?;
    if let Some(conflict) = project_cmd::project_deploy_conflicts(&plan) {
        return Err(map_app_err(conflict));
    }
    if !dry_run {
        project_cmd::apply_project_deploy(store, &plan).map_err(map_app_err)?;
    }

    let mut targets = Vec::new();
    for target in &plan {
        let created = target.state == project_cmd::ProjectDeployState::Create;
        if created && !dry_run {
            if std::fs::symlink_metadata(&target.path).is_err() {
                bail!("deployment incomplete: {} was not written", target.path);
            }
            store.log_audit(
                AuditDraft::new("deploy")
                    .skill(target.skill_id.clone(), target.skill.clone())
                    .tool(target.agent.clone())
                    .detail(format!("project {}", record.path))
                    .ok(),
            );
        }
        targets.push(ProjectTargetReport {
            skill: target.skill.clone(),
            agent: target.agent.clone(),
            shared_by: target.shared_by.clone(),
            path: target.path.clone(),
            result: match (created, dry_run) {
                (true, true) => "would_create",
                (true, false) => "created",
                (false, _) => "already_deployed",
            }
            .to_string(),
            sync_status: target.sync_status.clone(),
            warnings: target.warnings.clone(),
        });
    }

    Ok(ProjectDeploymentReport {
        ok: true,
        action: "deploy".to_string(),
        dry_run,
        project_id: record.id,
        project_path: record.path,
        agents,
        preset: preset_name,
        skill_count: skills.len(),
        pair_count: plan.len(),
        changed_pairs: targets.iter().filter(|t| t.result != "already_deployed").count(),
        skills: skills.into_iter().map(|skill| skill.name).collect(),
        targets,
        not_deployed: Vec::new(),
    })
}

fn undeploy_from_project(
    store: &SkillStore,
    reference: &str,
    references: &[String],
    preset: Option<&str>,
    agents: &[String],
    force: bool,
    dry_run: bool,
) -> anyhow::Result<ProjectDeploymentReport> {
    let record = resolve_project(store, reference)?;
    let (skills, preset_name) = project_skill_selection(store, references, preset)?;
    let skill_ids: Vec<String> = skills.iter().map(|skill| skill.id.clone()).collect();
    let agents = dedup_keys(agents);

    let plan = project_cmd::plan_project_undeploy(store, &record.id, &skill_ids, &agents)
        .map_err(map_app_err)?;
    if !force {
        if let Some(conflict) = project_cmd::project_removal_conflicts(&plan) {
            return Err(map_app_err(conflict));
        }
    }

    let mut targets = Vec::new();
    for target in &plan {
        if !dry_run {
            // The planned path, not a lookup by name: the enabled and
            // disabled slots can hold different things.
            project_cmd::remove_planned_project_copy(store, &record.id, target, force)
                .map_err(map_app_err)?;
            store.log_audit(
                AuditDraft::new("undeploy")
                    .skill(target.skill_id.clone(), target.skill.clone())
                    .tool(target.agent.clone())
                    .detail(format!("project {}", record.path))
                    .ok(),
            );
        }
        targets.push(ProjectTargetReport {
            skill: target.skill.clone(),
            agent: target.agent.clone(),
            shared_by: target.shared_by.clone(),
            path: target.path.clone(),
            result: if dry_run { "would_remove" } else { "removed" }.to_string(),
            sync_status: Some(target.sync_status.clone()),
            warnings: Vec::new(),
        });
    }
    let not_deployed = skills
        .iter()
        .filter(|skill| !plan.iter().any(|target| target.skill_id == skill.id))
        .map(|skill| skill.name.clone())
        .collect();

    Ok(ProjectDeploymentReport {
        ok: true,
        action: "undeploy".to_string(),
        dry_run,
        project_id: record.id,
        project_path: record.path,
        agents,
        preset: preset_name,
        skill_count: skills.len(),
        pair_count: targets.len(),
        changed_pairs: targets.len(),
        skills: skills.into_iter().map(|skill| skill.name).collect(),
        targets,
        not_deployed,
    })
}

fn import_from_project(
    store: &SkillStore,
    reference: &str,
    relative_path: &str,
    agent: &str,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<ProjectImportReport> {
    let record = resolve_project(store, reference)?;
    let result = if dry_run {
        let plan = project_cmd::plan_project_import(store, &record.id, relative_path, agent)
            .map_err(map_app_err)?;
        if let Some(refusal) = project_cmd::project_import_refusal(&plan, force) {
            return Err(map_app_err(refusal));
        }
        plan
    } else {
        project_cmd::import_project_skill_to_center_internal(
            store,
            record.id.clone(),
            relative_path.to_string(),
            agent.to_string(),
            force,
        )
        .map_err(map_app_err)?
    };
    Ok(ProjectImportReport {
        ok: true,
        dry_run,
        result,
    })
}

// ── git ───────────────────────────────────────────────────────────────────

fn run_git(
    args: GitArgs,
    store: &SkillStore,
    has_skills_root: bool,
    json: bool,
) -> anyhow::Result<()> {
    // The app applies the saved git engine (git2 / system) and proxy before
    // anything that can reach the network; the CLI does the same (24f74cd).
    git_cmd::sync_engine_pref(store);
    match args.command {
        GitCommand::Status => {
            println!("{}", backup_status::render(&central_repo::skills_dir(), json)?);
        }
        GitCommand::Init => {
            git_cmd::init_backup_repo(store)?;
            print_json(&git_backup::get_status(&central_repo::skills_dir())?, json);
        }
        GitCommand::Clone { url } => {
            // sm-69q.18: reindex under the clone's lock
            // (reindex_guard::clone_and_reindex), or the running app's next
            // metadata write deletes the cloned skills' records. `--skills-root`
            // may point anywhere, so there a populated folder that is not a
            // repo is refused rather than merged into the clone.
            git_cmd::clone_backup(store, &url, has_skills_root)?;
            print_json(&git_backup::get_status(&central_repo::skills_dir())?, json);
        }
        GitCommand::SetRemote { url } => {
            git_cmd::set_backup_remote(store, &url)?;
            print_json(&git_backup::get_status(&central_repo::skills_dir())?, json);
        }
        GitCommand::Pull => {
            // Same engine gate as the GUI sync (object merge by default,
            // merge_engine=system opts out). A raw line merge from this CLI
            // would read as an old-client violation on other devices (§6).
            let dir = central_repo::skills_dir();
            let device = store
                .get_setting("backup_device_name")
                .ok()
                .flatten()
                .map(|v| git_backup::sanitize_device_name(&v))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(git_backup::default_device_name);
            // sm-69q.18: the reindex runs under the pull's own lock; between
            // two locks the app could write metadata from the pre-pull DB.
            reindex_guard::pull_and_reindex(store, &dir, &device)?;
            print_json(&git_backup::get_status(&dir)?, json);
        }
        GitCommand::Push => {
            git_backup::push(&central_repo::skills_dir())?;
            print_json(&git_backup::get_status(&central_repo::skills_dir())?, json);
        }
        GitCommand::Commit { message } => {
            let tag = git_cmd::commit_backup_snapshot(store, &message)?;
            print_json(&serde_json::json!({"ok": true, "tag": tag}), json);
        }
        GitCommand::Versions { limit } => print_json(
            &git_backup::list_snapshot_versions(&central_repo::skills_dir(), limit)?,
            json,
        ),
        GitCommand::Restore { tag } => {
            // sm-69q.18: reindex under the restore's lock (see Clone).
            reindex_guard::restore_and_reindex(store, &central_repo::skills_dir(), &tag)?;
            print_json(&git_backup::get_status(&central_repo::skills_dir())?, json);
        }
        GitCommand::PruneSyncRefs => {
            let removed = git_backup::prune_hidden_refs_on_remote(&central_repo::skills_dir())?;
            print_json(&serde_json::json!({ "removed": removed }), json);
        }
    }
    Ok(())
}

// ── helpers ───────────────────────────────────────────────────────────────

/// Keep the `AppError` itself in the chain rather than only its sentence:
/// `main` downcasts it to emit a machine-readable JSON envelope for the kinds
/// that carry details (a deployment refusal names the paths in the way).
/// The `--json` failure envelope.
///
/// Most failures are one sentence and `COMMAND_FAILED`. A few carry specifics
/// the caller has to act on rather than repeat — a deployment refusal names
/// the paths in the way — and those pass their structure straight through, so
/// an agent can say which directory is blocking and offer the way out (#363).
fn error_envelope(err: &anyhow::Error) -> serde_json::Value {
    let message = format!("{err:#}");
    if let Some(selection) = err.downcast_ref::<SkillSelectionError>() {
        let mut value = serde_json::json!({
            "ok": false,
            "code": selection.code,
            "message": message.clone(),
            "error": message,
        });
        if !selection.candidates.is_empty() {
            value["details"] = serde_json::json!({ "candidates": selection.candidates });
        }
        return value;
    }
    match err.downcast_ref::<AppError>() {
        Some(app_err) if app_err.details.is_some() => {
            let mut value = serde_json::to_value(app_err).unwrap();
            let object = value.as_object_mut().unwrap();
            object.insert("ok".into(), serde_json::Value::Bool(false));
            // Derive the code from the kind that is already on the wire, so a
            // future detail-carrying kind cannot ship a contradicting code.
            let code = object
                .get("kind")
                .and_then(|kind| kind.as_str())
                .unwrap_or("command_failed")
                .to_ascii_uppercase();
            object.insert("code".into(), serde_json::Value::String(code));
            object.insert("error".into(), serde_json::Value::String(message));
            value
        }
        _ => serde_json::json!({
            "ok": false,
            "code": "COMMAND_FAILED",
            "message": message.clone(),
            "error": message,
        }),
    }
}

fn map_app_err(e: AppError) -> anyhow::Error {
    anyhow::Error::new(e)
}

fn print_json<T: Serialize>(value: &T, json: bool) {
    println!("{}", render_json(value, json));
}

/// Compact with `--json`, indented for a person reading the terminal.
fn render_json<T: Serialize>(value: &T, json: bool) -> String {
    if json {
        serde_json::to_string(value).unwrap()
    } else {
        serde_json::to_string_pretty(value).unwrap()
    }
}

#[cfg(test)]
mod tests {
    /// An agent has to name the directory that is in the way and say the
    /// contents survived. Flattening the refusal into one sentence is what
    /// made that impossible, so the paths must reach the envelope as data.
    #[test]
    fn a_deployment_refusal_keeps_its_paths_in_the_json_envelope() {
        let err = map_app_err(AppError::target_conflict(
            "Refusing to deploy: 1 of 2 target(s) …",
            vec![app_lib::core::error::TargetConflictDetail {
                path: "/home/me/.claude/skills/db".to_string(),
                reason: "is not a managed deployment".to_string(),
            }],
        ));

        let envelope = error_envelope(&err);
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["code"], "TARGET_CONFLICT");
        assert_eq!(envelope["kind"], "target_conflict");
        assert_eq!(
            envelope["details"]["conflicts"][0]["path"],
            "/home/me/.claude/skills/db"
        );
    }

    /// Everything else keeps the shape callers already parse.
    #[test]
    fn an_ordinary_failure_keeps_the_command_failed_envelope() {
        let envelope = error_envelope(&anyhow!("no agent key provided"));
        assert_eq!(envelope["code"], "COMMAND_FAILED");
        assert_eq!(envelope["message"], "no agent key provided");
        assert!(envelope.get("details").is_none());
    }

    use super::*;
    use app_lib::core::skill_store::{ScenarioRecord, SkillRecord};
    use app_lib::core::tool_adapters::{CustomToolDef, ToolCategory};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn agents_add_custom_registers_the_agent_and_rejects_a_duplicate() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let skills = tmp.path().join("hermes-work/skills");
        let args = |key: &str| match Cli::try_parse_from([
            "skills-manager-cli",
            "agents",
            "add-custom",
            key,
            "--path",
            skills.to_str().unwrap(),
            "--name",
            "Hermes Work",
            "--project-path",
            ".hermes/skills",
        ])
        .unwrap()
        .command
        {
            Commands::Tools(args) => args,
            other => panic!("unexpected command {other:?}"),
        };

        run_tools(args("hermes-work"), &store, true).unwrap();
        let custom = tool_service::get_custom_tools(&store);
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].key, "hermes-work");
        assert_eq!(custom[0].display_name, "Hermes Work");
        assert_eq!(
            custom[0].project_relative_skills_dir.as_deref(),
            Some(".hermes/skills")
        );

        assert!(run_tools(args("hermes-work"), &store, true).is_err());
        assert_eq!(tool_service::get_custom_tools(&store).len(), 1);
    }

    #[test]
    fn deployment_dry_runs_refuse_a_foreign_target_without_changes() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let source = tmp.path().join("central/demo");
        let target_root = tmp.path().join("agent-skills");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target_root).unwrap();
        fs::write(source.join("SKILL.md"), "# Demo\n").unwrap();
        tool_service::set_custom_tools(
            &store,
            &[CustomToolDef {
                key: "test_agent".to_string(),
                display_name: "Test Agent".to_string(),
                skills_dir: target_root.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: ToolCategory::Coding,
                icon: None,
            }],
        )
        .unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "skill-demo".to_string(),
                name: "demo".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: Some(source.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: source.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        store
            .insert_scenario(&ScenarioRecord {
                id: "preset-demo".to_string(),
                name: "Demo".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .add_skill_to_scenario("preset-demo", "skill-demo")
            .unwrap();

        let target = target_root.join("demo");
        let foreign = tmp.path().join("foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("mine.txt"), "keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&foreign, &target).unwrap();
        #[cfg(not(unix))]
        {
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("mine.txt"), "keep").unwrap();
        }

        let skill_err = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            true,
        )
        .unwrap_err();
        let preset_err =
            run_preset_deployment(&store, "Demo", &["test_agent".to_string()], true, true)
                .unwrap_err();
        let sync_err = run_sync(&store, Some("Demo"), Some("test_agent"), true).unwrap_err();
        assert_eq!(store.get_active_scenario_id().unwrap(), None);
        assert!(store.get_all_targets().unwrap().is_empty());
        let real_skill_err = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            false,
        )
        .unwrap_err();
        let real_preset_err =
            run_preset_deployment(&store, "Demo", &["test_agent".to_string()], true, false)
                .unwrap_err();
        let real_sync_err = run_sync(&store, Some("Demo"), Some("test_agent"), false).unwrap_err();
        for error in [
            skill_err,
            preset_err,
            sync_err,
            real_skill_err,
            real_preset_err,
            real_sync_err,
        ] {
            let envelope = error_envelope(&error);
            assert_eq!(envelope["code"], "TARGET_CONFLICT");
            assert_eq!(
                envelope["details"]["conflicts"][0]["path"],
                target.to_string_lossy().as_ref()
            );
        }
        assert_eq!(fs::read_to_string(target.join("mine.txt")).unwrap(), "keep");
        assert!(store.get_all_targets().unwrap().is_empty());
    }

    #[test]
    fn parses_agent_friendly_commands_and_aliases() {
        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "skills",
            "deploy",
            "browser",
            "--to",
            "codex",
            "--agent",
            "claude_code",
            "--dry-run",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Deploy {
                    agents,
                    dry_run: true,
                    ..
                }
            }) if agents == vec!["codex", "claude_code"]
        ));

        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "skills",
            "list",
            "--query",
            "react",
            "--tag",
            "frontend",
            "--preset",
            "Web Dev",
            "--deployed-to",
            "claude_code",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::List {
                    query: Some(query),
                    tags,
                    preset: Some(preset),
                    deployed_to: Some(agent),
                    ..
                }
            }) if query == "react"
                && tags == vec!["frontend"]
                && preset == "Web Dev"
                && agent == "claude_code"
        ));

        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "agents",
            "enable",
            "codex",
            "claude_code",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tools(ToolsArgs {
                command: ToolsCommand::Enable { agents }
            }) if agents == vec!["codex", "claude_code"]
        ));

        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "presets",
            "open",
            "Web Dev",
            "--agent",
            "codex",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Presets(PresetArgs {
                command: PresetCommand::Deploy {
                    reference,
                    agents,
                    ..
                }
            }) if reference == "Web Dev" && agents == vec!["codex"]
        ));
    }

    /// One library skill `demo` and one custom agent `test_agent` deploying to
    /// `<tmp>/agent-skills`, with `sync_mode` set to `mode`.
    pub(super) fn sync_mode_fixture(tmp: &Path, mode: &str) -> (SkillStore, PathBuf) {
        let store = SkillStore::new(&tmp.join("skills.db")).unwrap();
        let source = tmp.join("central/demo");
        let target_root = tmp.join("agent-skills");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target_root).unwrap();
        fs::write(
            source.join("SKILL.md"),
            "---\nname: demo\ndescription: test skill\n---\n",
        )
        .unwrap();
        tool_service::set_custom_tools(
            &store,
            &[CustomToolDef {
                key: "test_agent".to_string(),
                display_name: "Test Agent".to_string(),
                skills_dir: target_root.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: ToolCategory::Coding,
                icon: None,
            }],
        )
        .unwrap();
        store.set_setting("sync_mode", mode).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "skill-demo".to_string(),
                name: "demo".to_string(),
                description: Some("test skill".to_string()),
                source_type: "local".to_string(),
                source_ref: Some(source.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: source.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        (store, target_root)
    }

    pub(super) fn recorded_mode(store: &SkillStore) -> String {
        let targets = store.get_all_targets().unwrap();
        assert_eq!(targets.len(), 1);
        targets[0].mode.clone()
    }

    /// #654: a link deployed in Symlink mode is rewritten as a copy by the next
    /// deploy after the setting changed to Copy, so the report counts it and
    /// the audit log records it, dry run included.
    #[cfg(unix)]
    #[test]
    fn deploy_counts_a_link_it_converts_after_switching_to_copy() {
        let tmp = tempdir().unwrap();
        let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
        let deploy = |dry_run: bool| {
            run_skill_deployment(
                &store,
                &["demo".to_string()],
                &["test_agent".to_string()],
                true,
                dry_run,
            )
            .unwrap()
        };
        let target = target_root.join("demo");

        assert_eq!(deploy(false).changed_pairs, 1);
        assert!(fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
        assert_eq!(recorded_mode(&store), "symlink");
        assert_eq!(deploy(false).changed_pairs, 0, "same mode: nothing to do");

        store.set_setting("sync_mode", "copy").unwrap();
        assert_eq!(deploy(true).changed_pairs, 1, "dry run sees the conversion");
        assert!(fs::symlink_metadata(&target).unwrap().file_type().is_symlink());

        let audit_before = store.list_audit(None).unwrap().len();
        assert_eq!(deploy(false).changed_pairs, 1);
        assert!(fs::symlink_metadata(&target).unwrap().is_dir());
        assert_eq!(recorded_mode(&store), "copy");
        assert_eq!(store.list_audit(None).unwrap().len(), audit_before + 1);

        assert_eq!(deploy(false).changed_pairs, 0, "converted: nothing left to do");
    }

    /// #654: changing the setting converts the links deployed in the old mode
    /// without another deploy, and leaves a recorded copy alone when switching
    /// back to Symlink (a copy still serves Symlink mode, #153).
    #[cfg(unix)]
    #[test]
    fn switching_sync_mode_converts_existing_links() {
        let tmp = tempdir().unwrap();
        let (store, target_root) = sync_mode_fixture(tmp.path(), "symlink");
        run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            false,
        )
        .unwrap();
        let target = target_root.join("demo");
        assert_eq!(
            scenario_service::resync_targets_to_sync_mode(&store).unwrap(),
            0,
            "nothing is off the current mode"
        );
        assert!(fs::symlink_metadata(&target).unwrap().file_type().is_symlink());

        store.set_setting("sync_mode", "copy").unwrap();
        assert_eq!(scenario_service::resync_targets_to_sync_mode(&store).unwrap(), 1);
        assert!(fs::symlink_metadata(&target).unwrap().is_dir());
        assert!(target.join("SKILL.md").is_file());
        assert_eq!(recorded_mode(&store), "copy");

        store.set_setting("sync_mode", "symlink").unwrap();
        assert_eq!(scenario_service::resync_targets_to_sync_mode(&store).unwrap(), 0);
        assert!(fs::symlink_metadata(&target).unwrap().is_dir());
    }

    #[test]
    fn parses_the_evaluation_commands() {
        let cli = Cli::try_parse_from([
            "skills-manager-cli",
            "--json",
            "skills",
            "evaluate",
            "browser",
            "--agent",
            "claude_code",
            "--evaluator",
            "skill-judge",
            "--model",
            "sonnet",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Evaluate {
                    reference,
                    agent: Some(agent),
                    evaluator: Some(evaluator),
                    model: Some(model),
                    incoming: false,
                }
            }) if reference == "browser"
                && agent == "claude_code"
                && evaluator == "skill-judge"
                && model == "sonnet"
        ));

        // sm-69q.10
        let cli =
            Cli::try_parse_from(["skills-manager-cli", "skills", "evaluate", "browser", "--incoming"])
                .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Evaluate { incoming: true, .. }
            })
        ));

        let cli =
            Cli::try_parse_from(["skills-manager-cli", "skills", "evaluations", "browser"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Skills(SkillsArgs {
                command: SkillsCommand::Evaluations { reference }
            }) if reference == "browser"
        ));
    }

    #[test]
    fn parses_the_watch_and_fork_commands() {
        let parse = |args: &[&str]| {
            let mut full = vec!["skills-manager-cli", "skills"];
            full.extend_from_slice(args);
            match Cli::try_parse_from(full).unwrap().command {
                Commands::Skills(SkillsArgs { command }) => command,
                other => panic!("{other:?}"),
            }
        };
        assert!(matches!(
            parse(&[
                "watch", "add", "mine", "--git-url", "owner/repo", "--subpath", "skills/x",
                "--branch", "dev", "--revision", "abc123", "--note", "lifted retry",
            ]),
            SkillsCommand::Watch(WatchArgs {
                command: WatchCommand::Add {
                    reference, git_url, subpath: Some(subpath), branch: Some(branch),
                    revision: Some(revision), note: Some(note),
                }
            }) if reference == "mine" && git_url == "owner/repo" && subpath == "skills/x"
                && branch == "dev" && revision == "abc123" && note == "lifted retry"
        ));
        assert!(matches!(
            parse(&["watch", "list", "mine", "--check"]),
            SkillsCommand::Watch(WatchArgs {
                command: WatchCommand::List {
                    reference: Some(reference),
                    all: false,
                    moved: false,
                    check: true,
                }
            }) if reference == "mine"
        ));
        assert!(matches!(
            parse(&["watch", "list", "--all", "--moved"]),
            SkillsCommand::Watch(WatchArgs {
                command: WatchCommand::List {
                    reference: None,
                    all: true,
                    moved: true,
                    check: false,
                }
            })
        ));
        assert!(matches!(
            parse(&["watch", "remove", "mine", "ab12cd34"]),
            SkillsCommand::Watch(WatchArgs {
                command: WatchCommand::Remove { reference, id }
            }) if reference == "mine" && id == "ab12cd34"
        ));
        assert!(matches!(
            parse(&["watch", "seen", "mine", "ab12cd34"]),
            SkillsCommand::Watch(WatchArgs {
                command: WatchCommand::Seen { reference, id }
            }) if reference == "mine" && id == "ab12cd34"
        ));
        assert!(matches!(
            parse(&["fork", "theirs", "--as", "mine"]),
            SkillsCommand::Fork { reference, new_name }
                if reference == "theirs" && new_name == "mine"
        ));
        assert!(
            Cli::try_parse_from(["skills-manager-cli", "skills", "fork", "theirs"]).is_err(),
            "--as is required"
        );
    }

    /// `skills check --json` carries `watched_moved` for every skill, and the
    /// list only when the skill watches something.
    #[test]
    fn check_reports_carry_watched_moved() {
        let report = CheckReport {
            skill_id: "s".to_string(),
            name: "s".to_string(),
            source_type: "local".to_string(),
            update_status: "local_only".to_string(),
            last_check_error: None,
            skipped: false,
            pinned: false,
            watched: WatchedCheck::default(),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["watched_moved"], false);
        assert!(value.get("watched").is_none());
    }

    #[test]
    fn skill_and_preset_deployment_round_trip() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        let source = tmp.path().join("central/demo");
        let target_root = tmp.path().join("agent-skills");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target_root).unwrap();
        fs::write(
            source.join("SKILL.md"),
            "---\nname: demo\ndescription: test skill\n---\n",
        )
        .unwrap();
        fs::write(source.join("payload.txt"), "managed").unwrap();

        let test_agent = CustomToolDef {
            key: "test_agent".to_string(),
            display_name: "Test Agent".to_string(),
            skills_dir: target_root.to_string_lossy().to_string(),
            project_relative_skills_dir: None,
            category: ToolCategory::Coding,
            icon: None,
        };
        tool_service::set_custom_tools(&store, &[test_agent.clone()]).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "skill-demo".to_string(),
                name: "demo".to_string(),
                description: Some("test skill".to_string()),
                source_type: "local".to_string(),
                source_ref: Some(source.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: source.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        let dry_run = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            true,
        )
        .unwrap();
        assert_eq!(dry_run.changed_pairs, 1);
        assert!(!target_root.join("demo").exists());
        assert!(store.get_all_targets().unwrap().is_empty());

        let deployed = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            false,
        )
        .unwrap();
        assert_eq!(deployed.changed_pairs, 1);
        assert_eq!(
            fs::read_to_string(target_root.join("demo/payload.txt")).unwrap(),
            "managed"
        );
        let status = skill_status(&store, "demo").unwrap();
        assert!(status
            .agents
            .iter()
            .any(|agent| agent.key == "test_agent" && agent.deployed));

        let dry_remove = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            false,
            true,
        )
        .unwrap();
        assert_eq!(dry_remove.changed_pairs, 1);
        assert!(target_root.join("demo").exists());

        run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            false,
            false,
        )
        .unwrap();
        assert!(!target_root.join("demo").exists());
        assert!(store.get_all_targets().unwrap().is_empty());
        let audit_count = store.list_audit(None).unwrap().len();
        let noop_remove = run_skill_deployment(
            &store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            false,
            false,
        )
        .unwrap();
        assert_eq!(noop_remove.changed_pairs, 0);
        assert_eq!(store.list_audit(None).unwrap().len(), audit_count);

        store
            .insert_scenario(&ScenarioRecord {
                id: "preset-web".to_string(),
                name: "Web Dev".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store
            .add_skill_to_scenario("preset-web", "skill-demo")
            .unwrap();

        let deployed =
            run_preset_deployment(&store, "Web Dev", &["test_agent".to_string()], true, false)
                .unwrap();
        assert_eq!(deployed.changed_pairs, 1);
        let status = preset_status(&store, "Web Dev", &["test_agent".to_string()], &[]).unwrap();
        assert_eq!(status.agents[0].status, "active");

        store
            .set_setting(
                "disabled_tools",
                &serde_json::to_string(&vec!["test_agent"]).unwrap(),
            )
            .unwrap();
        let status = preset_status(&store, "Web Dev", &[], &[]).unwrap();
        assert!(status
            .agents
            .iter()
            .any(|agent| agent.key == "test_agent" && agent.status == "active"));

        tool_service::set_custom_tools(&store, &[]).unwrap();
        let status = skill_status(&store, "demo").unwrap();
        assert!(status
            .agents
            .iter()
            .any(|agent| { agent.key == "test_agent" && agent.deployed && !agent.installed }));

        run_preset_deployment(&store, "Web Dev", &[], false, false).unwrap();
        tool_service::set_custom_tools(&store, &[test_agent]).unwrap();
        let status = preset_status(&store, "Web Dev", &["test_agent".to_string()], &[]).unwrap();
        assert_eq!(status.agents[0].status, "inactive");
        assert!(!target_root.join("demo").exists());

        store.set_setting("disabled_tools", "[]").unwrap();
        let missing_source = tmp.path().join("central/broken");
        store
            .insert_skill(&SkillRecord {
                id: "skill-broken".to_string(),
                name: "broken".to_string(),
                description: Some("missing source".to_string()),
                source_type: "local".to_string(),
                source_ref: Some(missing_source.to_string_lossy().to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: missing_source.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let audit_count = store.list_audit(None).unwrap().len();
        let error = run_skill_deployment(
            &store,
            &["demo".to_string(), "broken".to_string()],
            &["test_agent".to_string()],
            true,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("deployment incomplete"));
        assert!(target_root.join("demo").exists());
        assert!(!target_root.join("broken").exists());
        let audit = store.list_audit(None).unwrap();
        assert_eq!(audit.len(), audit_count + 1);
        assert_eq!(audit[0].action, "deploy");
        assert_eq!(audit[0].skill_id.as_deref(), Some("skill-demo"));
    }

    const LOCAL_CHECK_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_LOCAL_CHECK_PROBE";

    /// `skills check` on a local skill used to answer `skipped: true` with
    /// whatever status was stored, which reads as "checked, up to date" (#590).
    /// A check takes the central-repo lock, so this runs in a child test
    /// process whose library root is a temp folder, never the live one.
    #[test]
    fn check_compares_a_local_skill_with_its_source_folder() {
        let root = tempdir().unwrap();
        let name = concat!(module_path!(), "::local_check_probe").split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(LOCAL_CHECK_PROBE_ENV, root.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "run by check_compares_a_local_skill_with_its_source_folder in a child process"]
    fn local_check_probe() {
        let Some(root) = std::env::var_os(LOCAL_CHECK_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(root.join("skills")));
        fs::create_dir_all(&base).unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        let source = root.join("work/demo");
        let central = root.join("central/demo");
        for dir in [&source, &central] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        }
        let hash = installer::hash_local_source(&source).unwrap();
        let record = |id: &str, source_type: &str| SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: source_type.to_string(),
            source_ref: Some(source.to_string_lossy().to_string()),
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: central.with_file_name(id).to_string_lossy().to_string(),
            content_hash: Some(hash.clone()),
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "unknown".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        // As an install leaves it: checked a moment ago, nothing compared yet.
        let mut installed = record("demo", "local");
        installed.update_status = "local_only".to_string();
        installed.last_checked_at = Some(chrono::Utc::now().timestamp_millis());
        store.insert_skill(&installed).unwrap();
        let check = || {
            run_check(&store, Some("demo"), false, false)
                .unwrap()
                .remove(0)
        };

        let report = check();
        assert!(!report.skipped);
        assert_eq!(report.update_status, "up_to_date");

        fs::write(source.join("SKILL.md"), "---\nname: demo\n---\nedited\n").unwrap();
        assert_eq!(check().update_status, "update_available");

        fs::remove_dir_all(&source).unwrap();
        assert_eq!(check().update_status, "source_missing");

        store.insert_skill(&record("imported", "import")).unwrap();
        let report = run_check(&store, Some("imported"), false, false)
            .unwrap()
            .remove(0);
        assert_eq!(report.update_status, "source_missing");

        store.insert_skill(&record("site", "well-known")).unwrap();
        let report = run_check(&store, Some("site"), false, true)
            .unwrap()
            .remove(0);
        assert!(report.skipped);

        // The checks took their lock in the temp library.
        assert!(base.join(".skills-manager.lock").exists());
    }

    // ── pin and diff (sm-69q.5) ──

    #[test]
    fn parses_pin_unpin_and_diff() {
        let parse = |args: &[&str]| {
            let mut full = vec!["skills-manager-cli", "skills"];
            full.extend_from_slice(args);
            match Cli::try_parse_from(full).map(|cli| cli.command) {
                Ok(Commands::Skills(SkillsArgs { command })) => Ok(command),
                Ok(other) => panic!("unexpected command {other:?}"),
                Err(err) => Err(err),
            }
        };
        assert!(matches!(
            parse(&["pin", "browser", "--note", "reviewed"]).unwrap(),
            SkillsCommand::Pin { reference, note: Some(note) }
                if reference == "browser" && note == "reviewed"
        ));
        assert!(matches!(
            parse(&["unpin", "browser"]).unwrap(),
            SkillsCommand::Unpin { reference } if reference == "browser"
        ));
        assert!(matches!(
            parse(&["diff", "browser"]).unwrap(),
            SkillsCommand::Diff { upstream: false, commits: false, .. }
        ));
        assert!(matches!(
            parse(&["diff", "browser", "--commits"]).unwrap(),
            SkillsCommand::Diff { upstream: false, commits: true, .. }
        ));
        assert!(parse(&["diff", "browser", "--upstream", "--commits"]).is_err());
        assert!(matches!(
            parse(&["list", "--pinned"]).unwrap(),
            SkillsCommand::List { pinned: true, .. }
        ));
    }

    #[test]
    fn update_all_names_a_pinned_skill_and_check_carries_the_pin() {
        let skill = SkillRecord {
            id: "s".to_string(),
            name: "pinned-one".to_string(),
            description: None,
            source_type: "git".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: "/x".to_string(),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "update_available".to_string(),
            last_checked_at: None,
            last_check_error: None,
        };
        let value = serde_json::to_value(UpdateReport::pinned(&skill, None)).unwrap();
        assert_eq!(value["pinned"], true);
        assert_eq!(value["refreshed"], false);
        assert_eq!(value["name"], "pinned-one");
        assert!(value["error"].is_null());

        let plain = UpdateReport::new(&skill, UpdateOutcome::Unchanged);
        assert!(serde_json::to_value(plain).unwrap().get("pinned").is_none());
    }

    const PIN_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_PIN_PROBE";

    /// `update --all` on a library with a pinned skill, run in a child test
    /// process so the library root can be pointed at a temp folder without
    /// touching the other tests in this binary.
    #[test]
    fn update_all_skips_a_pinned_skill_and_a_single_update_refuses() {
        let root = tempdir().unwrap();
        let name = concat!(module_path!(), "::update_pin_probe")
            .split_once("::")
            .unwrap()
            .1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(PIN_PROBE_ENV, root.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "run by update_all_skips_a_pinned_skill_and_a_single_update_refuses in a child process"]
    fn update_pin_probe() {
        let Some(root) = std::env::var_os(PIN_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        let dir = skills.join("held");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---
name: held
---
").unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        let rev = "1".repeat(40);
        store
            .insert_skill(&SkillRecord {
                id: "held-id".to_string(),
                name: "held".to_string(),
                description: None,
                source_type: "git".to_string(),
                // Never contacted: a pinned skill is skipped before any network.
                source_ref: Some("https://pin-cli-test.invalid/r.git".to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: Some(rev.clone()),
                remote_revision: Some("2".repeat(40)),
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "update_available".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        pinning::pin(&store, "held-id", Some("reviewed")).unwrap();

        let reports = run_update(&store, None, true).unwrap();
        assert_eq!(reports.len(), 1);
        let value = serde_json::to_value(&reports[0]).unwrap();
        assert_eq!(value["name"], "held");
        assert_eq!(value["pinned"], true);
        assert_eq!(value["refreshed"], false);
        assert!(value["error"].is_null());
        let row = store.get_skill_by_id("held-id").unwrap().unwrap();
        assert_eq!(row.source_revision.as_deref(), Some(rev.as_str()));

        let single = run_update(&store, Some("held"), false).unwrap();
        let message = single[0].error.as_deref().unwrap();
        assert!(message.contains("skills unpin held"), "{message}");
    }

    const KEPT_LOCAL_PROBE_ENV: &str = "SKILLS_MANAGER_CLI_KEPT_LOCAL_PROBE";

    /// sm-2eo.4: `skills show` and `skills status` report a baseline only for
    /// a git or skills.sh skill. A keep-local stopped before removing the
    /// baseline leaves one beside a local skill until the next start. Run in
    /// a child test process, as above.
    #[test]
    fn show_and_status_report_no_baseline_left_beside_a_local_skill() {
        let root = tempdir().unwrap();
        let name = concat!(module_path!(), "::kept_local_probe").split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(KEPT_LOCAL_PROBE_ENV, root.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "run by show_and_status_report_no_baseline_left_beside_a_local_skill in a child process"]
    fn kept_local_probe() {
        let Some(root) = std::env::var_os(KEPT_LOCAL_PROBE_ENV).map(PathBuf::from) else {
            return;
        };
        let base = root.join("base");
        let skills = root.join("skills");
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills.clone()));
        fs::create_dir_all(&base).unwrap();
        let dir = skills.join("kept");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: kept\n---\n").unwrap();
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        store
            .insert_skill(&SkillRecord {
                id: "kept-id".to_string(),
                name: "kept".to_string(),
                description: None,
                source_type: "git".to_string(),
                source_ref: Some("https://kept-cli-test.invalid/r.git".to_string()),
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: Some("1".repeat(40)),
                remote_revision: Some("1".repeat(40)),
                central_path: dir.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "up_to_date".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let origin = app_lib::core::baseline::Origin::Install;
        app_lib::core::baseline::record("kept-id", &"1".repeat(40), origin, &dir).unwrap();
        assert!(show_skill(&store, "kept").unwrap().baseline.is_some());
        assert!(skill_status(&store, "kept").unwrap().baseline.is_some());

        // What a keep-local stopped after its save leaves: a local skill, and
        // the baseline it no longer has a source for.
        store
            .update_skill_after_reinstall(
                "kept-id", "kept", None, "local", None, None, None, None, None, None, None, "local_only",
            )
            .unwrap();
        assert!(app_lib::core::baseline::load("kept-id").unwrap().is_some());
        assert!(show_skill(&store, "kept").unwrap().baseline.is_none());
        assert!(skill_status(&store, "kept").unwrap().baseline.is_none());
    }

    // sm-69q.4: the update path itself is tested end to end in
    // core::baseline::overwrites; this pins the CLI's JSON shape.
    #[test]
    fn update_reports_held_overwrites_beside_removals_and_omits_them_when_empty() {
        let report = |outcome, overwrites| UpdateReport {
            skill_id: "id".to_string(),
            name: "demo".to_string(),
            source_type: "git".to_string(),
            outcome,
            skipped: false,
            refreshed: false,
            error: None,
            update_status: "up_to_date".to_string(),
            suggested_sources: Vec::new(),
            held_back_removals: Vec::new(),
            pinned: false,
            overwrites,
        };
        let plain = serde_json::to_value(report(UpdateOutcome::Unchanged, HeldOverwrites::default())).unwrap();
        assert!(plain.get("held_back_overwrites").is_none(), "{plain}");
        assert!(plain.get("held_back_reason").is_none(), "{plain}");

        let held = serde_json::to_value(report(UpdateOutcome::HeldOverwrites, HeldOverwrites {
            held_back_overwrites: vec!["library: SKILL.md".to_string()],
            held_back_reason: Some(app_lib::core::baseline::OverwriteReason::LocalChanges),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(held["refreshed"], false);
        assert_eq!(held["held_back_overwrites"][0], "library: SKILL.md");
        assert_eq!(held["held_back_reason"], "local_changes");
        assert!(held["error"].is_null(), "a hold is not an error");
        assert!(held.get("merged").is_none() && held.get("merge_conflicts").is_none());
    }

    // sm-69q.6: a merged update names its merged files; a held merge its
    // conflicts. Both are omitted when empty.
    #[test]
    fn update_reports_merged_files_and_merge_conflicts() {
        use app_lib::core::skill_update_merge::{ConflictKind, MergeConflict};
        let report = |outcome, overwrites| UpdateReport {
            skill_id: "id".to_string(),
            name: "demo".to_string(),
            source_type: "git".to_string(),
            outcome,
            skipped: false,
            refreshed: outcome == UpdateOutcome::Merged,
            error: None,
            update_status: "up_to_date".to_string(),
            suggested_sources: Vec::new(),
            held_back_removals: Vec::new(),
            pinned: false,
            overwrites,
        };
        let merged = serde_json::to_value(report(UpdateOutcome::Merged, HeldOverwrites {
            merged: vec!["SKILL.md".to_string()],
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(merged["merged"][0], "SKILL.md");
        assert!(merged.get("merge_conflicts").is_none());
        let held = serde_json::to_value(report(UpdateOutcome::HeldMergeConflict, HeldOverwrites {
            merge_conflicts: vec![MergeConflict {
                path: "notes.md".to_string(),
                kind: ConflictKind::Text,
                local_sha256: None,
                upstream_sha256: None,
            }],
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(held["merge_conflicts"][0]["path"], "notes.md");
        assert_eq!(held["merge_conflicts"][0]["kind"], "text");
    }
}

// sm-69q.11: the adapted-skills scenarios through the CLI.
#[cfg(test)]
#[path = "../cli/tests/adapted_skills.rs"]
mod adapted_skills_tests;

// sm-69q.18: git restore / clone / pull leave no stale database behind.
#[cfg(test)]
#[path = "../cli/tests/stale_db.rs"]
mod stale_db_tests;

// sm-m4g: a CLI command never chooses a preset.
#[cfg(test)]
#[path = "../cli/tests/no_active_preset.rs"]
mod no_active_preset_tests;

// sm-1pg.2: `skills deploy --dry-run` lists what a mode conversion rewrites.
#[cfg(test)]
#[path = "../cli/tests/sync_mode_deploy.rs"]
mod sync_mode_deploy_tests;

// sm-2eo.7: `health` parses and exits as `skills update` does.
#[cfg(test)]
#[path = "../cli/tests/health.rs"]
mod health_tests;

// sm-1pg.3: one skill per install, and dry runs that fail like the real run.
#[cfg(test)]
#[path = "../cli/tests/cli_contracts.rs"]
mod cli_contracts_tests;

/// Binary-wide mutex and RAII guard serializing runtime base/home/skills dir
/// overrides across ALL in-process tests in `skills-manager-cli` when running
/// under single-process `cargo test --bin` (`AGY-W9-W2-8`).
#[cfg(test)]
pub(crate) static CLI_RUNTIME_OVERRIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct CliRuntimeOverrideGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl CliRuntimeOverrideGuard {
    pub(crate) fn acquire() -> Self {
        let lock = CLI_RUNTIME_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Self { _lock: lock }
    }
}

#[cfg(test)]
impl Drop for CliRuntimeOverrideGuard {
    fn drop(&mut self) {
        app_lib::core::central_repo::set_runtime_skills_dir_override(None);
        app_lib::core::central_repo::set_runtime_base_dir_override(None);
        app_lib::core::central_repo::set_runtime_home_dir_override(None);
    }
}

// Stage 2 Track 2 Wave 2: composable presets & preset-to-target bindings CLI.
#[cfg(test)]
#[path = "../cli/tests/preset_composition_and_bindings.rs"]
mod preset_composition_and_bindings_tests;

#[cfg(test)]
mod project_tests {
    use super::*;
    use app_lib::core::skill_store::SkillRecord;
    use app_lib::core::tool_adapters::{CustomToolDef, ToolCategory};
    use std::fs;
    use tempfile::{tempdir, TempDir};

    struct Fx {
        tmp: TempDir,
        store: SkillStore,
        repo: PathBuf,
    }

    fn write_skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n{body}\n")).unwrap();
    }

    /// A store with a custom agent whose project directory is `.test/skills`,
    /// one library skill `demo`, and one registered project.
    fn fixture() -> Fx {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("skills.db")).unwrap();
        tool_service::set_custom_tools(
            &store,
            &[CustomToolDef {
                key: "test_agent".to_string(),
                display_name: "Test Agent".to_string(),
                skills_dir: tmp.path().join("agent-skills").to_string_lossy().to_string(),
                project_relative_skills_dir: Some(".test/skills".to_string()),
                category: ToolCategory::Coding,
                icon: None,
            }],
        )
        .unwrap();
        let central = tmp.path().join("central/demo");
        write_skill(&central, "demo", "# Demo");
        store
            .insert_skill(&SkillRecord {
                id: "skill-demo".to_string(),
                name: "demo".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: central.to_string_lossy().to_string(),
                content_hash: None,
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        project_cmd::add_project_internal(&store, repo.to_string_lossy().to_string()).unwrap();
        let repo = dunce::canonicalize(&repo).unwrap();
        Fx { tmp, store, repo }
    }

    fn repo_ref(fx: &Fx) -> String {
        fx.repo.to_string_lossy().to_string()
    }

    fn envelope_code(err: &anyhow::Error) -> String {
        error_envelope(err)["code"].as_str().unwrap().to_string()
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("skills-manager-cli").chain(args.iter().copied()))
    }

    #[test]
    fn parses_project_commands() {
        assert!(parse(&["projects", "deploy", ".", "demo", "--agent", "codex", "--dry-run"]).is_ok());
        assert!(parse(&["projects", "deploy", ".", "--preset", "Web", "--to", "codex"]).is_ok());
        assert!(parse(&["projects", "deploy", ".", "demo"]).is_err(), "--agent is required");
        assert!(parse(&["projects", "deploy", ".", "--agent", "codex"]).is_err(), "skills or --preset");
        assert!(
            parse(&["projects", "deploy", ".", "demo", "--preset", "Web", "--agent", "codex"]).is_err(),
            "skills and --preset are exclusive"
        );
        assert!(parse(&["projects", "undeploy", ".", "demo"]).is_ok(), "--agent is optional");
        assert!(parse(&["projects", "undeploy", ".", "demo", "--force", "--from", "codex"]).is_ok());
        assert!(parse(&["projects", "import", ".", "mine"]).is_err(), "--agent is required");
        assert!(parse(&["--json", "projects", "show", ".", "--agent", "codex"]).is_ok());
    }

    /// `--skills-root` opens another database, which has no projects.
    #[test]
    fn projects_commands_refuse_skills_root() {
        let cli = parse(&["--skills-root", "/tmp/elsewhere", "projects", "list"]).unwrap();
        let err = reject_skills_root_for_projects(&cli).unwrap_err();
        assert!(err.to_string().contains("--skills-root"));
        let other = parse(&["--skills-root", "/tmp/elsewhere", "skills", "list"]).unwrap();
        assert!(reject_skills_root_for_projects(&other).is_ok());
        let plain = parse(&["projects", "list"]).unwrap();
        assert!(reject_skills_root_for_projects(&plain).is_ok());
    }

    #[test]
    fn resolve_project_accepts_any_spelling_and_explains_an_unregistered_dir() {
        let fx = fixture();
        let id = fx.store.get_all_projects().unwrap()[0].id.clone();
        for spelling in [repo_ref(&fx), format!("{}/", repo_ref(&fx)), id.clone(), "repo".to_string()] {
            assert_eq!(resolve_project(&fx.store, &spelling).unwrap().id, id, "{spelling}");
        }
        let other = fx.tmp.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let err = resolve_project(&fx.store, &other.to_string_lossy()).unwrap_err();
        assert!(err.to_string().contains("projects add"), "{err}");
        let err = resolve_project(&fx.store, "nope").unwrap_err();
        assert!(err.to_string().contains("projects list"), "{err}");
    }

    #[test]
    fn project_dry_runs_write_nothing() {
        let fx = fixture();
        let repo = repo_ref(&fx);
        let target = fx.repo.join(".test/skills/demo");

        // add --dry-run: no row, no directories predicted or created (F10).
        let fresh = fx.tmp.path().join("fresh");
        fs::create_dir_all(&fresh).unwrap();
        let report = add_project(&fx.store, &fresh, true).unwrap();
        assert!(report.project_id.is_none());
        assert!(report.created_dirs.is_empty());
        assert!(!fresh.join(".claude").exists());
        assert_eq!(fx.store.get_all_projects().unwrap().len(), 1);

        // deploy --dry-run: reported, not written.
        let report = deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], true).unwrap();
        assert_eq!(report.targets[0].result, "would_create");
        assert!(fs::symlink_metadata(&target).is_err());
        assert!(fx.store.list_audit(None).unwrap().is_empty());

        // a real deploy, so there is something to undeploy.
        let report = deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], false).unwrap();
        assert_eq!(report.targets[0].result, "created");
        assert!(target.join("SKILL.md").is_file());
        let audits = fx.store.list_audit(None).unwrap().len();

        // undeploy --dry-run: reported, not removed.
        let report = undeploy_from_project(&fx.store, &repo, &["demo".into()], None, &[], false, true).unwrap();
        assert_eq!(report.targets[0].result, "would_remove");
        assert!(target.join("SKILL.md").is_file());
        assert_eq!(fx.store.list_audit(None).unwrap().len(), audits);

        // import --dry-run of a project-only skill: no library row.
        write_skill(&fx.repo.join(".test/skills/mine"), "mine", "# Mine");
        let report = import_from_project(&fx.store, &repo, "mine", "test_agent", false, true).unwrap();
        assert_eq!(report.result.action, project_cmd::ProjectImportAction::Create);
        assert_eq!(fx.store.get_all_skills().unwrap().len(), 1);

        // remove --dry-run: still registered.
        let mut cli = parse(&["projects", "remove", &repo, "--dry-run"]).unwrap();
        let Commands::Projects(args) = std::mem::replace(&mut cli.command, Commands::Repo(RepoArgs { command: RepoCommand::Status })) else {
            unreachable!()
        };
        run_projects(args, &fx.store, true).unwrap();
        assert_eq!(fx.store.get_all_projects().unwrap().len(), 1);
    }

    /// Something else sits where the skill would go: the dry run must refuse
    /// with the machine-readable conflict, exactly as the real run would.
    #[test]
    fn deploy_refuses_a_foreign_directory_in_dry_run_and_real_run() {
        let fx = fixture();
        let squatter = fx.repo.join(".test/skills/demo");
        fs::create_dir_all(&squatter).unwrap();
        fs::write(squatter.join("notes.txt"), "not a skill").unwrap();

        for dry_run in [true, false] {
            let err = deploy_to_project(&fx.store, &repo_ref(&fx), &["demo".into()], None, &["test_agent".into()], dry_run).unwrap_err();
            assert_eq!(envelope_code(&err), "TARGET_CONFLICT", "dry_run={dry_run}: {err:#}");
        }
        assert_eq!(fs::read_to_string(squatter.join("notes.txt")).unwrap(), "not a skill");
    }

    #[test]
    fn undeploy_refuses_an_edited_copy_in_dry_run_and_removes_it_with_force() {
        let fx = fixture();
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let repo = repo_ref(&fx);
        deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], false).unwrap();
        let copy = fx.repo.join(".test/skills/demo");
        fs::write(copy.join("SKILL.md"), "---\nname: demo\n---\n# Edited\n").unwrap();

        for dry_run in [true, false] {
            let err = undeploy_from_project(&fx.store, &repo, &["demo".into()], None, &[], false, dry_run).unwrap_err();
            assert_eq!(envelope_code(&err), "TARGET_CONFLICT", "dry_run={dry_run}");
            assert!(copy.join("SKILL.md").is_file());
        }
        let report = undeploy_from_project(&fx.store, &repo, &["demo".into()], None, &[], true, false).unwrap();
        assert_eq!(report.targets[0].result, "removed");
        assert!(!copy.exists());
    }

    /// The dry run of an import that would overwrite a differing library copy
    /// refuses it the way the real run does.
    #[test]
    fn import_dry_run_refuses_an_overwrite_without_force() {
        let fx = fixture();
        fx.store.set_setting("sync_mode", "copy").unwrap();
        let repo = repo_ref(&fx);
        deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], false).unwrap();
        fs::write(fx.repo.join(".test/skills/demo/SKILL.md"), "---\nname: demo\n---\n# Better\n").unwrap();

        let err = import_from_project(&fx.store, &repo, "demo", "test_agent", false, true).unwrap_err();
        assert_eq!(envelope_code(&err), "TARGET_CONFLICT");
        let ok = import_from_project(&fx.store, &repo, "demo", "test_agent", true, true).unwrap();
        assert_eq!(ok.result.action, project_cmd::ProjectImportAction::Overwrite);
    }

    /// Review finding 1: the CLI must delete the copy it planned and checked
    /// (the disabled one), never the unrelated files in the enabled slot, and
    /// report that path.
    #[test]
    fn undeploy_removes_the_planned_copy_not_the_enabled_slot() {
        let fx = fixture();
        let disabled = fx.repo.join(".test/skills-disabled/demo");
        fs::create_dir_all(&disabled).unwrap();
        fs::copy(fx.tmp.path().join("central/demo/SKILL.md"), disabled.join("SKILL.md")).unwrap();
        let junk = fx.repo.join(".test/skills/demo");
        fs::create_dir_all(&junk).unwrap();
        fs::write(junk.join("notes.txt"), "mine").unwrap();

        let report = undeploy_from_project(&fx.store, &repo_ref(&fx), &["demo".into()], None, &[], false, false).unwrap();
        assert_eq!(report.targets.len(), 1);
        assert_eq!(PathBuf::from(&report.targets[0].path), disabled);
        assert!(!disabled.exists(), "the planned copy is removed");
        assert_eq!(fs::read_to_string(junk.join("notes.txt")).unwrap(), "mine");
    }

    #[test]
    fn deploy_is_idempotent_and_reports_already_deployed() {
        let fx = fixture();
        let repo = repo_ref(&fx);
        deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], false).unwrap();
        let again = deploy_to_project(&fx.store, &repo, &["demo".into()], None, &["test_agent".into()], false).unwrap();
        assert_eq!(again.targets[0].result, "already_deployed");
        assert_eq!(again.changed_pairs, 0);
    }

    #[test]
    fn projects_add_dry_run_and_real_run_agree_on_lazy_dirs() {
        let fx = fixture();
        let fresh = fx.tmp.path().join("lazy-repo");
        fs::create_dir_all(&fresh).unwrap();

        let dry = add_project(&fx.store, &fresh, true).unwrap();
        assert!(dry.dry_run);
        assert!(dry.project_id.is_none());
        assert!(dry.created_dirs.is_empty());
        assert!(!fresh.join(".claude").exists());

        let real = add_project(&fx.store, &fresh, false).unwrap();
        assert!(!real.dry_run);
        assert!(real.project_id.is_some());
        assert_eq!(real.created_dirs, dry.created_dirs);
        assert!(real.created_dirs.is_empty());
        assert!(!fresh.join(".claude").exists());
        assert!(!fresh.join(".claude/skills").exists());
        assert!(!fresh.join(".claude/skills-disabled").exists());
    }

    #[test]
    fn skills_status_and_show_include_project_deployments() {
        let fx = fixture();
        let repo = repo_ref(&fx);
        deploy_to_project(
            &fx.store,
            &repo,
            &["demo".into()],
            None,
            &["test_agent".into()],
            false,
        )
        .unwrap();

        let status_json = serde_json::to_value(skill_status(&fx.store, "demo").unwrap()).unwrap();
        assert_eq!(status_json["deployed_to"], serde_json::json!([]));
        let status_deps = status_json["deployments"].as_array().unwrap();
        assert_eq!(status_deps.len(), 1, "{status_json}");
        assert_eq!(status_deps[0]["target_kind"], "project_dir");
        assert_eq!(status_deps[0]["agent_key"], "test_agent");
        assert_eq!(status_deps[0]["project_name"], "repo");
        assert_eq!(status_deps[0]["relative_path"], "demo");
        assert_eq!(status_deps[0]["enabled"], true);

        let show_json = serde_json::to_value(show_skill(&fx.store, "demo").unwrap()).unwrap();
        let show_deps = show_json["deployments"].as_array().unwrap();
        assert_eq!(show_deps.len(), 1, "{show_json}");
        assert_eq!(show_deps[0]["target_kind"], "project_dir");
        assert_eq!(show_deps[0]["agent_key"], "test_agent");
    }

    #[test]
    fn projects_show_reports_overlaps_and_name_collisions() {
        let fx = fixture();
        let repo = repo_ref(&fx);

        // Deploy `demo` globally for `test_agent` so deploying it to the
        // project creates a global+project double-load overlap.
        run_skill_deployment(
            &fx.store,
            &["demo".to_string()],
            &["test_agent".to_string()],
            true,
            false,
        )
        .unwrap();

        let dry_deploy = deploy_to_project(
            &fx.store,
            &repo,
            &["demo".into()],
            None,
            &["test_agent".into()],
            true,
        )
        .unwrap();
        assert!(
            !dry_deploy.targets[0].warnings.is_empty(),
            "dry-run project deploy should surface non-blocking overlap warnings"
        );

        deploy_to_project(
            &fx.store,
            &repo,
            &["demo".into()],
            None,
            &["test_agent".into()],
            false,
        )
        .unwrap();

        // Add a second active project skill declaring the same frontmatter `name: demo`.
        write_skill(&fx.repo.join(".test/skills/demo-dup"), "demo", "# Duplicate name");

        let show_json = serde_json::to_value(show_project(&fx.store, &repo, None).unwrap()).unwrap();
        let overlaps = show_json["overlaps"].as_array().unwrap();
        assert!(
            overlaps.iter().any(|item| {
                item["agent_key"] == "test_agent"
                    && item["frontmatter_name"] == "demo"
                    && item["match_reason"] == "same_skill"
            }),
            "expected global+project overlap in projects show JSON: {show_json}"
        );

        let collisions = show_json["name_collisions"].as_array().unwrap();
        assert_eq!(collisions.len(), 1, "{show_json}");
        assert_eq!(collisions[0]["frontmatter_name"], "demo");
        assert_eq!(collisions[0]["scope"], "within_target");
        assert_eq!(collisions[0]["entries"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn r1_agy3_codex18_projects_show_agent_filter_uses_reader_set_and_syncs_nested_project() {
        let fx = fixture();
        let repo = repo_ref(&fx);

        // Configure explicit global dirs for `codex` and `cline` (so both are installed & enabled).
        let codex_global = fx.tmp.path().join("global/codex/skills");
        let cline_global = fx.tmp.path().join("global/agents/skills");
        fs::create_dir_all(&codex_global).unwrap();
        fs::create_dir_all(&cline_global).unwrap();
        fx.store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "codex": codex_global,
                    "cline": cline_global,
                    "antigravity": fx.tmp.path().join("global/antigravity/skills"),
                })
                .to_string(),
            )
            .unwrap();

        // Deploy `demo` globally for BOTH `codex` and `cline`.
        run_skill_deployment(
            &fx.store,
            &["demo".to_string()],
            &["codex".to_string(), "cline".to_string()],
            true,
            false,
        )
        .unwrap();

        // Deploy `demo` into the project's shared `.agents/skills` (canonical group `antigravity`,
        // read by BOTH `codex` and `cline`), plus a colliding `demo-dup` declaring `name: demo`.
        deploy_to_project(
            &fx.store,
            &repo,
            &["demo".into()],
            None,
            &["antigravity".into()],
            false,
        )
        .unwrap();
        write_skill(&fx.repo.join(".agents/skills/demo-dup"), "demo", "# Duplicate");

        // Filter by `--agent codex`: must include `.agents/skills` entries, ONLY `codex` overlaps
        // (both `demo` via same_skill and `demo-dup` via same_frontmatter_name, never `cline`),
        // collisions affecting `codex`, and keep nested `project.overlaps`/`name_collisions` synced!
        let codex_show = show_project(&fx.store, &repo, Some("codex")).unwrap();
        assert_eq!(codex_show.skills.len(), 2, "codex reads .agents/skills");
        assert_eq!(codex_show.overlaps.len(), 2);
        assert!(codex_show.overlaps.iter().all(|o| o.agent_key == "codex"));
        assert!(codex_show
            .overlaps
            .iter()
            .any(|o| o.match_reason == "same_skill"));
        assert!(codex_show
            .overlaps
            .iter()
            .any(|o| o.match_reason == "same_frontmatter_name"));
        assert_eq!(codex_show.name_collisions.len(), 1);
        assert_eq!(codex_show.project.project.overlaps, codex_show.overlaps);
        assert_eq!(
            codex_show.project.project.name_collisions,
            codex_show.name_collisions
        );

        // Filter by `--agent cline`: must include ONLY `cline` overlaps (never `codex`),
        // and keep nested `project.overlaps` in sync!
        let cline_show = show_project(&fx.store, &repo, Some("cline")).unwrap();
        assert_eq!(cline_show.skills.len(), 2);
        assert_eq!(cline_show.overlaps.len(), 2);
        assert!(cline_show.overlaps.iter().all(|o| o.agent_key == "cline"));
        assert_eq!(cline_show.project.project.overlaps, cline_show.overlaps);
    }

    #[test]
    fn r1_codex20_skills_list_deployed_to_matches_project_only_and_shared_readers_excluding_disabled() {
        let fx = fixture();
        let repo = repo_ref(&fx);

        let codex_global = fx.tmp.path().join("global/codex/skills");
        let ag_global = fx.tmp.path().join("global/antigravity/skills");
        let claude_global = fx.tmp.path().join("global/claude/skills");
        fs::create_dir_all(&codex_global).unwrap();
        fs::create_dir_all(&ag_global).unwrap();
        fs::create_dir_all(&claude_global).unwrap();
        fx.store
            .set_setting(
                "custom_tool_paths",
                &serde_json::json!({
                    "codex": codex_global,
                    "antigravity": ag_global,
                    "claude_code": claude_global,
                })
                .to_string(),
            )
            .unwrap();

        // Add a second managed skill that will be deployed ONLY as disabled in `.claude/skills-disabled`.
        let disabled_src = fx.tmp.path().join("center/paused-skill");
        write_skill(&disabled_src, "paused-skill", "# Paused");
        fx.store
            .insert_skill(&app_lib::core::skill_store::SkillRecord {
                id: "s-paused".to_string(),
                name: "paused-skill".to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: disabled_src.to_string_lossy().to_string(),
                content_hash: app_lib::core::content_hash::hash_directory(&disabled_src).ok(),
                enabled: true,
                created_at: 1,
                updated_at: 1,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            })
            .unwrap();

        // Deploy `demo` ONLY to project `.agents/skills` (no global deployment).
        deploy_to_project(
            &fx.store,
            &repo,
            &["demo".into()],
            None,
            &["antigravity".into()],
            false,
        )
        .unwrap();

        // Place `paused-skill` strictly in `.claude/skills-disabled` and reconcile.
        write_skill(
            &fx.repo.join(".claude/skills-disabled/paused-skill"),
            "paused-skill",
            "# Paused",
        );
        project_cmd::get_project_detail_internal(&fx.store, &fx.store.get_all_projects().unwrap()[0].id)
            .unwrap();

        // `--deployed-to codex` matches `demo` via shared `.agents/skills` reader membership!
        let codex_listed =
            list_skills_filtered(&fx.store, None, &[], None, Some("codex"), false, false, None)
                .unwrap();
        assert_eq!(codex_listed.len(), 1);
        assert_eq!(codex_listed[0].name, "demo");
        // Legacy `deployed_to` field remains backward-compatible (empty for project-only skill).
        assert!(codex_listed[0].deployed_to.is_empty());

        // `--deployed-to antigravity` also matches `demo`.
        let ag_listed = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("antigravity"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(ag_listed.len(), 1);
        assert_eq!(ag_listed[0].name, "demo");

        // `--deployed-to claude_code` must NOT match the disabled-only skill.
        let claude_listed = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("claude_code"),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(claude_listed.is_empty());
    }

    #[test]
    fn r1_codex23_v9_upgraded_project_deployments_visible_immediately_in_skills_status_show_list() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("skills.db");
        let center_demo = tmp.path().join("center/demo");
        let repo = tmp.path().join("repo");
        write_skill(&center_demo, "demo", "# Demo");
        write_skill(&repo.join(".claude/skills/demo"), "demo", "# Demo");
        let center_hash = app_lib::core::content_hash::hash_directory(&center_demo).unwrap();

        // Build a v9 database directly (simulating pre-Wave-7 user with an existing project).
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
            // Create up through v9 schema by initializing via SkillStore on a temp DB or direct DDL:
            // easier and faithful: let SkillStore create v10, then drop v10 tables & revert user_version to 9.
        }
        let _seed = SkillStore::new(&db_path).unwrap();
        drop(_seed);
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;
                 DROP TABLE target_entries;
                 DROP TABLE deployments;
                 DROP TABLE deployment_targets;
                 PRAGMA user_version = 9;
                 PRAGMA foreign_keys=ON;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO skills (id, name, source_type, central_path, content_hash, enabled, created_at, updated_at, status)
                 VALUES ('s-demo', 'demo', 'local', ?1, ?2, 1, 10, 10, 'ok')",
                rusqlite::params![center_demo.to_string_lossy().to_string(), center_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projects (id, name, path, workspace_type, sort_order, created_at, updated_at)
                 VALUES ('p-v9', 'repo', ?1, 'project', 0, 10, 10)",
                rusqlite::params![repo.to_string_lossy().to_string()],
            )
            .unwrap();
        }

        // Opening the DB upgrades v9 -> v10 purely in SQLite (zero disk I/O -> 0 project targets yet).
        let store = SkillStore::new(&db_path).unwrap();
        assert!(
            store
                .list_deployment_targets_for_project("p-v9")
                .unwrap()
                .is_empty(),
            "migration must stay disk-free"
        );

        // Immediately query `skills status` WITHOUT opening any project command first!
        let status = skill_status(&store, "demo").unwrap();
        assert_eq!(status.deployments.len(), 1);
        assert_eq!(status.deployments[0].target_kind, "project_dir");
        assert_eq!(status.deployments[0].agent_key, "claude_code");
        assert_eq!(status.deployments[0].project_id.as_deref(), Some("p-v9"));

        // `skills show` and `skills list --deployed-to claude_code` agree immediately.
        let show = show_skill(&store, "demo").unwrap();
        assert_eq!(show.deployments.len(), 1);
        let listed = list_skills_filtered(
            &store,
            None,
            &[],
            None,
            Some("claude_code"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "demo");
    }

    #[test]
    fn r2_m8_skills_list_deployed_to_accepts_registered_linked_workspace_reader() {
        let fx = fixture();
        let linked_root = fx.tmp.path().join("workshop-skills");
        write_skill(&linked_root.join("demo"), "demo", "# Demo");

        // Register a linked workspace whose `linked_agent_key` is a user-chosen name
        // (`workshop`) that is NOT a built-in or custom tool adapter.
        fx.store
            .insert_project(&app_lib::core::skill_store::ProjectRecord {
                id: "p-workshop".to_string(),
                name: "Workshop".to_string(),
                path: linked_root.to_string_lossy().to_string(),
                workspace_type: "linked".to_string(),
                linked_agent_key: Some("workshop".to_string()),
                linked_agent_name: Some("Workshop".to_string()),
                disabled_path: None,
                sort_order: 1,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();
        project_cmd::get_project_detail_internal(&fx.store, "p-workshop").unwrap();

        // `--deployed-to workshop` must resolve the registered linked workspace reader.
        let by_key = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("workshop"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(by_key.len(), 1);
        assert_eq!(by_key[0].name, "demo");

        // `--deployed-to linked:p-workshop` also resolves by target ID.
        let by_id = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("linked:p-workshop"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].name, "demo");

        // Disabling the linked target suppresses active `--deployed-to` matches (M7)
        // without turning it into `unknown agent`.
        let mut target = fx
            .store
            .get_deployment_target("linked:p-workshop")
            .unwrap()
            .unwrap();
        target.enabled = false;
        fx.store.upsert_deployment_target(&target).unwrap();
        let disabled_res = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("workshop"),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(disabled_res.is_empty());

        // Genuinely unknown agents still return `unknown agent`.
        let err = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("definitely-nonexistent-agent"),
            false,
            false,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown agent"), "unexpected error: {err}");
    }

    #[test]
    fn r1b_deployed_to_resolves_hermes_profile_alias_project_name_project_id_and_rejects_ambiguous()
    {
        let fx = fixture();
        let seed_extra_skill = |id: &str, name: &str| {
            let dir = fx.tmp.path().join("central").join(name);
            write_skill(&dir, name, &format!("# {name}"));
            let hash = app_lib::core::content_hash::hash_directory(&dir).unwrap();
            let rec = SkillRecord {
                id: id.to_string(),
                name: name.to_string(),
                description: None,
                source_type: "local".to_string(),
                source_ref: None,
                source_ref_resolved: None,
                source_subpath: None,
                source_branch: None,
                source_revision: None,
                remote_revision: None,
                central_path: dir.to_string_lossy().to_string(),
                content_hash: Some(hash),
                enabled: true,
                created_at: 10,
                updated_at: 10,
                status: "ok".to_string(),
                update_status: "local_only".to_string(),
                last_checked_at: None,
                last_check_error: None,
            };
            fx.store.insert_skill(&rec).unwrap();
            rec
        };

        let profile_skill = seed_extra_skill("skill-profile-only", "profile-only");
        let proj_skill = seed_extra_skill("skill-proj-only", "proj-only");

        // 1. Register Hermes named profile (`instance:hermes:profile:dev`) and deploy `profile-only`.
        let hermes_dir = fx.tmp.path().join("hermes-dev-skills");
        let deployed_profile_dir = hermes_dir.join("profile-only");
        write_skill(&deployed_profile_dir, "profile-only", "# profile-only");
        let hermes_target = app_lib::commands::inbox::register_agent_instance_target_internal(
            &fx.store,
            "hermes",
            "profile:dev",
            "Hermes (dev)",
            &hermes_dir.to_string_lossy(),
            true,
            Some("copy".to_string()),
        )
        .unwrap();
        fx.store
            .upsert_deployment(&app_lib::core::target_registry::DeploymentRecord {
                id: "dep-hermes-dev".to_string(),
                skill_id: profile_skill.id.clone(),
                target_id: hermes_target.id.clone(),
                relative_path: "profile-only".to_string(),
                target_path: deployed_profile_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: profile_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        // 2. Register a project (`proj-alpha`, name `AlphaRepo`) and deploy `proj-only` into it.
        let proj_dir = fx.tmp.path().join("alpha-repo");
        let proj_skill_dir = proj_dir.join(".claude/skills/proj-only");
        write_skill(&proj_skill_dir, "proj-only", "# proj-only");
        fx.store
            .insert_project(&app_lib::core::skill_store::ProjectRecord {
                id: "proj-alpha".to_string(),
                name: "AlphaRepo".to_string(),
                path: proj_dir.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 0,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();
        let proj_target = fx
            .store
            .upsert_deployment_target(&app_lib::core::target_registry::DeploymentTargetRecord {
                id: app_lib::core::target_registry::project_dir_target_id(
                    "proj-alpha",
                    ".claude/skills",
                ),
                kind: app_lib::core::target_registry::TargetKind::ProjectDir,
                agent_key: "claude_code".to_string(),
                instance_key: Some(".claude/skills".to_string()),
                project_id: Some("proj-alpha".to_string()),
                display_name: "AlphaRepo (.claude/skills)".to_string(),
                skills_dir: proj_dir.join(".claude/skills").to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: Some("copy".to_string()),
                auto_link_identical: false,
                discovery_source: "project".to_string(),
                enabled: true,
                hidden: false,
                created_at: 10,
                updated_at: 10,
            })
            .unwrap();
        fx.store
            .upsert_deployment(&app_lib::core::target_registry::DeploymentRecord {
                id: "dep-proj-alpha".to_string(),
                skill_id: proj_skill.id.clone(),
                target_id: proj_target.id.clone(),
                relative_path: "proj-only".to_string(),
                target_path: proj_skill_dir.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(10),
                last_error: None,
                source_hash: proj_skill.content_hash.clone(),
                deployed_tree_oid: None,
            })
            .unwrap();

        // Mark v10 reconciled so list_skills_filtered uses our seeded targets directly.
        fx.store.set_setting("projects_v10_reconciled", "1").unwrap();

        // (a) Documented Hermes profile alias: `--deployed-to hermes:profile:dev` (`CODEX-W2-25`).
        let by_profile_alias = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("hermes:profile:dev"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(by_profile_alias.len(), 1);
        assert_eq!(by_profile_alias[0].id, profile_skill.id);

        // (b) Project by unambiguous name: `--deployed-to AlphaRepo` (case-insensitive).
        let by_proj_name = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("alpharepo"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(by_proj_name.len(), 1);
        assert_eq!(by_proj_name[0].id, proj_skill.id);

        // (c) Project by exact ID: `--deployed-to proj-alpha`.
        let by_proj_id = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("proj-alpha"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(by_proj_id.len(), 1);
        assert_eq!(by_proj_id[0].id, proj_skill.id);

        // (d) Ambiguous project name refusal: add a second project sharing name `AlphaRepo`.
        let proj_dir_2 = fx.tmp.path().join("alpha-repo-2");
        std::fs::create_dir_all(&proj_dir_2).unwrap();
        fx.store
            .insert_project(&app_lib::core::skill_store::ProjectRecord {
                id: "proj-alpha-2".to_string(),
                name: "AlphaRepo".to_string(),
                path: proj_dir_2.to_string_lossy().to_string(),
                workspace_type: "project".to_string(),
                linked_agent_key: None,
                linked_agent_name: None,
                disabled_path: None,
                sort_order: 1,
                created_at: 11,
                updated_at: 11,
            })
            .unwrap();
        let ambig_err = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("AlphaRepo"),
            false,
            false,
            None,
        )
        .expect_err("ambiguous project name must be rejected")
        .to_string();
        assert!(
            ambig_err.contains("ambiguous"),
            "unexpected error: {ambig_err}"
        );
    }

    #[test]
    fn deployed_to_shared_dir_uses_user_scope_read_roots_not_project_relative_dir() {
        use app_lib::core::central_repo;
        use app_lib::core::target_registry::{
            DeploymentRecord, DeploymentTargetRecord, TargetKind, SHARED_USER_AGENTS_KEY,
            SHARED_USER_AGENTS_TARGET_ID,
        };

        let _home_guard = crate::CliRuntimeOverrideGuard::acquire();
        let fx = fixture();
        let home = fx.tmp.path().join("home");
        let shared_dir = home.join(".agents/skills");
        std::fs::create_dir_all(&shared_dir).unwrap();
        central_repo::set_runtime_home_dir_override(Some(home.clone()));

        fx.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
                kind: TargetKind::SharedDir,
                agent_key: SHARED_USER_AGENTS_KEY.to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Shared (~/.agents/skills)".to_string(),
                skills_dir: shared_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin_shared".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-shared-user".to_string(),
                skill_id: "skill-demo".to_string(),
                target_id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
                relative_path: "demo".to_string(),
                target_path: shared_dir.join("demo").to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Register two custom tools:
        // 1. `mytool_proj_only`: separate global root `~/.mytool/skills`, project root `.agents/skills`
        // 2. `mytool_user_shared`: global root directly points to `~/.agents/skills`
        tool_service::set_custom_tools(
            &fx.store,
            &[
                CustomToolDef {
                    key: "mytool_proj_only".to_string(),
                    display_name: "MyTool Project Only".to_string(),
                    skills_dir: home.join(".mytool/skills").to_string_lossy().to_string(),
                    project_relative_skills_dir: Some(".agents/skills".to_string()),
                    category: ToolCategory::Coding,
                    icon: None,
                },
                CustomToolDef {
                    key: "mytool_user_shared".to_string(),
                    display_name: "MyTool User Shared".to_string(),
                    skills_dir: shared_dir.to_string_lossy().to_string(),
                    project_relative_skills_dir: Some(".mytool/skills".to_string()),
                    category: ToolCategory::Coding,
                    icon: None,
                },
            ],
        )
        .unwrap();
        fx.store.set_setting("projects_v10_reconciled", "1").unwrap();

        // (a) Built-in user-level shared readers (`codex`, `gemini_cli`) match `shared:user_agents`.
        for agent in ["codex", "gemini_cli"] {
            let matched = list_skills_filtered(
                &fx.store,
                None,
                &[],
                None,
                Some(agent),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                matched.len(),
                1,
                "built-in shared reader '{agent}' must match shared:user_agents"
            );
            assert_eq!(matched[0].id, "skill-demo");
        }

        // (b) Custom tool with separate global dir and `.agents/skills` project dir must NOT match.
        let proj_only = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("mytool_proj_only"),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(
            proj_only.is_empty(),
            "custom tool reading .agents/skills only at project scope must not match shared:user_agents"
        );

        // (c) `cline` (whose global dir IS `~/.agents/skills`) and `mytool_user_shared` MUST match.
        for agent in ["cline", "mytool_user_shared"] {
            let matched = list_skills_filtered(
                &fx.store,
                None,
                &[],
                None,
                Some(agent),
                false,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                matched.len(),
                1,
                "user-level shared root reader '{agent}' must match shared:user_agents"
            );
            assert_eq!(matched[0].id, "skill-demo");
        }

        // (d) Overriding `global:cline` to a separate directory removes `shared:user_agents` match.
        fx.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: "global:cline".to_string(),
                kind: TargetKind::GlobalAgent,
                agent_key: "cline".to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Cline".to_string(),
                skills_dir: home
                    .join(".cline-custom/skills")
                    .to_string_lossy()
                    .to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "custom_override".to_string(),
                enabled: true,
                hidden: false,
                created_at: 2,
                updated_at: 2,
            })
            .unwrap();
        let cline_overridden = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("cline"),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(
            cline_overridden.is_empty(),
            "overridden global:cline pointing elsewhere must not match shared:user_agents"
        );
    }

    #[test]
    fn r2_04_cli_deployed_to_matches_user_root_directory_alias() {
        use app_lib::core::central_repo;
        use app_lib::core::target_registry::{
            DeploymentRecord, DeploymentTargetRecord, TargetKind, SHARED_USER_AGENTS_KEY,
            SHARED_USER_AGENTS_TARGET_ID,
        };
        use app_lib::core::tool_adapters::{CustomToolDef, ToolCategory};

        let _home_guard = crate::CliRuntimeOverrideGuard::acquire();
        let fx = fixture();
        let home = fx.tmp.path().join("home");
        let shared_dir = home.join(".agents").join("skills");
        let skill_path = shared_dir.join("demo");
        std::fs::create_dir_all(&skill_path).unwrap();
        std::fs::write(skill_path.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        central_repo::set_runtime_home_dir_override(Some(home.clone()));

        let custom_alias_dir = home.join(".alias-custom-agent").join("skills");
        std::fs::create_dir_all(custom_alias_dir.parent().unwrap()).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&shared_dir, &custom_alias_dir).is_err() {
                junction::create(&shared_dir, &custom_alias_dir).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&shared_dir, &custom_alias_dir).unwrap();
        }

        fx.store
            .upsert_deployment_target(&DeploymentTargetRecord {
                id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
                kind: TargetKind::SharedDir,
                agent_key: SHARED_USER_AGENTS_KEY.to_string(),
                instance_key: None,
                project_id: None,
                display_name: "Shared (~/.agents/skills)".to_string(),
                skills_dir: shared_dir.to_string_lossy().to_string(),
                disabled_dir: None,
                recursive_scan: false,
                sync_mode_override: None,
                auto_link_identical: false,
                discovery_source: "builtin_shared".to_string(),
                enabled: true,
                hidden: false,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        fx.store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-alias-shared".to_string(),
                skill_id: "skill-demo".to_string(),
                target_id: SHARED_USER_AGENTS_TARGET_ID.to_string(),
                relative_path: "demo".to_string(),
                target_path: skill_path.to_string_lossy().to_string(),
                mode: "symlink".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        tool_service::set_custom_tools(
            &fx.store,
            &[
                CustomToolDef {
                    key: "mytool_dir_alias".to_string(),
                    display_name: "MyTool Dir Alias".to_string(),
                    skills_dir: custom_alias_dir.to_string_lossy().to_string(),
                    project_relative_skills_dir: Some(".mytool-alias/skills".to_string()),
                    category: ToolCategory::Coding,
                    icon: None,
                },
                CustomToolDef {
                    key: "mytool_proj_only_r204".to_string(),
                    display_name: "MyTool Project Only R204".to_string(),
                    skills_dir: home
                        .join(".mytool-proj-r204/skills")
                        .to_string_lossy()
                        .to_string(),
                    project_relative_skills_dir: Some(".agents/skills".to_string()),
                    category: ToolCategory::Coding,
                    icon: None,
                },
            ],
        )
        .unwrap();
        fx.store.set_setting("projects_v10_reconciled", "1").unwrap();

        let alias_matched = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("mytool_dir_alias"),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            alias_matched.len(),
            1,
            "custom adapter whose global skills_dir is a symlink/junction to ~/.agents/skills must match shared:user_agents"
        );
        assert_eq!(alias_matched[0].id, "skill-demo");

        let proj_only = list_skills_filtered(
            &fx.store,
            None,
            &[],
            None,
            Some("mytool_proj_only_r204"),
            false,
            false,
            None,
        )
        .unwrap();
        assert!(
            proj_only.is_empty(),
            "project-only .agents/skills custom adapter must remain excluded"
        );
    }

    #[test]
    fn w3_r1_cli_offline_root_guard_canonicalizes_missing_tail_under_aliased_home() {
        let scratch = tempfile::tempdir().unwrap();
        let outer_real = scratch.path().join("outer-cli-temp-real");
        let outer_alias = scratch.path().join("outer-cli-temp-alias");
        let real_home = outer_real.join("real-cli-home");
        let alias_home = outer_real.join("alias-cli-home");
        fs::create_dir_all(&real_home).unwrap();

        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&outer_real, &outer_alias).is_err() {
                junction::create(&outer_real, &outer_alias).unwrap();
            }
            if std::os::windows::fs::symlink_dir(&real_home, &alias_home).is_err() {
                junction::create(&real_home, &alias_home).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outer_real, &outer_alias).unwrap();
            std::os::unix::fs::symlink(&real_home, &alias_home).unwrap();
        }

        // Uncreated offline leaf under two nested aliases (simulating an aliased runner
        // TEMP like `/var -> /private/var` or `RUNNER~1 -> runneradmin` plus an aliased HOME).
        let uncreated_double_alias = outer_alias
            .join("alias-cli-home")
            .join("never-created-dir")
            .join("offline-leaf");
        let uncreated_intermediate = outer_alias
            .join("real-cli-home")
            .join("never-created-dir")
            .join("offline-leaf");
        let uncreated_canonical = dunce::canonicalize(&real_home)
            .unwrap()
            .join("never-created-dir")
            .join("offline-leaf");

        let _guard = CliOfflineRootGuard::new(vec![
            uncreated_double_alias.clone(),
            PathBuf::from(r"\\wsl.localhost\NeverWakeCliDistro\home\dev\.hermes\skills"),
        ]);

        assert!(
            is_cli_offline_or_stopped_wsl_path(&uncreated_double_alias),
            "outer_alias/alias_home spelling must be marked offline"
        );
        assert!(
            is_cli_offline_or_stopped_wsl_path(&uncreated_intermediate),
            "intermediate outer_alias/real_home spelling must also be marked offline"
        );
        assert!(
            is_cli_offline_or_stopped_wsl_path(&uncreated_canonical),
            "canonical real-home spelling must also be marked offline when leaf does not exist yet"
        );
        assert!(
            is_cli_offline_or_stopped_wsl_path(Path::new(
                r"\\wsl.localhost\NeverWakeCliDistro\home\dev\.hermes\skills\foo"
            )),
            "WSL UNC root must be recognized offline without canonicalization syscalls"
        );
    }

    #[cfg(windows)]
    #[test]
    fn w3_r3_cli_offline_root_guard_stops_before_wsl_unc_after_local_link_expansion() {
        let scratch = tempfile::tempdir().unwrap();
        let unrelated_offline = scratch.path().join("cli-unrelated-offline");
        fs::create_dir_all(&unrelated_offline).unwrap();

        let local_bridge = scratch.path().join("cli-local-wsl-bridge");
        let wsl_target = Path::new(r"\\wsl.localhost\unregistered-stopped-distro\home\user");

        if let Err(err) = std::os::windows::fs::symlink_dir(wsl_target, &local_bridge) {
            if err.raw_os_error() == Some(1314) {
                return;
            }
            panic!("failed to create local WSL UNC symlink: {err}");
        }

        let _guard = CliOfflineRootGuard::new(vec![unrelated_offline.clone()]);
        let fs_log = CliFsAccessLogGuard::start();

        let candidate = local_bridge.join("skills").join("foo");
        let is_offline = is_cli_offline_or_stopped_wsl_path(&candidate);
        let presence = probe_slot_presence_non_waking(&candidate);
        let probed = fs_log.snapshot();

        assert!(
            is_offline,
            "CLI guard must classify local link to stopped WSL UNC as offline without probing UNC"
        );
        assert_eq!(
            presence,
            NonWakingSlotPresence::Unverified,
            "non-waking CLI slot probe through local WSL bridge must fail closed as Unverified"
        );
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                let lower = s.to_ascii_lowercase();
                lower.contains("wsl.localhost")
                    || lower.contains("wsl$")
                    || app_lib::core::target_registry::is_wsl_unc_path(&s)
            }),
            "zero CLI filesystem calls may touch any WSL UNC path after local link expansion: {probed:?}"
        );
    }

    #[test]
    fn w3_r4_cli_offline_root_guard_stops_after_local_link_expands_into_offline_root() {
        let scratch = tempfile::tempdir().unwrap();
        let offline_root = scratch.path().join("offline-mount").join("skills-root");
        fs::create_dir_all(offline_root.join("sub").join("foo")).unwrap();

        let local_bridge = scratch.path().join("cli-local-offline-bridge");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&offline_root, &local_bridge).is_err() {
                junction::create(&offline_root, &local_bridge).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&offline_root, &local_bridge).unwrap();
        }

        let _guard = CliOfflineRootGuard::new(vec![offline_root.clone()]);
        let fs_log = CliFsAccessLogGuard::start();

        let candidate = local_bridge.join("sub").join("foo");
        let is_offline = is_cli_offline_or_stopped_wsl_path(&candidate);
        let presence = probe_slot_presence_non_waking(&candidate);
        let probed = fs_log.snapshot();

        assert!(
            is_offline,
            "CLI guard must classify local link expanding into registered offline root as offline"
        );
        assert_eq!(
            presence,
            NonWakingSlotPresence::Unverified,
            "non-waking CLI slot probe through local link to offline root must fail closed as Unverified"
        );
        assert!(
            !probed.iter().any(|p| {
                let s = p.to_string_lossy();
                s.contains("offline-mount") || s.contains("skills-root")
            }),
            "zero CLI filesystem calls may touch offline_root or any path beneath it after local link expansion: {probed:?}"
        );
    }

    #[test]
    fn cli_preset_bindings_sync_impact_dry_run_live_and_drift_invoke_wsl_probe_at_most_once() {
        use app_lib::core::skill_store::{ScenarioRecord, SkillTargetRecord};
        use app_lib::core::target_registry::{
            hermes_profiles::{self, WslRunningProbeResult},
            DeploymentRecord, DeploymentTargetRecord, TargetKind,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _runtime_guard = CliRuntimeOverrideGuard::acquire();
        // Install the fake stopped WSL probe runner BEFORE registering targets
        // or deploying seed skills so binary tests (`!cfg(test)` lib) can never
        // invoke real `wsl.exe` or touch live user shares (`CODEX-SMD1J-5`).
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&probe_calls);
        let _runner = hermes_profiles::scoped_wsl_probe_runner_override(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            WslRunningProbeResult::Confirmed(Vec::new())
        }));

        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("base");
        let home = scratch.path().join("home");
        let skills_dir = base.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills_dir.clone()));
        central_repo::set_runtime_home_dir_override(Some(home));
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let local_skills_dir = scratch.path().join("antigravity-skills");
        fs::create_dir_all(&local_skills_dir).unwrap();
        tool_service::set_custom_tools(
            &store,
            &[CustomToolDef {
                key: "cli_sync_local".to_string(),
                display_name: "CLI Sync Local".to_string(),
                skills_dir: local_skills_dir.to_string_lossy().to_string(),
                project_relative_skills_dir: None,
                category: ToolCategory::Coding,
                icon: None,
            }],
        )
        .unwrap();

        let local_target = DeploymentTargetRecord {
            id: "global:cli_sync_local".to_string(),
            kind: TargetKind::GlobalAgent,
            agent_key: "cli_sync_local".to_string(),
            instance_key: None,
            project_id: None,
            display_name: "CLI Sync Local".to_string(),
            skills_dir: local_skills_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let wsl_freehand = DeploymentTargetRecord {
            id: "instance:hermes:wsl:freehand".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:freehand".to_string()),
            project_id: None,
            display_name: "Hermes (WSL freehand)".to_string(),
            skills_dir: r"\\wsl.localhost\freehand\home\u\.hermes\skills".to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        let wsl_ubuntu = DeploymentTargetRecord {
            id: "instance:hermes:wsl:ubuntu".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:ubuntu".to_string()),
            project_id: None,
            display_name: "Hermes (WSL ubuntu)".to_string(),
            skills_dir: r"\\wsl.localhost\ubuntu\home\u\.hermes\skills".to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_deployment_target(&local_target).unwrap();
        store.upsert_deployment_target(&wsl_freehand).unwrap();
        store.upsert_deployment_target(&wsl_ubuntu).unwrap();

        let add_skill = |id: &str| {
            let dir = central_repo::skills_dir().join(id);
            write_skill(&dir, id, &format!("# {id}"));
            let hash = app_lib::core::content_hash::hash_directory(&dir).ok();
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: Some(format!("Skill {id}")),
                    source_type: "local".to_string(),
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
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        };

        let excluded_skills = ["ex-skill-1", "ex-skill-2", "ex-skill-3", "ex-skill-4"];
        for sid in excluded_skills {
            add_skill(sid);
        }
        store
            .insert_scenario(&ScenarioRecord {
                id: "p-cli-sync".to_string(),
                name: "CLI Sync Preset".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        for sid in excluded_skills {
            store.add_skill_to_scenario("p-cli-sync", sid).unwrap();
        }
        app_lib::core::preset_bindings::bind_preset_to_target(
            &store,
            &local_target.id,
            "p-cli-sync",
        )
        .unwrap();
        app_lib::core::preset_bindings::bind_preset_to_target(
            &store,
            &wsl_freehand.id,
            "p-cli-sync",
        )
        .unwrap();
        app_lib::core::preset_bindings::bind_preset_to_target(
            &store,
            &wsl_ubuntu.id,
            "p-cli-sync",
        )
        .unwrap();

        for sid in excluded_skills {
            app_lib::core::target_deploy::deploy_skill_to_target(
                &store,
                sid,
                &local_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            app_lib::core::preset_bindings::set_target_skill_exclusion(
                &store,
                &local_target.id,
                sid,
                true,
                Some("stage-7-prune"),
            )
            .unwrap();
        }

        // Seed 6 `\\wsl.localhost\freehand\...` rows across BOTH `deployments`
        // and `skill_targets` to reproduce the `presets sync --impact --dry-run`
        // WSL spawn storm.
        for idx in 0..6 {
            let sid = format!("freehand-skill-{idx}");
            add_skill(&sid);
            let wsl_path = format!(
                r"\\wsl.localhost\freehand\home\u\.hermes\skills\{sid}"
            );
            store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-cli-wsl-{idx}"),
                    skill_id: sid.clone(),
                    target_id: wsl_freehand.id.clone(),
                    relative_path: sid.clone(),
                    target_path: wsl_path.clone(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
            store
                .insert_target(&SkillTargetRecord {
                    id: format!("leg-cli-wsl-{idx}"),
                    skill_id: sid.clone(),
                    tool: "hermes".to_string(),
                    target_path: wsl_path,
                    mode: "copy".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }

        // Verify setup phase used our fake runner (not production `wsl.exe`) and
        // reset the counter before measuring the 3 CLI phases (`CODEX-SMD1J-5`).
        let setup_calls = probe_calls.swap(0, Ordering::SeqCst);
        assert!(
            setup_calls >= 1,
            "setup phase with registered WSL targets must exercise the scoped fake runner"
        );

        // (1) `presets sync --target global:cli_sync_local --impact --dry-run`
        //     runs BOTH `preview_target_reconcile_impact` AND `reconcile_target_presets(dry_run=true)`
        //     across 4 pending undeploys and 12 WSL rows — MUST invoke WSL probe ONCE.
        let dry_report = preset_bindings_cli::execute_presets_sync(
            &store,
            &[local_target.id.clone()],
            None,
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(dry_report.ok);
        assert_eq!(dry_report.impacts.len(), 1);
        assert_eq!(dry_report.results.len(), 1);
        assert_eq!(dry_report.results[0].undeployed.len(), 4);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "presets sync --impact --dry-run must invoke WSL probe at most once across impact + dry-run reconcile"
        );

        // (2) `presets drift` across all bound targets (local + 2 WSL targets)
        //     MUST invoke WSL probe ONCE (fresh pass: count = 2).
        preset_bindings_cli::run_presets_drift(&store, &[], None, true).unwrap();
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            2,
            "presets drift must invoke WSL probe at most once across all bound WSL targets"
        );

        // (3) Live `presets sync --target global:cli_sync_local --impact`
        //     MUST invoke WSL probe ONCE (fresh pass: count = 3) and remove all 4 skills.
        let live_report = preset_bindings_cli::execute_presets_sync(
            &store,
            &[local_target.id.clone()],
            None,
            false,
            false,
            false,
            true,
            false,
        )
        .unwrap();
        assert!(live_report.ok);
        assert_eq!(live_report.results[0].undeployed.len(), 4);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            3,
            "live presets sync --impact must invoke WSL probe at most once"
        );
        for sid in excluded_skills {
            assert!(
                !local_skills_dir.join(sid).exists(),
                "live presets sync must remove excluded skill {sid}"
            );
        }
    }

    #[test]
    fn cli_preset_bindings_and_skills_target_undeploy_dedup_disjoint_rows_dry_and_live() {
        use app_lib::core::skill_identity::FsAccessLogGuard;
        use app_lib::core::skill_store::{ScenarioRecord, SkillRecord, SkillTargetRecord};
        use app_lib::core::target_registry::hermes_profiles::{self, WslRunningProbeResult};
        use app_lib::core::target_registry::{
            DeploymentRecord, DeploymentTargetRecord, TargetKind,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _runtime_guard = CliRuntimeOverrideGuard::acquire();
        // Install the fake stopped WSL probe runner BEFORE any target setup or
        // seed deploys so binary tests never spawn real `wsl.exe` (`CODEX-SMD1J-5`).
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&probe_calls);
        let _runner = hermes_profiles::scoped_wsl_probe_runner_override(Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            WslRunningProbeResult::Confirmed(Vec::new())
        }));

        let scratch = tempfile::tempdir().unwrap();
        let scratch_canon = dunce::canonicalize(scratch.path()).unwrap();
        let base = scratch_canon.join("base");
        let home = scratch_canon.join("home");
        let skills_dir = base.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        central_repo::set_runtime_base_dir_override(Some(base.clone()));
        central_repo::set_runtime_skills_dir_override(Some(skills_dir.clone()));
        central_repo::set_runtime_home_dir_override(Some(home));
        let store = SkillStore::new(&base.join("skills.db")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        // Primary target from which K=4 skills will be undeployed via both
        // `skills undeploy` and `presets undeploy`.
        let primary_dir = scratch_canon.join("primary-skills");
        fs::create_dir_all(&primary_dir).unwrap();
        let primary_target = DeploymentTargetRecord {
            id: "instance:codex:profile:primary".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("profile:primary".to_string()),
            project_id: None,
            display_name: "Primary Local".to_string(),
            skills_dir: primary_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        // Disjoint ordinary target (3 existing rows + 1 missing-tail row).
        let ordinary_dir = scratch_canon.join("ordinary-skills");
        fs::create_dir_all(&ordinary_dir).unwrap();
        let ordinary_target = DeploymentTargetRecord {
            id: "instance:codex:profile:ordinary".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("profile:ordinary".to_string()),
            project_id: None,
            display_name: "Ordinary Disjoint".to_string(),
            skills_dir: ordinary_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        // Disjoint parent-aliased target (3 existing rows + 1 missing-tail row).
        let aliased_real_parent = scratch_canon.join("aliased-real-parent");
        let aliased_real_dir = aliased_real_parent.join("skills");
        fs::create_dir_all(&aliased_real_dir).unwrap();
        let aliased_link_parent = scratch_canon.join("aliased-link-parent");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(&aliased_real_parent, &aliased_link_parent)
                .is_err()
            {
                junction::create(&aliased_real_parent, &aliased_link_parent).unwrap();
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&aliased_real_parent, &aliased_link_parent).unwrap();
        }
        let aliased_link_dir = aliased_link_parent.join("skills");
        let aliased_target = DeploymentTargetRecord {
            id: "instance:codex:profile:aliased".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "codex".to_string(),
            instance_key: Some("profile:aliased".to_string()),
            project_id: None,
            display_name: "Aliased Disjoint".to_string(),
            skills_dir: aliased_link_dir.to_string_lossy().to_string(),
            disabled_dir: None,
            recursive_scan: false,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        // Synthetic stopped WSL target.
        let wsl_freehand = DeploymentTargetRecord {
            id: "instance:hermes:wsl:freehand".to_string(),
            kind: TargetKind::AgentInstance,
            agent_key: "hermes".to_string(),
            instance_key: Some("wsl:freehand".to_string()),
            project_id: None,
            display_name: "Hermes (WSL freehand)".to_string(),
            skills_dir: r"\\wsl.localhost\freehand\home\u\.hermes\skills".to_string(),
            disabled_dir: None,
            recursive_scan: true,
            sync_mode_override: Some("copy".to_string()),
            auto_link_identical: false,
            discovery_source: "wsl_manual".to_string(),
            enabled: true,
            hidden: false,
            created_at: 1,
            updated_at: 1,
        };

        store.upsert_deployment_target(&primary_target).unwrap();
        store.upsert_deployment_target(&ordinary_target).unwrap();
        store.upsert_deployment_target(&aliased_target).unwrap();
        store.upsert_deployment_target(&wsl_freehand).unwrap();

        let add_skill = |id: &str| {
            let dir = central_repo::skills_dir().join(id);
            write_skill(&dir, id, &format!("# {id}"));
            let hash = app_lib::core::content_hash::hash_directory(&dir).ok();
            store
                .insert_skill(&SkillRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    description: Some(format!("Skill {id}")),
                    source_type: "local".to_string(),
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
                    status: "ok".to_string(),
                    update_status: "local_only".to_string(),
                    last_checked_at: None,
                    last_check_error: None,
                })
                .unwrap();
        };

        let batch_skills: Vec<String> = (0..4).map(|i| format!("batch-rm-{i}")).collect();
        for sid in &batch_skills {
            add_skill(sid);
        }

        // Seed stable ordinary rows (3 existing + 1 missing).
        let mut ordinary_existing_paths = Vec::new();
        for idx in 0..3 {
            let sid = format!("ord-keep-{idx}");
            add_skill(&sid);
            app_lib::core::target_deploy::deploy_skill_to_target(
                &store,
                &sid,
                &ordinary_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            ordinary_existing_paths.push(ordinary_dir.join(&sid));
        }
        let ord_missing_sid = "ord-missing-0";
        add_skill(ord_missing_sid);
        let ord_missing_path = ordinary_dir.join(ord_missing_sid);
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-ord-missing-0".to_string(),
                skill_id: ord_missing_sid.to_string(),
                target_id: ordinary_target.id.clone(),
                relative_path: ord_missing_sid.to_string(),
                target_path: ord_missing_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Seed stable parent-aliased rows (3 existing + 1 missing).
        let mut aliased_real_existing_paths = Vec::new();
        for idx in 0..3 {
            let sid = format!("alias-keep-{idx}");
            add_skill(&sid);
            app_lib::core::target_deploy::deploy_skill_to_target(
                &store,
                &sid,
                &aliased_target.id,
                TargetDeployOptions::default(),
            )
            .unwrap();
            aliased_real_existing_paths.push(aliased_real_dir.join(&sid));
        }
        let alias_missing_sid = "alias-missing-0";
        add_skill(alias_missing_sid);
        let alias_missing_link_path = aliased_link_dir.join(alias_missing_sid);
        let alias_missing_real_path = aliased_real_dir.join(alias_missing_sid);
        store
            .upsert_deployment(&DeploymentRecord {
                id: "dep-alias-missing-0".to_string(),
                skill_id: alias_missing_sid.to_string(),
                target_id: aliased_target.id.clone(),
                relative_path: alias_missing_sid.to_string(),
                target_path: alias_missing_link_path.to_string_lossy().to_string(),
                mode: "copy".to_string(),
                enabled: true,
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
                deployed_tree_oid: None,
            })
            .unwrap();

        // Seed synthetic stopped WSL rows across both `deployments` and `skill_targets`.
        for idx in 0..4 {
            let sid = format!("wsl-row-{idx}");
            add_skill(&sid);
            let wsl_path = format!(r"\\wsl.localhost\freehand\home\u\.hermes\skills\{sid}");
            store
                .upsert_deployment(&DeploymentRecord {
                    id: format!("dep-batch-wsl-{idx}"),
                    skill_id: sid.clone(),
                    target_id: wsl_freehand.id.clone(),
                    relative_path: sid.clone(),
                    target_path: wsl_path.clone(),
                    mode: "copy".to_string(),
                    enabled: true,
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                    deployed_tree_oid: None,
                })
                .unwrap();
            store
                .insert_target(&SkillTargetRecord {
                    id: format!("leg-batch-wsl-{idx}"),
                    skill_id: sid.clone(),
                    tool: "hermes".to_string(),
                    target_path: wsl_path,
                    mode: "copy".to_string(),
                    status: "ok".to_string(),
                    synced_at: Some(1),
                    last_error: None,
                    source_hash: None,
                })
                .unwrap();
        }

        // Helper verifying positive cold observations bounded independently of K=4.
        let assert_disjoint_leaf_reads_bounded = |phase: &str, probed: &[PathBuf]| {
            for p in &ordinary_existing_paths {
                let hits = probed.iter().filter(|x| *x == p).count();
                assert!(
                    (1..=2).contains(&hits),
                    "{phase}: ordinary disjoint leaf {} expected 1..=2 probes across K=4 removals, got {hits}",
                    p.display()
                );
            }
            for p in &aliased_real_existing_paths {
                let hits = probed.iter().filter(|x| *x == p).count();
                assert!(
                    (1..=2).contains(&hits),
                    "{phase}: parent-aliased disjoint leaf {} expected 1..=2 probes across K=4 removals, got {hits}",
                    p.display()
                );
            }
            let ord_miss_hits = probed.iter().filter(|x| *x == &ord_missing_path).count();
            assert_eq!(
                ord_miss_hits, 1,
                "{phase}: ordinary missing-tail row expected exactly 1 probe across K=4 removals, got {ord_miss_hits}"
            );
            let alias_miss_hits = probed
                .iter()
                .filter(|x| *x == &alias_missing_real_path)
                .count();
            assert_eq!(
                alias_miss_hits, 1,
                "{phase}: parent-aliased missing-tail row expected exactly 1 probe across K=4 removals, got {alias_miss_hits}"
            );
        };

        // Helper deploying all K=4 batch skills into `primary_target`.
        let deploy_batch_skills = || {
            for sid in &batch_skills {
                app_lib::core::target_deploy::deploy_skill_to_target(
                    &store,
                    sid,
                    &primary_target.id,
                    TargetDeployOptions::default(),
                )
                .unwrap();
            }
        };

        deploy_batch_skills();
        assert!(probe_calls.swap(0, Ordering::SeqCst) >= 1);

        // (1) `skills undeploy s0 s1 s2 s3 --target T --dry-run`
        let fs_log = FsAccessLogGuard::start();
        let skills_dry = run_skill_target_undeploy(
            &store,
            &batch_skills,
            &[],
            std::slice::from_ref(&primary_target.id),
            TargetUndeployOptions {
                dry_run: true,
                allow_discard_unpushed_copy_edits: false,
            },
        )
        .unwrap();
        let probed = fs_log.snapshot();
        drop(fs_log);
        assert!(skills_dry.ok && skills_dry.changed_count == 4);
        assert_eq!(probe_calls.swap(0, Ordering::SeqCst), 1);
        assert_disjoint_leaf_reads_bounded("skills undeploy --dry-run", &probed);

        // (2) `skills undeploy s0 s1 s2 s3 --target T` (live)
        let fs_log = FsAccessLogGuard::start();
        let skills_live = run_skill_target_undeploy(
            &store,
            &batch_skills,
            &[],
            std::slice::from_ref(&primary_target.id),
            TargetUndeployOptions::default(),
        )
        .unwrap();
        let probed = fs_log.snapshot();
        drop(fs_log);
        assert!(skills_live.ok && skills_live.changed_count == 4);
        assert_eq!(probe_calls.swap(0, Ordering::SeqCst), 1);
        assert_disjoint_leaf_reads_bounded("skills undeploy live", &probed);
        for sid in &batch_skills {
            assert!(!primary_dir.join(sid).exists());
        }

        // Re-deploy K=4 skills and create preset `p-batch-rm` containing them.
        let preset = ScenarioRecord {
            id: "p-batch-rm".to_string(),
            name: "Batch Remove Preset".to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        };
        store.insert_scenario(&preset).unwrap();
        for sid in &batch_skills {
            store.add_skill_to_scenario(&preset.id, sid).unwrap();
        }
        deploy_batch_skills();
        probe_calls.store(0, Ordering::SeqCst);

        // (3) `presets undeploy P --target T --dry-run`
        let fs_log = FsAccessLogGuard::start();
        let preset_dry = preset_bindings_cli::execute_preset_deploy_to_resolved_targets(
            &store,
            &preset,
            &batch_skills,
            vec![primary_target.clone()],
            false,
            true,
            None,
        )
        .unwrap();
        let probed = fs_log.snapshot();
        drop(fs_log);
        assert!(preset_dry.ok && preset_dry.targets[0].undeploy.len() == 4);
        assert_eq!(probe_calls.swap(0, Ordering::SeqCst), 1);
        assert_disjoint_leaf_reads_bounded("presets undeploy --dry-run", &probed);

        // (4) `presets undeploy P --target T` (live)
        let fs_log = FsAccessLogGuard::start();
        let preset_live = preset_bindings_cli::execute_preset_deploy_to_resolved_targets(
            &store,
            &preset,
            &batch_skills,
            vec![primary_target.clone()],
            false,
            false,
            None,
        )
        .unwrap();
        let probed = fs_log.snapshot();
        drop(fs_log);
        assert!(preset_live.ok && preset_live.targets[0].undeploy.len() == 4);
        assert_eq!(probe_calls.swap(0, Ordering::SeqCst), 1);
        assert_disjoint_leaf_reads_bounded("presets undeploy live", &probed);
        for sid in &batch_skills {
            assert!(!primary_dir.join(sid).exists());
        }
    }
}
