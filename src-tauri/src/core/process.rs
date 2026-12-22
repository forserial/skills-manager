//! A generic child-process helper: a hidden command, plus a watched run with
//! streamed stdout, a deadline, cancellation and a process-tree kill.
//!
//! Modelled on `git_fetcher::run_git_watched`, which stays git-only and
//! untouched. The differences that matter here:
//!
//! - stdout is streamed line by line to the caller while the child runs,
//!   because agent CLIs report progress there;
//! - cancel and timeout kill the whole process tree, not just the direct
//!   child. An agent CLI launched through `node` or a batch shim has children
//!   of its own, and `Child::kill` alone would leave them running.

use std::ffi::OsStr;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the watch loop checks cancel, the deadline and the child.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How much stderr is kept. The rest is read and dropped so the child never
/// blocks on a full pipe.
const STDERR_CAP: usize = 64 * 1024;

/// How much stdout [`run_output_bounded`] keeps. The rest is drained and
/// dropped so a noisy child never blocks on a full OS pipe buffer.
pub(crate) const BOUNDED_STDOUT_CAP: usize = 256 * 1024;

/// Poll step for short-lived bounded probes (keeps fast commands responsive
/// without spinning the CPU).
const BOUNDED_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Maximum wall-clock time [`run_output_bounded`] spends tearing down a timed-out
/// child tree and reaping the direct child before handing any lingering reap to
/// a detached reaper thread (`CODEX-SMA9X-4`).
pub(crate) const BOUNDED_CLEANUP_ALLOWANCE: Duration = Duration::from_millis(400);

/// Raw output captured by [`run_output_bounded`].
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when stdout exceeded the capture cap and trailing bytes were
    /// drained and discarded (`CODEX-SMA9X-5`, `AGY-SMA9X-2`).
    pub stdout_truncated: bool,
    /// Non-`Interrupted` I/O error encountered while reading stdout, if any.
    pub stdout_io_error: Option<String>,
    /// True when the child exited but stdout did not reach EOF before the
    /// single shared wall-clock deadline elapsed (for example, a descendant
    /// inherited the write end of stdout).
    pub drain_timed_out: bool,
}

/// How long to wait, after the child exits, for its output pipes to close. A
/// grandchild that inherited the pipes can hold them open forever; past this
/// the remaining output is abandoned rather than hanging the caller.
pub(crate) const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// A `Command` that never flashes a console window on Windows, and does not
/// leak the AppImage's bundled libraries into the child on Linux. Same policy
/// as `git_command()`, for any program.
pub fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPDIR").is_some() {
        cmd.env_remove("LD_LIBRARY_PATH");
    }
    cmd
}

/// How a watched child ended, when it ended on its own.
#[derive(Debug, Clone)]
pub struct ExitInfo {
    /// The exit code, or `None` when the child was ended by a signal.
    pub code: Option<i32>,
    pub success: bool,
    /// The first [`STDERR_CAP`] bytes of stderr, lossily decoded.
    pub stderr: String,
}

#[derive(Debug)]
pub enum ProcessError {
    /// The child could not be started. `NotFound` means the program does not
    /// exist; on Windows, `InvalidInput` is also how std refuses arguments it
    /// cannot pass safely through a `.cmd`/`.bat` file.
    Spawn(std::io::Error),
    /// The cancel flag was raised; the process tree was killed.
    Cancelled,
    /// The deadline passed; the process tree was killed.
    TimedOut(Duration),
    /// Waiting on the child failed; the process tree was killed.
    Wait(std::io::Error),
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to start process: {e}"),
            Self::Cancelled => write!(f, "process cancelled"),
            Self::TimedOut(d) => write!(f, "process timed out after {}s", d.as_secs()),
            Self::Wait(e) => write!(f, "failed to wait for process: {e}"),
        }
    }
}

impl std::error::Error for ProcessError {}

