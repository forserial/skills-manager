use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::audit_log::{AuditDraft, AuditEntry};
use super::crypto;

static GET_ALL_SKILLS_CALL_COUNTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Reset and inspect the process-local `SkillStore::get_all_skills` call counter
/// for single-snapshot CLI regression tests (`AGY-W10-W2-7`).
pub fn reset_get_all_skills_call_count() {
    GET_ALL_SKILLS_CALL_COUNTER.store(0, std::sync::atomic::Ordering::SeqCst);
}

pub fn get_all_skills_call_count() -> usize {
    GET_ALL_SKILLS_CALL_COUNTER.load(std::sync::atomic::Ordering::SeqCst)
}

/// Create an OS temporary directory with owner-only (`0o700`) permissions on
/// Unix before any files are written inside (`R2-14` security fix).
pub(crate) fn create_private_tempdir(prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder
        .tempdir()
        .with_context(|| format!("failed to create private temporary directory ({prefix})"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .with_context(|| {
                format!(
                    "failed to enforce 0700 permissions on temporary directory {}",
                    dir.path().display()
                )
            })?;
    }
    Ok(dir)
}

#[cfg(test)]
type AfterRoMainCopyHook = Box<dyn FnMut(&Path) -> Result<()>>;

#[cfg(test)]
thread_local! {
    static AFTER_RO_MAIN_COPY_HOOK: std::cell::RefCell<Option<AfterRoMainCopyHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct AfterRoMainCopyGuard(());

#[cfg(test)]
impl Drop for AfterRoMainCopyGuard {
    fn drop(&mut self) {
        AFTER_RO_MAIN_COPY_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
pub(crate) fn on_after_ro_main_copy(
    hook: impl FnMut(&Path) -> Result<()> + 'static,
) -> AfterRoMainCopyGuard {
    AFTER_RO_MAIN_COPY_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    AfterRoMainCopyGuard(())
}

#[cfg(test)]
fn invoke_after_ro_main_copy_hook(db_path: &Path) -> Result<()> {
    AFTER_RO_MAIN_COPY_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(db_path)
        } else {
            Ok(())
        }
    })
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn read_file_slice(path: &Path, offset: u64, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    match file.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DbSnapshotFingerprint {
    db_len: u64,
    db_modified: Option<std::time::SystemTime>,
    /// SQLite database header bytes 24..28 (file change counter) + 92..96 (version-valid-for).
    db_header_counters: Option<[u8; 8]>,
    wal_exists: bool,
    wal_len: u64,
    wal_modified: Option<std::time::SystemTime>,
    /// First 32 bytes of `-wal` (magic, format, page size, checkpoint seq, salt-1, salt-2, checksums).
    wal_header: Option<[u8; 32]>,
    shm_exists: bool,
}

fn read_db_snapshot_fingerprint(
    db_path: &Path,
    wal_path: &Path,
    shm_path: &Path,
) -> Result<DbSnapshotFingerprint> {
    let db_meta = std::fs::metadata(db_path)
        .with_context(|| format!("failed to stat {}", db_path.display()))?;
    let mut change_counter = [0u8; 4];
    let mut version_valid_for = [0u8; 4];
    let db_header_counters = if read_file_slice(db_path, 24, &mut change_counter)?
        && read_file_slice(db_path, 92, &mut version_valid_for)?
    {
        let mut combined = [0u8; 8];
        combined[..4].copy_from_slice(&change_counter);
        combined[4..].copy_from_slice(&version_valid_for);
        Some(combined)
    } else {
        None
    };

    let (wal_exists, wal_len, wal_modified, wal_header) = match std::fs::metadata(wal_path) {
        Ok(meta) => {
            let mut hdr = [0u8; 32];
            let wal_header = read_file_slice(wal_path, 0, &mut hdr)?.then_some(hdr);
            (true, meta.len(), meta.modified().ok(), wal_header)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, 0, None, None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to stat {}", wal_path.display()))
        }
    };

    Ok(DbSnapshotFingerprint {
        db_len: db_meta.len(),
        db_modified: db_meta.modified().ok(),
        db_header_counters,
        wal_exists,
        wal_len,
        wal_modified,
        wal_header,
        shm_exists: shm_path.exists(),
    })
}

/// Ensure a private snapshot copy inside our disposable temp directory is
/// owner-writable even when the source database or WAL had its OS read-only
/// attribute/mode set (`R2-02`), without ever touching the source file.
fn make_private_snapshot_writable(path: &Path) -> std::io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(perms.mode() | 0o600);
    }
    #[cfg(not(unix))]
    {
        perms.set_readonly(false);
    }
    std::fs::set_permissions(path, perms)
}

fn clear_snapshot_files(snapshot_db: &Path) {
    for path in [
        snapshot_db.to_path_buf(),
        sidecar_path(snapshot_db, "-wal"),
        sidecar_path(snapshot_db, "-shm"),
    ] {
        let _ = make_private_snapshot_writable(&path);
        let _ = std::fs::remove_file(&path);
    }
}

/// Capture an ACID-consistent standalone SQLite copy of an active database into
/// `snapshot_db` via `VACUUM INTO` using a strictly read-only source handle.
///
/// Only called when `-shm` already exists so opening `db_path` never creates a
/// new sidecar in the live library (`R2-14`).
fn snapshot_active_db_vacuum_into(db_path: &Path, snapshot_db: &Path) -> Result<()> {
    clear_snapshot_files(snapshot_db);
    let dst = snapshot_db
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 snapshot path: {}", snapshot_db.display()))?;
    let src_conn =
        Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src_conn.busy_timeout(std::time::Duration::from_secs(5))?;
    src_conn
        .execute("VACUUM INTO ?1", params![dst])
        .with_context(|| {
            format!(
                "failed to create consistent read-only snapshot of {}",
                db_path.display()
            )
        })?;
    Ok(())
}

/// Settings keys whose values are encrypted at rest with AES-256-GCM.
const SENSITIVE_KEYS: &[&str] = &["proxy_url", "git_backup_remote_url"];

pub struct SkillStore {
    /// Visible to `core` so fork-owned tables (`fork_schema`) can keep their
    /// store methods in their own file.
    ///
    /// Declared BEFORE `_ro_snapshot_dir` so SQLite closes its file handles
    /// before any temporary read-only snapshot directory is removed on drop.
    pub(super) conn: Mutex<Connection>,
    secret_key: [u8; 32],
    /// The directory holding the database, where the library keeps its other
    /// state files.
    state_dir: PathBuf,
    /// This store's claim on the audit rows its update attempts keep as
    /// intents when they decide them (sm-2eo.2).
    pub(super) audit_owner: super::audit_log::AuditOwner,
    /// Temporary directory owning the private copy opened by `open_read_only`
    /// so WAL recovery never creates `-shm` sidecars in the live library (`R2-14`).
    _ro_snapshot_dir: Option<tempfile::TempDir>,
    /// Monotonic process-local store identifier so read-only snapshot caches
    /// never alias across recreated `SkillStore` instances.
    instance_id: u64,
}

fn next_skill_store_instance_id() -> u64 {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub source_type: String,
    pub source_ref: Option<String>,
    pub source_ref_resolved: Option<String>,
    pub source_subpath: Option<String>,
    pub source_branch: Option<String>,
    pub source_revision: Option<String>,
    pub remote_revision: Option<String>,
    pub central_path: String,
    pub content_hash: Option<String>,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub status: String,
    pub update_status: String,
    pub last_checked_at: Option<i64>,
    pub last_check_error: Option<String>,
}

/// A skill's row as a check read it: the source it reads, the revision and
/// content installed, and what the last check recorded. What the check found
/// is recorded only while the row is still so: a repoint, an update or a
/// newer check meanwhile makes it read again (sm-2eo.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillReadStamp {
    source_ref: Option<String>,
    source_ref_resolved: Option<String>,
    source_branch: Option<String>,
    source_subpath: Option<String>,
    source_revision: Option<String>,
    content_hash: Option<String>,
    remote_revision: Option<String>,
    update_status: String,
    last_checked_at: Option<i64>,
}

impl SkillReadStamp {
    pub fn of(skill: &SkillRecord) -> Self {
        Self {
            source_ref: skill.source_ref.clone(),
            source_ref_resolved: skill.source_ref_resolved.clone(),
            source_branch: skill.source_branch.clone(),
            source_subpath: skill.source_subpath.clone(),
            source_revision: skill.source_revision.clone(),
            content_hash: skill.content_hash.clone(),
            remote_revision: skill.remote_revision.clone(),
            update_status: skill.update_status.clone(),
            last_checked_at: skill.last_checked_at,
        }
    }
}

/// The source a check read, where the row still names it otherwise.
pub struct CheckedSource {
    pub clone_url: String,
    pub subpath: Option<String>,
    pub branch: Option<String>,
}

/// What one check of a skill found, recorded in one write.
pub struct CheckRecord {
    pub source: Option<CheckedSource>,
    /// A newer head recorded as the skill's source: its folder is the same
    /// there.
    pub source_revision: Option<String>,
    pub remote_revision: Option<String>,
    pub update_status: String,
    pub last_check_error: Option<String>,
}

/// How [`SkillStore::record_check_if_unchanged`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckWriteOutcome {
    Applied,
    /// The row changed since the check read it: nothing was written.
    StampMismatch,
    SkillMissing,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillTargetRecord {
    pub id: String,
    pub skill_id: String,
    pub tool: String,
    pub target_path: String,
    pub mode: String,
    pub status: String,
    pub synced_at: Option<i64>,
    pub last_error: Option<String>,
    /// SHA-256 of the central skill source at the time of the last
    /// successful sync. Compared against the current `skills.content_hash`
    /// to skip redundant Copy-mode resyncs (issue #153). `None` for rows
    /// written before this column existed, or when the source had no hash.
    pub source_hash: Option<String>,
}

