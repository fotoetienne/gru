//! Per-minion advisory lockfile for defence-in-depth against duplicate agent
//! subprocesses.
//!
//! The registry-level check in `session_claim::check_and_claim_session` is the
//! primary mechanism that prevents two processes from running an agent against
//! the same minion session. This module adds a kernel-enforced advisory lock
//! that holds for the lifetime of the owning process, so any future registry
//! bug (bad mode transition, stale PID not detected, concurrent write race in
//! the JSON file) still cannot produce two live agent subprocesses for the
//! same minion.
//!
//! Acquire the lock in the three process entry points that spawn an agent:
//!   - `fix::run_worker` (the background worker for `gru do`) — acquired at
//!     the top of the worker function, *before* any registry interaction, so
//!     contention short-circuits with `EXIT_ALREADY_RUNNING` without mutating
//!     any shared state.
//!   - `resume::check_resumption_preconditions` (for `gru resume`) — acquired
//!     *before* the registry claim, then carried through `ResumeContext` into
//!     `run_resume_pipeline` so the guard lives for the full pipeline.
//!   - `attach::handle_attach`, just before spawning the interactive agent —
//!     acquired *after* the registry claim (so the `mode == Autonomous`
//!     auto-stop branch can dislodge a running owner before retrying).
//!
//! The lock is released automatically on normal exit, panic, or SIGKILL — the
//! kernel drops the file lock when the fd is closed, so no shutdown handler is
//! required.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt;

use crate::session_claim::SessionClaimError;
use crate::workspace::Workspace;

/// Environment variable carrying the inherited lock fd from launcher to worker.
pub(crate) const INHERITED_LOCK_FD_ENV: &str = "GRU_MINION_LOCK_FD";

/// Lock fd passed by the launcher, captured once at startup.
#[cfg(unix)]
static INHERITED_FD: std::sync::OnceLock<std::os::unix::io::RawFd> = std::sync::OnceLock::new();

/// Reads and clears [`INHERITED_LOCK_FD_ENV`] once at startup. Call it from
/// `main` before the runtime starts (clearing an env var is not thread-safe).
/// Clearing keeps the fd number out of agent subprocesses and nested `gru`
/// calls; `spawn_worker` also strips the variable from every child it spawns
/// without a handoff.
pub(crate) fn capture_inherited_fd_from_env() {
    #[cfg(unix)]
    if let Some(v) = std::env::var_os(INHERITED_LOCK_FD_ENV) {
        // Safe here: called before the runtime (or any thread) exists. Clearing
        // keeps the fd number out of agent subprocesses and nested `gru` calls.
        std::env::remove_var(INHERITED_LOCK_FD_ENV);
        if let Some(fd) = v.to_str().and_then(|s| s.parse().ok()) {
            let _ = INHERITED_FD.set(fd);
        }
    }
}

/// The fd captured by [`capture_inherited_fd_from_env`], if any.
#[cfg(unix)]
pub(crate) fn captured_inherited_fd() -> Option<std::os::unix::io::RawFd> {
    INHERITED_FD.get().copied()
}

/// Path of the cleanup-marker lockfile that sits beside `<id>.lock`.
fn cleanup_marker_path(lock_file: &Path) -> PathBuf {
    lock_file.with_extension("cleanup")
}

/// Who, if anyone, holds a minion's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockState {
    /// Nobody holds it.
    Free,
    /// A launcher, worker, resume or attach process holds it (live owner).
    Owner,
    /// `gru clean` holds it while deleting the minion.
    Cleanup,
}

/// Classifies the holder of `minion_id`'s lock. Fails closed to `Owner`.
pub(crate) fn lock_state(minion_id: &str) -> LockState {
    match Workspace::global() {
        Ok(ws) => lock_state_in_dir(ws.state(), minion_id),
        Err(_) => LockState::Owner,
    }
}

/// Test-friendly variant of [`lock_state`].
pub(crate) fn lock_state_in_dir(state_dir: &Path, minion_id: &str) -> LockState {
    if !is_held_in_dir(state_dir, minion_id) {
        return LockState::Free;
    }
    // `gru clean` holds a second flock on `<id>.cleanup` alongside the main
    // lock. Probe it with a shared lock; never read file contents (a held
    // exclusive lock blocks reads on Windows). Fail closed to `Owner`.
    let tagged = match lock_path(state_dir, minion_id)
        .map(|p| cleanup_marker_path(&p))
        .map(|p| OpenOptions::new().read(true).open(p))
    {
        Ok(Ok(f)) => match FileExt::try_lock_shared(&f) {
            Ok(()) => {
                let _ = FileExt::unlock(&f);
                false
            }
            // Only genuine contention proves cleanup holds the marker; any
            // other error (e.g. ENOLCK) conservatively keeps `Owner`.
            Err(e) => is_lock_contention(&e),
        },
        // Missing or unreadable marker: no cleanup in progress.
        Ok(Err(_)) | Err(_) => false,
    };
    if tagged {
        LockState::Cleanup
    } else {
        LockState::Owner
    }
}