/// Run `cmd` to completion under a cancel flag and a deadline.
///
/// `stdin_bytes`, when given, is written to the child's stdin from a separate
/// thread and stdin is then closed; otherwise stdin is null. Each stdout line
/// (without its line ending) is passed to `on_stdout_line` on the calling
/// thread as soon as it arrives. stderr is collected and returned.
///
/// On cancel or timeout the whole process tree is killed before returning:
/// `taskkill /T /F` on Windows, the child's own process group on Unix.
pub fn run_watched<F: FnMut(&str)>(
    mut cmd: Command,
    stdin_bytes: Option<Vec<u8>>,
    cancel: &Arc<AtomicBool>,
    timeout: Duration,
    mut on_stdout_line: F,
) -> Result<ExitInfo, ProcessError> {
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so the whole tree can be killed at once.
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(ProcessError::Spawn)?;

    if let (Some(bytes), Some(mut stdin)) = (stdin_bytes, child.stdin.take()) {
        // A thread, so a child that writes a lot before reading its input
        // cannot deadlock against us. Dropping `stdin` closes it.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }

    let (line_tx, line_rx) = mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || read_lines(stdout, line_tx));
    } else {
        drop(line_tx);
    }
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let _ = stderr_tx.send(read_capped(stderr, STDERR_CAP));
        });
    } else {
        drop(stderr_tx);
    }

    let deadline = Instant::now().checked_add(timeout);
    let mut stdout_open = true;

    let status = loop {
        if stdout_open {
            match line_rx.recv_timeout(POLL_INTERVAL) {
                Ok(line) => {
                    on_stdout_line(&line);
                    while let Ok(line) = line_rx.try_recv() {
                        on_stdout_line(&line);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => stdout_open = false,
            }
        } else {
            std::thread::sleep(POLL_INTERVAL);
        }

        if cancel.load(Ordering::SeqCst) {
            kill_tree(&mut child);
            return Err(ProcessError::Cancelled);
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    kill_tree(&mut child);
                    return Err(ProcessError::TimedOut(timeout));
                }
            }
            Err(e) => {
                kill_tree(&mut child);
                return Err(ProcessError::Wait(e));
            }
        }
    };

    // The child is gone; whatever it wrote is already in the pipe. Drain it,
    // but do not wait forever on a grandchild that kept the pipe open.
    let drain_deadline = Instant::now() + DRAIN_GRACE;
    while stdout_open {
        let now = Instant::now();
        if now >= drain_deadline {
            log::warn!("process exited but its stdout stayed open; remaining output dropped");
            break;
        }
        match line_rx.recv_timeout((drain_deadline - now).min(POLL_INTERVAL)) {
            Ok(line) => on_stdout_line(&line),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => stdout_open = false,
        }
    }
    let stderr_wait = drain_deadline
        .saturating_duration_since(Instant::now())
        .max(POLL_INTERVAL);
    let stderr = stderr_rx.recv_timeout(stderr_wait).unwrap_or_default();

    Ok(ExitInfo {
        code: status.code(),
        success: status.success(),
        stderr,
    })
}

fn read_lines(stdout: impl Read, tx: mpsc::Sender<String>) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                    break;
                }
            }
        }
    }
}

struct PipeReadResult {
    bytes: Vec<u8>,
    truncated: bool,
    io_error: Option<String>,
}

/// Run `cmd` to completion under a single wall-clock deadline covering spawn,
/// execution, and pipe collection, returning raw (un-decoded) stdout/stderr
/// bytes plus completeness metadata (`CODEX-SMA9X-4`, `CODEX-SMA9X-5`).
///
/// Stdin is attached to null; stdout and stderr are drained concurrently on
/// background reader threads (capped in memory, drained to EOF, retrying
/// `Interrupted`) so the child cannot deadlock on a full OS pipe buffer.
/// If `timeout` expires before exit, cleanup runs under a bounded allowance
/// ([`BOUNDED_CLEANUP_ALLOWANCE`]) with a direct-child fallback and detached
/// reap handoff so callers and locks are never wedged.
pub fn run_output_bounded(
    cmd: Command,
    timeout: Duration,
) -> Result<BoundedOutput, ProcessError> {
    run_output_bounded_with_cap(cmd, timeout, BOUNDED_STDOUT_CAP)
}

pub(crate) fn run_output_bounded_with_cap(
    cmd: Command,
    timeout: Duration,
    stdout_cap: usize,
) -> Result<BoundedOutput, ProcessError> {
    run_output_bounded_with_options(
        cmd,
        timeout,
        stdout_cap,
        BOUNDED_CLEANUP_ALLOWANCE,
        None::<fn(u32, Instant)>,
    )
}

