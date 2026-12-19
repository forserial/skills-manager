use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Refuse to sync when `src` and `dst` overlap in either direction (equal,
/// dst inside src, or src inside dst). Otherwise the recursive copy walks
/// into the freshly-created `dst` and produces unbounded nesting (issue #61),
/// or the pre-copy removal of `dst` deletes the source along with it (#199).
///
/// `src` must exist and canonicalize — every caller is about to read from it,
/// and all destructive steps (remove target / remove destination) happen after
/// this check, so failing here protects the existing target. A missing `dst`
/// is the normal case for a fresh install and is judged via its parent.
///
/// A `dst` that is itself a link is judged by its own location (parent + name),
/// never by what it resolves to. Resolving it would report our own deployed
/// link as "inside the source" and refuse — which is what broke switching an
/// already-deployed skill from symlink to copy mode. Removing that link cannot
/// touch the source (links are unlinked, not followed), so its pointee is
/// irrelevant to both hazards this guard exists for.
pub(crate) fn ensure_dst_not_inside_src(src: &Path, dst: &Path) -> Result<()> {
    // Same path, before any link-aware special casing below: if `src` is itself
    // a link, judging `dst` lexically and `src` canonically would compare a link
    // against its pointee and miss the equality. Unlinking `dst` would then
    // destroy `src`, and the copy would "succeed" from the empty directory it
    // just created in its place.
    if src == dst {
        anyhow::bail!(
            "Source and destination are the same path {:?}; refusing to copy",
            src
        );
    }
    let src_canon = src
        .canonicalize()
        .with_context(|| format!("Source {:?} does not exist or is not accessible", src))?;
    let dst_is_link = std::fs::symlink_metadata(dst)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false);
    let lexical_dst = || -> Option<PathBuf> {
        let parent = dst.parent()?.canonicalize().ok()?;
        let name = dst.file_name()?;
        Some(parent.join(name))
    };
    let dst_canon: Option<PathBuf> = if dst_is_link {
        lexical_dst()
    } else {
        dst.canonicalize().ok().or_else(lexical_dst)
    };
    // The same link reached by two spellings (`./x` vs `x`) is still the same
    // object, and the lexical/canonical mismatch above would hide it.
    if dst_is_link {
        let lexical_src = || -> Option<PathBuf> {
            let parent = src.parent()?.canonicalize().ok()?;
            Some(parent.join(src.file_name()?))
        };
        if let (Some(a), Some(b)) = (lexical_src(), dst_canon.as_ref()) {
            if a == *b {
                anyhow::bail!(
                    "Source and destination are the same path {:?}; refusing to copy",
                    src
                );
            }
        }
    }
    if let Some(dst_canon) = dst_canon {
        if dst_canon.starts_with(&src_canon) {
            anyhow::bail!(
                "Destination {:?} is inside source {:?}; refusing to copy to avoid infinite recursion",
                dst,
                src
            );
        }
        if src_canon.starts_with(&dst_canon) {
            anyhow::bail!(
                "Source {:?} is inside destination {:?}; refusing to avoid deleting the source",
                src,
                dst
            );
        }
    }
    Ok(())
}

/// What is actually sitting at a deployment target right now.
///
/// Classified from `symlink_metadata` only — never `is_dir()`, which follows
/// links and would report a Windows junction or a directory symlink as a real
/// directory, sending it down the `remove_dir_all` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetState {
    /// Nothing there. Deploying cannot destroy anything.
    Absent,
    /// A link that resolves to the source we are about to deploy — ours by
    /// construction, and unlinking it cannot touch the source.
    LinkToSource,
    /// A link pointing somewhere else, or a dangling one. The link itself is
    /// user configuration even when its pointee is gone.
    ForeignLink,
    /// A real directory. Indistinguishable from a copy-mode deployment by
    /// filesystem inspection alone.
    RealDir,
    /// A real file. We never deploy a bare file, so this is always the user's.
    RealFile,
}

/// What the caller is authorized to destroy at the target.
///
/// This is an enum rather than a bool so that adding it to `sync_skill` breaks
/// every call site and forces each one to state its intent — the property worth
/// having in a fix for silent data loss (issue #363).
#[derive(Debug, Clone, Copy)]
pub enum ReplacePolicy<'a> {
    /// Only proceed when nothing of the user's can be lost. Anything we cannot
    /// prove is ours is refused.
    NoClobber,
    /// The caller found a `skill_targets` row claiming exactly this path.
    ///
    /// The row is historical intent, not proof of what is on disk now, so it
    /// only authorizes removing an object whose *current* type matches the
    /// recorded mode: a row saying `symlink` must never authorize deleting a
    /// real directory that replaced our link.
    Recorded { mode: &'a str },
    /// Explicit user intent: adopt an existing directory into the library,
    /// `--force`, or "update this copy from center".
    UserConfirmed,
}

impl ReplacePolicy<'_> {
    /// Whether this policy authorizes destroying `state`. See the module tests
    /// for the full decision table.
    fn permits(&self, state: TargetState) -> bool {
        match state {
            // Nothing to lose either way.
            TargetState::Absent | TargetState::LinkToSource => true,
            TargetState::ForeignLink => match self {
                ReplacePolicy::NoClobber => false,
                // Our own link can dangle after the library moves, so a
                // symlink row still authorizes replacing a link. A copy row
                // does not: something turned our directory into a link.
                ReplacePolicy::Recorded { mode } => matches!(*mode, "symlink" | "junction"),
                ReplacePolicy::UserConfirmed => true,
            },
            TargetState::RealDir => match self {
                ReplacePolicy::NoClobber => false,
                ReplacePolicy::Recorded { mode } => *mode == "copy",
                ReplacePolicy::UserConfirmed => true,
            },
            // We never deploy a bare file, so no record can vouch for one.
            TargetState::RealFile => matches!(self, ReplacePolicy::UserConfirmed),
        }
    }

    pub(crate) fn describe(&self) -> &'static str {
        match self {
            ReplacePolicy::NoClobber => "is not managed by Skills Manager",
            ReplacePolicy::Recorded { .. } => "does not match its recorded deployment",
            ReplacePolicy::UserConfirmed => "cannot be replaced",
        }
    }
}

/// A write was refused because the target is not ours to destroy.
///
/// A distinct type so callers can tell an ownership refusal — where the right
/// response is to report the conflict to the user — from an ordinary IO error,
/// which reconcile paths have always tolerated and logged.
#[derive(Debug)]
pub struct ReplaceRefused {
    pub target: PathBuf,
    pub reason: &'static str,
}

/// The one place this refusal is worded. `ReplaceRefused` and the
/// `TargetConflict` that carries it out to callers both render through here so
/// the two cannot drift apart.
pub fn refusal_message(target: &Path, reason: &str) -> String {
    format!(
        "Refusing to replace {target:?}: it {reason}. The existing content was left untouched — \
         import it into the library, or move it aside, and try again."
    )
}

impl std::fmt::Display for ReplaceRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&refusal_message(&self.target, self.reason))
    }
}

impl std::error::Error for ReplaceRefused {}

/// Classify `target` and check `policy` against it, returning the state that
/// may then be removed. The single place the refusal decision and its wording
/// live, so `sync_skill` and [`preflight_replace`] can never disagree.
fn authorize_replacement(
    source: &Path,
    target: &Path,
    policy: ReplacePolicy<'_>,
) -> Result<TargetState> {
    let state = classify_target(target, Some(source))?;
    if !policy.permits(state) {
        return Err(ReplaceRefused {
            target: target.to_path_buf(),
            reason: policy.describe(),
        }
        .into());
    }
    Ok(state)
}

/// Whether [`sync_skill`] would be allowed to write here, without touching
/// anything. For batch callers that must refuse the whole operation before
/// mutating any of it (#363, expectation 4).
///
/// This is a preflight, not an authorization: `sync_skill` re-checks
/// immediately before it removes anything, because the filesystem can change
/// in between.
pub fn preflight_replace(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
) -> Result<()> {
    if is_target_current(source, target, mode, None, None) {
        return Ok(());
    }
    authorize_replacement(source, target, policy).map(|_| ())
}

/// Classify what is at `target` without following links.
///
/// `source` is the deployment source, used only to recognize a link that already
/// points at it. Pass `None` when there is no source to compare against.
pub fn classify_target(target: &Path, source: Option<&Path>) -> Result<TargetState> {
    let metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(TargetState::Absent),
        // A target we cannot even stat is not evidence that it is ours.
        Err(err) => {
            return Err(anyhow::Error::from(err)
                .context(format!("Cannot inspect existing target {:?}", target)));
        }
    };

    if metadata.file_type().is_symlink() {
        // `LinkToSource` is universally permitted, so it must only be reached
        // with a real source to compare against. Callers with no source (undeploy
        // and friends) pass `None`: an empty path would canonicalize to the
        // process CWD and turn a user's link into "ours".
        if source.is_some_and(|source| symlink_points_to(target, source)) {
            return Ok(TargetState::LinkToSource);
        }
        return Ok(TargetState::ForeignLink);
    }
    if metadata.is_dir() {
        Ok(TargetState::RealDir)
    } else {
        Ok(TargetState::RealFile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Symlink,
    Copy,
}

impl SyncMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncMode::Symlink => "symlink",
            SyncMode::Copy => "copy",
        }
    }
}

/// The mode the `sync_mode` setting asks for, before any agent's exception.
pub fn configured_sync_mode(configured_mode: Option<&str>) -> SyncMode {
    match configured_mode {
        Some("copy") => SyncMode::Copy,
        Some("symlink") => SyncMode::Symlink,
        _ => SyncMode::Symlink,
    }
}

/// The mode for an agent's global skills directory: the setting's, for every
/// agent. Antigravity's Windows exception is in how a link is made
/// ([`link_fallback_for_tool`]), not in the mode: upstream gives it copies on
/// Windows whatever the setting (#653), but a true directory symbolic link
/// does load in Antigravity, so this fork copies only where one cannot be made.
pub fn sync_mode_for_tool(_tool_key: &str, configured_mode: Option<&str>) -> SyncMode {
    configured_sync_mode(configured_mode)
}

/// Antigravity's agent key. It skips directory junctions, so a link to it must
/// be a true symbolic link (see [`link_fallback_for_tool`]), and it does not
/// load a project skill that links outside the workspace (#653), which the
/// project deployment code accounts for.
pub const ANTIGRAVITY: &str = "antigravity";

/// What a link deployment becomes where Windows cannot make a true directory
/// symbolic link (no Developer Mode, no SeCreateSymbolicLinkPrivilege).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkFallback {
    /// A directory junction, then a copy. A junction serves most agents
    /// exactly as a symbolic link does (#126).
    JunctionThenCopy,
    /// A copy: the agent skips junctions, so one would deploy nothing.
    Copy,
}

pub fn link_fallback_for_tool(tool_key: &str) -> LinkFallback {
    if tool_key == ANTIGRAVITY {
        LinkFallback::Copy
    } else {
        LinkFallback::JunctionThenCopy
    }
}

