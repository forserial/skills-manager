//! `skills identity` CLI command (`sm-7h8.6` / `B-11`): audit library-wide
//! frontmatter `name:` collisions and folder-slug mismatches strictly read-only.

use std::fmt::Write as _;

use super::*;
use app_lib::commands::target_deploy as target_deploy_cmd;
use app_lib::core::skill_identity::LibraryIdentityReportDto;

#[derive(Args, Debug)]
pub(crate) struct IdentityArgs {
    /// Show only duplicate frontmatter `name:` collision groups (omit non-colliding slug mismatches).
    #[arg(long)]
    pub collisions_only: bool,
}

pub(crate) fn run_skills_identity(
    args: IdentityArgs,
    store: &SkillStore,
    json: bool,
) -> anyhow::Result<()> {
    app_lib::core::target_registry::hermes_profiles::with_wsl_probe_pass(|| {
        let mut report =
            target_deploy_cmd::audit_library_skill_identity_internal(store).map_err(map_app_err)?;
        if args.collisions_only {
            report.slug_name_mismatches.clear();
        }

        if json {
            print_json(&report, true);
        } else {
            println!("{}", render_identity_plain(&report, args.collisions_only));
        }
        Ok(())
    })
}

pub(crate) fn render_identity_plain(
    report: &LibraryIdentityReportDto,
    collisions_only: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Skill identity audit: {} library skill(s) scanned",
        report.total_skills_scanned
    );

    if report.duplicate_frontmatter_groups.is_empty() {
        out.push_str("  Duplicate frontmatter names: 0\n");
    } else {
        let _ = writeln!(
            out,
            "  Duplicate frontmatter names ({} group(s)):",
            report.duplicate_frontmatter_groups.len()
        );
        for group in &report.duplicate_frontmatter_groups {
            let _ = writeln!(
                out,
                "    - name: '{}' (key: '{}', {} skills)",
                group.frontmatter_name,
                group.normalized_key,
                group.members.len()
            );
            for member in &group.members {
                let _ = writeln!(
                    out,
                    "      * {} (id: {}, slug: {}, active deployments: {}) — {}",
                    member.name,
                    member.skill_id,
                    member.folder_slug,
                    member.active_deployment_count,
                    member.central_path
                );
            }
        }
    }

    if !collisions_only {
        if report.slug_name_mismatches.is_empty() {
            out.push_str("  Slug/frontmatter mismatches: 0\n");
        } else {
            let _ = writeln!(
                out,
                "  Slug/frontmatter mismatches ({}):",
                report.slug_name_mismatches.len()
            );
            for mismatch in &report.slug_name_mismatches {
                let collision_note = if mismatch.collides_with_skill_ids.is_empty() {
                    String::new()
                } else {
                    format!(
                        " [collides with: {}]",
                        mismatch.collides_with_skill_ids.join(", ")
                    )
                };
                let _ = writeln!(
                    out,
                    "    - slug '{}' != frontmatter '{}' (id: {}){}",
                    mismatch.folder_slug,
                    mismatch.frontmatter_name,
                    mismatch.skill_id,
                    collision_note
                );
            }
        }
    }

    out.trim_end().to_string()
}