#[cfg(windows)]
struct WindowsJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WindowsJobGuard {
    /// Attach `child` to a Job Object configured with
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so terminating or closing the job
    /// kills the entire descendant tree atomically in the kernel without
    /// spawning `taskkill.exe` (`CODEX-SMA9X-4`).
    fn assign(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        // SAFETY: Win32 kernel32 Job Object creation with null attributes/name.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: POD Win32 struct zero-initialized before setting LimitFlags.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok_limit = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok_limit == 0 {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        let ok_assign = unsafe { AssignProcessToJobObject(handle, child.as_raw_handle()) };
        if ok_assign == 0 {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(Self { handle })
    }

    fn terminate_and_close(mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        if !self.handle.is_null() {
            // SAFETY: Valid owned Job Object handle; terminates all processes in the job.
            unsafe {
                TerminateJobObject(self.handle, 1);
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            // SAFETY: Closes owned Job Object handle (also kills remaining members via KILL_ON_JOB_CLOSE).
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

pub(crate) fn run_output_bounded_with_options<K>(
    mut cmd: Command,
    timeout: Duration,
    stdout_cap: usize,
    cleanup_allowance: Duration,
    custom_tree_killer: Option<K>,
) -> Result<BoundedOutput, ProcessError>
where
    K: FnOnce(u32, Instant),
{
    let deadline = Instant::now().checked_add(timeout);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(ProcessError::Spawn)?;
    #[cfg(windows)]
    let job_guard = WindowsJobGuard::assign(&child);

    let (stdout_tx, stdout_rx) = mpsc::channel::<PipeReadResult>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let _ = stdout_tx.send(read_bytes_capped_status(stdout, stdout_cap));
        });
    } else {
        drop(stdout_tx);
    }

    let (stderr_tx, stderr_rx) = mpsc::channel::<PipeReadResult>();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let _ = stderr_tx.send(read_bytes_capped_status(stderr, STDERR_CAP));
        });
    } else {
        drop(stderr_tx);
    }

    let mut stdout_done: Option<Option<PipeReadResult>> = None;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if deadline.is_some_and(|d| now >= d) {
                    kill_tree_bounded(
                        child,
                        #[cfg(windows)]
                        job_guard,
                        cleanup_allowance,
                        custom_tree_killer,
                    );
                    return Err(ProcessError::TimedOut(timeout));
                }
                let step = deadline
                    .map(|d| d.saturating_duration_since(now).min(BOUNDED_POLL_INTERVAL))
                    .unwrap_or(BOUNDED_POLL_INTERVAL);
                if stdout_done.is_none() {
                    match stdout_rx.recv_timeout(step) {
                        Ok(res) => stdout_done = Some(Some(res)),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => stdout_done = Some(None),
                    }
                } else {
                    std::thread::sleep(step);
                }
            }
            Err(e) => {
                kill_tree_bounded(
                    child,
                    #[cfg(windows)]
                    job_guard,
                    cleanup_allowance,
                    custom_tree_killer,
                );
                return Err(ProcessError::Wait(e));
            }
        }
    };

    // Reuse the single elapsed deadline for pipe collection instead of granting
    // a fresh grace window after `timeout` (`CODEX-SMA9X-4`, `CODEX-SMA9X-5`).
    let (stdout, stdout_truncated, stdout_io_error, drain_timed_out) = match stdout_done {
        Some(Some(res)) => (res.bytes, res.truncated, res.io_error, false),
        Some(None) => (Vec::new(), false, None, true),
        None => {
            let wait = deadline
                .map(|d| d.saturating_duration_since(Instant::now()))
                .unwrap_or(DRAIN_GRACE);
            match stdout_rx.recv_timeout(wait) {
                Ok(res) => (res.bytes, res.truncated, res.io_error, false),
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                    (Vec::new(), false, None, true)
                }
            }
        }
    };

    let stderr_wait = deadline
        .map(|d| d.saturating_duration_since(Instant::now()))
        .unwrap_or(DRAIN_GRACE);
    let stderr = match stderr_rx.recv_timeout(stderr_wait) {
        Ok(res) => res.bytes,
        Err(_) => Vec::new(),
    };

    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stdout_io_error,
        drain_timed_out,
    })
}

fn read_bytes_capped_status(mut source: impl Read, cap: usize) -> PipeReadResult {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut io_error = None;
    let mut chunk = [0u8; 8192];
    loop {
        match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                let take = n.min(room);
                if take > 0 {
                    kept.extend_from_slice(&chunk[..take]);
                }
                if take < n {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                io_error = Some(err.to_string());
                break;
            }
        }
    }
    PipeReadResult {
        bytes: kept,
        truncated,
        io_error,
    }
}

fn read_capped(source: impl Read, cap: usize) -> String {
    String::from_utf8_lossy(&read_bytes_capped_status(source, cap).bytes).into_owned()
}

fn reap_child_in_background(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("sm-child-reaper".to_string())
        .spawn(move || {
            let _ = child.kill();
            let _ = child.wait();
        });
}

/// Wait on `helper` until `deadline`; if it stalls past `deadline`, terminate it
/// (and its job tree on Windows) and transfer reaping to a detached worker so
/// cleanup never blocks indefinitely.
#[cfg(any(windows, test))]
pub(crate) fn run_cleanup_helper_bounded(mut cmd: Command, deadline: Instant) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut helper) = cmd.spawn() else {
        return;
    };
    #[cfg(windows)]
    let helper_job = WindowsJobGuard::assign(&helper);
    loop {
        match helper.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    #[cfg(windows)]
                    if let Some(job) = helper_job {
                        job.terminate_and_close();
                    }
                    let _ = helper.kill();
                    reap_child_in_background(helper);
                    return;
                }
                let step = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(10));
                std::thread::sleep(step);
            }
            Err(_) => {
                #[cfg(windows)]
                if let Some(job) = helper_job {
                    job.terminate_and_close();
                }
                let _ = helper.kill();
                reap_child_in_background(helper);
                return;
            }
        }
    }
}

fn default_bounded_tree_kill(pid: u32, helper_deadline: Instant) {
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let taskkill = std::path::Path::new(&system_root)
            .join("System32")
            .join("taskkill.exe");
        let mut cmd = hidden_command(taskkill);
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        run_cleanup_helper_bounded(cmd, helper_deadline);
    }
    #[cfg(unix)]
    {
        let _ = helper_deadline;
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if let Ok(pgid) = i32::try_from(pid) {
            // SAFETY: plain libc call; negative PID targets the process group
            // the child leads (`cmd.process_group(0)`).
            unsafe {
                kill(-pgid, SIGKILL);
            }
        }
    }
}