/// The fallback for one physical deployment that several agents read, such
/// as a skills directory two adapters share: a copy as soon as one of them
/// skips junctions, since a junction there would deploy nothing to it.
pub fn link_fallback_for_tools<'a>(tools: impl IntoIterator<Item = &'a str>) -> LinkFallback {
    if tools
        .into_iter()
        .any(|tool| link_fallback_for_tool(tool) == LinkFallback::Copy)
    {
        LinkFallback::Copy
    } else {
        LinkFallback::JunctionThenCopy
    }
}

/// What is at a path, read without following a link. On Windows std reports a
/// junction and a true symbolic link alike (`is_symlink()`), so the reparse
/// tag decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Absent,
    /// A true symbolic link: on Windows, an `IO_REPARSE_TAG_SYMLINK` reparse point.
    Symlink,
    /// A directory junction (`IO_REPARSE_TAG_MOUNT_POINT`), dangling or not.
    /// Never seen off Windows.
    Junction,
    /// A directory, a file, or a reparse point of another kind.
    Other,
}

/// Read what is at `path` without following it. An error means the entry
/// could not be inspected, and is never reported as one kind or another.
pub fn entry_kind(path: &Path) -> std::io::Result<EntryKind> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(EntryKind::Absent),
        Err(err) => return Err(err),
    };
    #[cfg(windows)]
    {
        reparse_entry_kind(path, &metadata)
    }
    #[cfg(not(windows))]
    {
        Ok(if metadata.file_type().is_symlink() {
            EntryKind::Symlink
        } else {
            EntryKind::Other
        })
    }
}

/// The reparse tag of `path`, read from the reparse point itself. A junction
/// whose target is gone is still a junction, and the attributes-only handle,
/// sharing everything, cannot be refused by another program's open handle.
/// (`junction::exists` follows the link first and opens with no sharing.)
#[cfg(windows)]
fn reparse_entry_kind(path: &Path, metadata: &std::fs::Metadata) -> std::io::Result<EntryKind> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
    };

    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(EntryKind::Other);
    }
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: the handle stays open for the call, and `info` is a
    // FILE_ATTRIBUTE_TAG_INFO of exactly the size passed.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::addr_of_mut!(info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if read == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(match info.ReparseTag {
        IO_REPARSE_TAG_SYMLINK => EntryKind::Symlink,
        IO_REPARSE_TAG_MOUNT_POINT => EntryKind::Junction,
        _ => EntryKind::Other,
    })
}

/// Whether `target` is a junction that `tool_key`'s agent would not read: a
/// deployment that deploys nothing, whatever its record says. Only the path
/// of an agent that skips junctions is inspected.
pub fn tool_skips_junction_at(tool_key: &str, target: &Path) -> std::io::Result<bool> {
    if link_fallback_for_tool(tool_key) != LinkFallback::Copy {
        return Ok(false);
    }
    Ok(entry_kind(target)? == EntryKind::Junction)
}

#[cfg(all(windows, test))]
thread_local! {
    static SYMLINK_PRIVILEGE_WITHHELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, this thread's directory symbolic links fail the way they do on
/// Windows without Developer Mode, so a test sees the junction-only fallback on
/// any machine.
#[cfg(all(windows, test))]
pub(crate) struct WithheldSymlinkPrivilege(());

#[cfg(all(windows, test))]
pub(crate) fn withhold_symlink_privilege() -> WithheldSymlinkPrivilege {
    SYMLINK_PRIVILEGE_WITHHELD.with(|withheld| withheld.set(true));
    WithheldSymlinkPrivilege(())
}

#[cfg(all(windows, test))]
impl Drop for WithheldSymlinkPrivilege {
    fn drop(&mut self) {
        SYMLINK_PRIVILEGE_WITHHELD.with(|withheld| withheld.set(false));
    }
}

/// Whether this machine lets a test make a true directory symbolic link
/// (Developer Mode or the privilege), probed inside `dir`. Tests that need one
/// skip without it.
#[cfg(all(windows, test))]
pub(crate) fn true_dir_symlinks_available(dir: &Path) -> bool {
    let probe_source = dir.join("probe-source");
    let probe_link = dir.join("probe-link");
    std::fs::create_dir_all(&probe_source).unwrap();
    let available = std::os::windows::fs::symlink_dir(&probe_source, &probe_link).is_ok();
    if available {
        std::fs::remove_dir(&probe_link).unwrap();
    }
    available
}

#[cfg(windows)]
fn create_dir_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if SYMLINK_PRIVILEGE_WITHHELD.with(|withheld| withheld.get()) {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
        return Err(std::io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD));
    }
    std::os::windows::fs::symlink_dir(source, target)
}

pub fn target_dir_name(central_path: &Path, skill_name: &str) -> String {
    central_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| skill_name.to_string())
}

pub fn sync_skill(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
) -> Result<SyncMode> {
    sync_skill_with_fallback(source, target, mode, policy, LinkFallback::JunctionThenCopy)
}

/// [`sync_skill`] into `tool_key`'s skills directory: a link it would skip is
/// neither made nor kept (see [`link_fallback_for_tool`]).
pub fn sync_skill_for_tool(
    tool_key: &str,
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
) -> Result<SyncMode> {
    sync_skill_with_fallback(source, target, mode, policy, link_fallback_for_tool(tool_key))
}

/// [`sync_skill`] with the link fallback chosen by the caller, for a target
/// several agents share (see [`link_fallback_for_tools`]).
///
/// The new deployment is made beside the target first (`.X.staged-<uuid>`, as
/// installs name theirs) and swapped in only once it is complete: a copy that
/// fails partway, or a link that cannot be made, leaves whatever was at the
/// target as it was.
pub fn sync_skill_with_fallback(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
    fallback: LinkFallback,
) -> Result<SyncMode> {
    deploy(source, target, mode, policy, fallback, false).map(|deployed| deployed.mode)
}

/// What [`deploy_skill_with_fallback`] made at the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployment {
    /// The mode actually made, which a link fallback can turn into `Copy`.
    pub mode: SyncMode,
    /// For a copy written by this call, the [`tree_digest`] of the staged copy
    /// taken before it was published at the target: exactly the bytes this
    /// call wrote, whatever another program does at the target afterwards.
    /// `None` after a link, when the target was already current, or when the
    /// digest could not be taken.
    pub written_digest: Option<String>,
    /// For a copy written by this call, the tree OID written into
    /// `cache_dir()/baselines.git` from the private staged copy before swap,
    /// ready to be pinned under `refs/deployments/<deployment_id>`.
    /// `None` for symlinks, no-ops, or when `BaseStore` is unavailable.
    pub written_tree_oid: Option<String>,
}

/// [`sync_skill_with_fallback`] for a caller that journals the copy it writes
/// (`copy_journal`) and so needs to know exactly what it wrote.
pub fn deploy_skill_with_fallback(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
    fallback: LinkFallback,
) -> Result<Deployment> {
    deploy(source, target, mode, policy, fallback, true)
}

/// Deploy `source` into the location named by `deployment`, snapshot any
/// written copy into `baselines.git` (`refs/deployments/<deployment_id>`),
/// and persist the updated `deployments` row (`mode`, `source_hash`,
/// `deployed_tree_oid`, `synced_at`, `status = "ok"`).
pub fn deploy_and_record_deployment(
    store: &crate::core::skill_store::SkillStore,
    deployment: &crate::core::target_registry::DeploymentRecord,
    source: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
    fallback: LinkFallback,
    source_hash: Option<String>,
) -> Result<crate::core::target_registry::DeploymentRecord> {
    let target = Path::new(&deployment.target_path);
    let deployed = deploy_skill_with_fallback(source, target, mode, policy, fallback)?;
    let now = chrono::Utc::now().timestamp_millis();

    let mut updated = deployment.clone();
    updated.mode = deployed.mode.as_str().to_string();
    updated.status = "ok".to_string();
    updated.last_error = None;
    updated.synced_at = Some(now);
    updated.source_hash = source_hash;

    if deployed.mode == SyncMode::Copy {
        let tree_oid = match deployed.written_tree_oid {
            Some(oid) => Some(oid),
            None if can_use_base_store() => {
                Some(crate::core::baseline::write_managed_deployment_tree(target).with_context(
                    || {
                        format!(
                            "Could not snapshot copy deployment {} into base store",
                            target.display()
                        )
                    },
                )?)
            }
            None => None,
        };
        updated.deployed_tree_oid = tree_oid.clone();
        let saved = store.upsert_deployment(&updated)?;
        if let Some(oid) = &tree_oid {
            if let Err(err) = crate::core::baseline::pin_deployment_tree(&saved.id, oid) {
                let _ = store.clear_deployment_tree_oid(&saved.id);
                return Err(err.context(format!(
                    "Could not pin deployment base tree {oid} for {}",
                    saved.id
                )));
            }
        }
        Ok(saved)
    } else {
        updated.deployed_tree_oid = None;
        let saved = store.upsert_deployment(&updated)?;
        if can_use_base_store() {
            crate::core::baseline::forget_deployment_tree(&saved.id);
        }
        Ok(saved)
    }
}

/// Typed error marker attached when a copy deployment fails to snapshot into
/// the local `baselines.git` object store before swap (`R2-06`).
#[derive(Debug)]
pub(crate) struct CopySnapshotError(pub(crate) String);

impl std::fmt::Display for CopySnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CopySnapshotError {}

fn can_use_base_store() -> bool {
    #[cfg(test)]
    {
        crate::core::central_repo::base_dir_override_active()
    }
    #[cfg(not(test))]
    {
        true
    }
}

fn deploy(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    policy: ReplacePolicy<'_>,
    fallback: LinkFallback,
    digest_copy: bool,
) -> Result<Deployment> {
    // Internal self-check uses no hash context, so Copy mode always
    // proceeds — the caller (e.g. `sync_desired_targets`) is the place
    // that knows about freshness and can short-circuit. A junction resolves
    // to the source like a link, but an agent that skips junctions reads
    // nothing there, so for it the junction is replaced.
    let skipped_junction = fallback == LinkFallback::Copy
        && entry_kind(target)
            .with_context(|| format!("Cannot inspect existing target {:?}", target))?
            == EntryKind::Junction;
    if !skipped_junction && is_target_current(source, target, mode, None, None) {
        return Ok(Deployment {
            mode,
            written_digest: None,
            written_tree_oid: None,
        });
    }

    // Decide what we are allowed to destroy before touching anything. This
    // runs here, immediately before the removal, rather than only in a caller
    // preflight: a preflight result cannot authorize a later deletion (#363).
    let state = authorize_replacement(source, target, policy)?;

    // A real write to a watched dir follows: mute the watcher so this
    // app-initiated change doesn't echo back as a redundant refresh (#248).
    crate::core::file_watcher::mute_self_writes(target);

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent dir {:?}", parent))?;
    }

    ensure_dst_not_inside_src(source, target)?;

    let staged = sibling_path(target, "staged")?;
    crate::core::file_watcher::mute_self_writes(&staged);
    let written = match write_deployment(source, &staged, mode, fallback) {
        Ok(written) => written,
        Err(err) => {
            discard_staged(&staged);
            return Err(err.context(format!(
                "Failed to deploy {:?}; the existing target was left as it was",
                target
            )));
        }
    };
    #[cfg(test)]
    swap_step(SwapStep::Staged, target);
    // Taken while the copy is still private: once it is at the target, any
    // program can change it before the caller looks. Fail closed BEFORE swap if
    // snapshotting the staged copy into the local base store fails (`R2-06`).
    let written_digest = (digest_copy && written == SyncMode::Copy)
        .then(|| staged_digest(&staged, target))
        .flatten();
    let written_tree_oid = if digest_copy && written == SyncMode::Copy && can_use_base_store() {
        match crate::core::baseline::write_managed_deployment_tree(&staged) {
            Ok(oid) => Some(oid),
            Err(err) => {
                discard_staged(&staged);
                return Err(err.context(CopySnapshotError(format!(
                    "Failed to snapshot copy deployment staged for {} into local base store; the existing target was left as it was",
                    target.display()
                ))));
            }
        }
    } else {
        None
    };
    if let Err(err) = swap_into_place(source, target, state, policy, &staged) {
        discard_staged(&staged);
        return Err(err);
    }
    #[cfg(test)]
    swap_step(SwapStep::Published, target);
    Ok(Deployment {
        mode: written,
        written_digest,
        written_tree_oid,
    })
}