/// Subdirectory under `~/.gru/state/` holding per-minion lockfiles.
const MINION_LOCKS_SUBDIR: &str = "minions";

/// Attempts at taking the exclusive lock before reporting contention.
const ACQUIRE_ATTEMPTS: u32 = 5;
/// Delay between exclusive-lock attempts.
const ACQUIRE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Rejects minion IDs containing characters that could escape the lock directory.
///
/// Any `/`, `\`, or `..` in an ID would let a caller (corrupt registry entry,
/// hand-passed `--worker` flag) write a lockfile outside `<state>/minions/`.
/// Mirrors the same defence applied to minion IDs in `workspace::archive_dir`.
fn validate_minion_id(minion_id: &str) -> io::Result<()> {
    if minion_id.is_empty()
        || minion_id.contains('/')
        || minion_id.contains('\\')
        || minion_id.contains("..")
        || minion_id.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Minion ID '{minion_id}' contains invalid characters"),
        ));
    }
    Ok(())
}

/// Computes the lockfile path `<state>/minions/<minion_id>.lock`.
///
/// Callers must have validated `minion_id` via [`validate_minion_id`] first —
/// this function performs a final containment check but does not re-validate
/// characters.
fn lock_path(state_dir: &Path, minion_id: &str) -> io::Result<PathBuf> {
    let minions_dir = state_dir.join(MINION_LOCKS_SUBDIR);
    let path = minions_dir.join(format!("{minion_id}.lock"));

    // Belt-and-braces containment check: refuse any joined path whose components
    // include `..`, since a lexical `starts_with` alone would accept
    // `minions/../escape.lock`. Done on the constructed path (no filesystem
    // touch) so traversal is caught before we open anything.
    use std::path::Component;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Minion lock path would escape {}", minions_dir.display()),
        ));
    }
    if !path.starts_with(&minions_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Minion lock path would escape {}", minions_dir.display()),
        ));
    }
    Ok(path)
}

/// Path of `minion_id`'s lockfile, which its owner keeps open.
pub(crate) fn lock_file(minion_id: &str) -> Result<PathBuf> {
    validate_minion_id(minion_id)?;
    let ws = Workspace::global().context("Failed to initialize workspace for minion lock")?;
    Ok(lock_path(ws.state(), minion_id)?)
}

/// RAII guard holding an exclusive advisory lock on a per-minion lockfile.
///
/// When this guard is dropped the kernel releases the lock (via fd close).
/// Holding the fd is what enforces the lock — callers should keep this guard
/// alive for as long as they own the minion's agent process.
pub(crate) struct MinionLock {
    // Declared first so it is released *before* `file`: a new owner must never
    // see the main lock free while a stale cleanup marker is still held.
    _cleanup_marker: Option<File>,
    // Held only for its Drop impl / underlying fd; not otherwise accessed.
    #[allow(dead_code)]
    file: File,
    minion_id: String,
    path: PathBuf,
}

impl MinionLock {
    /// Attempts to acquire an exclusive non-blocking lock on
    /// `~/.gru/state/minions/<minion_id>.lock`.
    ///
    /// Returns [`SessionClaimError::LockContention`] if another process
    /// already holds the lock. The separate variant (distinct from
    /// [`SessionClaimError::AlreadyRunning`]) avoids fabricating a
    /// registry mode we don't know, and keeps the `mode == Autonomous`
    /// branching in `handle_attach` bound strictly to the registry-level
    /// claim. Other IO failures propagate as [`anyhow::Error`].
    ///
    /// On contention this retries for about 80ms (`ACQUIRE_ATTEMPTS` x
    /// `ACQUIRE_RETRY_DELAY`) before giving up, so a short-lived probe by
    /// `gru clean` (see [`is_held`]) isn't mistaken for a duplicate owner.
    /// Callers that report contention (e.g. via `session_claim`) see that
    /// added delay.
    ///
    /// The retry does not cover `gru clean` *removing* the minion: it then
    /// holds the exclusive lock across status checks, deletion and the
    /// registry update, which can take seconds. A worker, resume or attach in
    /// that window gets `LockContention`, which is the intended outcome.
    pub(crate) fn try_acquire(minion_id: &str) -> Result<Self> {
        let ws = Workspace::global().context("Failed to initialize workspace for minion lock")?;
        Self::try_acquire_in_dir(ws.state(), minion_id)
    }