/// Bounded tree kill with Job Object termination (Windows), direct-child
/// fallback, and explicit reap ownership transfer (`CODEX-SMA9X-4`). Never
/// blocks callers past `allowance`.
fn kill_tree_bounded<K>(
    mut child: Child,
    #[cfg(windows)] job_guard: Option<WindowsJobGuard>,
    allowance: Duration,
    custom_tree_killer: Option<K>,
) where
    K: FnOnce(u32, Instant),
{
    let cleanup_start = Instant::now();
    let cleanup_deadline = cleanup_start + allowance;
    let helper_budget = allowance
        .checked_mul(2)
        .map(|d| d / 3)
        .unwrap_or(allowance)
        .min(Duration::from_millis(250));
    let helper_deadline = cleanup_start + helper_budget;

    // `child` is still unreaped, so its PID / PGID cannot have been reused.
    if let Some(custom_killer) = custom_tree_killer {
        custom_killer(child.id(), helper_deadline);
    }

    #[cfg(windows)]
    {
        if let Some(job) = job_guard {
            job.terminate_and_close();
        } else {
            default_bounded_tree_kill(child.id(), helper_deadline);
        }
    }
    #[cfg(not(windows))]
    {
        default_bounded_tree_kill(child.id(), helper_deadline);
    }

    // Direct-child fallback regardless of tree-kill helper outcome.
    let _ = child.kill();

    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                let now = Instant::now();
                if now >= cleanup_deadline {
                    reap_child_in_background(child);
                    return;
                }
                let step = cleanup_deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(10));
                std::thread::sleep(step);
            }
            Err(_) => {
                reap_child_in_background(child);
                return;
            }
        }
    }
}