fn staged_digest(staged: &Path, target: &Path) -> Option<String> {
    match tree_digest(staged) {
        Ok(digest) => Some(digest),
        Err(err) => {
            log::warn!(
                "Cannot take the digest of the copy staged for {}: {err:#}",
                target.display()
            );
            None
        }
    }
}

/// Create a directory link (symlink, or Windows directory junction when
/// `fallback == LinkFallback::JunctionThenCopy` and symlink privilege is absent)
/// at `at`, never silently falling back to a copy.
pub(crate) fn create_dir_link_only(
    source: &Path,
    at: &Path,
    fallback: LinkFallback,
) -> Result<()> {
    #[cfg(unix)]
    {
        let _ = fallback;
        std::os::unix::fs::symlink(source, at)
            .with_context(|| format!("Failed to create symlink {:?} -> {:?}", at, source))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        match create_dir_symlink(source, at) {
            Ok(()) => Ok(()),
            Err(err) if fallback == LinkFallback::Copy => Err(anyhow::Error::from(err).context(
                format!(
                    "Failed to create directory symlink {:?} -> {:?} (junction fallback is disallowed for this target)",
                    at, source
                ),
            )),
            Err(err) => junction::create(source, at).with_context(|| {
                format!(
                    "Failed to create directory symlink ({err}) or junction {:?} -> {:?}",
                    at, source
                )
            }),
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (source, at, fallback);
        anyhow::bail!("Directory symlinks are not supported on this platform");
    }
}

/// Bounded rename retry for transient Windows sharing-violation / antivirus
/// locks during directory swaps (sm-5qn).
pub(crate) fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        const MAX_ATTEMPTS: usize = 6;
        const BACKOFF_MS: u64 = 40;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;

        let mut last_err = None;
        for attempt in 0..MAX_ATTEMPTS {
            match std::fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let retryable = err.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(
                            err.raw_os_error(),
                            Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                        );
                    if !retryable || attempt + 1 == MAX_ATTEMPTS {
                        return Err(err);
                    }
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(
                        BACKOFF_MS * (attempt as u64 + 1),
                    ));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

/// Make a deployment of `source` at `at`, where nothing is. Returns the mode
/// actually made, which a link fallback can turn into `Copy`.
fn write_deployment(
    source: &Path,
    at: &Path,
    mode: SyncMode,
    fallback: LinkFallback,
) -> Result<SyncMode> {
    match mode {
        SyncMode::Symlink => {
            #[cfg(unix)]
            {
                let _ = fallback;
                std::os::unix::fs::symlink(source, at).with_context(|| {
                    format!("Failed to create symlink {:?} -> {:?}", at, source)
                })?;
                Ok(SyncMode::Symlink)
            }
            #[cfg(windows)]
            {
                match create_dir_symlink(source, at) {
                    Ok(()) => Ok(SyncMode::Symlink),
                    Err(err) if fallback == LinkFallback::Copy => {
                        log::info!(
                            "symlink_dir {:?} -> {:?} failed ({err}); copying instead of a junction the agent would skip",
                            at,
                            source
                        );
                        copy_dir_recursive(source, at)?;
                        Ok(SyncMode::Copy)
                    }
                    Err(err) => {
                        // Typical causes: missing SeCreateSymbolicLinkPrivilege,
                        // Developer Mode disabled, or non-NTFS target volume.
                        // A directory junction needs no privilege on local NTFS
                        // volumes and is equivalent for our purposes (issue #126),
                        // so try that before degrading to a full copy. Junctions
                        // cannot point at remote/UNC paths (e.g. \\wsl.localhost),
                        // which is where the copy fallback still applies.
                        //
                        // A junction is reported back as `SyncMode::Symlink`:
                        // std treats mount points as symlinks (`is_symlink()`,
                        // `read_link`), so freshness checks and removal handle
                        // it exactly like a real directory symlink.
                        match junction::create(source, at) {
                            Ok(()) => {
                                log::info!(
                                    "symlink_dir {:?} -> {:?} failed ({err}); created directory junction instead",
                                    at,
                                    source
                                );
                                Ok(SyncMode::Symlink)
                            }
                            Err(junction_err) => {
                                log::warn!(
                                    "symlink_dir ({err}) and junction ({junction_err}) both failed for {:?} -> {:?}, falling back to copy",
                                    at,
                                    source
                                );
                                copy_dir_recursive(source, at)?;
                                Ok(SyncMode::Copy)
                            }
                        }
                    }
                }
            }
            #[cfg(all(not(unix), not(windows)))]
            {
                let _ = fallback;
                copy_dir_recursive(source, at)?;
                Ok(SyncMode::Copy)
            }
        }
        SyncMode::Copy => {
            copy_dir_recursive(source, at)?;
            Ok(SyncMode::Copy)
        }
    }
}

/// A hidden name beside `target`: `.X.staged-<uuid>` for a deployment being
/// made, `.X.backup-<uuid>` for the one it replaces, as installs and updates
/// name theirs in the library (sm-69q.20).
fn sibling_path(target: &Path, kind: &str) -> Result<PathBuf> {
    let name = target
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Deployment target {:?} has no name", target))?;
    Ok(target.with_file_name(format!(
        ".{}.{kind}-{}",
        name.to_string_lossy(),
        uuid::Uuid::new_v4()
    )))
}

/// Put the deployment made at `staged` in place of what was authorized at
/// `target` as `state`. The old entry is moved aside, and removed only once
/// the new one is in place; when a step fails before that, it is put back, so
/// a failed replacement never loses the deployment that was there.
///
/// Every move into `target` refuses to replace what it finds there
/// ([`rename_noreplace`]): an entry another program made at the path in the
/// meantime is the user's, whatever was authorized before it appeared.
fn swap_into_place(
    source: &Path,
    target: &Path,
    state: TargetState,
    policy: ReplacePolicy<'_>,
    staged: &Path,
) -> Result<()> {
    if state == TargetState::Absent {
        return rename_noreplace(staged, target).map_err(|err| move_in_error(err, target));
    }
    let backup = sibling_path(target, "backup")?;
    crate::core::file_watcher::mute_self_writes(&backup);
    // A rename moves a link itself, never what it points to.
    std::fs::rename(target, &backup)
        .with_context(|| format!("Failed to set aside existing target {:?}", target))?;
    #[cfg(test)]
    swap_step(SwapStep::SetAside, target);

    // What was set aside is authorized again, against the source: the entry
    // may have changed since it was classified, and a link to the source that
    // became a link elsewhere is no longer ours to remove (#363).
    let moved = match classify_target(&backup, Some(source)) {
        Ok(moved) if policy.permits(moved) => moved,
        Ok(_) => {
            put_back(&backup, target)?;
            return Err(ReplaceRefused {
                target: target.to_path_buf(),
                reason: policy.describe(),
            }
            .into());
        }
        Err(err) => {
            put_back(&backup, target)?;
            return Err(err.context(format!("{:?} was put back as it was", target)));
        }
    };
    if let Err(err) = rename_noreplace(staged, target) {
        put_back(&backup, target)?;
        return Err(move_in_error(err, target).context("the existing target was put back"));
    }
    if let Err(err) = remove_classified_target(&backup, moved) {
        log::warn!(
            "Replaced {:?}, but the previous deployment set aside at {:?} could not be removed: {err}",
            target,
            backup
        );
    }
    Ok(())
}

/// A move into `target` that found it taken is an ownership refusal, like one
/// found before the write began.
fn move_in_error(err: std::io::Error, target: &Path) -> anyhow::Error {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        return ReplaceRefused {
            target: target.to_path_buf(),
            reason: "appeared while the deployment was being made",
        }
        .into();
    }
    anyhow::Error::from(err).context(format!(
        "Failed to move the new deployment into {:?}",
        target
    ))
}

/// Move the set-aside deployment back. If something took `target` meanwhile,
/// both are kept: the newcomer at `target`, the previous deployment where it
/// was set aside.
fn put_back(backup: &Path, target: &Path) -> Result<()> {
    rename_noreplace(backup, target).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!(
                "{:?} was taken by another program while it was being replaced; it was left \
                 as it is, and the previous deployment is kept at {:?}",
                target,
                backup
            )
        } else {
            anyhow::Error::from(err).context(format!(
                "Failed to put the previous deployment back at {:?}; it is at {:?}",
                target, backup
            ))
        }
    })
}