    /// Test-friendly variant that acquires the lock under an explicit state
    /// directory rather than the global workspace. Used by unit tests to
    /// avoid clashing with the real `~/.gru/state/minions/`.
    pub(crate) fn try_acquire_in_dir(state_dir: &Path, minion_id: &str) -> Result<Self> {
        Self::acquire_untagged(state_dir, minion_id)
    }

    /// Takes the lock on behalf of `gru clean`, plus a second "cleanup marker"
    /// lock on `<id>.cleanup`, so probes ([`lock_state_in_dir`]) can tell a
    /// cleanup claim from a live owner. The marker is a separate file held with
    /// its own flock: it is never stale (released on drop or process exit),
    /// readable on every platform, and published atomically with respect to
    /// the lock itself. Fails (releasing the main lock) if the marker can't be
    /// taken.
    pub(crate) fn try_acquire_for_cleanup(minion_id: &str) -> Result<Self> {
        let ws = Workspace::global().context("Failed to initialize workspace for minion lock")?;
        Self::try_acquire_for_cleanup_in_dir(ws.state(), minion_id)
    }

    /// Test-friendly variant of [`Self::try_acquire_for_cleanup`].
    pub(crate) fn try_acquire_for_cleanup_in_dir(
        state_dir: &Path,
        minion_id: &str,
    ) -> Result<Self> {
        // Take the main lock first, then the marker. The reverse order would
        // hold the marker while retrying the main lock, making a live owner
        // look like `Cleanup` (the dangerous misclassification: it can
        // authorize a duplicate worker). With main-first, the only transient
        // misread is a cleanup briefly looking like an `Owner` between the two
        // acquires or while releasing, which fails safe (`AlreadyRunning`).
        let mut lock = Self::try_acquire_in_dir(state_dir, minion_id)?;
        let marker_path = cleanup_marker_path(&lock.path);
        let marker = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&marker_path)
            .with_context(|| format!("Failed to open cleanup marker {}", marker_path.display()))?;
        // Retry briefly: `lock_state` probes the marker with a short shared
        // lock, and that must not make cleanup skip a minion.
        let mut attempt = 0;
        loop {
            match marker.try_lock_exclusive() {
                Ok(()) => break,
                Err(e) if is_lock_contention(&e) && attempt + 1 < ACQUIRE_ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(ACQUIRE_RETRY_DELAY);
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e).context(format!(
                        "Failed to lock cleanup marker {}",
                        marker_path.display()
                    )))
                }
            }
        }
        lock._cleanup_marker = Some(marker);
        Ok(lock)
    }

    fn acquire_untagged(state_dir: &Path, minion_id: &str) -> Result<Self> {
        validate_minion_id(minion_id)
            .with_context(|| format!("Invalid minion ID for lock: {minion_id:?}"))?;
        let path = lock_path(state_dir, minion_id)
            .with_context(|| format!("Failed to resolve lock path for {minion_id:?}"))?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create lock directory {}", parent.display()))?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Failed to open minion lock file {}", path.display()))?;

        // Retry briefly on contention: `gru clean` probes the lock with a
        // short-lived shared lock (see `is_held`), and a worker starting at that
        // instant must not mistake the probe for a duplicate owner. A real owner
        // holds the lock far longer than the retry window.
        let mut attempt = 0;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => {
                    return Ok(MinionLock {
                        _cleanup_marker: None,
                        file,
                        minion_id: minion_id.to_string(),
                        path,
                    })
                }
                Err(e) if is_lock_contention(&e) => {
                    attempt += 1;
                    if attempt >= ACQUIRE_ATTEMPTS {
                        return Err(SessionClaimError::LockContention {
                            minion_id: minion_id.to_string(),
                        }
                        .into());
                    }
                    // Blocking on purpose: this only runs on contention, waits at
                    // most ~80ms total, and keeps this function sync for callers.
                    // Async callers (fix/attach/resume) tolerate the brief stall.
                    std::thread::sleep(ACQUIRE_RETRY_DELAY);
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("Failed to acquire minion lock {}", path.display())))
                }
            }
        }
    }

    /// Raw fd of the lockfile, for handing the lock to a spawned worker.
    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsRawFd;
        self.file.as_raw_fd()
    }

    /// Adopts a lock the launcher took before spawning this process (issue #977).
    ///
    /// The launcher takes the lock before creating the worktree and passes the
    /// open fd to the worker (the flock lives on the open file description, so
    /// it survives the launcher dropping its copy). Fails unless `fd` really
    /// refers to `<state>/minions/<minion_id>.lock`, so a stale or unrelated
    /// fd number from the environment can never be mistaken for the lock.
    #[cfg(unix)]
    pub(crate) fn adopt_inherited_in_dir(
        state_dir: &Path,
        minion_id: &str,
        fd: std::os::unix::io::RawFd,
    ) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::FromRawFd;

        validate_minion_id(minion_id)
            .with_context(|| format!("Invalid minion ID for lock: {minion_id:?}"))?;
        let path = lock_path(state_dir, minion_id)
            .with_context(|| format!("Failed to resolve lock path for {minion_id:?}"))?;
        // Reject anything that can't be a lock fd inherited from the launcher
        // (stdio fds, negatives, closed fds) before touching it.
        if fd <= 2 {
            anyhow::bail!("Inherited lock fd {fd} is out of range");
        }
        // SAFETY: `ManuallyDrop` below means we never close `fd`, so a stale or
        // foreign fd number is left untouched. `F_GETFD` is read-only and an
        // invalid fd just makes it return -1.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("Inherited lock fd {fd} is not open"));
        }
        let expected = std::fs::metadata(&path)
            .with_context(|| format!("Failed to stat lock file {}", path.display()))?;
        let file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        let actual = file
            .metadata()
            .context("Inherited lock fd is not a valid open file")?;
        if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
            // Foreign fd: leave it exactly as we found it.
            anyhow::bail!("Inherited fd {fd} is not the lock file {}", path.display());
        }

        // It is this minion's lockfile. Make it close-on-exec now, before any
        // further check, so even if we reject it below it can't leak the flock
        // into agent subprocesses.
        // SAFETY: plain fcntl on an fd we just confirmed is the lockfile.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
            // It is our lockfile: close it so the fallback acquire can't
            // contend with this inherited open file description.
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err).with_context(|| format!("Failed to set CLOEXEC on lock fd {fd}"));
        }
        // Matching dev/inode only shows this is the same file. Re-taking the
        // exclusive lock succeeds on the genuinely inherited open file
        // description (it already owns the lock) and fails if another owner
        // holds the flock through a separately opened fd.
        if let Err(e) = file.try_lock_exclusive() {
            // Close the (matching) inherited fd so it can't keep the flock's
            // open file description alive and block the fallback acquire.
            unsafe { libc::close(fd) };
            return Err(anyhow::Error::new(e)
                .context(format!("Inherited fd {fd} does not own {}", path.display())));
        }
        let file = std::mem::ManuallyDrop::into_inner(file);

        Ok(MinionLock {
            _cleanup_marker: None,
            file,
            minion_id: minion_id.to_string(),
            path,
        })
    }

    /// [`Self::adopt_inherited_in_dir`] under the global workspace state dir.
    #[cfg(unix)]
    pub(crate) fn adopt_inherited(minion_id: &str, fd: std::os::unix::io::RawFd) -> Result<Self> {
        let ws = Workspace::global().context("Failed to initialize workspace for minion lock")?;
        Self::adopt_inherited_in_dir(ws.state(), minion_id, fd)
    }

    /// The minion ID associated with this lock (for diagnostics / tests).
    #[cfg(test)]
    pub(crate) fn minion_id(&self) -> &str {
        &self.minion_id
    }

    /// The path of the lockfile (for diagnostics / tests).
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Returns `true` if some process currently holds the lock for `minion_id`.
///
/// This is the most reliable liveness signal available: the kernel releases the
/// lock when the owning process exits, so unlike a recorded PID it cannot be
/// fooled by PID reuse or a registry entry that was never updated.
///
/// Probes by briefly taking a shared lock (released immediately on drop) and
/// never creates the lockfile. Fails closed: only a missing lockfile or a
/// successful probe report "not held"; any other error (workspace unavailable,
/// unreadable file, invalid ID) reports "held", since callers use this to
/// decide whether deleting a minion's files is safe.
pub(crate) fn is_held(minion_id: &str) -> bool {
    match Workspace::global() {
        Ok(ws) => is_held_in_dir(ws.state(), minion_id),
        Err(_) => true,
    }
}