/// Kill `child` and everything it started, then reap it.
///
/// The child is still unreaped when this runs, so its PID (and on Unix its
/// process-group ID) cannot have been reused by an unrelated process. On
/// Unix only a child spawned as a process-group leader takes its group with
/// it; any other child is killed alone.
pub(crate) fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let taskkill = std::path::Path::new(&system_root)
            .join("System32")
            .join("taskkill.exe");
        let _ = hidden_command(taskkill)
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if let Ok(pgid) = i32::try_from(child.id()) {
            // SAFETY: plain libc call; a negative PID addresses the process
            // group the child leads (it was spawned with process_group(0)).
            unsafe {
                kill(-pgid, SIGKILL);
            }
        }
    }
    // The direct child, in case the tree kill did not reach it.
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A shell running `script`: `cmd /D /S /C "<script>"` on Windows, `sh -c`
    /// elsewhere. The script reaches cmd verbatim (`raw_arg`), so it can carry
    /// its own quotes.
    pub(crate) fn shell(script: &str) -> Command {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut cmd = hidden_command("cmd");
            cmd.args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{script}\""));
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = hidden_command("sh");
            cmd.arg("-c").arg(script);
            cmd
        }
    }

    fn never() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    const PROBE_ENV: &str = "SKILLS_MANAGER_PROCESS_TREE_PROBE";
    const PROBE_PID_FILE_ENV: &str = "SKILLS_MANAGER_PROCESS_TREE_PROBE_PID_FILE";

    /// Not a real test: the process-tree tests below run this binary again,
    /// filtered to this function, as a grandchild that reports its PID and
    /// then sleeps. Without the environment variable it does nothing.
    #[test]
    fn process_tree_probe() {
        if std::env::var_os(PROBE_ENV).is_none() {
            return;
        }
        let pid = std::process::id();
        if let Some(pid_file) = std::env::var_os(PROBE_PID_FILE_ENV) {
            let _ = std::fs::write(pid_file, pid.to_string());
        }
        println!("PROBE_PID={pid}");
        std::thread::sleep(Duration::from_secs(60));
    }

    /// A shell that starts the probe as its child, so the probe is the
    /// grandchild of whoever runs the shell. On Unix the trailing `; true`
    /// stops `sh` from exec'ing the probe in place of itself.
    fn shell_with_probe_grandchild() -> Command {
        let exe = std::env::current_exe().unwrap();
        let filter = concat!(module_path!(), "::process_tree_probe")
            .split_once("::")
            .unwrap()
            .1;
        #[cfg(windows)]
        let script = format!(
            "\"{}\" --exact {filter} --nocapture --test-threads=1",
            exe.display()
        );
        #[cfg(not(windows))]
        let script = format!(
            "'{}' --exact {filter} --nocapture --test-threads=1; true",
            exe.display()
        );
        let mut cmd = shell(&script);
        cmd.env(PROBE_ENV, "1");
        cmd
    }

    /// libtest prints "test <name> ... " without a newline before the test
    /// runs, so the marker can arrive mid-line.
    fn probe_pid(line: &str) -> Option<u32> {
        let (_, pid) = line.split_once("PROBE_PID=")?;
        pid.trim().parse().ok()
    }

    fn process_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let out = hidden_command("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
        }
        #[cfg(unix)]
        {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // SAFETY: signal 0 only checks that the PID exists.
            unsafe { kill(pid as i32, 0) == 0 }
        }
    }

    /// Wait briefly for `pid` to disappear: the kill is synchronous, but the
    /// OS may take a moment to tear the process down.
    fn gone_within(pid: u32, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if !process_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        !process_alive(pid)
    }

    #[test]
    fn stdout_lines_are_streamed_while_the_child_runs() {
        #[cfg(windows)]
        let script = "echo first& ping -n 3 127.0.0.1 >nul& echo second";
        #[cfg(not(windows))]
        let script = "echo first; sleep 2; echo second";

        let mut seen: Vec<(String, Instant)> = Vec::new();
        let exit = run_watched(
            shell(script),
            None,
            &never(),
            Duration::from_secs(30),
            |line| seen.push((line.to_string(), Instant::now())),
        )
        .unwrap();

        assert!(exit.success);
        let lines: Vec<&str> = seen.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(lines, ["first", "second"]);
        // Delivered as they were written, not all at the end.
        let gap = seen[1].1.duration_since(seen[0].1);
        assert!(gap >= Duration::from_secs(1), "lines arrived {gap:?} apart");
    }

    #[test]
    fn stdin_is_fed_and_exit_code_and_stderr_are_reported() {
        #[cfg(windows)]
        let script = "sort& echo oops 1>&2& exit /b 3";
        #[cfg(not(windows))]
        let script = "sort; echo oops >&2; exit 3";

        let mut lines = Vec::new();
        let exit = run_watched(
            shell(script),
            Some(b"banana\ncherry\napple\n".to_vec()),
            &never(),
            Duration::from_secs(30),
            |line| lines.push(line.to_string()),
        )
        .unwrap();

        assert_eq!(lines, ["apple", "banana", "cherry"]);
        assert_eq!(exit.code, Some(3));
        assert!(!exit.success);
        assert_eq!(exit.stderr.trim(), "oops");
    }

    #[test]
    fn a_missing_program_is_a_spawn_error_not_a_hang() {
        let started = Instant::now();
        let err = run_watched(
            hidden_command("skills-manager-no-such-program-4f1c"),
            Some(b"ignored".to_vec()),
            &never(),
            Duration::from_secs(30),
            |_| {},
        )
        .unwrap_err();
        match err {
            ProcessError::Spawn(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
            other => panic!("expected a spawn error, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancel_kills_the_whole_process_tree() {
        let cancel = never();
        let grandchild = Mutex::new(None);
        let started = Instant::now();
        let result = run_watched(
            shell_with_probe_grandchild(),
            None,
            &cancel,
            Duration::from_secs(120),
            |line| {
                if let Some(pid) = probe_pid(line) {
                    *grandchild.lock().unwrap() = Some(pid);
                    cancel.store(true, Ordering::SeqCst);
                }
            },
        );

        assert!(
            matches!(result, Err(ProcessError::Cancelled)),
            "expected Cancelled, got {result:?}"
        );
        // The probe sleeps 60 s; returning well before that means we did not
        // wait for it.
        assert!(started.elapsed() < Duration::from_secs(45));
        let pid = grandchild
            .lock()
            .unwrap()
            .expect("the probe never reported its PID");
        assert!(
            gone_within(pid, Duration::from_secs(5)),
            "grandchild {pid} survived the cancel"
        );
    }

    #[test]
    fn timeout_kills_the_whole_process_tree() {
        let grandchild = Mutex::new(None);
        let started = Instant::now();
        let result = run_watched(
            shell_with_probe_grandchild(),
            None,
            &never(),
            Duration::from_secs(8),
            |line| {
                if let Some(pid) = probe_pid(line) {
                    *grandchild.lock().unwrap() = Some(pid);
                }
            },
        );

        assert!(
            matches!(result, Err(ProcessError::TimedOut(d)) if d == Duration::from_secs(8)),
            "expected TimedOut, got {result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(45));
        let pid = grandchild
            .lock()
            .unwrap()
            .expect("the probe never reported its PID before the timeout");
        assert!(
            gone_within(pid, Duration::from_secs(5)),
            "grandchild {pid} survived the timeout"
        );
    }

    const BOUNDED_PROBE_MODE_ENV: &str = "SKILLS_MANAGER_BOUNDED_OUTPUT_PROBE_MODE";

    /// Helper test entry invoked as a child process by the `run_output_bounded`
    /// tests below so raw bytes, >64 KiB concurrent stdout+stderr, exact-cap,
    /// cap+1 mid-name splits, and inherited open pipes are exercised identically
    /// across Windows, Linux, and macOS without shell encoding quirks.
    #[test]
    fn bounded_output_probe_child() {
        let Some(mode) = std::env::var(BOUNDED_PROBE_MODE_ENV).ok() else {
            return;
        };
        match mode.as_str() {
            "raw_utf16le" => {
                let mut bytes = vec![0xFFu8, 0xFE];
                for ch in "openclaw\r\nfreehand\r\n".encode_utf16() {
                    bytes.extend_from_slice(&ch.to_le_bytes());
                }
                let _ = std::io::stdout().write_all(&bytes);
                let _ = std::io::stdout().flush();
            }
            "large_concurrent" => {
                // Write >64 KiB to BOTH stdout and stderr concurrently to prove
                // concurrent reader threads prevent pipe buffer deadlocks.
                let err_handle = std::thread::spawn(|| {
                    let payload = vec![b'E'; 96 * 1024];
                    let _ = std::io::stderr().write_all(&payload);
                    let _ = std::io::stderr().flush();
                });
                let out_payload = vec![b'O'; 100 * 1024];
                let _ = std::io::stdout().write_all(&out_payload);
                let _ = std::io::stdout().flush();
                let _ = err_handle.join();
            }
            "exact_cap" => {
                let cap: usize = std::env::var("SKILLS_MANAGER_BOUNDED_PROBE_CAP")
                    .unwrap()
                    .parse()
                    .unwrap();
                let payload = vec![b'a'; cap];
                let _ = std::io::stdout().write_all(&payload);
                let _ = std::io::stdout().flush();
            }
            "cap_plus_one_split" => {
                // Fill up to `cap - 6`, then write `Ubuntu-24.04\r\n` so slicing
                // at `cap` would leave a bogus trailing `Ubuntu` token.
                let cap: usize = std::env::var("SKILLS_MANAGER_BOUNDED_PROBE_CAP")
                    .unwrap()
                    .parse()
                    .unwrap();
                let line = b"alpha\n";
                let mut buf = Vec::with_capacity(cap + 16);
                while buf.len() + line.len() <= cap.saturating_sub(6) {
                    buf.extend_from_slice(line);
                }
                while buf.len() < cap.saturating_sub(6) {
                    buf.push(b'\n');
                }
                buf.extend_from_slice(b"Ubuntu-24.04\r\n");
                let _ = std::io::stdout().write_all(&buf);
                let _ = std::io::stdout().flush();
            }
            "inherit_open_pipe" => {
                // Spawn a sleeping child that inherits our stdout handle, record
                // its PID so the test can clean it up, then exit 0 immediately!
                let exe = std::env::current_exe().unwrap();
                let filter = concat!(module_path!(), "::process_tree_probe")
                    .split_once("::")
                    .unwrap()
                    .1;
                let mut child_cmd = hidden_command(exe);
                child_cmd
                    .args(["--exact", filter, "--nocapture", "--test-threads=1"])
                    .env(PROBE_ENV, "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::null());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    // Put the sleeper in its own process group so `kill(-sleeper_pid, SIGKILL)`
                    // targets the sleeper's actual PGID rather than the exited parent's PGID
                    // (`CODEX-SMA9X-R2-1`).
                    child_cmd.process_group(0);
                }
                if let Some(pid_file) = std::env::var_os(PROBE_PID_FILE_ENV) {
                    child_cmd.env(PROBE_PID_FILE_ENV, pid_file);
                }
                let _ = child_cmd.spawn();
            }
            _ => {}
        }
    }

    fn bounded_probe_command(mode: &str) -> Command {
        let exe = std::env::current_exe().unwrap();
        let filter = concat!(module_path!(), "::bounded_output_probe_child")
            .split_once("::")
            .unwrap()
            .1;
        let mut cmd = hidden_command(exe);
        cmd.args(["--exact", filter, "--nocapture", "--test-threads=1"])
            .env(BOUNDED_PROBE_MODE_ENV, mode);
        cmd
    }

    #[test]
    fn run_output_bounded_captures_raw_bytes_and_kills_process_tree_on_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("probe.pid");
        let mut cmd = shell_with_probe_grandchild();
        cmd.env(PROBE_PID_FILE_ENV, &pid_file);

        let started = Instant::now();
        let result = run_output_bounded(cmd, Duration::from_secs(4));
        assert!(
            matches!(result, Err(ProcessError::TimedOut(d)) if d == Duration::from_secs(4)),
            "expected TimedOut(4s), got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "bounded run must abort promptly instead of waiting 60s; took {:?}",
            started.elapsed()
        );
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild should have recorded its PID before timeout")
            .trim()
            .parse()
            .unwrap();
        assert!(
            gone_within(pid, Duration::from_secs(5)),
            "grandchild {pid} survived run_output_bounded timeout"
        );
    }

    #[test]
    fn run_output_bounded_preserves_raw_utf16le_nul_bytes_and_drains_large_stdout_stderr() {
        // 1. Raw UTF-16LE with BOM and embedded NUL bytes preserved verbatim.
        let raw_out =
            run_output_bounded(bounded_probe_command("raw_utf16le"), Duration::from_secs(15))
                .expect("raw_utf16le probe should succeed");
        assert!(raw_out.status.success());
        assert!(!raw_out.stdout_truncated);
        assert!(raw_out.stdout_io_error.is_none());
        assert!(!raw_out.drain_timed_out);
        let mut expected = vec![0xFFu8, 0xFE];
        for ch in "openclaw\r\nfreehand\r\n".encode_utf16() {
            expected.extend_from_slice(&ch.to_le_bytes());
        }
        // libtest adds its own banner around stdout; verify the exact raw
        // UTF-16LE NUL-bearing byte sequence appears intact without lossy UTF-8 conversion.
        assert!(
            raw_out
                .stdout
                .windows(expected.len())
                .any(|w| w == expected.as_slice()),
            "raw UTF-16LE bytes must be preserved verbatim without lossy decoding"
        );

        // 2. Concurrent >64 KiB stdout + >64 KiB stderr drains cleanly without pipe deadlock.
        let large_out = run_output_bounded(
            bounded_probe_command("large_concurrent"),
            Duration::from_secs(15),
        )
        .expect("large concurrent stdout+stderr must drain without deadlock");
        assert!(large_out.status.success());
        assert!(!large_out.stdout_truncated);
        assert!(large_out.stdout.len() >= 100 * 1024);
        assert_eq!(large_out.stderr.len(), STDERR_CAP);
    }

    #[test]
    fn run_output_bounded_reports_exact_cap_clean_and_cap_plus_one_truncated() {
        // Use a custom cap on a small predictable payload via direct pipe reader
        // AND via a real child process with `run_output_bounded_with_cap`.
        let exact_bytes = vec![b'x'; 256 * 1024];
        let exact_res = read_bytes_capped_status(std::io::Cursor::new(&exact_bytes), 256 * 1024);
        assert_eq!(exact_res.bytes.len(), 256 * 1024);
        assert!(!exact_res.truncated, "exact cap must NOT set truncated");
        assert!(exact_res.io_error.is_none());

        let over_bytes = vec![b'x'; 256 * 1024 + 1];
        let over_res = read_bytes_capped_status(std::io::Cursor::new(&over_bytes), 256 * 1024);
        assert_eq!(over_res.bytes.len(), 256 * 1024);
        assert!(over_res.truncated, "cap + 1 must set truncated");
        assert!(over_res.io_error.is_none());

        // Real child exceeding cap (mid-name split of `Ubuntu-24.04\r\n` at cap).
        let mut cmd = bounded_probe_command("cap_plus_one_split");
        cmd.env("SKILLS_MANAGER_BOUNDED_PROBE_CAP", "262144");
        let out = run_output_bounded_with_cap(cmd, Duration::from_secs(15), 262_144)
            .expect("over-cap child must still drain cleanly without deadlock");
        assert!(out.status.success());
        assert!(
            out.stdout_truncated,
            "child exceeding 256 KiB cap must set stdout_truncated=true"
        );
        assert_eq!(out.stdout.len(), 262_144);
    }

    #[test]
    fn read_bytes_capped_retries_interrupted_and_surfaces_io_error() {
        struct FlakyReader {
            steps: Vec<std::io::Result<Vec<u8>>>,
            pos: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.steps.len() {
                    return Ok(0);
                }
                let step = std::mem::replace(&mut self.steps[self.pos], Ok(Vec::new()));
                self.pos += 1;
                match step {
                    Ok(bytes) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Err(e) => Err(e),
                }
            }
        }

        // 1. Interrupted errors are retried cleanly until EOF.
        let retry_reader = FlakyReader {
            steps: vec![
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "ein1")),
                Ok(b"open".to_vec()),
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "ein2")),
                Ok(b"claw\n".to_vec()),
            ],
            pos: 0,
        };
        let ok = read_bytes_capped_status(retry_reader, 1024);
        assert_eq!(ok.bytes, b"openclaw\n");
        assert!(!ok.truncated);
        assert!(ok.io_error.is_none());

        // 2. Non-Interrupted I/O fault is recorded distinctly instead of treated as clean EOF.
        let fault_reader = FlakyReader {
            steps: vec![
                Ok(b"openclaw\n".to_vec()),
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe read fault")),
            ],
            pos: 0,
        };
        let err = read_bytes_capped_status(fault_reader, 1024);
        assert!(
            err.io_error
                .as_deref()
                .is_some_and(|m| m.contains("pipe read fault")),
            "expected recorded io_error, got: {:?}",
            err.io_error
        );
    }

    #[test]
    fn run_output_bounded_marks_drain_timed_out_when_descendant_holds_stdout_open() {
        struct SleeperCleanupGuard {
            pid_file: std::path::PathBuf,
            cleaned_pid: Option<u32>,
        }

        impl SleeperCleanupGuard {
            fn kill_pid(pid: u32) {
                #[cfg(unix)]
                {
                    extern "C" {
                        fn kill(pid: i32, sig: i32) -> i32;
                    }
                    const SIGKILL: i32 = 9;
                    if let Ok(ip) = i32::try_from(pid) {
                        // SAFETY: sleeper was placed in its own process group (`process_group(0)`);
                        // signal both the group and direct PID for deterministic teardown.
                        unsafe {
                            kill(-ip, SIGKILL);
                            kill(ip, SIGKILL);
                        }
                    }
                }
                #[cfg(windows)]
                {
                    default_bounded_tree_kill(pid, Instant::now() + Duration::from_secs(2));
                }
            }

            fn read_pid_with_wait(&self, limit: Duration) -> Option<u32> {
                let until = Instant::now() + limit;
                loop {
                    if let Ok(raw) = std::fs::read_to_string(&self.pid_file) {
                        if let Ok(pid) = raw.trim().parse::<u32>() {
                            return Some(pid);
                        }
                    }
                    if Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }

            fn cleanup_and_assert_gone(&mut self) {
                let pid = self
                    .read_pid_with_wait(Duration::from_secs(1))
                    .expect("inherited-pipe sleeper must write its PID receipt");
                Self::kill_pid(pid);
                self.cleaned_pid = Some(pid);
                assert!(
                    gone_within(pid, Duration::from_secs(5)),
                    "test cleanup must terminate inherited-pipe sleeper {pid}"
                );
            }
        }

        impl Drop for SleeperCleanupGuard {
            fn drop(&mut self) {
                if self.cleaned_pid.is_none() {
                    if let Some(pid) = self.read_pid_with_wait(Duration::from_millis(200)) {
                        Self::kill_pid(pid);
                    }
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("leaked-pipe.pid");
        let mut sleeper_guard = SleeperCleanupGuard {
            pid_file: pid_file.clone(),
            cleaned_pid: None,
        };
        let mut cmd = bounded_probe_command("inherit_open_pipe");
        cmd.env(PROBE_PID_FILE_ENV, &pid_file);

        let started = Instant::now();
        let out = run_output_bounded(cmd, Duration::from_secs(3))
            .expect("parent exited 0; should return BoundedOutput with drain_timed_out");
        let elapsed = started.elapsed();

        assert!(out.status.success());
        assert!(
            out.drain_timed_out,
            "descendant holding stdout open past deadline must set drain_timed_out=true"
        );
        assert!(
            elapsed < Duration::from_secs(12),
            "must share single deadline instead of blocking 60s; took {elapsed:?}"
        );

        sleeper_guard.cleanup_and_assert_gone();
    }

    #[test]
    fn run_output_bounded_stalled_and_failing_cleanup_helpers_remain_bounded_and_unblock_second_caller()
    {
        #[cfg(windows)]
        let slow_child_script = "ping -n 61 127.0.0.1 >nul";
        #[cfg(not(windows))]
        let slow_child_script = "sleep 60";

        // 1. Stalled cleanup helper (sleeps 60s) is aborted within cleanup allowance,
        //    direct child fallback still kills & reaps the child promptly.
        let started_stalled = Instant::now();
        let stalled_res = run_output_bounded_with_options(
            shell(slow_child_script),
            Duration::from_millis(150),
            BOUNDED_STDOUT_CAP,
            Duration::from_millis(350),
            Some(|_pid, helper_deadline| {
                run_cleanup_helper_bounded(shell(slow_child_script), helper_deadline);
            }),
        );
        assert!(
            matches!(stalled_res, Err(ProcessError::TimedOut(d)) if d == Duration::from_millis(150)),
            "expected TimedOut, got {stalled_res:?}"
        );
        assert!(
            started_stalled.elapsed() < Duration::from_secs(8),
            "stalled cleanup helper must not stall caller; took {:?}",
            started_stalled.elapsed()
        );

        // 2. Failing cleanup helper (exits non-zero without killing anything) still
        //    falls back to direct child kill & reap cleanly.
        #[cfg(windows)]
        let fail_helper_script = "exit /b 1";
        #[cfg(not(windows))]
        let fail_helper_script = "exit 1";

        let started_failing = Instant::now();
        let failing_res = run_output_bounded_with_options(
            shell(slow_child_script),
            Duration::from_millis(150),
            BOUNDED_STDOUT_CAP,
            Duration::from_millis(350),
            Some(|_pid, helper_deadline| {
                run_cleanup_helper_bounded(shell(fail_helper_script), helper_deadline);
            }),
        );
        assert!(
            matches!(failing_res, Err(ProcessError::TimedOut(d)) if d == Duration::from_millis(150)),
            "expected TimedOut, got {failing_res:?}"
        );
        assert!(
            started_failing.elapsed() < Duration::from_secs(8),
            "failing cleanup helper must not stall caller; took {:?}",
            started_failing.elapsed()
        );

        // 3. A second caller progresses immediately without being wedged.
        #[cfg(windows)]
        let fast_script = "echo ok";
        #[cfg(not(windows))]
        let fast_script = "printf 'ok\\n'";
        let second = run_output_bounded(shell(fast_script), Duration::from_secs(5))
            .expect("second caller must succeed immediately after bounded cleanup");
        assert!(second.status.success());
        assert_eq!(String::from_utf8_lossy(&second.stdout).trim(), "ok");
    }
}