#[cfg(test)]
std::thread_local! {
    static FORCE_RENAME_NOREPLACE_UNSUPPORTED_ON_DIR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// RAII test guard forcing [`rename_noreplace`] on a real directory to take the
/// unsupported exclusive-directory-rename failure branch (`R2-06`): on Linux
/// and macOS it injects a raw unsupported-operation OS error from the exclusive
/// syscall so execution enters the production Unix fallback; on Windows (which
/// has no Unix fallback) it simulates the caller-visible `Unsupported` result.
#[cfg(test)]
pub(crate) struct ForceRenameNoreplaceUnsupportedOnDirGuard {
    prev: bool,
}

#[cfg(test)]
impl ForceRenameNoreplaceUnsupportedOnDirGuard {
    pub(crate) fn enable() -> Self {
        let prev = FORCE_RENAME_NOREPLACE_UNSUPPORTED_ON_DIR.with(|flag| flag.replace(true));
        Self { prev }
    }
}

#[cfg(test)]
impl Drop for ForceRenameNoreplaceUnsupportedOnDirGuard {
    fn drop(&mut self) {
        FORCE_RENAME_NOREPLACE_UNSUPPORTED_ON_DIR.with(|flag| flag.set(self.prev));
    }
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
fn force_rename_noreplace_unsupported_on_dir() -> bool {
    FORCE_RENAME_NOREPLACE_UNSUPPORTED_ON_DIR.with(std::cell::Cell::get)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn simulated_unix_atomic_unsupported_raw_os_error() -> std::io::Error {
    // Representative raw errno values decoded by std to `ErrorKind::Unsupported`:
    // Linux `ENOSYS` (38) and macOS `ENOTSUP` (45).
    #[cfg(target_os = "linux")]
    const UNSUPPORTED_ERRNO: i32 = 38;
    #[cfg(target_os = "macos")]
    const UNSUPPORTED_ERRNO: i32 = 45;
    std::io::Error::from_raw_os_error(UNSUPPORTED_ERRNO)
}

#[cfg(any(not(windows), test))]
fn unsupported_exclusive_dir_rename_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic exclusive directory rename is not supported on this filesystem",
    )
}

/// Move `from` to `to` only while nothing is at `to`: an entry that appeared
/// there is never replaced, and the move fails with `AlreadyExists` (or
/// `Unsupported` when a Unix filesystem cannot guarantee an atomic exclusive
/// directory move). `std::fs::rename` replaces a file or a link at the
/// destination (on Unix, an empty directory too), which would let a deployment
/// or rollback overwrite whatever another program put at the path.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(all(windows, test))]
    if force_rename_noreplace_unsupported_on_dir() {
        let meta = std::fs::symlink_metadata(from)?;
        let is_real_dir = meta.file_type().is_dir()
            && !meta.file_type().is_symlink()
            && entry_kind(from).unwrap_or(EntryKind::Other) == EntryKind::Other;
        if is_real_dir {
            return Err(unsupported_exclusive_dir_rename_error());
        }
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let (from_wide, to_wide) = (wide_path(from)?, wide_path(to)?);
        // SAFETY: both are NUL-terminated UTF-16 paths that outlive the call.
        // No MOVEFILE_REPLACE_EXISTING: an occupied destination fails the move,
        // and a reparse point is moved itself, never what it points to.
        if unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(test)]
            let atomic_result = if force_rename_noreplace_unsupported_on_dir() {
                Err(simulated_unix_atomic_unsupported_raw_os_error())
            } else {
                rename_noreplace_unix_atomic(from, to)
            };
            #[cfg(not(test))]
            let atomic_result = rename_noreplace_unix_atomic(from, to);

            match atomic_result {
                // Fall back only when the kernel or filesystem lacks atomic
                // no-replace rename (ENOSYS / ENOTSUP / EINVAL), never on EEXIST
                // or a NUL-byte CString error.
                Err(err)
                    if err.raw_os_error().is_some()
                        && matches!(
                            err.kind(),
                            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                        ) => {}
                moved => return moved,
            }
        }

        // Portable atomic fallbacks when RENAME_NOREPLACE / RENAME_EXCL is
        // unavailable (`R2-06`):
        // - Symlinks: POSIX `symlink(2)` fails atomically with EEXIST.
        // - Regular files: POSIX `link(2)` fails atomically with EEXIST.
        // - Directories (and any other entry kind): NEVER fall back to
        //   replacing `std::fs::rename(from, to)`; fail closed with
        //   `ErrorKind::Unsupported` so callers retain and report the backup.
        let file_type = std::fs::symlink_metadata(from)?.file_type();
        #[cfg(unix)]
        if file_type.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
            return std::fs::remove_file(from);
        }
        if file_type.is_file() {
            std::fs::hard_link(from, to)?;
            return std::fs::remove_file(from);
        }
        Err(unsupported_exclusive_dir_rename_error())
    }
}