/// Test-friendly variant of [`is_held`] using an explicit state directory.
pub(crate) fn is_held_in_dir(state_dir: &Path, minion_id: &str) -> bool {
    if validate_minion_id(minion_id).is_err() {
        return true;
    }
    let Ok(path) = lock_path(state_dir, minion_id) else {
        return true;
    };
    let file = match OpenOptions::new().read(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    match FileExt::try_lock_shared(&file) {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            false
        }
        Err(_) => true,
    }
}

impl std::fmt::Debug for MinionLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinionLock")
            .field("minion_id", &self.minion_id)
            .field("path", &self.path)
            .finish()
    }
}

/// Filename of the shared/exclusive barrier lock between `gru clean` and
/// commands (`gru prompt`, `gru review`) that may reuse an existing checkout
/// before their own registry entry is written (issue #1032).
const CLEAN_BARRIER_FILE: &str = "clean.lock";

/// Shared/exclusive advisory lock coordinating `gru clean` with startup of
/// commands that reuse an existing checkout (issue #1032).
///
/// - Launchers (`gru prompt`, `gru review`) take a **shared** lock from before
///   discovering/validating a reused checkout until their own registry entry
///   is written (at which point their per-minion [`MinionLock`] protects the
///   checkout). Multiple launchers can start concurrently.
/// - `gru clean` takes an **exclusive** lock right before each final owner
///   re-check and destructive removal (keeping network checks like PR-head
///   lookups outside the barrier), so it waits for any in-flight startup to
///   register and blocks new creations/reuses while deleting.
///
/// Released automatically on drop, panic, or SIGKILL via kernel fd close.
/// Lock ordering: always acquired before the registry lock (`minions.json.lock`).
pub(crate) struct CleanBarrier {
    _file: File,
}