/// One row of the pending-conflict projection (merge-engine design §4).
#[derive(Debug, Clone, Serialize)]
pub struct PendingConflictRow {
    pub skill_id: String,
    pub theirs_commit: String,
    pub theirs_path: Option<String>,
    pub detected_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredSkillRecord {
    pub id: String,
    pub tool: String,
    pub found_path: String,
    pub name_guess: Option<String>,
    pub fingerprint: Option<String>,
    pub found_at: i64,
    pub imported_skill_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub path: String,
    pub workspace_type: String,
    pub linked_agent_key: Option<String>,
    pub linked_agent_name: Option<String>,
    pub disabled_path: Option<String>,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioSkillToolToggleRecord {
    pub scenario_id: String,
    pub skill_id: String,
    pub tool: String,
    pub enabled: bool,
    pub updated_at: i64,
}

impl SkillStore {
    pub fn new(db_path: &PathBuf) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        // busy_timeout makes concurrent CLI + GUI writers wait briefly instead
        // of failing immediately with SQLITE_BUSY. 5s is generous for any
        // realistic write contention here.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;

        super::migrations::run_migrations(&conn)?;
        super::fork_schema::ensure_fork_schema(&conn)?;
        super::backup_health::sanitize_legacy_setting(&conn)?;

        // Derive key file path from the database directory.
        let key_path = db_path
            .parent()
            .map(|p| p.join(".secret.key"))
            .unwrap_or_else(|| PathBuf::from(".secret.key"));
        let secret_key = crypto::load_or_create_key(&key_path)?;

        let store = Self {
            conn: Mutex::new(conn),
            secret_key,
            state_dir: db_path.parent().map(Path::to_path_buf).unwrap_or_default(),
            audit_owner: Default::default(),
            _ro_snapshot_dir: None,
            instance_id: next_skill_store_instance_id(),
        };
        // Audit rows journaled or kept as intents but not written, as when
        // the app stopped after an update decided (sm-2eo.2).
        if let Err(err) = super::audit_log::recover(&store) {
            log::warn!("cannot write the waiting audit rows yet: {err:#}");
        }
        Ok(store)
    }

    /// Ephemeral in-memory SQLite store with the full schema initialized and
    /// zero filesystem side effects (used for CLI `--dry-run` against an
    /// uninitialized library or nonexistent `--skills-root` — `CODEX-W2-24`).
    pub fn new_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        super::migrations::run_migrations(&conn)?;
        super::fork_schema::ensure_fork_schema(&conn)?;
        super::backup_health::sanitize_legacy_setting(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            secret_key: [0u8; 32],
            state_dir: PathBuf::new(),
            audit_owner: Default::default(),
            _ro_snapshot_dir: None,
            instance_id: next_skill_store_instance_id(),
        })
    }

    /// Open an existing SQLite database strictly read-only without mutating the
    /// live database file, running WAL pragmas on it, creating `.secret.key`,
    /// running audit recovery, or creating `-shm` sidecars in the live library
    /// (`CODEX-W2-24`, `R2-14`).
    ///
    /// - When `-shm` already exists (an active WAL session is open), takes an
    ///   ACID-consistent snapshot via `VACUUM INTO` over a read-only connection
    ///   into a `0700` private temp directory so concurrent checkpoints cannot
    ///   lose committed WAL frames.
    /// - When `-shm` does not exist (quiescent DB or WAL-without-SHM backup),
    ///   copies `.db` + optional `.db-wal` into the `0700` private temp
    ///   directory inside a bounded fingerprint-verification loop so a mid-copy
    ///   WAL checkpoint triggers a consistent retry (or active-DB fallback)
    ///   while quiescent previews create zero `-shm` files in `--skills-root`.
    /// - Runs supported migrations on the private disposable snapshot copy
    ///   before enabling `PRAGMA query_only = ON`, so pre-upgrade databases
    ///   (e.g. `v10`) can serve current read-only queries without altering the
    ///   live database on disk (`CODEX-W8-W1-9`).
    pub fn open_read_only(db_path: &Path) -> Result<Self> {
        const MAX_SNAPSHOT_ATTEMPTS: usize = 8;

        let snapshot_dir = create_private_tempdir("skills-manager-ro-")?;
        let db_file_name = db_path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid database path: {}", db_path.display()))?;
        let snapshot_db = snapshot_dir.path().join(db_file_name);
        let snapshot_wal = sidecar_path(&snapshot_db, "-wal");
        let wal_path = sidecar_path(db_path, "-wal");
        let shm_path = sidecar_path(db_path, "-shm");

        let mut snapshot_ready = false;
        for attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
            if shm_path.exists() {
                snapshot_active_db_vacuum_into(db_path, &snapshot_db)?;
                snapshot_ready = true;
                break;
            }

            clear_snapshot_files(&snapshot_db);
            let fp_before = read_db_snapshot_fingerprint(db_path, &wal_path, &shm_path)?;
            if fp_before.shm_exists {
                snapshot_active_db_vacuum_into(db_path, &snapshot_db)?;
                snapshot_ready = true;
                break;
            }

            std::fs::copy(db_path, &snapshot_db)?;
            make_private_snapshot_writable(&snapshot_db)?;

            #[cfg(test)]
            invoke_after_ro_main_copy_hook(db_path)?;

            let mut sidecar_vanished = false;
            if fp_before.wal_exists || wal_path.exists() {
                match std::fs::copy(&wal_path, &snapshot_wal) {
                    Ok(_) => {
                        make_private_snapshot_writable(&snapshot_wal)?;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        sidecar_vanished = true;
                    }
                    Err(err) => return Err(err.into()),
                }
            }

            let fp_after = read_db_snapshot_fingerprint(db_path, &wal_path, &shm_path)?;
            if !sidecar_vanished && !fp_after.shm_exists && fp_before == fp_after {
                snapshot_ready = true;
                break;
            }

            if attempt + 1 < MAX_SNAPSHOT_ATTEMPTS {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        if !snapshot_ready {
            if shm_path.exists() {
                snapshot_active_db_vacuum_into(db_path, &snapshot_db)?;
            } else {
                anyhow::bail!(
                    "could not capture a consistent read-only snapshot of {} after {} attempts",
                    db_path.display(),
                    MAX_SNAPSHOT_ATTEMPTS
                );
            }
        }

        // Normalize permissions on the private snapshot copy (never the source
        // DB) in case `VACUUM INTO` or a copy inherited a read-only attribute.
        make_private_snapshot_writable(&snapshot_db)?;
        if snapshot_wal.exists() {
            make_private_snapshot_writable(&snapshot_wal)?;
        }

        // Open the private snapshot copy read-write solely so SQLite can
        // recover committed `-wal` frames into a temp `-shm` inside
        // `snapshot_dir` and bring the disposable copy up to the current
        // schema (never touching the live database file), then lock the
        // connection with `PRAGMA query_only`.
        let conn = Connection::open_with_flags(
            &snapshot_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        super::migrations::run_migrations(&conn)?;
        super::fork_schema::ensure_fork_schema(&conn)?;
        conn.execute_batch("PRAGMA query_only = ON;")?;

        let key_path = db_path
            .parent()
            .map(|p| p.join(".secret.key"))
            .unwrap_or_else(|| PathBuf::from(".secret.key"));
        let secret_key = if key_path.exists() {
            crypto::load_or_create_key(&key_path)?
        } else {
            [0u8; 32]
        };

        Ok(Self {
            conn: Mutex::new(conn),
            secret_key,
            state_dir: db_path.parent().map(Path::to_path_buf).unwrap_or_default(),
            audit_owner: Default::default(),
            _ro_snapshot_dir: Some(snapshot_dir),
            instance_id: next_skill_store_instance_id(),
        })
    }

    /// Monotonic process-local store identifier.
    pub(crate) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// The directory holding the database: the library's base directory, or a
    /// test's own temporary one.
    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    // ── Skills CRUD ──

    /// Older external CLI runs stored the root argument joined to the skill
    /// directory. Adoption also stored that same path as the local source.
    pub(super) fn resolve_external_record_paths(
        &self,
        requested: &Path,
        root: &Path,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let changes = {
            let mut stmt = conn.prepare("SELECT id, central_path FROM skills")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut changes = Vec::new();
            for row in rows {
                let (id, recorded) = row?;
                if let Some(path) = super::central_repo::resolve_external_record(
                    Path::new(&recorded),
                    requested,
                    root,
                ) {
                    changes.push((id, recorded, path));
                }
            }
            changes
        };
        if !changes.is_empty() {
            let tx = conn.unchecked_transaction()?;
            for (id, previous, path) in changes {
                tx.execute(
                    "UPDATE skills SET central_path = ?1,
                         source_ref = CASE WHEN source_type IN ('local', 'import') AND source_ref = ?3
                                           THEN ?1 ELSE source_ref END
                     WHERE id = ?2 AND central_path = ?3",
                    params![path.to_string_lossy(), id, previous],
                )?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    pub fn insert_skill(&self, skill: &SkillRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO skills (
                id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                created_at, updated_at, status, update_status, last_checked_at, last_check_error
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                skill.id,
                skill.name,
                skill.description,
                skill.source_type,
                skill.source_ref,
                skill.source_ref_resolved,
                skill.source_subpath,
                skill.source_branch,
                skill.source_revision,
                skill.remote_revision,
                skill.central_path,
                skill.content_hash,
                skill.enabled,
                skill.created_at,
                skill.updated_at,
                skill.status,
                skill.update_status,
                skill.last_checked_at,
                skill.last_check_error,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_skill(&self, skill: &SkillRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO skills (
                id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                created_at, updated_at, status, update_status, last_checked_at, last_check_error
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                source_type = excluded.source_type,
                source_ref = excluded.source_ref,
                source_ref_resolved = excluded.source_ref_resolved,
                source_subpath = excluded.source_subpath,
                source_branch = excluded.source_branch,
                source_revision = excluded.source_revision,
                remote_revision = excluded.remote_revision,
                central_path = excluded.central_path,
                content_hash = excluded.content_hash,
                enabled = excluded.enabled,
                updated_at = excluded.updated_at,
                status = excluded.status,
                update_status = excluded.update_status,
                last_checked_at = excluded.last_checked_at,
                last_check_error = excluded.last_check_error",
            params![
                skill.id,
                skill.name,
                skill.description,
                skill.source_type,
                skill.source_ref,
                skill.source_ref_resolved,
                skill.source_subpath,
                skill.source_branch,
                skill.source_revision,
                skill.remote_revision,
                skill.central_path,
                skill.content_hash,
                skill.enabled,
                skill.created_at,
                skill.updated_at,
                skill.status,
                skill.update_status,
                skill.last_checked_at,
                skill.last_check_error,
            ],
        )?;
        Ok(())
    }

    pub fn get_all_skills(&self) -> Result<Vec<SkillRecord>> {
        GET_ALL_SKILLS_CALL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                    source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                    created_at, updated_at, status, update_status, last_checked_at, last_check_error
             FROM skills ORDER BY name",
        )?;
        let rows = stmt.query_map([], map_skill_row)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn get_skill_by_id(&self, id: &str) -> Result<Option<SkillRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                    source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                    created_at, updated_at, status, update_status, last_checked_at, last_check_error
             FROM skills WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], map_skill_row)?;
        Ok(rows.next().and_then(|r| r.ok()))
    }

    pub fn get_skill_by_central_path(&self, central_path: &str) -> Result<Option<SkillRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                    source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                    created_at, updated_at, status, update_status, last_checked_at, last_check_error
             FROM skills WHERE central_path = ?1",
        )?;
        let mut rows = stmt.query_map(params![central_path], map_skill_row)?;
        Ok(rows.next().and_then(|r| r.ok()))
    }

    pub fn get_skill_by_source_ref(
        &self,
        source_type: &str,
        source_ref: &str,
    ) -> Result<Option<SkillRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                    source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                    created_at, updated_at, status, update_status, last_checked_at, last_check_error
             FROM skills
             WHERE source_type = ?1 AND source_ref = ?2",
        )?;
        let mut rows = stmt.query_map(params![source_type, source_ref], map_skill_row)?;
        Ok(rows.next().and_then(|r| r.ok()))
    }

    pub fn update_skill_source_metadata(
        &self,
        id: &str,
        source_ref_resolved: Option<&str>,
        source_subpath: Option<&str>,
        source_branch: Option<&str>,
        source_revision: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE skills
             SET source_ref_resolved = ?1, source_subpath = ?2, source_branch = ?3, source_revision = ?4, updated_at = ?5
             WHERE id = ?6",
            params![
                source_ref_resolved,
                source_subpath,
                source_branch,
                source_revision,
                now,
                id
            ],
        )?;
        Ok(())
    }

    /// Record a newer revision for content that did not change. `updated_at` is
    /// left alone: nothing in the library was touched.
    pub fn update_skill_source_revision(&self, id: &str, source_revision: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE skills SET source_revision = ?1 WHERE id = ?2",
            params![source_revision, id],
        )?;
        Ok(())
    }

    pub fn update_skill_check_state(
        &self,
        id: &str,
        remote_revision: Option<&str>,
        update_status: &str,
        last_check_error: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE skills
             SET remote_revision = ?1, update_status = ?2, last_checked_at = ?3, last_check_error = ?4
             WHERE id = ?5",
            params![remote_revision, update_status, now, last_check_error, id],
        )?;
        Ok(())
    }

    /// Record what a check found for `id`, if its row is still as `read_as`
    /// says, in one write transaction: a write that waits for another never
    /// records an older read over what that one recorded (sm-2eo.7 R6).
    pub fn record_check_if_unchanged(
        &self,
        id: &str,
        read_as: &SkillReadStamp,
        record: &CheckRecord,
    ) -> Result<CheckWriteOutcome> {
        self.in_write_transaction(|conn| {
            let current = conn
                .query_row(
                    "SELECT id, name, description, source_type, source_ref, source_ref_resolved,
                            source_subpath, source_branch, source_revision, remote_revision,
                            central_path, content_hash, enabled, created_at, updated_at, status,
                            update_status, last_checked_at, last_check_error
                     FROM skills WHERE id = ?1",
                    params![id],
                    map_skill_row,
                )
                .optional()?;
            let Some(current) = current else {
                return Ok(CheckWriteOutcome::SkillMissing);
            };
            if SkillReadStamp::of(&current) != *read_as {
                return Ok(CheckWriteOutcome::StampMismatch);
            }

            let now = chrono::Utc::now().timestamp_millis();
            if let Some(source) = &record.source {
                conn.execute(
                    "UPDATE skills
                     SET source_ref_resolved = ?1, source_subpath = ?2, source_branch = ?3,
                         updated_at = ?4
                     WHERE id = ?5",
                    params![source.clone_url, source.subpath, source.branch, now, id],
                )?;
            }
            if let Some(source_revision) = &record.source_revision {
                conn.execute(
                    "UPDATE skills SET source_revision = ?1 WHERE id = ?2",
                    params![source_revision, id],
                )?;
            }
            conn.execute(
                "UPDATE skills
                 SET remote_revision = ?1, update_status = ?2, last_checked_at = ?3,
                     last_check_error = ?4
                 WHERE id = ?5",
                params![
                    record.remote_revision,
                    record.update_status,
                    now,
                    record.last_check_error,
                    id
                ],
            )?;
            Ok(CheckWriteOutcome::Applied)
        })
    }

    pub fn update_skill_update_status(&self, id: &str, update_status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE skills SET update_status = ?1 WHERE id = ?2",
            params![update_status, id],
        )?;
        Ok(())
    }

    pub fn update_skill_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE skills SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
            params![enabled, now, id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_skill_after_install(
        &self,
        id: &str,
        name: &str,
        description: Option<&str>,
        source_revision: Option<&str>,
        remote_revision: Option<&str>,
        content_hash: Option<&str>,
        update_status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE skills
             SET name = ?1, description = ?2, source_revision = ?3, remote_revision = ?4, content_hash = ?5,
                 updated_at = ?6, update_status = ?7, last_checked_at = ?6, last_check_error = NULL
             WHERE id = ?8",
            params![
                name,
                description,
                source_revision,
                remote_revision,
                content_hash,
                now,
                update_status,
                id
            ],
        )?;
        Ok(())
    }

    pub fn update_skill_source_ref(&self, id: &str, source_ref: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE skills SET source_ref = ?1 WHERE id = ?2",
            params![source_ref, id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_skill_after_reinstall(
        &self,
        id: &str,
        name: &str,
        description: Option<&str>,
        source_type: &str,
        source_ref: Option<&str>,
        source_ref_resolved: Option<&str>,
        source_subpath: Option<&str>,
        source_branch: Option<&str>,
        source_revision: Option<&str>,
        remote_revision: Option<&str>,
        content_hash: Option<&str>,
        update_status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE skills
             SET name = ?1, description = ?2, source_type = ?3, source_ref = ?4, source_ref_resolved = ?5,
                 source_subpath = ?6, source_branch = ?7, source_revision = ?8, remote_revision = ?9,
                 content_hash = ?10, updated_at = ?11, status = 'ok', update_status = ?12, last_checked_at = ?11,
                 last_check_error = NULL
             WHERE id = ?13",
            params![
                name,
                description,
                source_type,
                source_ref,
                source_ref_resolved,
                source_subpath,
                source_branch,
                source_revision,
                remote_revision,
                content_hash,
                now,
                update_status,
                id
            ],
        )?;
        Ok(())
    }

    /// Park every skill's `central_path`, but those of `kept`, on a unique
    /// placeholder before a reindex rewrites them. Path reassignments between
    /// existing skills (renames, collision reshuffles after a merge) would
    /// otherwise collide with the UNIQUE constraint mid-loop — e.g. skill A
    /// moving onto the path skill B is about to vacate.
    pub fn park_central_paths_for_reindex(
        &self,
        kept: &std::collections::HashSet<String>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let ids = conn
            .prepare("SELECT id FROM skills")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for id in ids.iter().filter(|id| !kept.contains(*id)) {
            conn.execute(
                "UPDATE skills SET central_path = 'sm-reindex-parked://' || id WHERE id = ?1",
                params![id],
            )?;
        }
        Ok(())
    }

    /// `skill_id → (stamp, content_hash)` as the reindex last recorded them.
    pub fn get_content_stamps(
        &self,
    ) -> Result<std::collections::HashMap<String, (String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT skill_id, stamp, content_hash FROM skill_content_stamps")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn set_content_stamp(&self, skill_id: &str, stamp: &str, content_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO skill_content_stamps (skill_id, stamp, content_hash)
             VALUES (?1, ?2, ?3)",
            params![skill_id, stamp, content_hash],
        )?;
        Ok(())
    }

    /// Delete the row of `id`. The hold the audit log had for it ends in the
    /// same write, so a skill brought back under the id has its next hold
    /// logged, whoever deleted the row (a reindex, a sync) (sm-2eo.2).
    pub fn delete_skill(&self, id: &str) -> Result<()> {
        self.in_write_transaction(|conn| {
            conn.execute("DELETE FROM skills WHERE id = ?1", params![id])?;
            super::audit_policy::end_active_hold(conn, id)
        })
    }

    // ── Targets ──

    pub fn insert_target(&self, target: &SkillTargetRecord) -> Result<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;

        let read_previous = |conn: &Connection| -> rusqlite::Result<Option<SkillTargetRecord>> {
            conn.query_row(
                "SELECT id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash
                 FROM skill_targets
                 WHERE skill_id = ?1 AND tool = ?2",
                params![target.skill_id, target.tool],
                |row| {
                    Ok(SkillTargetRecord {
                        id: row.get(0)?,
                        skill_id: row.get(1)?,
                        tool: row.get(2)?,
                        target_path: row.get(3)?,
                        mode: row.get(4)?,
                        status: row.get(5)?,
                        synced_at: row.get(6)?,
                        last_error: row.get(7)?,
                        source_hash: row.get(8)?,
                    })
                },
            )
            .optional()
        };

        let write_legacy = |conn: &Connection| -> rusqlite::Result<()> {
            conn.execute(
                "INSERT OR REPLACE INTO skill_targets (id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    target.id,
                    target.skill_id,
                    target.tool,
                    target.target_path,
                    target.mode,
                    target.status,
                    target.synced_at,
                    target.last_error,
                    target.source_hash,
                ],
            )?;
            Ok(())
        };

        let sync_unified = |conn: &Connection, previous_path: Option<&str>| -> rusqlite::Result<()> {
            let specs = super::target_registry::load_global_tool_specs(conn).map_err(|err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    err.to_string(),
                )))
            })?;
            let now = chrono::Utc::now().timestamp_millis();
            super::target_registry::sync_global_target_deployment(
                conn,
                target,
                previous_path,
                &specs,
                now,
            )
            .map_err(|err| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    err.to_string(),
                )))
            })?;
            Ok(())
        };

        // Inside an existing outer transaction, run both writes inside a savepoint so
        // an outer rollback undoes both `skill_targets` and unified `deployments`.
        if !conn.is_autocommit() {
            let savepoint = conn.savepoint_with_name("sm_target")?;
            let previous = read_previous(&savepoint)?;
            write_legacy(&savepoint)?;
            sync_unified(
                &savepoint,
                previous.as_ref().map(|row| row.target_path.as_str()),
            )?;
            savepoint.commit()?;
            return Ok(());
        }

        // In autocommit mode, wrap both writes in a single `BEGIN IMMEDIATE`
        // transaction so normal inserts publish one atomic durable WAL commit
        // (M11). Because `write_legacy` is the very first write in the
        // transaction, if a `BEFORE INSERT ... RAISE(FAIL)` trigger aborts it,
        // committing preserves the trigger's own side-effects (matching SQLite
        // autocommit) without persisting anything to `skill_targets` or
        // `deployments`. Any failure in `sync_unified` rolls back both tables.
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let previous = match read_previous(&conn) {
            Ok(prev) => prev,
            Err(err) => {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK;");
                }
                return Err(err.into());
            }
        };

        if let Err(err) = write_legacy(&conn) {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("COMMIT;");
            }
            return Err(err.into());
        }

        if let Err(err) = sync_unified(
            &conn,
            previous.as_ref().map(|row| row.target_path.as_str()),
        ) {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            return Err(err.into());
        }

        conn.execute_batch("COMMIT;")?;
        Ok(())
    }

    pub fn get_targets_for_skill(&self, skill_id: &str) -> Result<Vec<SkillTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash FROM skill_targets WHERE skill_id = ?1",
        )?;
        let rows = stmt.query_map(params![skill_id], |row| {
            Ok(SkillTargetRecord {
                id: row.get(0)?,
                skill_id: row.get(1)?,
                tool: row.get(2)?,
                target_path: row.get(3)?,
                mode: row.get(4)?,
                status: row.get(5)?,
                synced_at: row.get(6)?,
                last_error: row.get(7)?,
                source_hash: row.get(8)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn get_all_targets(&self) -> Result<Vec<SkillTargetRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, skill_id, tool, target_path, mode, status, synced_at, last_error, source_hash FROM skill_targets",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SkillTargetRecord {
                id: row.get(0)?,
                skill_id: row.get(1)?,
                tool: row.get(2)?,
                target_path: row.get(3)?,
                mode: row.get(4)?,
                status: row.get(5)?,
                synced_at: row.get(6)?,
                last_error: row.get(7)?,
                source_hash: row.get(8)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn delete_target(&self, skill_id: &str, tool: &str) -> Result<()> {
        self.in_write_transaction(|conn| {
            conn.execute(
                "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                params![skill_id, tool],
            )?;

            super::target_registry::delete_global_target_deployment(conn, skill_id, tool)
                .map_err(|err| {
                    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                        err.to_string(),
                    )))
                })?;
            Ok(())
        })
    }

    // ── Discovered Skills ──

    pub fn clear_discovered(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM discovered_skills", [])?;
        Ok(())
    }

    pub fn insert_discovered(&self, rec: &DiscoveredSkillRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO discovered_skills (id, tool, found_path, name_guess, fingerprint, found_at, imported_skill_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                rec.id,
                rec.tool,
                rec.found_path,
                rec.name_guess,
                rec.fingerprint,
                rec.found_at,
                rec.imported_skill_id,
            ],
        )?;
        Ok(())
    }

    pub fn get_all_discovered(&self) -> Result<Vec<DiscoveredSkillRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool, found_path, name_guess, fingerprint, found_at, imported_skill_id FROM discovered_skills",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DiscoveredSkillRecord {
                id: row.get(0)?,
                tool: row.get(1)?,
                found_path: row.get(2)?,
                name_guess: row.get(3)?,
                fingerprint: row.get(4)?,
                found_at: row.get(5)?,
                imported_skill_id: row.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    // ── Cache ──

    pub fn get_cache(&self, key: &str, ttl_secs: i64) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut stmt = conn
            .prepare("SELECT data FROM skillssh_cache WHERE cache_key = ?1 AND fetched_at > ?2")?;
        let cutoff = now - ttl_secs;
        let mut rows = stmt.query_map(params![key, cutoff], |row| row.get::<_, String>(0))?;
        Ok(rows.next().and_then(|r| r.ok()))
    }

    pub fn set_cache(&self, key: &str, data: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT OR REPLACE INTO skillssh_cache (cache_key, data, fetched_at) VALUES (?1, ?2, ?3)",
            params![key, data, now],
        )?;
        Ok(())
    }

    // ── Pending conflicts (merge-engine design §4) ──
    // A rebuildable UI projection of the trailer-derived pending set; never
    // an input to merge decisions.

    pub fn replace_pending_conflicts(&self, rows: &[PendingConflictRow]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM pending_conflicts", [])?;
        for row in rows {
            tx.execute(
                "INSERT OR REPLACE INTO pending_conflicts
                 (skill_id, theirs_commit, theirs_path, detected_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![row.skill_id, row.theirs_commit, row.theirs_path, row.detected_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_pending_conflicts(&self) -> Result<Vec<PendingConflictRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT skill_id, theirs_commit, theirs_path, detected_at
             FROM pending_conflicts ORDER BY detected_at DESC, skill_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PendingConflictRow {
                    skill_id: row.get(0)?,
                    theirs_commit: row.get(1)?,
                    theirs_path: row.get(2)?,
                    detected_at: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ── Settings ──

    pub fn proxy_url(&self) -> Option<String> {
        self.get_setting("proxy_url")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        // Read the raw stored value while holding the lock, then release it
        // before any write-back so we don't re-enter the mutex.
        let raw = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
            let mut rows = stmt.query_map(params![key], |row| row.get::<_, String>(0))?;
            rows.next().and_then(|r| r.ok())
        };

        let value = match raw {
            None => return Ok(None),
            Some(v) => v,
        };

        if key == super::auto_backup::SETTING_LAST_ERROR {
            let clean = super::backup_health::sanitize(&value);
            if clean != value {
                self.conn.lock().unwrap().execute(
                    "UPDATE settings SET value=?1 WHERE key=?2 AND value=?3",
                    params![clean, key, value],
                )?;
            }
            return Ok(Some(clean));
        }
        if SENSITIVE_KEYS.contains(&key) {
            if crypto::is_encrypted(&value) {
                // Happy path: already encrypted, just decrypt.
                Ok(Some(crypto::decrypt(&self.secret_key, &value)?))
            } else {
                // Backward compat: old plaintext value — upgrade it silently.
                let encrypted = crypto::encrypt(&self.secret_key, &value)?;
                let conn = self.conn.lock().unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                    params![key, encrypted],
                )?;
                Ok(Some(value))
            }
        } else {
            Ok(Some(value))
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let stored = self.stored_setting_value(key, value)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, stored],
        )?;
        Ok(())
    }

    /// Read one setting, let `change` decide its new value, and write that
    /// value as one write (sm-1pg.4), so no writer can change the value
    /// between this read and this write.
    ///
    /// On its own it is a `BEGIN IMMEDIATE` transaction: a writer on another
    /// connection, in this process or another, waits for it (up to the busy
    /// timeout), and this connection's lock holds off other threads. Inside a
    /// transaction already open on this connection (a reindex's savepoint,
    /// which releases the lock between its steps), it is a savepoint in that
    /// one, as in [`Self::in_write_transaction`], since SQLite cannot begin a
    /// transaction within a transaction. Its write then lands when that
    /// transaction commits and is undone if it rolls back.
    ///
    /// `change` receives the value as [`Self::get_setting`] would return it
    /// and returns the value to store, or `None` to leave the stored one as
    /// it is, together with the caller's result. It runs while the database
    /// is locked, so it must not use the store or do I/O. When `change`
    /// fails, nothing is written and its error is the inner one; the outer
    /// error is a database failure.
    pub fn update_setting<T, E>(
        &self,
        key: &str,
        change: impl FnOnce(Option<String>) -> std::result::Result<(Option<String>, T), E>,
    ) -> Result<std::result::Result<T, E>> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
        if conn.is_autocommit() {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let outcome = self.change_setting(&tx, key, change)?;
            tx.commit()?;
            Ok(outcome)
        } else {
            let savepoint = conn.savepoint_with_name("sm_setting")?;
            let outcome = self.change_setting(&savepoint, key, change)?;
            savepoint.commit()?;
            Ok(outcome)
        }
    }

    /// The read, change and write of [`Self::update_setting`], inside the
    /// transaction it opened. A refused or empty change writes nothing, so
    /// committing that transaction leaves the setting as it was.
    fn change_setting<T, E>(
        &self,
        conn: &Connection,
        key: &str,
        change: impl FnOnce(Option<String>) -> std::result::Result<(Option<String>, T), E>,
    ) -> Result<std::result::Result<T, E>> {
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        let current = stored
            .map(|value| self.readable_setting_value(key, value))
            .transpose()?;

        let (new_value, outcome) = match change(current) {
            Ok(changed) => changed,
            Err(err) => return Ok(Err(err)),
        };
        if let Some(new_value) = new_value {
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, self.stored_setting_value(key, &new_value)?],
            )?;
        }
        Ok(Ok(outcome))
    }

    /// The form a setting is kept in: encrypted when it is sensitive, with
    /// credentials scrubbed when it is the last backup error, as given
    /// otherwise.
    fn stored_setting_value(&self, key: &str, value: &str) -> Result<String> {
        Ok(if SENSITIVE_KEYS.contains(&key) {
            crypto::encrypt(&self.secret_key, value)?
        } else if key == super::auto_backup::SETTING_LAST_ERROR {
            super::backup_health::sanitize(value)
        } else {
            value.to_string()
        })
    }

    /// A stored value as [`Self::get_setting`] returns it, without its
    /// write-backs: a sensitive value decrypted (a legacy plaintext one is
    /// returned as it is, and the next write encrypts it), the last backup
    /// error scrubbed.
    fn readable_setting_value(&self, key: &str, stored: String) -> Result<String> {
        if SENSITIVE_KEYS.contains(&key) && crypto::is_encrypted(&stored) {
            return crypto::decrypt(&self.secret_key, &stored);
        }
        if key == super::auto_backup::SETTING_LAST_ERROR {
            return Ok(super::backup_health::sanitize(&stored));
        }
        Ok(stored)
    }

    pub fn remap_tool_key_references(&self, old_key: &str, new_key: &str) -> Result<()> {
        if old_key == new_key {
            return Ok(());
        }
        self.in_write_transaction(|conn| {
            // scenario_skill_tools has a composite PK (scenario_id, skill_id, tool). If both old/new
            // rows exist for the same skill in the same scenario, keep the new-key row.
            conn.execute(
                "DELETE FROM scenario_skill_tools AS old_rows
                 WHERE old_rows.tool = ?1
                   AND EXISTS (
                     SELECT 1
                     FROM scenario_skill_tools AS new_rows
                     WHERE new_rows.tool = ?2
                       AND new_rows.scenario_id = old_rows.scenario_id
                       AND new_rows.skill_id = old_rows.skill_id
                   )",
                params![old_key, new_key],
            )?;
            conn.execute(
                "UPDATE scenario_skill_tools SET tool = ?2 WHERE tool = ?1",
                params![old_key, new_key],
            )?;

            // skill_targets has UNIQUE(skill_id, tool). Same strategy: keep existing new-key rows.
            conn.execute(
                "DELETE FROM skill_targets AS old_rows
                 WHERE old_rows.tool = ?1
                   AND EXISTS (
                     SELECT 1
                     FROM skill_targets AS new_rows
                     WHERE new_rows.tool = ?2
                       AND new_rows.skill_id = old_rows.skill_id
                   )",
                params![old_key, new_key],
            )?;
            conn.execute(
                "UPDATE skill_targets SET tool = ?2 WHERE tool = ?1",
                params![old_key, new_key],
            )?;

            conn.execute(
                "UPDATE discovered_skills SET tool = ?2 WHERE tool = ?1",
                params![old_key, new_key],
            )?;
            super::target_registry::remap_global_agent_targets_in_conn(conn, old_key, new_key)?;
            Ok(())
        })
    }

    pub fn has_tool_key_references(&self, key: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT EXISTS(SELECT 1 FROM skill_targets WHERE tool = ?1)
             OR EXISTS(SELECT 1 FROM discovered_skills WHERE tool = ?1)
             OR EXISTS(SELECT 1 FROM scenario_skill_tools WHERE tool = ?1)",
        )?;
        let exists: i64 = stmt.query_row(params![key], |row| row.get(0))?;
        Ok(exists != 0)
    }

    // ── Scenarios ──

    pub fn insert_scenario(&self, scenario: &ScenarioRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO scenarios (id, name, description, icon, sort_order, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                scenario.id,
                scenario.name,
                scenario.description,
                scenario.icon,
                scenario.sort_order,
                scenario.created_at,
                scenario.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Atomically seed an unselected `"Default"` preset only when `scenarios`
    /// is empty (`sm-0c6`). Concurrent first opens serialize on SQLite's
    /// `BEGIN IMMEDIATE` write lock so the second opener observes the existing
    /// row cleanly instead of tripping `UNIQUE constraint failed: scenarios.name`.
    pub fn seed_default_scenario_if_empty(&self) -> Result<Option<ScenarioRecord>> {
        self.in_write_transaction(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM scenarios", [], |row| row.get(0))?;
            if count > 0 {
                return Ok(None);
            }
            let now = chrono::Utc::now().timestamp_millis();
            let default_scenario = ScenarioRecord {
                id: uuid::Uuid::new_v4().to_string(),
                name: "Default".to_string(),
                description: Some("Default startup scenario".to_string()),
                icon: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            };
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO scenarios
                    (id, name, description, icon, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    default_scenario.id,
                    default_scenario.name,
                    default_scenario.description,
                    default_scenario.icon,
                    default_scenario.sort_order,
                    default_scenario.created_at,
                    default_scenario.updated_at,
                ],
            )?;
            Ok((inserted > 0).then_some(default_scenario))
        })
    }

    pub fn get_all_scenarios(&self) -> Result<Vec<ScenarioRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, icon, sort_order, created_at, updated_at FROM scenarios ORDER BY sort_order, created_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ScenarioRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                icon: row.get(3)?,
                sort_order: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn update_scenario(
        &self,
        id: &str,
        name: &str,
        description: Option<&str>,
        icon: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE scenarios SET name = ?1, description = ?2, icon = ?3, updated_at = ?4 WHERE id = ?5",
            params![name, description, icon, now, id],
        )?;
        Ok(())
    }

    pub fn delete_scenario(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM scenarios WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn reorder_scenarios(&self, ids: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute(
                "UPDATE scenarios SET sort_order = ?1 WHERE id = ?2",
                params![i as i32, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn reorder_projects(&self, ids: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute(
                "UPDATE projects SET sort_order = ?1 WHERE id = ?2",
                params![i as i32, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ── Scenario-Skill mapping ──

    pub fn add_skill_to_scenario(&self, scenario_id: &str, skill_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT OR IGNORE INTO scenario_skills (scenario_id, skill_id, added_at) VALUES (?1, ?2, ?3)",
            params![scenario_id, skill_id, now],
        )?;
        Ok(())
    }

    pub fn remove_skill_from_scenario(&self, scenario_id: &str, skill_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM scenario_skills WHERE scenario_id = ?1 AND skill_id = ?2",
            params![scenario_id, skill_id],
        )?;
        Ok(())
    }

    pub fn reorder_scenario_skills(&self, scenario_id: &str, skill_ids: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (i, skill_id) in skill_ids.iter().enumerate() {
            tx.execute(
                "UPDATE scenario_skills SET sort_order = ?1 WHERE scenario_id = ?2 AND skill_id = ?3",
                params![i as i32, scenario_id, skill_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_skill_ids_for_scenario(&self, scenario_id: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT skill_id FROM scenario_skills WHERE scenario_id = ?1 ORDER BY sort_order, added_at",
        )?;
        let rows = stmt.query_map(params![scenario_id], |row| row.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn get_skills_for_scenario(&self, scenario_id: &str) -> Result<Vec<SkillRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.name, s.description, s.source_type, s.source_ref, s.source_ref_resolved, s.source_subpath,
                    s.source_branch, s.source_revision, s.remote_revision, s.central_path, s.content_hash, s.enabled,
                    s.created_at, s.updated_at, s.status, s.update_status, s.last_checked_at, s.last_check_error
             FROM skills s
             INNER JOIN scenario_skills ss ON s.id = ss.skill_id
             WHERE ss.scenario_id = ?1
             ORDER BY ss.sort_order, s.name",
        )?;
        let rows = stmt.query_map(params![scenario_id], map_skill_row)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn count_skills_for_scenario(&self, scenario_id: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM scenario_skills WHERE scenario_id = ?1",
            params![scenario_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    pub fn get_scenarios_for_skill(&self, skill_id: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT scenario_id FROM scenario_skills WHERE skill_id = ?1")?;
        let rows = stmt.query_map(params![skill_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn ensure_scenario_skill_tool_defaults_in_conn(
        conn: &Connection,
        scenario_id: &str,
        skill_id: &str,
        tools: &[String],
    ) -> rusqlite::Result<()> {
        if tools.is_empty() {
            return Ok(());
        }

        let mut existing_stmt = conn.prepare(
            "SELECT tool
             FROM scenario_skill_tools
             WHERE scenario_id = ?1 AND skill_id = ?2",
        )?;
        let existing_rows = existing_stmt.query_map(params![scenario_id, skill_id], |row| {
            row.get::<_, String>(0)
        })?;
        let existing_tools: std::collections::HashSet<String> = existing_rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect();

        let now = chrono::Utc::now().timestamp_millis();
        for tool in tools {
            if existing_tools.contains(tool) {
                continue;
            }
            conn.execute(
                "INSERT OR IGNORE INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
                 VALUES (?1, ?2, ?3, 1, ?4)",
                params![scenario_id, skill_id, tool, now],
            )?;
        }
        Ok(())
    }

    pub(crate) fn set_scenario_skill_tool_enabled_in_conn(
        conn: &Connection,
        scenario_id: &str,
        skill_id: &str,
        tool: &str,
        enabled: bool,
    ) -> rusqlite::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(scenario_id, skill_id, tool)
             DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at",
            params![scenario_id, skill_id, tool, enabled, now],
        )?;
        Ok(())
    }

    pub fn ensure_scenario_skill_tool_defaults(
        &self,
        scenario_id: &str,
        skill_id: &str,
        tools: &[String],
    ) -> Result<()> {
        if tools.is_empty() {
            return Ok(());
        }

        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        Self::ensure_scenario_skill_tool_defaults_in_conn(&tx, scenario_id, skill_id, tools)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_scenario_skill_tool_enabled(
        &self,
        scenario_id: &str,
        skill_id: &str,
        tool: &str,
        enabled: bool,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        Self::set_scenario_skill_tool_enabled_in_conn(&conn, scenario_id, skill_id, tool, enabled)?;
        Ok(())
    }

    pub fn replace_scenarios_from_metadata(
        &self,
        scenarios: &[super::sync_metadata::ScenarioMetaFile],
    ) -> Result<()> {
        // A savepoint: it nests inside the reindex transaction (sm-69q.22).
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.savepoint()?;
        let metadata_ids: std::collections::HashSet<&str> =
            scenarios.iter().map(|s| s.scenario_id.as_str()).collect();
        {
            let mut stmt = tx.prepare("SELECT id FROM scenarios")?;
            let ids = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                if !metadata_ids.contains(id.as_str()) {
                    tx.execute("DELETE FROM scenarios WHERE id = ?1", params![id])?;
                }
            }
        }
        let now = chrono::Utc::now().timestamp_millis();
        for scenario in scenarios {
            tx.execute(
                "INSERT INTO scenarios (id, name, description, icon, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    icon = excluded.icon,
                    sort_order = excluded.sort_order,
                    updated_at = excluded.updated_at",
                params![
                    scenario.scenario_id,
                    scenario.name,
                    scenario.description,
                    scenario.icon,
                    scenario.sort_order,
                    now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn replace_scenario_memberships_from_metadata(
        &self,
        memberships: &[super::sync_metadata::ScenarioSkillMetaFile],
    ) -> Result<()> {
        // A savepoint: it nests inside the reindex transaction (sm-69q.22).
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.savepoint()?;
        tx.execute("DELETE FROM scenario_skill_tools", [])?;
        tx.execute("DELETE FROM scenario_skills", [])?;

        // OR IGNORE / OR REPLACE don't suppress FK violations in SQLite, so we
        // must skip memberships that reference skills or scenarios no longer in the DB.
        let valid_skill_ids: std::collections::HashSet<String> = {
            let mut stmt = tx.prepare("SELECT id FROM skills")?;
            let ids: rusqlite::Result<std::collections::HashSet<String>> =
                stmt.query_map([], |row| row.get::<_, String>(0))?.collect();
            ids?
        };
        let valid_scenario_ids: std::collections::HashSet<String> = {
            let mut stmt = tx.prepare("SELECT id FROM scenarios")?;
            let ids: rusqlite::Result<std::collections::HashSet<String>> =
                stmt.query_map([], |row| row.get::<_, String>(0))?.collect();
            ids?
        };

        let now = chrono::Utc::now().timestamp_millis();
        for member in memberships {
            if !valid_skill_ids.contains(&member.skill_id)
                || !valid_scenario_ids.contains(&member.scenario_id)
            {
                log::warn!(
                    "Skipping stale scenario membership (scenario_id={}, skill_id={}): referenced skill or scenario no longer exists",
                    member.scenario_id,
                    member.skill_id
                );
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO scenario_skills (scenario_id, skill_id, added_at, sort_order)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    member.scenario_id,
                    member.skill_id,
                    now,
                    member.sort_order,
                ],
            )?;
            for (tool, enabled) in &member.tools {
                tx.execute(
                    "INSERT OR REPLACE INTO scenario_skill_tools (scenario_id, skill_id, tool, enabled, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        member.scenario_id,
                        member.skill_id,
                        tool,
                        enabled,
                        now,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_scenario_skill_tool_toggles(
        &self,
        scenario_id: &str,
        skill_id: &str,
    ) -> Result<Vec<ScenarioSkillToolToggleRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT scenario_id, skill_id, tool, enabled, updated_at
             FROM scenario_skill_tools
             WHERE scenario_id = ?1 AND skill_id = ?2
             ORDER BY tool",
        )?;
        let rows = stmt.query_map(params![scenario_id, skill_id], |row| {
            Ok(ScenarioSkillToolToggleRecord {
                scenario_id: row.get(0)?,
                skill_id: row.get(1)?,
                tool: row.get(2)?,
                enabled: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_enabled_tools_for_scenario_skill(
        &self,
        scenario_id: &str,
        skill_id: &str,
    ) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT tool
             FROM scenario_skill_tools
             WHERE scenario_id = ?1 AND skill_id = ?2 AND enabled = 1",
        )?;
        let rows = stmt.query_map(params![scenario_id, skill_id], |row| {
            row.get::<_, String>(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ── Active Scenario ──

    pub fn get_active_scenario_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT scenario_id FROM active_scenario WHERE key = 'current'")?;
        let mut rows = stmt.query_map([], |row| row.get::<_, Option<String>>(0))?;
        Ok(rows.next().and_then(|r| r.ok()).flatten())
    }

    pub fn clear_active_scenario(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM active_scenario WHERE key = 'current'", [])?;
        Ok(())
    }

    /// Clears the active mark only while it names `scenario_id`. A caller that
    /// read the mark earlier then cannot clear one that another client set
    /// since (sm-sxw).
    pub fn clear_active_scenario_if(&self, scenario_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM active_scenario WHERE key = 'current' AND scenario_id = ?1",
            params![scenario_id],
        )?;
        Ok(())
    }

    pub fn set_active_scenario(&self, scenario_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO active_scenario (key, scenario_id) VALUES ('current', ?1)",
            params![scenario_id],
        )?;
        Ok(())
    }

    // ── Projects ──

    pub fn insert_project(&self, project: &ProjectRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO projects (
                id, name, path, workspace_type, linked_agent_key, linked_agent_name, disabled_path,
                sort_order, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                project.id,
                project.name,
                project.path,
                project.workspace_type,
                project.linked_agent_key,
                project.linked_agent_name,
                project.disabled_path,
                project.sort_order,
                project.created_at,
                project.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_all_projects(&self) -> Result<Vec<ProjectRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, path, workspace_type, linked_agent_key, linked_agent_name, disabled_path,
                    sort_order, created_at, updated_at
             FROM projects
             ORDER BY sort_order, created_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ProjectRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                workspace_type: row.get(3)?,
                linked_agent_key: row.get(4)?,
                linked_agent_name: row.get(5)?,
                disabled_path: row.get(6)?,
                sort_order: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn get_project_by_id(&self, id: &str) -> Result<Option<ProjectRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, path, workspace_type, linked_agent_key, linked_agent_name, disabled_path,
                    sort_order, created_at, updated_at
             FROM projects
             WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], |row| {
            Ok(ProjectRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                workspace_type: row.get(3)?,
                linked_agent_key: row.get(4)?,
                linked_agent_name: row.get(5)?,
                disabled_path: row.get(6)?,
                sort_order: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        })?;
        Ok(rows.next().and_then(|r| r.ok()))
    }

    pub fn delete_project(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM projects WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Skill Tags ──

    pub fn get_all_tags(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT DISTINCT tag FROM skill_tags ORDER BY tag")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn set_tags_for_skill(&self, skill_id: &str, tags: &[String]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM skill_tags WHERE skill_id = ?1",
            params![skill_id],
        )?;
        for tag in tags {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                conn.execute(
                    "INSERT OR IGNORE INTO skill_tags (skill_id, tag) VALUES (?1, ?2)",
                    params![skill_id, trimmed],
                )?;
            }
        }
        Ok(())
    }

    pub fn get_tags_map(&self) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT skill_id, tag FROM skill_tags ORDER BY tag")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for row in rows.filter_map(|r| r.ok()) {
            map.entry(row.0).or_default().push(row.1);
        }
        Ok(map)
    }

    /// Globally rename a tag across every skill that carries it. Returns the
    /// ids of the affected skills so the caller can refresh their metadata.
    /// If a skill already has `new`, the rows are merged (no duplicate) thanks
    /// to `UPDATE OR IGNORE` followed by removing any leftover old rows.
    pub fn rename_tag(&self, old: &str, new: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let affected: Vec<String> = {
            let mut stmt =
                conn.prepare("SELECT DISTINCT skill_id FROM skill_tags WHERE tag = ?1")?;
            let rows = stmt.query_map(params![old], |row| row.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        // Guard self-rename: the cleanup DELETE below would otherwise wipe the
        // tag entirely (the UPDATE is a no-op when old == new).
        if old == new {
            return Ok(affected);
        }
        // One transaction so a crash can't leave the tag half-renamed (the
        // non-conflicting rows updated while merged rows still hold `old`).
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE OR IGNORE skill_tags SET tag = ?1 WHERE tag = ?2",
            params![new, old],
        )?;
        tx.execute("DELETE FROM skill_tags WHERE tag = ?1", params![old])?;
        tx.commit()?;
        Ok(affected)
    }

    /// Globally remove a tag from every skill that carries it. Returns the ids
    /// of the affected skills so the caller can refresh their metadata.
    pub fn delete_tag(&self, name: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let affected: Vec<String> = {
            let mut stmt =
                conn.prepare("SELECT DISTINCT skill_id FROM skill_tags WHERE tag = ?1")?;
            let rows = stmt.query_map(params![name], |row| row.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        conn.execute("DELETE FROM skill_tags WHERE tag = ?1", params![name])?;
        Ok(affected)
    }

    // ── Audit log ──

    /// Append an audit entry. Best-effort: errors are swallowed so callers
    /// never have to wrap or propagate them. Auto-prunes as
    /// [`super::audit_policy`] says.
    pub fn log_audit(&self, draft: AuditDraft) {
        let _ = self.try_log_audit(draft);
    }

    /// [`Self::log_audit`] for a caller that acts only once the entry is
    /// recorded: written, or, while a transaction is open on the connection,
    /// journaled to be written when it ends ([`super::audit_log::record`]).
    /// An error means it is neither; pruning stays best effort.
    pub fn try_log_audit(&self, draft: AuditDraft) -> Result<()> {
        super::audit_log::record(self, draft)
    }

    /// Run `work` as one write, all or nothing (sm-2eo.2). On its own it is
    /// a `BEGIN IMMEDIATE` transaction: another connection, in this process
    /// or another, waits for it (up to the busy timeout) instead of acting on
    /// what it is about to change. Inside a transaction already open on this
    /// connection (the reindex's savepoint), it is a savepoint in that one,
    /// since SQLite cannot begin a transaction within a transaction, and the
    /// open one already holds the database's write lock or takes it with
    /// its first write.
    pub(crate) fn in_write_transaction<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("the database connection is poisoned"))?;
        if conn.is_autocommit() {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = work(&tx)?;
            tx.commit()?;
            Ok(value)
        } else {
            let savepoint = conn.savepoint_with_name("sm_audit")?;
            let value = work(&savepoint)?;
            savepoint.commit()?;
            Ok(value)
        }
    }

    /// Read the most recent audit entries (newest first), with every waiting
    /// one that can be written by now. When `limit` is `None`, returns
    /// everything.
    pub fn list_audit(&self, limit: Option<i64>) -> Result<Vec<AuditEntry>> {
        if let Err(err) = super::audit_log::flush(self) {
            log::warn!("cannot write the waiting audit rows yet: {err:#}");
        }
        let conn = self.conn.lock().unwrap();
        let sql = if limit.is_some() {
            "SELECT id, ts, action, skill_id, skill_name, tool, success, detail
             FROM audit_log ORDER BY id DESC LIMIT ?1"
        } else {
            "SELECT id, ts, action, skill_id, skill_name, tool, success, detail
             FROM audit_log ORDER BY id DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AuditEntry> {
            Ok(AuditEntry {
                id: row.get(0)?,
                ts: row.get(1)?,
                action: row.get(2)?,
                skill_id: row.get(3)?,
                skill_name: row.get(4)?,
                tool: row.get(5)?,
                success: row.get::<_, i32>(6)? != 0,
                detail: row.get(7)?,
            })
        };
        let rows = if let Some(n) = limit {
            stmt.query_map(params![n], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map([], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    /// Remove a single `deployments` row by exact ID without touching disk,
    /// preserving `skill_targets` whenever another surviving deployment for
    /// `(skill_id, target_id)` still exists (`CODEX-W8-W3-1`).
    ///
    /// When `mark_external_owned` is `false` (used for missing-record cleanup),
    /// no `target_entries` row is created on the absent slot.
    pub(crate) fn forget_deployment_db_only_preserving_siblings(
        &self,
        deployment_id: &str,
        mark_external_owned: bool,
    ) -> Result<Option<super::target_registry::DeploymentRecord>> {
        use super::target_registry::{
            bump_target_mutation_epoch_in_conn, record_explicit_entry_disposition_in_conn,
            DeploymentRecord, OwnershipClass, TargetKind, UserDisposition,
        };

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<DeploymentRecord> {
            Ok(DeploymentRecord {
                id: row.get(0)?,
                skill_id: row.get(1)?,
                target_id: row.get(2)?,
                relative_path: row.get(3)?,
                target_path: row.get(4)?,
                mode: row.get(5)?,
                enabled: row.get::<_, i32>(6)? != 0,
                status: row.get(7)?,
                synced_at: row.get(8)?,
                last_error: row.get(9)?,
                source_hash: row.get(10)?,
                deployed_tree_oid: row.get(11)?,
            })
        };

        self.in_write_transaction(|conn| {
            let existing: Option<(DeploymentRecord, String, String)> = conn
                .query_row(
                    "SELECT d.id, d.skill_id, d.target_id, d.relative_path, d.target_path,
                            d.mode, d.enabled, d.status, d.synced_at, d.last_error,
                            d.source_hash, d.deployed_tree_oid, t.kind, t.agent_key
                     FROM deployments d
                     INNER JOIN deployment_targets t ON t.id = d.target_id
                     WHERE d.id = ?1",
                    params![deployment_id],
                    |row| Ok((map_row(row)?, row.get(12)?, row.get(13)?)),
                )
                .optional()?;

            let Some((deployment, kind, agent_key)) = existing else {
                return Ok(None);
            };

            conn.execute(
                "DELETE FROM deployments WHERE id = ?1",
                params![deployment.id],
            )?;

            if kind == TargetKind::GlobalAgent.as_str() {
                let survivor: Option<DeploymentRecord> = conn
                    .query_row(
                        "SELECT id, skill_id, target_id, relative_path, target_path,
                                mode, enabled, status, synced_at, last_error,
                                source_hash, deployed_tree_oid
                         FROM deployments
                         WHERE skill_id = ?1 AND target_id = ?2
                         ORDER BY enabled DESC, COALESCE(synced_at, 0) DESC, id ASC
                         LIMIT 1",
                        params![deployment.skill_id, deployment.target_id],
                        map_row,
                    )
                    .optional()?;

                match survivor {
                    None => {
                        conn.execute(
                            "DELETE FROM skill_targets WHERE skill_id = ?1 AND tool = ?2",
                            params![deployment.skill_id, agent_key],
                        )?;
                    }
                    Some(surviving) => {
                        // Repoint legacy `skill_targets` only if it referenced the deleted row.
                        conn.execute(
                            "UPDATE skill_targets
                             SET id = ?1, target_path = ?2, mode = ?3, status = ?4,
                                 synced_at = ?5, last_error = ?6, source_hash = ?7
                             WHERE skill_id = ?8 AND tool = ?9
                               AND (id = ?10 OR target_path = ?11)",
                            params![
                                surviving.id,
                                surviving.target_path,
                                surviving.mode,
                                surviving.status,
                                surviving.synced_at,
                                surviving.last_error,
                                surviving.source_hash,
                                deployment.skill_id,
                                agent_key,
                                deployment.id,
                                deployment.target_path,
                            ],
                        )?;
                    }
                }
            }

            if mark_external_owned {
                let now = chrono::Utc::now().timestamp_millis();
                let entry_id = uuid::Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO target_entries (
                        id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                        ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                     )
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?9)
                     ON CONFLICT(target_id, relative_path) DO UPDATE SET
                        found_path = excluded.found_path,
                        ownership_class = excluded.ownership_class,
                        matched_skill_id = excluded.matched_skill_id,
                        user_disposition = excluded.user_disposition,
                        last_seen_at = excluded.last_seen_at",
                    params![
                        entry_id,
                        deployment.target_id,
                        deployment.relative_path,
                        deployment.target_path,
                        deployment.source_hash,
                        OwnershipClass::ThirdParty.as_str(),
                        deployment.skill_id,
                        UserDisposition::ExternalOwned.as_str(),
                        now,
                    ],
                )?;
                let saved_entry_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM target_entries WHERE target_id = ?1 AND relative_path = ?2",
                        params![deployment.target_id, deployment.relative_path],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = saved_entry_id {
                    record_explicit_entry_disposition_in_conn(
                        conn,
                        &id,
                        UserDisposition::ExternalOwned,
                    )?;
                }
            }

            bump_target_mutation_epoch_in_conn(conn, &deployment.target_id)?;
            Ok(Some(deployment))
        })
    }
}

#[cfg(test)]
mod audit_log_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn log_audit_appends_and_lists_newest_first() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();

        store.log_audit(AuditDraft::new("install").skill("id1", "first").ok());
        store.log_audit(AuditDraft::new("install").skill("id2", "second").ok());
        store.log_audit(
            AuditDraft::new("remove")
                .skill("id1", "first")
                .fail("missing"),
        );

        let entries = store.list_audit(None).unwrap();
        assert_eq!(entries.len(), 3);
        // Newest first
        assert_eq!(entries[0].action, "remove");
        assert!(!entries[0].success);
        assert_eq!(entries[0].detail.as_deref(), Some("missing"));
        assert_eq!(entries[2].action, "install");
        assert_eq!(entries[2].skill_name.as_deref(), Some("first"));
    }

    #[test]
    fn log_audit_respects_limit() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        for i in 0..5 {
            store.log_audit(AuditDraft::new("sync").detail(format!("{i}")).ok());
        }
        let entries = store.list_audit(Some(2)).unwrap();
        assert_eq!(entries.len(), 2);
        // Newest first — latest detail is "4".
        assert_eq!(entries[0].detail.as_deref(), Some("4"));
    }
}

#[cfg(test)]
mod setting_update_tests {
    use super::*;
    use tempfile::tempdir;

    /// `update_setting` uses the forms `get_setting` and `set_setting` use: a
    /// sensitive value reaches the change decrypted and is stored encrypted.
    #[test]
    fn an_update_sees_a_sensitive_setting_decrypted_and_stores_it_encrypted() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.set_setting("proxy_url", "http://old.example:8080").unwrap();

        let seen = store
            .update_setting("proxy_url", |current| {
                let new_value = Some("http://new.example:8080".to_string());
                Ok::<_, std::convert::Infallible>((new_value, current))
            })
            .unwrap()
            .unwrap();

        assert_eq!(seen.as_deref(), Some("http://old.example:8080"));
        assert_eq!(
            store.get_setting("proxy_url").unwrap().as_deref(),
            Some("http://new.example:8080")
        );
        let stored: String = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = 'proxy_url'", [], |row| row.get(0))
            .unwrap();
        assert!(crypto::is_encrypted(&stored));
    }

    #[test]
    fn a_failed_update_writes_nothing_and_frees_the_connection() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let outcome = store
            .update_setting("sync_mode", |_| Err::<(Option<String>, ()), _>("refused"))
            .unwrap();

        assert_eq!(outcome, Err("refused"));
        assert_eq!(store.get_setting("sync_mode").unwrap().as_deref(), Some("copy"));
        store.set_setting("sync_mode", "symlink").unwrap();
        assert_eq!(store.get_setting("sync_mode").unwrap().as_deref(), Some("symlink"));
    }

    #[test]
    fn an_update_with_no_new_value_leaves_the_stored_one() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.set_setting("sync_mode", "copy").unwrap();

        let seen = store
            .update_setting("sync_mode", |current| {
                Ok::<_, std::convert::Infallible>((None, current))
            })
            .unwrap()
            .unwrap();

        assert_eq!(seen.as_deref(), Some("copy"));
        assert_eq!(store.get_setting("sync_mode").unwrap().as_deref(), Some("copy"));
    }
}

#[cfg(test)]
mod scenario_membership_tests {
    use super::*;
    use crate::core::sync_metadata::ScenarioSkillMetaFile;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn sample_skill(id: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: format!("/tmp/{id}"),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    fn membership(scenario_id: &str, skill_id: &str) -> ScenarioSkillMetaFile {
        let mut tools = BTreeMap::new();
        tools.insert("ToolA".to_string(), true);
        ScenarioSkillMetaFile {
            schema_version: 1,
            scenario_id: scenario_id.to_string(),
            skill_id: skill_id.to_string(),
            sort_order: 0,
            tools,
        }
    }

    #[test]
    fn skips_memberships_referencing_missing_skill_or_scenario() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();

        store.insert_scenario(&ScenarioRecord {
            id: "s1".to_string(),
            name: "S1".to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        })
        .unwrap();
        store.upsert_skill(&sample_skill("k1")).unwrap();

        let memberships = vec![
            membership("s1", "k1"),       // valid
            membership("s1", "ghost"),    // skill missing
            membership("ghost-s", "k1"),  // scenario missing
        ];

        // Must not panic with a FOREIGN KEY constraint failure.
        store
            .replace_scenario_memberships_from_metadata(&memberships)
            .unwrap();

        assert_eq!(store.get_skill_ids_for_scenario("s1").unwrap(), vec!["k1"]);
        assert_eq!(
            store.get_enabled_tools_for_scenario_skill("s1", "k1").unwrap(),
            vec!["ToolA"]
        );
        assert!(store
            .get_enabled_tools_for_scenario_skill("ghost-s", "k1")
            .unwrap()
            .is_empty());
    }

    /// `ensure_scenario_skill_tool_defaults` seeds the per-preset *intent*
    /// flag only: `skill_targets`, the actual deployment table, must stay
    /// untouched and independent of the flag. The toggle UI used to read the
    /// flag as "synced", reporting preset membership edits as green
    /// checks (#384).
    #[test]
    fn tool_defaults_seed_enabled_flags_without_deployments() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();

        store
            .insert_scenario(&ScenarioRecord {
                id: "s1".to_string(),
                name: "S1".to_string(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.upsert_skill(&sample_skill("k1")).unwrap();
        store.add_skill_to_scenario("s1", "k1").unwrap();

        store
            .ensure_scenario_skill_tool_defaults(
                "s1",
                "k1",
                &["ToolA".to_string(), "ToolB".to_string()],
            )
            .unwrap();

        let toggles = store.get_scenario_skill_tool_toggles("s1", "k1").unwrap();
        assert_eq!(toggles.len(), 2);
        assert!(toggles.iter().all(|toggle| toggle.enabled));
        // Membership is a DB edit only: no `skill_targets` deployment rows.
        assert!(store.get_targets_for_skill("k1").unwrap().is_empty());

        // The deployment fact lives in `skill_targets` and stays independent
        // from the flag: one tool deployed, the other merely enabled.
        store
            .insert_target(&SkillTargetRecord {
                id: "t1".to_string(),
                skill_id: "k1".to_string(),
                tool: "ToolA".to_string(),
                target_path: "/tmp/agent/ToolA/k1".to_string(),
                mode: "copy".to_string(),
                status: "ok".to_string(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        assert_eq!(
            store
                .get_targets_for_skill("k1")
                .unwrap()
                .into_iter()
                .map(|target| target.tool)
                .collect::<Vec<_>>(),
            vec!["ToolA".to_string()]
        );
    }
}

impl SkillStore {
    /// Every skill, as [`Self::get_all_skills`] reads them, but a row that
    /// cannot be read is an error, never left out: the health report and
    /// the contacts kept for installed sources must not miss one (sm-2eo.7).
    pub(crate) fn get_all_skills_strict(&self) -> Result<Vec<SkillRecord>> {
        let conn = self.conn.lock().unwrap();
        all_skills_strict(&conn)
    }
}

fn all_skills_strict(conn: &Connection) -> Result<Vec<SkillRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, description, source_type, source_ref, source_ref_resolved, source_subpath,
                source_branch, source_revision, remote_revision, central_path, content_hash, enabled,
                created_at, updated_at, status, update_status, last_checked_at, last_check_error
         FROM skills ORDER BY name",
    )?;
    let skills = stmt
        .query_map([], map_skill_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(skills)
}

/// The skills in the database at `db_path`, read strictly without opening a
/// store: no migration runs and nothing is written (sm-2eo.7).
pub(crate) fn skills_in(db_path: &Path) -> Result<Vec<SkillRecord>> {
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    all_skills_strict(&conn)
}

fn map_skill_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillRecord> {
    Ok(SkillRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        source_type: row.get(3)?,
        source_ref: row.get(4)?,
        source_ref_resolved: row.get(5)?,
        source_subpath: row.get(6)?,
        source_branch: row.get(7)?,
        source_revision: row.get(8)?,
        remote_revision: row.get(9)?,
        central_path: row.get(10)?,
        content_hash: row.get(11)?,
        enabled: row.get::<_, i32>(12)? != 0,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        status: row.get(15)?,
        update_status: row.get(16)?,
        last_checked_at: row.get(17)?,
        last_check_error: row.get(18)?,
    })
}

#[cfg(test)]
mod tag_tests {
    use super::*;
    use tempfile::tempdir;

    fn skill(id: &str) -> SkillRecord {
        SkillRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            source_type: "import".to_string(),
            source_ref: None,
            source_ref_resolved: None,
            source_subpath: None,
            source_branch: None,
            source_revision: None,
            remote_revision: None,
            central_path: format!("/tmp/{id}"),
            content_hash: None,
            enabled: true,
            created_at: 1,
            updated_at: 1,
            status: "ok".to_string(),
            update_status: "local_only".to_string(),
            last_checked_at: None,
            last_check_error: None,
        }
    }

    #[test]
    fn rename_tag_updates_all_and_merges_into_existing() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.insert_skill(&skill("a")).unwrap();
        store.insert_skill(&skill("b")).unwrap();
        store.set_tags_for_skill("a", &["old".into()]).unwrap();
        // b already carries the target name, so the rename must merge, not dup.
        store
            .set_tags_for_skill("b", &["old".into(), "new".into()])
            .unwrap();

        let mut affected = store.rename_tag("old", "new").unwrap();
        affected.sort();
        assert_eq!(affected, vec!["a".to_string(), "b".to_string()]);

        assert_eq!(store.get_all_tags().unwrap(), vec!["new".to_string()]);
        let map = store.get_tags_map().unwrap();
        assert_eq!(map.get("a").unwrap(), &vec!["new".to_string()]);
        assert_eq!(map.get("b").unwrap(), &vec!["new".to_string()]);
    }

    #[test]
    fn rename_tag_to_itself_is_noop_not_delete() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.insert_skill(&skill("a")).unwrap();
        store.set_tags_for_skill("a", &["keep".into()]).unwrap();

        let affected = store.rename_tag("keep", "keep").unwrap();
        assert_eq!(affected, vec!["a".to_string()]);
        // The tag must survive a self-rename, not be wiped.
        assert_eq!(store.get_all_tags().unwrap(), vec!["keep".to_string()]);
    }

    #[test]
    fn delete_tag_removes_from_all_skills() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        store.insert_skill(&skill("a")).unwrap();
        store.insert_skill(&skill("b")).unwrap();
        store
            .set_tags_for_skill("a", &["keep".into(), "drop".into()])
            .unwrap();
        store.set_tags_for_skill("b", &["drop".into()]).unwrap();

        let mut affected = store.delete_tag("drop").unwrap();
        affected.sort();
        assert_eq!(affected, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(store.get_all_tags().unwrap(), vec!["keep".to_string()]);
        let map = store.get_tags_map().unwrap();
        assert_eq!(map.get("a").unwrap(), &vec!["keep".to_string()]);
        assert!(map.get("b").is_none());
    }
}

#[cfg(test)]
mod active_scenario_tests {
    use super::*;
    use tempfile::tempdir;

    fn scenario(id: &str) -> ScenarioRecord {
        ScenarioRecord {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            icon: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        }
    }

    /// A client that closes the preset it read as active leaves the mark of a
    /// preset another client applied since (sm-sxw).
    #[test]
    fn a_conditional_clear_leaves_a_mark_naming_another_preset() {
        let tmp = tempdir().unwrap();
        let store = SkillStore::new(&tmp.path().join("test.db")).unwrap();
        for id in ["closed", "applied"] {
            store.insert_scenario(&scenario(id)).unwrap();
        }

        store.set_active_scenario("applied").unwrap();
        store.clear_active_scenario_if("closed").unwrap();
        let active = store.get_active_scenario_id().unwrap();
        assert_eq!(active.as_deref(), Some("applied"));

        store.clear_active_scenario_if("applied").unwrap();
        assert_eq!(store.get_active_scenario_id().unwrap(), None);
    }

    #[test]
    fn signoff_open_read_only_survives_mid_copy_wal_checkpoint_and_keeps_zero_shm_when_quiescent() {
        let tmp = tempdir().unwrap();

        // Build a WAL DB with a committed marker kept in `-wal` (uncheckpointed).
        let live_dir = tmp.path().join("live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_db = live_dir.join("skills-manager.db");
        let live_store = SkillStore::new(&live_db).unwrap();
        let reader_conn = Connection::open(&live_db).unwrap();
        reader_conn
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM settings;")
            .unwrap();
        live_store
            .set_setting("signoff_r214_marker", "committed_in_wal")
            .unwrap();
        let live_wal = sidecar_path(&live_db, "-wal");
        let live_shm = sidecar_path(&live_db, "-shm");
        assert!(live_wal.exists() && std::fs::metadata(&live_wal).unwrap().len() > 0);
        assert!(live_shm.exists(), "active WAL session should hold -shm");

        // (a) Active WAL DB (`-shm` exists): `open_read_only` uses `VACUUM INTO`
        //     and reads the committed WAL marker cleanly.
        {
            let ro_active = SkillStore::open_read_only(&live_db).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir = ro_active
                    ._ro_snapshot_dir
                    .as_ref()
                    .expect("open_read_only must own private snapshot tempdir");
                assert_eq!(
                    std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
                    0o700,
                    "read-only snapshot tempdir must be 0700 on Unix"
                );
            }
            assert_eq!(
                ro_active
                    .get_setting("signoff_r214_marker")
                    .unwrap()
                    .as_deref(),
                Some("committed_in_wal"),
                "active WAL open_read_only must observe WAL-committed marker"
            );
        }

        // Snapshot ONLY `.db` + `.db-wal` (NO `.db-shm`) into two clean directories.
        let checkpoint_dir = tmp.path().join("mid-copy-checkpoint");
        let quiescent_dir = tmp.path().join("quiescent-wal-only");
        std::fs::create_dir_all(&checkpoint_dir).unwrap();
        std::fs::create_dir_all(&quiescent_dir).unwrap();
        for dir in [&checkpoint_dir, &quiescent_dir] {
            std::fs::copy(&live_db, dir.join("skills-manager.db")).unwrap();
            std::fs::copy(&live_wal, dir.join("skills-manager.db-wal")).unwrap();
        }
        let _ = reader_conn.execute_batch("ROLLBACK;");
        drop(reader_conn);
        drop(live_store);

        // (b) Inject a SQLite WAL checkpoint (`PRAGMA wal_checkpoint(TRUNCATE)`)
        //     right after the first `.db` copy and before `.db-wal` copy:
        //     `open_read_only` must detect the mid-copy checkpoint, retry, and
        //     still observe the pre-existing committed marker!
        let checkpoint_db = checkpoint_dir.join("skills-manager.db");
        assert!(!sidecar_path(&checkpoint_db, "-shm").exists());
        let mut fired = false;
        {
            let _hook = on_after_ro_main_copy(move |path| {
                if !fired {
                    fired = true;
                    let ckpt_conn = Connection::open(path)?;
                    ckpt_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
                    drop(ckpt_conn);
                }
                Ok(())
            });
            let ro_after_ckpt = SkillStore::open_read_only(&checkpoint_db).unwrap();
            assert_eq!(
                ro_after_ckpt
                    .get_setting("signoff_r214_marker")
                    .unwrap()
                    .as_deref(),
                Some("committed_in_wal"),
                "open_read_only must survive a WAL checkpoint between main-file and WAL copy"
            );
        }

        // (c) Quiescent WAL-only DB (`.db` + `.db-wal`, no `.db-shm`):
        //     reads the WAL-committed marker while creating ZERO `-shm` sidecar!
        let quiescent_db = quiescent_dir.join("skills-manager.db");
        assert!(!sidecar_path(&quiescent_db, "-shm").exists());
        {
            let ro_quiescent = SkillStore::open_read_only(&quiescent_db).unwrap();
            assert_eq!(
                ro_quiescent
                    .get_setting("signoff_r214_marker")
                    .unwrap()
                    .as_deref(),
                Some("committed_in_wal"),
                "quiescent WAL-only open_read_only must read WAL-committed marker"
            );
        }
        assert!(
            !sidecar_path(&quiescent_db, "-shm").exists(),
            "quiescent WAL-only open_read_only must not create -shm in --skills-root"
        );
    }

    #[test]
    fn open_read_only_migrates_disposable_v10_snapshot_without_touching_live_db() {
        let _scratch = crate::core::central_repo::Scratch::new();
        let tmp = tempdir().unwrap();
        let live_dir = tmp.path().join("v10-live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_db = live_dir.join("skills-manager.db");

        // Create a real v10-schema SQLite database (target_entries lacks
        // `owner_hint` and `link_target`, `discovered_skills` has a legacy row,
        // and `PRAGMA user_version = 10`).
        {
            let seed_store = SkillStore::new(&live_db).unwrap();
            drop(seed_store);

            let conn = Connection::open(&live_db).unwrap();
            conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON;")
                .unwrap();
            conn.execute_batch(
                r#"
                DROP TABLE target_entries;
                CREATE TABLE target_entries (
                    id TEXT PRIMARY KEY,
                    target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
                    relative_path TEXT NOT NULL,
                    found_path TEXT NOT NULL,
                    frontmatter_name TEXT,
                    fingerprint TEXT,
                    ownership_class TEXT NOT NULL,
                    matched_skill_id TEXT REFERENCES skills(id) ON DELETE SET NULL,
                    user_disposition TEXT NOT NULL DEFAULT 'inbox',
                    first_seen_at INTEGER NOT NULL,
                    last_seen_at INTEGER NOT NULL,
                    UNIQUE(target_id, relative_path)
                );

                INSERT INTO deployment_targets (
                    id, kind, agent_key, instance_key, project_id, display_name,
                    skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
                    sync_mode_override, auto_link_identical, discovery_source,
                    enabled, hidden, created_at, updated_at
                ) VALUES (
                    'global:claude_code', 'global_agent', 'claude_code', NULL, NULL, 'Claude Code',
                    'C:\Users\me\.claude\skills', 'c:/users/me/.claude/skills', NULL, 0,
                    NULL, 0, 'builtin', 1, 0, 10, 10
                );

                INSERT INTO target_entries (
                    id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                    ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                ) VALUES (
                    'entry-v10', 'global:claude_code', 'local-skill', 'C:\Users\me\.claude\skills\local-skill',
                    'local-skill', 'fp-1', 'agent_authored', NULL, 'inbox', 50, 60
                );

                INSERT INTO discovered_skills (id, tool, found_path, name_guess, fingerprint, found_at)
                VALUES ('disc-v10', 'openclaw', 'C:\Users\me\.openclaw\skills\stale', 'stale', 'fp-stale', 10);

                PRAGMA user_version = 10;
                "#,
            )
            .unwrap();
        }

        // Remove `.secret.key` if `SkillStore::new` created it so we can assert
        // `open_read_only` creates zero files or sidecars in `live_dir`.
        let _ = std::fs::remove_file(live_dir.join(".secret.key"));

        let dir_inventory = |dir: &Path| -> Vec<(String, u64)> {
            let mut entries: Vec<(String, u64)> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (
                        e.file_name().to_string_lossy().to_string(),
                        e.metadata().unwrap().len(),
                    )
                })
                .collect();
            entries.sort();
            entries
        };
        let inventory_before = dir_inventory(&live_dir);

        // Open read-only snapshot and execute current v11 entry queries.
        let ro_store = SkillStore::open_read_only(&live_db).unwrap();
        let entries = ro_store.list_target_entries(None).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "entry-v10");
        assert_eq!(entries[0].owner_hint, None);
        assert_eq!(entries[0].link_target, None);

        let inbox =
            crate::commands::inbox::list_inbox_items_internal(&ro_store, None, false, false)
                .unwrap();
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(inbox.items[0].id, "entry-v10");

        // Snapshot connection must remain read-only (`PRAGMA query_only = ON`).
        assert!(
            ro_store.set_setting("should_fail", "1").is_err(),
            "open_read_only snapshot must enforce PRAGMA query_only = ON"
        );
        drop(ro_store);

        // Live database directory and file contents must be completely untouched.
        assert_eq!(dir_inventory(&live_dir), inventory_before);

        let verify_conn = Connection::open_with_flags(
            &live_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let live_version: u32 = verify_conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(live_version, 10, "live DB user_version must remain 10");

        let live_disc_count: i64 = verify_conn
            .query_row("SELECT COUNT(*) FROM discovered_skills", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            live_disc_count, 1,
            "live DB discovered_skills rows must remain intact"
        );

        let has_owner_hint = verify_conn
            .prepare("PRAGMA table_info(target_entries)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .iter()
            .any(|col| col == "owner_hint");
        assert!(
            !has_owner_hint,
            "live v10 DB target_entries must not have owner_hint added"
        );
    }

    #[test]
    fn r2_02_open_read_only_handles_os_readonly_v10_db_preserving_source() {
        struct RestoreWritableGuard(PathBuf);
        impl Drop for RestoreWritableGuard {
            fn drop(&mut self) {
                if let Ok(meta) = std::fs::metadata(&self.0) {
                    let mut perms = meta.permissions();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        perms.set_mode(perms.mode() | 0o600);
                    }
                    #[cfg(not(unix))]
                    {
                        perms.set_readonly(false);
                    }
                    let _ = std::fs::set_permissions(&self.0, perms);
                }
            }
        }

        let _scratch = crate::core::central_repo::Scratch::new();
        let tmp = tempdir().unwrap();
        let live_dir = tmp.path().join("v10-ro-live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_db = live_dir.join("skills-manager.db");

        {
            let seed_store = SkillStore::new(&live_db).unwrap();
            drop(seed_store);

            let conn = Connection::open(&live_db).unwrap();
            conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON;")
                .unwrap();
            conn.execute_batch(
                r#"
                DROP TABLE target_entries;
                CREATE TABLE target_entries (
                    id TEXT PRIMARY KEY,
                    target_id TEXT NOT NULL REFERENCES deployment_targets(id) ON DELETE CASCADE,
                    relative_path TEXT NOT NULL,
                    found_path TEXT NOT NULL,
                    frontmatter_name TEXT,
                    fingerprint TEXT,
                    ownership_class TEXT NOT NULL,
                    matched_skill_id TEXT REFERENCES skills(id) ON DELETE SET NULL,
                    user_disposition TEXT NOT NULL DEFAULT 'inbox',
                    first_seen_at INTEGER NOT NULL,
                    last_seen_at INTEGER NOT NULL,
                    UNIQUE(target_id, relative_path)
                );
                INSERT INTO deployment_targets (
                    id, kind, agent_key, instance_key, project_id, display_name,
                    skills_dir, normalized_skills_dir, disabled_dir, recursive_scan,
                    sync_mode_override, auto_link_identical, discovery_source,
                    enabled, hidden, created_at, updated_at
                ) VALUES (
                    'shared:user_agents', 'shared_dir', 'agents_shared', NULL, NULL,
                    'Shared User Agents', '/tmp/shared-ro', '/tmp/shared-ro', NULL, 0,
                    NULL, 0, 'builtin', 1, 0, 1000, 1000
                );
                INSERT INTO target_entries (
                    id, target_id, relative_path, found_path, frontmatter_name, fingerprint,
                    ownership_class, matched_skill_id, user_disposition, first_seen_at, last_seen_at
                ) VALUES (
                    'entry-v10-ro', 'shared:user_agents', 'demo-skill', '/tmp/shared-ro/demo-skill',
                    'demo-skill', 'fp-ro', 'agent_authored', NULL, 'inbox', 1000, 1000
                );
                INSERT INTO discovered_skills (
                    id, tool, found_path, name_guess, fingerprint, found_at
                ) VALUES (
                    'disc-v10-ro', 'claude_code', '/tmp/claude/demo', 'demo', 'fp-ro', 1000
                );
                PRAGMA user_version = 10;
                "#,
            )
            .unwrap();
        }
        let _ = std::fs::remove_file(live_dir.join(".secret.key"));

        let _restore_guard = RestoreWritableGuard(live_db.clone());
        {
            let mut perms = std::fs::metadata(&live_db).unwrap().permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(0o444);
            }
            #[cfg(not(unix))]
            {
                perms.set_readonly(true);
            }
            std::fs::set_permissions(&live_db, perms).unwrap();
        }
        assert!(
            std::fs::metadata(&live_db).unwrap().permissions().readonly(),
            "source v10 DB fixture must be marked OS read-only"
        );

        let bytes_before = std::fs::read(&live_db).unwrap();
        let mut names_before: Vec<String> = std::fs::read_dir(&live_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names_before.sort();

        let ro_store = SkillStore::open_read_only(&live_db)
            .expect("open_read_only must migrate a private owner-writable copy of an OS read-only v10 DB");
        let entries = ro_store.list_target_entries(None).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "entry-v10-ro");
        assert_eq!(entries[0].owner_hint, None);
        assert_eq!(entries[0].link_target, None);

        let inbox =
            crate::commands::inbox::list_inbox_items_internal(&ro_store, None, false, false)
                .unwrap();
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(inbox.items[0].id, "entry-v10-ro");
        assert!(ro_store.set_setting("ro_check", "1").is_err());
        drop(ro_store);

        // Source DB remains read-only, byte-identical, user_version=10, discovered_skills intact.
        assert!(std::fs::metadata(&live_db).unwrap().permissions().readonly());
        assert_eq!(std::fs::read(&live_db).unwrap(), bytes_before);
        let mut names_after: Vec<String> = std::fs::read_dir(&live_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names_after.sort();
        assert_eq!(names_after, names_before);

        let verify_conn = Connection::open_with_flags(
            &live_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let version: u32 = verify_conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 10);
        let disc_count: i64 = verify_conn
            .query_row("SELECT COUNT(*) FROM discovered_skills", [], |r| r.get(0))
            .unwrap();
        assert_eq!(disc_count, 1);
    }
}