/// Kernel-atomic `renameat2(..., RENAME_NOREPLACE)` on Linux (`R2-06`): fails
/// with `EEXIST` (`ErrorKind::AlreadyExists`) when anything—including an empty
/// directory—already exists at `to`. The `libc` crate is not a dependency, so
/// the symbol is declared directly.
#[cfg(target_os = "linux")]
fn rename_noreplace_unix_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: c_uint = 1;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { renameat2(AT_FDCWD, from.as_ptr(), AT_FDCWD, to.as_ptr(), RENAME_NOREPLACE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Kernel-atomic `renamex_np(..., RENAME_EXCL)` on macOS (`R2-06`): fails with
/// `EEXIST` (`ErrorKind::AlreadyExists`) when anything—including an empty
/// directory—already exists at `to`. The `libc` crate is not a dependency, so
/// the symbol is declared directly.
#[cfg(target_os = "macos")]
fn rename_noreplace_unix_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    const RENAME_EXCL: c_uint = 0x0000_0004;

    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `path` as a NUL-terminated wide string for a Win32 call, made absolute and
/// given the `\\?\` prefix when long, as std does for its own file calls.
#[cfg(windows)]
fn wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let absolute = std::path::absolute(path)?;
    let text = absolute.as_os_str();
    let is_short = text.len() < 248;
    let verbatim: std::ffi::OsString = if is_short || text.to_string_lossy().starts_with(r"\\") {
        text.to_os_string()
    } else {
        let mut prefixed = std::ffi::OsString::from(r"\\?\");
        prefixed.push(text);
        prefixed
    };
    Ok(verbatim.encode_wide().chain(std::iter::once(0)).collect())
}

/// Remove a deployment that was never swapped in. It is ours by construction.
fn discard_staged(staged: &Path) {
    if let Err(err) = remove_target(staged) {
        log::warn!(
            "Could not remove the unfinished deployment {:?}: {err}",
            staged
        );
    }
}

/// Decide whether the existing target is already in the desired state.
///
/// - **Symlink mode**: the target must be a symlink pointing at `source`.
/// - **Copy mode**: the target must still exist on disk **and** the
///   previously synced source hash must equal the current source hash
///   (both must be `Some`). The existence check protects against a
///   user manually deleting the synced directory between sessions —
///   without it a stale hash would cause us to skip a re-copy the
///   user needs. Callers without hash context should pass `None`,
///   which preserves the historical "always recopy" behavior. See
///   `SkillTargetRecord.source_hash` and issue #153 for context.
pub fn is_target_current(
    source: &Path,
    target: &Path,
    mode: SyncMode,
    last_synced_source_hash: Option<&str>,
    current_source_hash: Option<&str>,
) -> bool {
    match mode {
        SyncMode::Symlink => symlink_points_to(target, source),
        SyncMode::Copy => match (last_synced_source_hash, current_source_hash) {
            (Some(stored), Some(current)) if stored == current => {
                std::fs::symlink_metadata(target).is_ok()
            }
            _ => false,
        },
    }
}

fn symlink_points_to(target: &Path, source: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(target) else {
        return false;
    };
    if !metadata.file_type().is_symlink() {
        return false;
    }

    let Ok(link_target) = std::fs::read_link(target) else {
        return false;
    };
    let resolved_link_target = if link_target.is_absolute() {
        link_target
    } else {
        target
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(link_target)
    };

    if resolved_link_target == source {
        return true;
    }

    match (resolved_link_target.canonicalize(), source.canonicalize()) {
        (Ok(link), Ok(src)) => link == src,
        _ => false,
    }
}

/// Remove a target that was already classified, using an operation that only
/// works on that kind of object.
///
/// This is the difference between "we checked, then deleted whatever we found"
/// and "we deleted the thing we checked". If a real directory replaces a link
/// between the classification and this call, `remove_file` fails with an error
/// instead of `remove_dir_all` quietly eating it — the exact race that makes a
/// check-then-`remove_target` sequence still unsafe.
pub fn remove_classified_target(target: &Path, state: TargetState) -> Result<()> {
    match state {
        TargetState::Absent => Ok(()),
        TargetState::LinkToSource | TargetState::ForeignLink => {
            crate::core::file_watcher::mute_self_writes(target);
            remove_link(target)
        }
        TargetState::RealFile => {
            crate::core::file_watcher::mute_self_writes(target);
            std::fs::remove_file(target).map_err(Into::into)
        }
        TargetState::RealDir => {
            crate::core::file_watcher::mute_self_writes(target);
            // Only reachable via `Recorded { mode: "copy" }` or UserConfirmed.
            std::fs::remove_dir_all(target).map_err(Into::into)
        }
    }
}

/// Remove a deployment target only while what is on disk still matches the
/// deployment we recorded. Returns `false` when the object was preserved
/// because it no longer does.
///
/// Undeploy and cleanup paths reach a path through a `skill_targets` row, and
/// a row is a statement about the past: if the user replaced our link with a
/// real directory of their own, the row still points at it. Removing on the
/// row's word alone deletes that directory (#363, expectation 5).
///
/// Link-vs-source identity is irrelevant here — a `symlink` row authorizes
/// removing a link whether or not it still resolves to the skill we deployed
/// (the library may have moved) — so no source path is required.
pub fn remove_recorded_target(target: &Path, recorded_mode: &str) -> Result<bool> {
    let state = classify_target(target, None)?;
    let policy = ReplacePolicy::Recorded {
        mode: recorded_mode,
    };
    if !policy.permits(state) {
        return Ok(false);
    }
    remove_classified_target(target, state)?;
    Ok(true)
}

/// Row-driven removal for cleanup paths: remove only while the disk still
/// matches the record, and report a preserved replacement instead of falling
/// back to [`remove_target`]. Every caller that deletes what a `skill_targets`
/// row points at should go through here (or [`remove_recorded_target`]) — a
/// row is a statement about the past, never proof that whatever is on disk is
/// ours (#363 expectation 5, #435).
pub fn remove_recorded_target_or_warn(target: &Path, recorded_mode: &str) -> bool {
    match remove_recorded_target(target, recorded_mode) {
        Ok(true) => true,
        Ok(false) => {
            log::warn!(
                "Preserving {}: no longer matches its recorded {recorded_mode} deployment; \
                 removing the record only",
                target.display()
            );
            false
        }
        Err(e) => {
            log::warn!("Failed to remove sync target {}: {e}", target.display());
            false
        }
    }
}

/// Whether what is at `target` is still consistent with a deployment recorded
/// as `recorded_mode`. `false` means something else took the path over, which
/// is why an undeploy may leave a path behind on purpose.
pub fn matches_recorded_deployment(target: &Path, recorded_mode: &str) -> Result<bool> {
    let state = classify_target(target, None)?;
    if state == TargetState::Absent {
        return Ok(false);
    }
    let policy = ReplacePolicy::Recorded {
        mode: recorded_mode,
    };
    Ok(policy.permits(state))
}

/// Unlink a symlink (or, on Windows, a directory symlink / junction) without
/// following it.
fn remove_link(target: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        let metadata = match std::fs::symlink_metadata(target) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if !metadata.file_type().is_symlink() {
            anyhow::bail!(
                "Refusing to remove {:?}: expected a link but found a real file or directory",
                target
            );
        }
        // `remove_dir` on a directory link removes the link, not its contents.
        if metadata.file_type().is_symlink_dir() {
            std::fs::remove_dir(target)?;
        } else {
            std::fs::remove_file(target)?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        // `remove_file` unlinks a symlink of either kind and refuses a real
        // directory outright, which is precisely the guarantee wanted here.
        match std::fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// Unconditional removal of whatever is at `target`.
///
/// **Unchecked**: this will `remove_dir_all` a real directory regardless of
/// whose it is. Deployment paths must go through [`remove_classified_target`]
/// (or [`sync_skill`]) instead; this remains for callers that have already
/// established ownership another way.
pub fn remove_target(target: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    // An actual removal from a watched dir follows: mute the self-write echo.
    crate::core::file_watcher::mute_self_writes(target);

    if metadata.file_type().is_symlink() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            // Decide from the link's own metadata: `target.is_dir()` follows
            // the link, so a dangling directory symlink/junction would be
            // misclassified as a file and `remove_file` would fail, leaving
            // a broken link behind.
            if metadata.file_type().is_symlink_dir() {
                std::fs::remove_dir(target)?;
            } else {
                std::fs::remove_file(target)?;
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::remove_file(target)?;
        }
    } else if metadata.is_dir() {
        std::fs::remove_dir_all(target)?;
    } else {
        std::fs::remove_file(target)?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let dest_path = dst.join(entry.file_name());
        if ft.is_dir() {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            #[cfg(test)]
            simulated_copy_failure()?;
            std::fs::copy(entry.path(), &dest_path)?;
        }
    }
    Ok(())
}

/// Whether `target` is a real directory holding exactly what
/// [`copy_dir_recursive`] writes from `source`: the same names, no links, no
/// `.git` directory, and every file byte for byte. Unlike the content hash,
/// it skips nothing the copy keeps (`.gitignore`, `.DS_Store`, caches), so
/// `true` means a new copy over `target` loses nothing.
pub fn is_exact_copy(source: &Path, target: &Path) -> Result<bool> {
    // A link or a file is no copy; `symlink_metadata` does not follow links.
    if !std::fs::symlink_metadata(target)?.file_type().is_dir() {
        return Ok(false);
    }
    let mut expected = std::collections::HashMap::new();
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        if is_dir && entry.file_name() == ".git" {
            continue;
        }
        expected.insert(entry.file_name(), (entry.path(), is_dir));
    }

    let mut found = 0;
    for entry in std::fs::read_dir(target)? {
        let entry = entry?;
        let Some((source_path, is_dir)) = expected.get(&entry.file_name()) else {
            return Ok(false);
        };
        let file_type = entry.file_type()?;
        let same = if *is_dir {
            file_type.is_dir() && is_exact_copy(source_path, &entry.path())?
        } else {
            file_type.is_file() && std::fs::read(source_path)? == std::fs::read(entry.path())?
        };
        if !same {
            return Ok(false);
        }
        found += 1;
    }
    Ok(found == expected.len())
}

/// A digest of exactly what the directory `dir` holds: every name, whether it
/// is a directory or a file, and every file's bytes, skipping nothing. Two
/// trees have the same digest only if each is an exact copy of the other. A
/// link anywhere in it is an error, like anything that cannot be read: a copy
/// writes real entries only.
pub fn tree_digest(dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};

    // Every name and file is length-prefixed and every directory carries its
    // entry count, so no two different trees feed the same bytes.
    fn add_dir(dir: &Path, hasher: &mut Sha256) -> Result<()> {
        let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        hasher.update((entries.len() as u64).to_le_bytes());
        for entry in entries {
            let name = entry.file_name();
            hasher.update((name.as_encoded_bytes().len() as u64).to_le_bytes());
            hasher.update(name.as_encoded_bytes());
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                hasher.update(b"d");
                add_dir(&entry.path(), hasher)?;
            } else if file_type.is_file() {
                let bytes = std::fs::read(entry.path())?;
                hasher.update(b"f");
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            } else {
                anyhow::bail!("{:?} is a link, which no copy writes", entry.path());
            }
        }
        Ok(())
    }

    if !std::fs::symlink_metadata(dir)?.file_type().is_dir() {
        anyhow::bail!("{dir:?} is not a directory");
    }
    let mut hasher = Sha256::new();
    add_dir(dir, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
thread_local! {
    static COPIES_BEFORE_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// While alive, this thread's deployment copies fail after `copies` files, the
/// way a full disk or a locked file fails one partway.
#[cfg(test)]
pub(crate) struct FailingCopies(());

#[cfg(test)]
pub(crate) fn fail_copies_after(copies: usize) -> FailingCopies {
    COPIES_BEFORE_FAILURE.with(|left| left.set(Some(copies)));
    FailingCopies(())
}

#[cfg(test)]
impl Drop for FailingCopies {
    fn drop(&mut self) {
        COPIES_BEFORE_FAILURE.with(|left| left.set(None));
    }
}

/// The points of a replacement a test can act at, as another program would.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapStep {
    /// The new deployment is complete beside the target; nothing moved yet.
    Staged,
    /// The previous deployment was moved aside; the target path is empty.
    SetAside,
    /// The new deployment is at the target; its caller has not seen it yet.
    Published,
}

#[cfg(test)]
type SwapHookFn = Box<dyn FnMut(SwapStep, &Path)>;

#[cfg(test)]
thread_local! {
    static SWAP_HOOK: std::cell::RefCell<Option<SwapHookFn>> = const { std::cell::RefCell::new(None) };
}

/// While alive, `hook` runs at each [`SwapStep`] of this thread's replacements.
#[cfg(test)]
pub(crate) struct SwapHook(());

#[cfg(test)]
pub(crate) fn on_swap_step(hook: impl FnMut(SwapStep, &Path) + 'static) -> SwapHook {
    SWAP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    SwapHook(())
}

#[cfg(test)]
impl Drop for SwapHook {
    fn drop(&mut self) {
        SWAP_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn swap_step(step: SwapStep, target: &Path) {
    SWAP_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(step, target);
        }
    });
}

#[cfg(test)]
fn simulated_copy_failure() -> std::io::Result<()> {
    COPIES_BEFORE_FAILURE.with(|left| match left.get() {
        Some(0) => Err(std::io::Error::other("simulated copy failure")),
        Some(copies) => {
            left.set(Some(copies - 1));
            Ok(())
        }
        None => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    // ── sync_mode_for_tool ──

    #[test]
    fn sync_mode_defaults_to_symlink() {
        assert!(matches!(
            sync_mode_for_tool("claude-code", None),
            SyncMode::Symlink
        ));
    }

    #[test]
    fn sync_mode_cursor_defaults_to_symlink() {
        assert!(matches!(
            sync_mode_for_tool("cursor", None),
            SyncMode::Symlink
        ));
    }

    #[test]
    fn sync_mode_explicit_copy_overrides_default() {
        assert!(matches!(
            sync_mode_for_tool("claude-code", Some("copy")),
            SyncMode::Copy
        ));
    }

    #[test]
    fn sync_mode_explicit_symlink_overrides_cursor_default() {
        assert!(matches!(
            sync_mode_for_tool("cursor", Some("symlink")),
            SyncMode::Symlink
        ));
    }

    #[test]
    fn sync_mode_unknown_config_falls_back_to_tool_default() {
        assert!(matches!(
            sync_mode_for_tool("cursor", Some("invalid")),
            SyncMode::Symlink
        ));
        assert!(matches!(
            sync_mode_for_tool("claude-code", Some("invalid")),
            SyncMode::Symlink
        ));
    }

    /// #653, adapted: Antigravity follows the setting like every agent, on
    /// every platform; what it never gets is a junction in place of a link.
    #[test]
    fn antigravity_follows_the_setting_but_never_falls_back_to_a_junction() {
        for configured in [None, Some("symlink"), Some("copy")] {
            assert_eq!(
                sync_mode_for_tool("antigravity", configured),
                configured_sync_mode(configured)
            );
        }
        assert_eq!(link_fallback_for_tool("antigravity"), LinkFallback::Copy);
        assert_eq!(link_fallback_for_tool("cursor"), LinkFallback::JunctionThenCopy);
    }

    /// #653, adapted: where only a junction could be made, Antigravity gets a
    /// copy, and every other agent still gets the junction (#126).
    #[cfg(windows)]
    #[test]
    fn without_symlink_privilege_antigravity_gets_a_copy_and_others_a_junction() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        let _no_symlinks = withhold_symlink_privilege();

        let antigravity = tmp.path().join("antigravity");
        let mode = sync_skill_for_tool(
            ANTIGRAVITY,
            &src,
            &antigravity,
            SyncMode::Symlink,
            ReplacePolicy::NoClobber,
        )
        .unwrap();
        assert_eq!(mode, SyncMode::Copy);
        assert_eq!(classify_target(&antigravity, Some(&src)).unwrap(), TargetState::RealDir);
        assert!(antigravity.join("SKILL.md").is_file());

        let cursor = tmp.path().join("cursor");
        let mode =
            sync_skill_for_tool("cursor", &src, &cursor, SyncMode::Symlink, ReplacePolicy::NoClobber)
                .unwrap();
        assert_eq!(mode, SyncMode::Symlink);
        assert_eq!(entry_kind(&cursor).unwrap(), EntryKind::Junction);
    }

    /// A junction from an earlier deployment deploys nothing to Antigravity,
    /// so it is replaced: by a true symbolic link where one can be made, by a
    /// copy where it cannot. Another agent keeps its junction as current.
    #[cfg(windows)]
    #[test]
    fn an_antigravity_junction_is_replaced_and_another_agents_kept() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        let recorded_link = ReplacePolicy::Recorded { mode: "symlink" };

        junction::create(&src, &tgt).unwrap();
        assert_eq!(entry_kind(&tgt).unwrap(), EntryKind::Junction);
        assert!(tool_skips_junction_at(ANTIGRAVITY, &tgt).unwrap());
        assert!(!tool_skips_junction_at("cursor", &tgt).unwrap());
        let mode = sync_skill_for_tool("cursor", &src, &tgt, SyncMode::Symlink, recorded_link).unwrap();
        assert_eq!(mode, SyncMode::Symlink);
        assert_eq!(
            entry_kind(&tgt).unwrap(),
            EntryKind::Junction,
            "another agent's junction is current"
        );

        if true_dir_symlinks_available(tmp.path()) {
            let mode =
                sync_skill_for_tool(ANTIGRAVITY, &src, &tgt, SyncMode::Symlink, recorded_link).unwrap();
            assert_eq!(mode, SyncMode::Symlink);
            assert_eq!(
                entry_kind(&tgt).unwrap(),
                EntryKind::Symlink,
                "a true symbolic link now"
            );
            assert!(!tool_skips_junction_at(ANTIGRAVITY, &tgt).unwrap());
            let mode =
                sync_skill_for_tool(ANTIGRAVITY, &src, &tgt, SyncMode::Symlink, recorded_link).unwrap();
            assert_eq!(mode, SyncMode::Symlink, "a true symbolic link is current");
            remove_target(&tgt).unwrap();
            junction::create(&src, &tgt).unwrap();
        } else {
            eprintln!("skipped the true-symlink half: this machine cannot create one");
        }

        let _no_symlinks = withhold_symlink_privilege();
        let mode = sync_skill_for_tool(ANTIGRAVITY, &src, &tgt, SyncMode::Symlink, recorded_link).unwrap();
        assert_eq!(mode, SyncMode::Copy);
        assert_eq!(classify_target(&tgt, Some(&src)).unwrap(), TargetState::RealDir);
        assert!(src.join("SKILL.md").is_file(), "replacing the junction left the source alone");
    }

    /// Finding 1: the reparse tag is read from the entry itself, so a junction
    /// whose target is gone is still a junction, and a true symbolic link is
    /// never one.
    #[cfg(windows)]
    #[test]
    fn entry_kind_tells_a_dangling_junction_from_a_true_symlink() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        fs::create_dir_all(&src).unwrap();
        let dir = tmp.path().join("dir");
        fs::create_dir_all(&dir).unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, "x").unwrap();

        let dangling = tmp.path().join("dangling");
        junction::create(&src, &dangling).unwrap();
        let symlink = tmp.path().join("symlink");
        let has_symlink = true_dir_symlinks_available(tmp.path())
            && std::os::windows::fs::symlink_dir(&src, &symlink).is_ok();
        fs::remove_dir(&src).unwrap();

        assert!(!dangling.exists(), "the junction resolves to nothing");
        assert_eq!(entry_kind(&dangling).unwrap(), EntryKind::Junction);
        assert!(tool_skips_junction_at(ANTIGRAVITY, &dangling).unwrap());
        assert!(!tool_skips_junction_at("cursor", &dangling).unwrap());
        assert_eq!(entry_kind(&dir).unwrap(), EntryKind::Other);
        assert_eq!(entry_kind(&file).unwrap(), EntryKind::Other);
        assert_eq!(
            entry_kind(&tmp.path().join("absent")).unwrap(),
            EntryKind::Absent
        );
        if has_symlink {
            assert_eq!(entry_kind(&symlink).unwrap(), EntryKind::Symlink);
            assert!(!tool_skips_junction_at(ANTIGRAVITY, &symlink).unwrap());
        } else {
            eprintln!("skipped the true-symlink case: this machine cannot create one");
        }
    }

    /// Finding 1: an entry that cannot be inspected is an error, never a
    /// verdict that it is fine.
    #[test]
    fn entry_kind_reports_an_uninspectable_path_as_an_error() {
        let tmp = tempdir().unwrap();
        assert_eq!(
            entry_kind(&tmp.path().join("absent")).unwrap(),
            EntryKind::Absent
        );
        let unreadable = tmp.path().join("bad\0name");
        assert!(entry_kind(&unreadable).is_err());
        assert!(tool_skips_junction_at(ANTIGRAVITY, &unreadable).is_err());
    }

    /// Finding 2: a replacement that fails partway leaves the deployment that
    /// was there, and nothing half-made beside it.
    #[test]
    fn a_failed_replacement_keeps_the_existing_deployment() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# new").unwrap();
        fs::write(src.join("notes.md"), "new notes").unwrap();
        let agents = tmp.path().join("agents");
        let tgt = agents.join("demo");
        fs::create_dir_all(&tgt).unwrap();
        fs::write(tgt.join("SKILL.md"), "# old").unwrap();

        let failing = fail_copies_after(1);
        let err = sync_skill(
            &src,
            &tgt,
            SyncMode::Copy,
            ReplacePolicy::Recorded { mode: "copy" },
        )
        .unwrap_err();
        drop(failing);

        assert!(
            format!("{err:#}").contains("simulated copy failure"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(tgt.join("SKILL.md")).unwrap(), "# old");
        assert!(!tgt.join("notes.md").exists());
        let names: Vec<_> = fs::read_dir(&agents)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("demo")],
            "no leftovers beside it"
        );

        let mode = sync_skill(
            &src,
            &tgt,
            SyncMode::Copy,
            ReplacePolicy::Recorded { mode: "copy" },
        )
        .unwrap();
        assert_eq!(mode, SyncMode::Copy);
        assert_eq!(fs::read_to_string(tgt.join("SKILL.md")).unwrap(), "# new");
        assert_eq!(
            fs::read_dir(&agents).unwrap().count(),
            1,
            "the old copy was removed"
        );
    }

    /// Finding 2: an Antigravity junction whose replacement copy fails stays
    /// in place: a failed conversion never removes the deployment it meant to
    /// replace.
    #[cfg(windows)]
    #[test]
    fn a_failed_junction_conversion_keeps_the_junction() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        let agents = tmp.path().join("agents");
        fs::create_dir_all(&agents).unwrap();
        let tgt = agents.join("demo");
        junction::create(&src, &tgt).unwrap();
        let _no_symlinks = withhold_symlink_privilege();

        let failing = fail_copies_after(0);
        let result = sync_skill_for_tool(
            ANTIGRAVITY,
            &src,
            &tgt,
            SyncMode::Symlink,
            ReplacePolicy::Recorded { mode: "symlink" },
        );
        drop(failing);

        assert!(result.is_err());
        assert_eq!(entry_kind(&tgt).unwrap(), EntryKind::Junction);
        assert!(
            tgt.join("SKILL.md").is_file(),
            "the junction still resolves"
        );
        assert_eq!(
            fs::read_dir(&agents).unwrap().count(),
            1,
            "no leftovers beside it"
        );
    }

    /// A directory link to `to` at `at`; on Windows a junction, which needs no
    /// privilege.
    fn dir_link(to: &Path, at: &Path) {
        #[cfg(windows)]
        junction::create(to, at).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
    }

    fn sorted_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn source_with_skill(root: &Path) -> PathBuf {
        let src = root.join("source");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# new").unwrap();
        src
    }

    /// Round 2 B1: what another program makes at an empty target while the
    /// deployment is being staged is the user's, and the deployment never
    /// moves over it.
    #[test]
    fn an_entry_made_at_an_empty_target_during_staging_is_never_replaced() {
        let tmp = tempdir().unwrap();
        let src = source_with_skill(tmp.path());
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let agents = tmp.path().join("agents");
        fs::create_dir_all(&agents).unwrap();

        let filed = agents.join("filed");
        let hook = on_swap_step(|step, target| {
            if step == SwapStep::Staged {
                fs::write(target, "mine").unwrap();
            }
        });
        let err = sync_skill(&src, &filed, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap_err();
        drop(hook);
        assert!(err.downcast_ref::<ReplaceRefused>().is_some(), "{err:#}");
        assert_eq!(fs::read_to_string(&filed).unwrap(), "mine");

        let linked = agents.join("linked");
        let their_dir = elsewhere.clone();
        let hook = on_swap_step(move |step, target| {
            if step == SwapStep::Staged {
                dir_link(&their_dir, target);
            }
        });
        let err =
            sync_skill(&src, &linked, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap_err();
        drop(hook);
        assert!(err.downcast_ref::<ReplaceRefused>().is_some(), "{err:#}");
        assert_eq!(
            classify_target(&linked, Some(&elsewhere)).unwrap(),
            TargetState::LinkToSource,
            "their link still points where they made it point"
        );

        assert_eq!(
            sorted_names(&agents),
            ["filed", "linked"],
            "no leftovers beside them"
        );
    }

    /// Round 2 B1: our link to the source, swapped for a link elsewhere while
    /// the copy replacing it was staged, is no longer ours to remove under
    /// NoClobber; it is put back and the write refused.
    #[test]
    fn a_link_to_the_source_turned_foreign_before_the_swap_is_kept() {
        let tmp = tempdir().unwrap();
        let src = source_with_skill(tmp.path());
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("SKILL.md"), "# theirs").unwrap();
        let agents = tmp.path().join("agents");
        fs::create_dir_all(&agents).unwrap();
        let tgt = agents.join("demo");
        dir_link(&src, &tgt);
        assert_eq!(
            classify_target(&tgt, Some(&src)).unwrap(),
            TargetState::LinkToSource
        );

        let their_dir = elsewhere.clone();
        let hook = on_swap_step(move |step, target| {
            if step == SwapStep::Staged {
                remove_target(target).unwrap();
                dir_link(&their_dir, target);
            }
        });
        let err = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap_err();
        drop(hook);

        assert!(err.downcast_ref::<ReplaceRefused>().is_some(), "{err:#}");
        assert_eq!(
            classify_target(&tgt, Some(&src)).unwrap(),
            TargetState::ForeignLink
        );
        assert_eq!(
            fs::read_to_string(tgt.join("SKILL.md")).unwrap(),
            "# theirs"
        );
        assert_eq!(
            sorted_names(&agents),
            ["demo"],
            "put back, nothing left beside it"
        );
    }

    /// Round 2 B1: when the target is taken while the previous deployment is
    /// set aside, putting it back never replaces the newcomer: both are kept,
    /// and the error says where.
    #[test]
    fn a_target_taken_while_set_aside_keeps_both_entries() {
        let tmp = tempdir().unwrap();
        let src = source_with_skill(tmp.path());
        let agents = tmp.path().join("agents");
        fs::create_dir_all(&agents).unwrap();
        let tgt = agents.join("demo");
        fs::write(&tgt, "the file the user agreed to replace").unwrap();

        let hook = on_swap_step(|step, target| {
            if step == SwapStep::SetAside {
                fs::write(target, "made meanwhile").unwrap();
            }
        });
        let err = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::UserConfirmed).unwrap_err();
        drop(hook);

        assert!(
            format!("{err:#}").contains("previous deployment is kept at"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&tgt).unwrap(), "made meanwhile");
        let names = sorted_names(&agents);
        assert_eq!(names.len(), 2, "{names:?}");
        let backup = names
            .iter()
            .find(|name| name.starts_with(".demo.backup-"))
            .unwrap_or_else(|| panic!("the previous deployment is kept: {names:?}"));
        assert_eq!(
            fs::read_to_string(agents.join(backup)).unwrap(),
            "the file the user agreed to replace"
        );
    }

    #[test]
    fn link_fallback_for_tools_copies_when_any_participant_skips_junctions() {
        assert_eq!(link_fallback_for_tools([]), LinkFallback::JunctionThenCopy);
        assert_eq!(
            link_fallback_for_tools(["cursor", "claude_code"]),
            LinkFallback::JunctionThenCopy
        );
        assert_eq!(
            link_fallback_for_tools(["cursor", ANTIGRAVITY]),
            LinkFallback::Copy
        );
        assert_eq!(
            link_fallback_for_tools([ANTIGRAVITY, "cursor"]),
            LinkFallback::Copy
        );
    }

    #[test]
    fn sync_mode_as_str() {
        assert_eq!(SyncMode::Symlink.as_str(), "symlink");
        assert_eq!(SyncMode::Copy.as_str(), "copy");
    }

    #[test]
    fn target_dir_name_uses_central_directory_name() {
        let central_path = Path::new("/central/skill123-2");

        assert_eq!(target_dir_name(central_path, "skill123"), "skill123-2");
    }

    #[test]
    fn target_dir_name_falls_back_to_skill_name() {
        assert_eq!(target_dir_name(Path::new(""), "skill123"), "skill123");
    }

    // ── sync_skill (filesystem) ──

    #[test]
    fn sync_skill_copy_creates_directory_with_files() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();

        let mode = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Copy));
        assert!(tgt.join("SKILL.md").exists());
        assert_eq!(fs::read_to_string(tgt.join("SKILL.md")).unwrap(), "# hello");
    }

    #[cfg(unix)]
    #[test]
    fn sync_skill_symlink_creates_symlink() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();

        let mode = sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Symlink));
        assert!(tgt.is_symlink());
    }

    #[cfg(windows)]
    #[test]
    fn sync_skill_symlink_creates_symlink_on_windows() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();

        let mode = sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Symlink));
        assert!(tgt.is_symlink());
    }

    #[cfg(windows)]
    #[test]
    fn junction_target_is_recognized_and_removable() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        junction::create(&src, &tgt).unwrap();

        // A junction must satisfy the symlink-mode freshness check so
        // later syncs skip instead of re-creating it on every startup.
        assert!(is_target_current(&src, &tgt, SyncMode::Symlink, None, None));
        assert!(tgt.join("SKILL.md").exists());

        // And sync_skill must treat it as already current.
        let mode = sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Symlink));

        remove_target(&tgt).unwrap();
        assert!(fs::symlink_metadata(&tgt).is_err());
        assert!(src.join("SKILL.md").exists());
    }

    #[cfg(windows)]
    #[test]
    fn remove_target_removes_dangling_junction() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        junction::create(&src, &tgt).unwrap();

        // Delete the junction's target so the link dangles.
        fs::remove_dir_all(&src).unwrap();

        remove_target(&tgt).unwrap();
        assert!(fs::symlink_metadata(&tgt).is_err());
    }

    /// The whole authorization contract in one place. Written out exhaustively
    /// so that widening any cell has to be a deliberate edit to this table
    /// rather than a side effect of touching `permits`.
    #[test]
    fn replace_policy_decision_table() {
        use TargetState::*;
        let copy = ReplacePolicy::Recorded { mode: "copy" };
        let link = ReplacePolicy::Recorded { mode: "symlink" };

        for state in [Absent, LinkToSource] {
            // Nothing of the user's exists at the target either way.
            assert!(ReplacePolicy::NoClobber.permits(state), "{state:?}");
            assert!(copy.permits(state), "{state:?}");
            assert!(link.permits(state), "{state:?}");
            assert!(ReplacePolicy::UserConfirmed.permits(state), "{state:?}");
        }

        // A foreign or dangling link is user configuration; only a symlink
        // record (ours, possibly dangling after a library move) or explicit
        // intent may replace it.
        assert!(!ReplacePolicy::NoClobber.permits(ForeignLink));
        assert!(!copy.permits(ForeignLink));
        assert!(link.permits(ForeignLink));
        assert!(ReplacePolicy::UserConfirmed.permits(ForeignLink));

        // A real directory is only ever ours under a copy record.
        assert!(!ReplacePolicy::NoClobber.permits(RealDir));
        assert!(copy.permits(RealDir));
        assert!(!link.permits(RealDir));
        assert!(ReplacePolicy::UserConfirmed.permits(RealDir));

        // We never deploy a bare file, so no record can vouch for one.
        assert!(!ReplacePolicy::NoClobber.permits(RealFile));
        assert!(!copy.permits(RealFile));
        assert!(!link.permits(RealFile));
        assert!(ReplacePolicy::UserConfirmed.permits(RealFile));
    }

    /// Without a source there is nothing a link can be "ours by pointing at",
    /// and `LinkToSource` is permitted by every policy — so an empty path here
    /// (which canonicalizes to the process CWD) would hand over a user's link.
    #[cfg(unix)]
    #[test]
    fn classify_target_without_source_never_reports_link_to_source() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(
            classify_target(&link, None).unwrap(),
            TargetState::ForeignLink
        );
    }

    /// The old contract was "replace whatever is at the target". That is the
    /// data loss in #363: an unmanaged directory is not ours to delete, and no
    /// record vouches for this one.
    #[test]
    fn sync_skill_refuses_unmanaged_existing_directory() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("new.md"), "new").unwrap();

        fs::create_dir_all(&tgt).unwrap();
        fs::write(tgt.join("unmanaged.txt"), "DO_NOT_OVERWRITE").unwrap();

        let err = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        // Byte-for-byte preservation is the whole point.
        assert_eq!(
            fs::read_to_string(tgt.join("unmanaged.txt")).unwrap(),
            "DO_NOT_OVERWRITE"
        );
        assert!(!tgt.join("new.md").exists());
    }

    /// A copy-mode row is what makes replacing a real directory legitimate:
    /// this is how an ordinary copy-mode re-sync updates its own target.
    #[test]
    fn sync_skill_replaces_recorded_copy_directory() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("new.md"), "new").unwrap();

        fs::create_dir_all(&tgt).unwrap();
        fs::write(tgt.join("old.md"), "old").unwrap();

        sync_skill(
            &src,
            &tgt,
            SyncMode::Copy,
            ReplacePolicy::Recorded { mode: "copy" },
        )
        .unwrap();
        assert!(tgt.join("new.md").exists());
        assert!(!tgt.join("old.md").exists());
    }

    /// A row saying "symlink" is evidence about a link, not about the real
    /// directory that replaced it. Trusting the row alone would delete content
    /// the user put there after our link went away.
    #[test]
    fn sync_skill_refuses_directory_that_replaced_a_recorded_symlink() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();

        fs::create_dir_all(&tgt).unwrap();
        fs::write(tgt.join("mine.txt"), "user content").unwrap();

        let err = sync_skill(
            &src,
            &tgt,
            SyncMode::Symlink,
            ReplacePolicy::Recorded { mode: "symlink" },
        )
        .unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(
            fs::read_to_string(tgt.join("mine.txt")).unwrap(),
            "user content"
        );
    }

    /// The main "does this break existing users" question. A rebuilt database
    /// has no `skill_targets` rows (the metadata snapshot does not carry them),
    /// so every already-deployed skill re-syncs with NoClobber. Symlink mode —
    /// the default — must stay fine, because the link already points at the
    /// source and nothing has to be destroyed.
    #[cfg(unix)]
    #[test]
    fn sync_skill_noclobber_accepts_our_own_existing_link_without_a_record() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&src, &tgt).unwrap();

        assert_eq!(
            classify_target(&tgt, Some(&src)).unwrap(),
            TargetState::LinkToSource
        );
        let mode = sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Symlink));
        assert_eq!(fs::read_link(&tgt).unwrap(), src);
    }

    /// Adoption and `--force` are the escape hatch, and they must actually work
    /// or the refusal above would be a dead end.
    #[test]
    fn sync_skill_user_confirmed_replaces_unmanaged_directory() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("new.md"), "new").unwrap();

        fs::create_dir_all(&tgt).unwrap();
        fs::write(tgt.join("old.md"), "old").unwrap();

        sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::UserConfirmed).unwrap();
        assert!(tgt.join("new.md").exists());
        assert!(!tgt.join("old.md").exists());
    }

    #[test]
    fn sync_skill_refuses_unmanaged_existing_file() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        fs::write(&tgt, "user file").unwrap();

        // Not even a matching record can vouch for a bare file.
        for policy in [
            ReplacePolicy::NoClobber,
            ReplacePolicy::Recorded { mode: "copy" },
            ReplacePolicy::Recorded { mode: "symlink" },
        ] {
            let err = sync_skill(&src, &tgt, SyncMode::Copy, policy).unwrap_err();
            assert!(err.to_string().contains("Refusing to replace"), "{err}");
        }
        assert_eq!(fs::read_to_string(&tgt).unwrap(), "user file");
    }

    #[cfg(unix)]
    #[test]
    fn sync_skill_refuses_foreign_symlink_and_keeps_its_pointee() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let elsewhere = tmp.path().join("elsewhere");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("mine.md"), "user content").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &tgt).unwrap();

        let err =
            sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read_link(&tgt).unwrap(), elsewhere);
        assert!(elsewhere.join("mine.md").exists());
    }

    /// A link with nothing behind it is still the user's configuration, so
    /// NoClobber leaves it alone — but our own record may replace it, which is
    /// what happens after the library moves and our links dangle.
    #[cfg(unix)]
    #[test]
    fn sync_skill_dangling_link_refused_unmanaged_replaced_when_recorded() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let gone = tmp.path().join("gone");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&gone, &tgt).unwrap();

        let err =
            sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");

        sync_skill(
            &src,
            &tgt,
            SyncMode::Symlink,
            ReplacePolicy::Recorded { mode: "symlink" },
        )
        .unwrap();
        assert_eq!(fs::read_link(&tgt).unwrap(), src);
    }

    /// Switching an already-deployed skill from symlink to copy used to fail:
    /// `ensure_dst_not_inside_src` canonicalized our own link back to the
    /// source and called it infinite recursion.
    #[cfg(unix)]
    #[test]
    fn sync_skill_switches_own_link_to_copy_mode() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&src, &tgt).unwrap();

        let mode = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap();
        assert!(matches!(mode, SyncMode::Copy));
        assert!(!tgt.is_symlink());
        assert_eq!(fs::read_to_string(tgt.join("SKILL.md")).unwrap(), "# hello");
        // The source must survive having its own link removed.
        assert!(src.join("SKILL.md").exists());
    }

    /// The classify-then-remove sequence must not degrade into "delete whatever
    /// is there now" if the object changes type in between.
    #[test]
    fn remove_classified_target_will_not_delete_a_directory_it_classified_as_a_link() {
        let tmp = tempdir().unwrap();
        let swapped = tmp.path().join("swapped");
        fs::create_dir_all(&swapped).unwrap();
        fs::write(swapped.join("precious.txt"), "data").unwrap();

        // Classified as a link earlier; a real directory is there now.
        let err = remove_classified_target(&swapped, TargetState::ForeignLink).unwrap_err();
        assert!(swapped.join("precious.txt").exists(), "{err}");
    }

    #[test]
    fn remove_recorded_target_preserves_content_that_replaced_a_link() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("target");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("mine.txt"), "user content").unwrap();

        // Row says we deployed a symlink; a real directory is there now.
        assert!(!remove_recorded_target(&path, "symlink").unwrap());
        assert_eq!(
            fs::read_to_string(path.join("mine.txt")).unwrap(),
            "user content"
        );

        // A copy row does authorize removing its own directory.
        assert!(remove_recorded_target(&path, "copy").unwrap());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn sync_skill_symlink_skips_existing_correct_link() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&src, &tgt).unwrap();

        let before = fs::symlink_metadata(&tgt).unwrap().modified().unwrap();
        let mode = sync_skill(&src, &tgt, SyncMode::Symlink, ReplacePolicy::NoClobber).unwrap();

        assert!(matches!(mode, SyncMode::Symlink));
        assert_eq!(fs::read_link(&tgt).unwrap(), src);
        assert_eq!(
            fs::symlink_metadata(&tgt).unwrap().modified().unwrap(),
            before
        );
    }

    // ── copy_dir_recursive ──

    #[test]
    fn copy_dir_recursive_skips_dot_git() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".git/config"), "git config").unwrap();
        fs::create_dir_all(src.join("subdir")).unwrap();
        fs::write(src.join("subdir/file.md"), "content").unwrap();
        fs::write(src.join("root.md"), "root").unwrap();

        let dst = tmp.path().join("dst");
        copy_dir_recursive(&src, &dst).unwrap();

        assert!(!dst.join(".git").exists());
        assert!(dst.join("subdir/file.md").exists());
        assert!(dst.join("root.md").exists());
    }

    /// Round 2 B3: only what a copy writes is an exact copy. A file the
    /// content hash skips (`.DS_Store`, `.gitignore`) is still the user's, so
    /// the hash agreeing is not enough to replace the directory.
    #[test]
    fn is_exact_copy_counts_every_file_the_hash_skips() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".git/config"), "git config").unwrap();
        fs::create_dir_all(src.join("subdir")).unwrap();
        fs::write(src.join("subdir/file.md"), "content").unwrap();
        fs::write(src.join("SKILL.md"), "# skill").unwrap();
        let copy = |name: &str| {
            let dst = tmp.path().join(name);
            copy_dir_recursive(&src, &dst).unwrap();
            dst
        };

        let exact = copy("exact");
        assert!(is_exact_copy(&src, &exact).unwrap());

        for extra in [".DS_Store", ".gitignore", "subdir/.DS_Store"] {
            let dst = copy(&format!("extra-{}", extra.replace('/', "-")));
            fs::write(dst.join(extra), "the user's").unwrap();
            assert_eq!(
                crate::core::content_hash::hash_directory(&dst).unwrap(),
                crate::core::content_hash::hash_directory(&src).unwrap(),
                "{extra}: the hash skips it"
            );
            assert!(!is_exact_copy(&src, &dst).unwrap(), "{extra}");
        }

        let edited = copy("edited");
        fs::write(edited.join("subdir/file.md"), "contenT").unwrap();
        assert!(!is_exact_copy(&src, &edited).unwrap());

        let missing = copy("missing");
        fs::remove_file(missing.join("SKILL.md")).unwrap();
        assert!(!is_exact_copy(&src, &missing).unwrap());

        let with_git = copy("with-git");
        fs::create_dir_all(with_git.join(".git")).unwrap();
        assert!(!is_exact_copy(&src, &with_git).unwrap());

        let link = tmp.path().join("link");
        dir_link(&exact, &link);
        assert!(!is_exact_copy(&src, &link).unwrap(), "a link is not a copy");
    }

    /// Round 3 B3: the digest a deployment journals of what it wrote matches
    /// that tree alone, every file the hash skips included.
    #[test]
    fn tree_digest_changes_with_every_name_and_byte() {
        let tmp = tempdir().unwrap();
        let tree = |name: &str| {
            let dir = tmp.path().join(name);
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("SKILL.md"), "# skill").unwrap();
            fs::write(dir.join("sub/notes.md"), "notes").unwrap();
            dir
        };
        let written = tree("written");
        let digest = tree_digest(&written).unwrap();
        assert_eq!(tree_digest(&tree("same")).unwrap(), digest);
        assert_eq!(tree_digest(&written).unwrap(), digest, "stable");

        let edited = tree("edited");
        fs::write(edited.join("sub/notes.md"), "noteS").unwrap();
        assert_ne!(tree_digest(&edited).unwrap(), digest);

        let extra = tree("extra");
        fs::write(extra.join(".DS_Store"), "theirs").unwrap();
        assert_ne!(
            tree_digest(&extra).unwrap(),
            digest,
            "a file the hash skips"
        );

        let moved = tree("moved");
        fs::rename(moved.join("sub/notes.md"), moved.join("notes.md")).unwrap();
        assert_ne!(tree_digest(&moved).unwrap(), digest, "same bytes elsewhere");

        let empty_dir = tree("empty-dir");
        fs::create_dir(empty_dir.join("empty")).unwrap();
        assert_ne!(tree_digest(&empty_dir).unwrap(), digest);

        let linked = tmp.path().join("linked");
        dir_link(&written, &linked);
        assert!(tree_digest(&linked).is_err(), "a link is no copy");
        let inner_link = tree("inner-link");
        dir_link(&written, &inner_link.join("link"));
        assert!(tree_digest(&inner_link).is_err());
    }

    // ── ensure_dst_not_inside_src ──

    #[test]
    fn ensure_dst_not_inside_src_rejects_subdirectory() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("skills");
        fs::create_dir_all(&src).unwrap();
        let dst = src.join("skills");

        let err = ensure_dst_not_inside_src(&src, &dst).unwrap_err();
        assert!(err.to_string().contains("infinite recursion"), "{err}");
    }

    #[test]
    fn ensure_dst_not_inside_src_rejects_same_path() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("skills");
        fs::create_dir_all(&src).unwrap();

        // Still rejected, now by the explicit same-path guard that runs before
        // the containment checks (it is what catches src == dst when both are
        // the same symlink, where lexical/canonical forms differ).
        let err = ensure_dst_not_inside_src(&src, &src).unwrap_err();
        assert!(err.to_string().contains("same path"), "{err}");
    }

    /// The symlink case the lexical-dst change opened up: unlinking `dst` would
    /// destroy `src`, and the copy would then "succeed" from the empty
    /// directory it created in its place.
    #[cfg(unix)]
    #[test]
    fn sync_skill_refuses_when_source_and_target_are_the_same_link() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("SKILL.md"), "# hello").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let err = sync_skill(&link, &link, SyncMode::Copy, ReplacePolicy::UserConfirmed)
            .unwrap_err();
        assert!(err.to_string().contains("same path"), "{err}");
        // The link and everything behind it must survive.
        assert!(link.is_symlink());
        assert!(real.join("SKILL.md").exists());

        // Two spellings of that same link must also be caught. `..` is used
        // rather than `.` because Rust's path comparison already normalizes a
        // non-leading `.` away, so `tmp/./link == tmp/link` would exit through
        // the plain `src == dst` guard and never reach the lexical comparison.
        let aliased = tmp.path().join("real").join("..").join("link");
        assert_ne!(aliased, link, "alias must not be trivially equal");
        let err = sync_skill(&aliased, &link, SyncMode::Copy, ReplacePolicy::UserConfirmed)
            .unwrap_err();
        assert!(err.to_string().contains("same path"), "{err}");
        assert!(link.is_symlink());
        assert!(real.join("SKILL.md").exists());
    }

    #[test]
    fn ensure_dst_not_inside_src_allows_disjoint_paths() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("skills");
        let dst = tmp.path().join("other").join("skills");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(dst.parent().unwrap()).unwrap();

        ensure_dst_not_inside_src(&src, &dst).unwrap();
    }

    #[test]
    fn ensure_dst_not_inside_src_allows_sibling_dst() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("skills");
        let dst = tmp.path().join("skills-disabled");
        fs::create_dir_all(&src).unwrap();

        ensure_dst_not_inside_src(&src, &dst).unwrap();
    }

    #[test]
    fn ensure_dst_not_inside_src_rejects_missing_source() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("does-not-exist");
        let dst = tmp.path().join("target");
        fs::create_dir_all(&dst).unwrap();

        let err = ensure_dst_not_inside_src(&src, &dst).unwrap_err();
        assert!(err.to_string().contains("not accessible"), "{err}");
    }

    #[test]
    fn ensure_dst_not_inside_src_rejects_source_inside_destination() {
        let tmp = tempdir().unwrap();
        let dst = tmp.path().join("skills");
        let src = dst.join("nested");
        fs::create_dir_all(&src).unwrap();

        let err = ensure_dst_not_inside_src(&src, &dst).unwrap_err();
        assert!(err.to_string().contains("deleting the source"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dst_not_inside_src_rejects_dangling_symlink_source() {
        // A dangling symlink source used to slip past the guard (canonicalize
        // failure returned Ok) and let the caller delete the destination
        // before the copy inevitably failed (#199 hardening).
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("dangling");
        std::os::unix::fs::symlink(tmp.path().join("gone"), &src).unwrap();
        let dst = tmp.path().join("target");
        fs::create_dir_all(&dst).unwrap();

        let err = ensure_dst_not_inside_src(&src, &dst).unwrap_err();
        assert!(err.to_string().contains("not accessible"), "{err}");
    }

    #[test]
    fn sync_skill_refuses_target_inside_source() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("skills");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("SKILL.md"), "# hello").unwrap();
        let tgt = src.join("skills");

        let err = sync_skill(&src, &tgt, SyncMode::Copy, ReplacePolicy::NoClobber).unwrap_err();
        assert!(err.to_string().contains("infinite recursion"), "{err}");
        // Source must be untouched after the rejection.
        assert!(src.join("SKILL.md").exists());
    }

    // ── remove_target ──

    #[test]
    fn remove_target_removes_directory() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("to_remove");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file.txt"), "data").unwrap();

        remove_target(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn remove_target_removes_file() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("file.txt");
        fs::write(&file, "data").unwrap();

        remove_target(&file).unwrap();
        assert!(!file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_target_removes_symlink() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        remove_target(&link).unwrap();
        assert!(!link.exists());
        assert!(real.exists()); // original untouched
    }

    #[cfg(windows)]
    #[test]
    fn remove_target_removes_directory_symlink() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("SKILL.md"), "# hello").unwrap();
        let link = tmp.path().join("link");
        std::os::windows::fs::symlink_dir(&real, &link).unwrap();

        remove_target(&link).unwrap();
        assert!(!link.exists());
        assert!(real.exists());
        assert!(real.join("SKILL.md").exists());
    }

    #[test]
    fn remove_target_nonexistent_is_ok() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("does_not_exist");
        assert!(remove_target(&path).is_ok());
    }

    // ── is_target_current copy-mode freshness (issue #153) ──

    #[test]
    fn is_target_current_copy_skips_when_hashes_match_and_target_exists() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&tgt).unwrap();
        assert!(is_target_current(
            &src,
            &tgt,
            SyncMode::Copy,
            Some("hash-abc"),
            Some("hash-abc"),
        ));
    }

    #[test]
    fn is_target_current_copy_resyncs_when_target_missing_even_if_hashes_match() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target-that-was-deleted");
        // User deleted the synced directory manually; we must re-copy.
        assert!(!is_target_current(
            &src,
            &tgt,
            SyncMode::Copy,
            Some("hash-abc"),
            Some("hash-abc"),
        ));
    }

    #[test]
    fn is_target_current_copy_resyncs_when_hashes_differ() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&tgt).unwrap();
        assert!(!is_target_current(
            &src,
            &tgt,
            SyncMode::Copy,
            Some("hash-old"),
            Some("hash-new"),
        ));
    }

    #[test]
    fn is_target_current_copy_resyncs_when_either_hash_missing() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        let tgt = tmp.path().join("target");
        fs::create_dir_all(&tgt).unwrap();
        // No previously recorded hash → must resync (e.g. row predates v6).
        assert!(!is_target_current(
            &src,
            &tgt,
            SyncMode::Copy,
            None,
            Some("hash-abc"),
        ));
        // Source has no current hash → must resync (defensive).
        assert!(!is_target_current(
            &src,
            &tgt,
            SyncMode::Copy,
            Some("hash-abc"),
            None,
        ));
        // Both missing → must resync.
        assert!(!is_target_current(&src, &tgt, SyncMode::Copy, None, None));
    }
}