impl CleanBarrier {
    /// Opens (creating if needed) the barrier lockfile under `state_dir`.
    fn open_in_dir(state_dir: &Path) -> Result<File> {
        std::fs::create_dir_all(state_dir).with_context(|| {
            format!(
                "Failed to create state directory for clean barrier: {}",
                state_dir.display()
            )
        })?;
        let path = state_dir.join(CLEAN_BARRIER_FILE);
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Failed to open clean barrier lockfile: {}", path.display()))
    }

    /// Acquires the barrier in **shared** mode under `state_dir`.
    pub(crate) fn enter_startup_in_dir(state_dir: &Path) -> Result<Self> {
        let file = Self::open_in_dir(state_dir)?;
        FileExt::lock_shared(&file).context("Failed to acquire shared clean barrier lock")?;
        Ok(Self { _file: file })
    }

    /// Acquires the barrier in **exclusive** mode under `state_dir`.
    pub(crate) fn enter_clean_in_dir(state_dir: &Path) -> Result<Self> {
        let file = Self::open_in_dir(state_dir)?;
        FileExt::lock_exclusive(&file).context("Failed to acquire exclusive clean barrier lock")?;
        Ok(Self { _file: file })
    }

    /// Non-blocking exclusive acquire under `state_dir` (for tests).
    #[cfg(test)]
    fn try_enter_clean_in_dir(state_dir: &Path) -> Result<Option<Self>> {
        let file = Self::open_in_dir(state_dir)?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(e) if is_lock_contention(&e) => Ok(None),
            Err(e) => {
                Err(anyhow::Error::new(e).context("Failed to probe exclusive clean barrier lock"))
            }
        }
    }

    /// Acquires the barrier in **shared** mode on a blocking thread.
    pub(crate) async fn enter_startup_async() -> Result<Self> {
        let ws = Workspace::global().context("Failed to initialize workspace for clean barrier")?;
        let state_dir = ws.state().to_path_buf();
        tokio::task::spawn_blocking(move || Self::enter_startup_in_dir(&state_dir))
            .await
            .context("Clean barrier startup lock task panicked")?
    }

    /// Acquires the barrier in **exclusive** mode under `state_dir` on a blocking thread.
    pub(crate) async fn enter_clean_in_dir_async(state_dir: &Path) -> Result<Self> {
        let state_dir = state_dir.to_path_buf();
        tokio::task::spawn_blocking(move || Self::enter_clean_in_dir(&state_dir))
            .await
            .context("Clean barrier clean lock task panicked")?
    }
}

/// Returns true if the error represents lock contention (file already locked).
///
/// Mirrors the detection logic in [`crate::file_lock`] — kept local so this
/// module can be used without pulling in the registry-level locking helpers.
fn is_lock_contention(e: &io::Error) -> bool {
    if matches!(e.kind(), io::ErrorKind::WouldBlock) {
        return true;
    }
    #[cfg(unix)]
    {
        if e.raw_os_error() == Some(libc::EAGAIN) || e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return true;
        }
    }
    #[cfg(windows)]
    if e.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn acquire_succeeds_on_first_call() {
        let tmp = tempdir().unwrap();
        let lock = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap();
        assert_eq!(lock.minion_id(), "M001");
        assert!(lock.path().exists(), "lockfile should be created on disk");
    }

    #[test]
    fn rejects_minion_ids_that_could_escape_state_dir() {
        let tmp = tempdir().unwrap();
        let minions_dir = tmp.path().join(MINION_LOCKS_SUBDIR);

        // Each of these would either traverse out of minions/ or drop a lockfile
        // at an attacker-chosen path. All must be rejected before open(2).
        let bad_ids = [
            "",                     // empty
            "..",                   // parent dir
            "../escape",            // traversal
            "foo/../../etc/passwd", // embedded traversal
            "a/b",                  // forward slash
            r"a\b",                 // backslash (Windows separator)
            "null\0byte",           // NUL byte
        ];

        for id in bad_ids {
            let err = MinionLock::try_acquire_in_dir(tmp.path(), id).unwrap_err_or_else(id);
            let msg = format!("{:#}", err);
            assert!(
                msg.contains("invalid characters") || msg.contains("escape"),
                "expected rejection for {id:?}, got: {msg}"
            );
        }

        // The minions/ directory should never have been written to since every
        // input was rejected before create_dir_all ran.
        assert!(
            !minions_dir.exists(),
            "no lockfiles should have been created for invalid IDs"
        );
    }

    /// Test helper: like `Result::unwrap_err`, but annotates the panic with the
    /// input that was expected to fail.
    trait UnwrapErrOrElse {
        type Err;
        fn unwrap_err_or_else(self, label: &str) -> Self::Err;
    }
    impl<T: std::fmt::Debug, E> UnwrapErrOrElse for std::result::Result<T, E> {
        type Err = E;
        fn unwrap_err_or_else(self, label: &str) -> E {
            match self {
                Ok(v) => panic!("expected error for input {label:?}, got Ok({v:?})"),
                Err(e) => e,
            }
        }
    }

    #[test]
    fn lock_path_rejects_traversal_even_if_validation_skipped() {
        let tmp = tempdir().unwrap();
        // Direct call into lock_path with a pathological ID — simulates a future
        // refactor that accidentally skips `validate_minion_id`. The containment
        // check must still catch the traversal.
        let err = lock_path(tmp.path(), "../escape").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn second_acquire_fails_with_lock_contention() {
        let tmp = tempdir().unwrap();
        let _first = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap();

        let err = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap_err();
        let claim = err
            .downcast_ref::<SessionClaimError>()
            .expect("second acquire must surface SessionClaimError::LockContention");
        match claim {
            SessionClaimError::LockContention { minion_id } => assert_eq!(minion_id, "M001"),
            other => panic!("expected LockContention, got {other:?}"),
        }
        // The Display message must not fabricate a registry mode (review feedback on #872).
        let msg = format!("{:#}", err);
        assert!(!msg.contains("mode:"), "unexpected mode in message: {msg}");
    }

    #[test]
    fn drop_releases_lock() {
        let tmp = tempdir().unwrap();
        {
            let _lock = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap();
            // Lock held inside this scope.
        }
        // After drop, a fresh acquire should succeed.
        let _lock2 = MinionLock::try_acquire_in_dir(tmp.path(), "M001")
            .expect("lock should be reacquirable after drop");
    }

    #[test]
    fn is_held_reports_live_lock() {
        let tmp = tempdir().unwrap();
        assert!(!is_held_in_dir(tmp.path(), "M001"), "missing lockfile");
        {
            let _lock = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap();
            assert!(is_held_in_dir(tmp.path(), "M001"));
            assert!(!is_held_in_dir(tmp.path(), "M002"));
        }
        // Lockfile still exists after drop, but nobody holds it.
        assert!(lock_path(tmp.path(), "M001").unwrap().exists());
        assert!(!is_held_in_dir(tmp.path(), "M001"));
        // Probing must not leave the lock held.
        let _again = MinionLock::try_acquire_in_dir(tmp.path(), "M001")
            .expect("probe must release its shared lock");
    }

    #[test]
    fn is_held_fails_closed_on_invalid_ids() {
        let tmp = tempdir().unwrap();
        assert!(is_held_in_dir(tmp.path(), "../escape"));
        assert!(is_held_in_dir(tmp.path(), ""));
    }

    #[test]
    fn acquire_succeeds_when_probe_releases_within_retry_window() {
        // Simulates `gru clean` probing at the instant a worker starts: a
        // short-lived shared lock must not make the worker give up.
        let tmp = tempdir().unwrap();
        // Create the lockfile, then release it.
        drop(MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap());
        let path = lock_path(tmp.path(), "M001").unwrap();
        let prober = OpenOptions::new().read(true).open(&path).unwrap();
        FileExt::try_lock_shared(&prober).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(prober);
        });
        let lock = MinionLock::try_acquire_in_dir(tmp.path(), "M001");
        releaser.join().unwrap();
        assert!(lock.is_ok(), "acquire must retry past a transient probe");
    }

    #[test]
    fn different_minions_do_not_conflict() {
        let tmp = tempdir().unwrap();
        let _a = MinionLock::try_acquire_in_dir(tmp.path(), "M001").unwrap();
        // A different minion ID must not be blocked by M001's lock.
        let _b = MinionLock::try_acquire_in_dir(tmp.path(), "M002").unwrap();
    }

    #[test]
    fn lock_directory_is_created_lazily() {
        let tmp = tempdir().unwrap();
        let minions_dir = tmp.path().join(MINION_LOCKS_SUBDIR);
        assert!(
            !minions_dir.exists(),
            "precondition: minions/ does not yet exist"
        );

        let _lock = MinionLock::try_acquire_in_dir(tmp.path(), "M042").unwrap();
        assert!(
            minions_dir.is_dir(),
            "minions/ must be created on first acquire"
        );
    }

    #[test]
    fn lock_across_processes_is_simulated_by_separate_fds() {
        // fs2 file locks are per-fd on the OS, so reopening the same path and
        // calling try_lock_exclusive is equivalent to another process trying
        // to take the lock. This exercises the same code path as the
        // "concurrent worker" integration test at a unit-test level.
        let tmp = tempdir().unwrap();
        let _holder = MinionLock::try_acquire_in_dir(tmp.path(), "M077").unwrap();

        let path = lock_path(tmp.path(), "M077").unwrap();
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        let err = contender
            .try_lock_exclusive()
            .expect_err("contender must not be able to lock held file");
        assert!(is_lock_contention(&err), "unexpected error kind: {err}");
    }

    /// Integration-style test (acceptance criterion for issue #865): spawn
    /// multiple concurrent workers against the same minion and confirm
    /// exactly one acquires the lock while the others fail with
    /// `SessionClaimError::LockContention`.
    ///
    /// Uses real OS threads rather than tokio tasks so each acquisition
    /// runs in parallel on distinct file descriptors (fs2 uses flock(2) on
    /// Unix, which is per-OFD — two opens from the same process still
    /// contend, so this models real cross-process behaviour).
    #[test]
    fn concurrent_workers_only_one_proceeds() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let tmp = tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        const WORKERS: usize = 8;
        let barrier = Arc::new(Barrier::new(WORKERS));

        let handles: Vec<_> = (0..WORKERS)
            .map(|_| {
                let state_dir = state_dir.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || -> Result<MinionLock> {
                    barrier.wait();
                    MinionLock::try_acquire_in_dir(&state_dir, "M100")
                })
            })
            .collect();

        let mut acquired = 0;
        let mut contended = 0;
        let mut other_err = 0;

        // Keep the winning lock alive until all contenders have been inspected
        // so that a slow thread doesn't racily succeed after the winner drops.
        let mut winners: Vec<MinionLock> = Vec::new();

        for h in handles {
            match h.join().expect("worker thread panicked") {
                Ok(lock) => {
                    winners.push(lock);
                    acquired += 1;
                }
                Err(e)
                    if matches!(
                        e.downcast_ref::<SessionClaimError>(),
                        Some(SessionClaimError::LockContention { .. })
                    ) =>
                {
                    contended += 1;
                }
                Err(_) => other_err += 1,
            }
        }

        assert_eq!(
            acquired, 1,
            "exactly one worker must acquire the lock (got {acquired})"
        );
        assert_eq!(
            contended,
            WORKERS - 1,
            "the remaining workers must surface LockContention (got {contended})"
        );
        assert_eq!(
            other_err, 0,
            "no worker should fail with an unexpected error"
        );
    }

    #[cfg(unix)]
    #[test]
    fn adopted_inherited_lock_keeps_minion_held() {
        use std::os::unix::io::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let launcher = MinionLock::try_acquire_in_dir(tmp.path(), "M900").unwrap();
        // Simulate the child's copy of the fd.
        let dup = unsafe { libc::dup(launcher.file.as_raw_fd()) };
        assert!(dup >= 0);
        let adopted = MinionLock::adopt_inherited_in_dir(tmp.path(), "M900", dup).unwrap();
        drop(launcher);
        assert!(is_held_in_dir(tmp.path(), "M900"));
        let flags = unsafe { libc::fcntl(adopted.raw_fd(), libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0, "adopted fd must be CLOEXEC");
        drop(adopted);
        assert!(!is_held_in_dir(tmp.path(), "M900"));
    }

    #[cfg(unix)]
    #[test]
    fn adopt_rejects_fd_for_other_file() {
        use std::os::unix::io::IntoRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let _real = MinionLock::try_acquire_in_dir(tmp.path(), "M901").unwrap();
        let other = tmp.path().join("other");
        std::fs::write(&other, "x").unwrap();
        let fd = File::open(&other).unwrap().into_raw_fd();
        // Foreign fds must be left exactly as found (still inheritable here).
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
        assert!(MinionLock::adopt_inherited_in_dir(tmp.path(), "M901", fd).is_err());
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0, "foreign fd must be untouched");
        unsafe { libc::close(fd) };
    }

    /// A real child that inherits the fd (CLOEXEC cleared in `pre_exec`, as in
    /// `spawn_worker`) keeps the minion held after the launcher drops its lock,
    /// and releases it when it exits.
    #[cfg(unix)]
    #[test]
    fn child_process_keeps_lock_after_launcher_drops() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let launcher = MinionLock::try_acquire_in_dir(tmp.path(), "M902").unwrap();
        let fd = launcher.raw_fd();

        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        drop(launcher);
        assert!(
            is_held_in_dir(tmp.path(), "M902"),
            "child must hold the lock"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        // macOS can release the lock a moment after `wait` returns.
        let start = std::time::Instant::now();
        while is_held_in_dir(tmp.path(), "M902") {
            assert!(start.elapsed().as_secs() < 5, "released on child exit");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn adopt_rejects_invalid_fds() {
        let tmp = tempfile::tempdir().unwrap();
        let _real = MinionLock::try_acquire_in_dir(tmp.path(), "M903").unwrap();
        for fd in [-1, 1, 987_654] {
            assert!(MinionLock::adopt_inherited_in_dir(tmp.path(), "M903", fd).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn adopt_rejects_separately_opened_fd_while_lock_held_elsewhere() {
        use std::os::unix::io::IntoRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let _owner = MinionLock::try_acquire_in_dir(tmp.path(), "M904").unwrap();
        let path = lock_path(tmp.path(), "M904").unwrap();
        let fd = File::open(&path).unwrap().into_raw_fd();
        // `adopt_inherited_in_dir` closes a matching fd when it rejects it, so
        // closing again here could hit an unrelated reused descriptor.
        assert!(MinionLock::adopt_inherited_in_dir(tmp.path(), "M904", fd).is_err());
    }

    #[test]
    fn lock_state_distinguishes_owner_from_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(lock_state_in_dir(tmp.path(), "M910"), LockState::Free);
        {
            let _o = MinionLock::try_acquire_in_dir(tmp.path(), "M910").unwrap();
            assert_eq!(lock_state_in_dir(tmp.path(), "M910"), LockState::Owner);
        }
        {
            let _c = MinionLock::try_acquire_for_cleanup_in_dir(tmp.path(), "M910").unwrap();
            assert_eq!(lock_state_in_dir(tmp.path(), "M910"), LockState::Cleanup);
        }
        // A stale cleanup tag must not make a later owner look like cleanup.
        assert_eq!(lock_state_in_dir(tmp.path(), "M910"), LockState::Free);
        let _o = MinionLock::try_acquire_in_dir(tmp.path(), "M910").unwrap();
        assert_eq!(lock_state_in_dir(tmp.path(), "M910"), LockState::Owner);
    }

    #[test]
    fn clean_barrier_allows_concurrent_startups_and_blocks_clean() {
        let tmp = tempdir().unwrap();
        let s1 = CleanBarrier::enter_startup_in_dir(tmp.path()).unwrap();
        let s2 = CleanBarrier::enter_startup_in_dir(tmp.path()).unwrap();
        assert!(
            CleanBarrier::try_enter_clean_in_dir(tmp.path())
                .unwrap()
                .is_none(),
            "exclusive clean lock must contend while startups hold shared locks"
        );
        drop(s1);
        assert!(
            CleanBarrier::try_enter_clean_in_dir(tmp.path())
                .unwrap()
                .is_none(),
            "exclusive clean lock must still contend while one startup remains"
        );
        drop(s2);
        let c = CleanBarrier::try_enter_clean_in_dir(tmp.path())
            .unwrap()
            .expect("exclusive clean lock should succeed once all startups drop");
        drop(c);
    }

    #[test]
    fn clean_barrier_blocks_startup_until_clean_finishes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let tmp = tempdir().unwrap();
        let clean_guard = CleanBarrier::enter_clean_in_dir(tmp.path()).unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_clone = Arc::clone(&entered);
        let dir = tmp.path().to_path_buf();

        let handle = thread::spawn(move || {
            let _startup = CleanBarrier::enter_startup_in_dir(&dir).unwrap();
            entered_clone.store(true, Ordering::SeqCst);
        });

        thread::sleep(Duration::from_millis(50));
        assert!(
            !entered.load(Ordering::SeqCst),
            "startup must block while clean holds exclusive lock"
        );
        drop(clean_guard);
        handle.join().unwrap();
        assert!(
            entered.load(Ordering::SeqCst),
            "startup must proceed once clean releases lock"
        );
    }
}
