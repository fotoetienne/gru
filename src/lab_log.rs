//! Persistent log file for `gru lab` (issue #986).
//!
//! The lab daemon copies its `tprintln!` output (blank lines included) and
//! its `log` records to `~/.gru/state/logs/lab.log`. Each non-blank line in
//! the file carries a full date-and-time prefix instead of the terminal's
//! `[HH:MM:SS]`, and log records are written as `LEVEL target: message`
//! instead of env_logger's terminal format. Bare `println!`/`eprintln!`
//! output from other modules is not copied. The file
//! rotates by size: when a write would push it past the limit, `lab.log`
//! becomes `lab.log.1`, `lab.log.1` becomes `lab.log.2`, and so on, keeping at
//! most `max_files` files in total.
//!
//! This module also prunes old per-Minion worker logs in the same directory
//! on lab startup.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Base file name of the lab log inside the logs directory.
pub(crate) const LAB_LOG_FILE_NAME: &str = "lab.log";

/// Process-wide lab log sink. Only set by `gru lab`; every other command
/// leaves it empty, so [`record`] is a no-op there.
static LAB_LOG: OnceLock<Mutex<RotatingFile>> = OnceLock::new();

/// Directory holding the lab log and per-Minion worker logs
/// (`~/.gru/state/logs`).
pub(crate) fn logs_dir() -> io::Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Failed to determine home directory",
        )
    })?;
    Ok(home.join(".gru").join("state").join("logs"))
}

/// Lock file in the logs directory that serializes worker-log opening
/// (shared) against pruning (exclusive), across all `gru lab` processes.
const LOGS_LOCK_FILE_NAME: &str = ".logs.lock";

fn lock_logs_dir(dir: &Path, exclusive: bool) -> io::Result<File> {
    use fs2::FileExt;
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOGS_LOCK_FILE_NAME))?;
    // Fully qualified: std's inherent `File::lock*` methods are newer than
    // the crate's MSRV.
    if exclusive {
        FileExt::lock_exclusive(&lock)?;
    } else {
        FileExt::lock_shared(&lock)?;
    }
    Ok(lock)
}

/// Open (or create) a worker log in `dir` for appending and set its
/// modification time to now.
///
/// Holds the shared logs-dir lock while doing so. Together with the recheck
/// in [`prune_minion_logs`], this means a log reopened by any lab (for
/// example `resume-<id>.log` from an earlier run) is either removed before
/// the open, so the open creates a fresh file, or is seen as fresh and kept.
/// Pruning can never unlink a log a worker is about to write to.
///
/// The mtime refresh is Unix-only (see [`set_mtime`]). On other platforms a
/// reopened log keeps its old mtime, so the recheck doesn't protect it; there
/// the OS refusing to delete an open file is the safeguard, and pruning logs
/// a "failed to remove" warning instead.
pub(crate) fn open_worker_log(dir: &Path, name: &str) -> io::Result<File> {
    let _lock = lock_logs_dir(dir, false)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))?;
    set_mtime(&file, SystemTime::now())?;
    Ok(file)
}

/// Set a file's access and modification times. (`File::set_modified` is
/// newer than the crate's MSRV.)
#[cfg(unix)]
pub(crate) fn set_mtime(file: &File, time: SystemTime) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let since_epoch = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let ts = libc::timespec {
        tv_sec: since_epoch.as_secs() as libc::time_t,
        tv_nsec: since_epoch.subsec_nanos() as _,
    };
    let times = [ts, ts];
    // SAFETY: the fd is valid for the lifetime of `file`, and `times` points
    // to two initialized timespecs as futimens requires.
    if unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// No-op: see the platform note on `open_worker_log`.
#[cfg(not(unix))]
pub(crate) fn set_mtime(_file: &File, _time: SystemTime) -> io::Result<()> {
    Ok(())
}

/// Size-rotated append-only log file.
pub(crate) struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    /// `None` only between closing the old handle in [`Self::rotate`] and a
    /// successful reopen; [`Self::write_all`] retries the open.
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    /// Open (or create) `path` for appending.
    ///
    /// `max_files` counts the live file, so `max_files = 5` keeps `lab.log`
    /// plus `lab.log.1` through `lab.log.4`. Values below 1 are treated as 1.
    pub(crate) fn open(path: PathBuf, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        let this = Self {
            path,
            max_bytes: max_bytes.max(1),
            max_files: max_files.max(1),
            file: Some(file),
            size,
        };
        this.remove_excess_archives();
        Ok(this)
    }

    /// Delete `lab.log.N` for every `N >= max_files`, so lowering
    /// `lab_log_max_files` also drops archives left over from the old limit.
    /// Best-effort: a file that can't be removed is left alone.
    fn remove_excess_archives(&self) {
        let (Some(dir), Some(base)) = (
            self.path.parent(),
            self.path.file_name().and_then(|n| n.to_str()),
        ) else {
            return;
        };
        let Ok(read_dir) = fs::read_dir(dir) else {
            return;
        };
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(index) = name
                .to_str()
                .and_then(|n| n.strip_prefix(base))
                .and_then(|rest| rest.strip_prefix('.'))
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<usize>().ok())
            else {
                continue;
            };
            if index >= self.max_files {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{}", index));
        PathBuf::from(name)
    }

    /// Shift `lab.log.N` → `lab.log.N+1` (dropping the oldest), move the live
    /// file to `lab.log.1`, and start a new empty live file.
    ///
    /// Always tries to reopen `self.path` at the end, even if an earlier step
    /// failed, so the handle points back at the live file name. This recovers
    /// when `lab.log` was deleted or moved while the lab was running (the old
    /// handle would otherwise keep writing to an unlinked or rotated file).
    ///
    /// The old handle is closed before any rename or delete: Windows refuses
    /// to rename or remove a file that is still open.
    ///
    /// Returns the first error hit, if any.
    fn rotate(&mut self) -> io::Result<()> {
        let mut first_err: Option<io::Error> = None;
        let mut note = |r: io::Result<()>| {
            if let Err(e) = r {
                if e.kind() != io::ErrorKind::NotFound {
                    first_err.get_or_insert(e);
                }
            }
        };

        if let Some(mut old) = self.file.take() {
            note(old.flush());
            drop(old);
        }
        let reopened = if self.max_files > 1 {
            note(fs::remove_file(self.rotated_path(self.max_files - 1)));
            for i in (1..self.max_files - 1).rev() {
                let from = self.rotated_path(i);
                if from.exists() {
                    note(fs::rename(&from, self.rotated_path(i + 1)));
                }
            }
            // NotFound here means lab.log vanished; reopening below recreates it.
            note(fs::rename(&self.path, self.rotated_path(1)));
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        } else {
            // Only one file allowed: start over in place.
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)
        };

        match reopened {
            Ok(file) => {
                self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
            }
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Append `buf`, rotating first if it would push the file past the limit.
    /// A single write larger than the limit still goes into one file.
    ///
    /// If rotation fails, the write goes to the current file and the size
    /// counter restarts, so the next attempt waits for another `max_bytes`
    /// instead of failing on every line.
    pub(crate) fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.size > 0 && self.size + buf.len() as u64 > self.max_bytes && self.rotate().is_err()
        {
            self.size = 0;
        }
        let file = match self.file.as_mut() {
            Some(file) => file,
            None => {
                // A previous rotation closed the handle but couldn't reopen it.
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?;
                self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file.insert(file)
            }
        };
        file.write_all(buf)?;
        self.size += buf.len() as u64;
        Ok(())
    }
}

/// Start writing lab output to `path`. Later calls are ignored.
pub(crate) fn init(path: PathBuf, max_bytes: u64, max_files: usize) -> io::Result<()> {
    let file = RotatingFile::open(path, max_bytes, max_files)?;
    let _ = LAB_LOG.set(Mutex::new(file));
    Ok(())
}

/// Append an empty line to the lab log, mirroring a blank `tprintln!()`.
/// Does nothing when the lab log is not initialized.
pub(crate) fn record_blank() {
    if let Some(lock) = LAB_LOG.get() {
        let mut file = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.write_all(b"\n");
    }
}

/// Append one line to the lab log, prefixed with a local timestamp.
/// Does nothing when the lab log is not initialized. Write errors are
/// dropped: the terminal copy of the message has already been shown, and
/// reporting through `log` here would recurse.
pub(crate) fn record(message: &str) {
    let Some(lock) = LAB_LOG.get() else {
        return;
    };
    let line = format_line(&chrono::Local::now(), message);
    let mut file = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = file.write_all(line.as_bytes());
}

fn format_line<Tz: chrono::TimeZone>(now: &chrono::DateTime<Tz>, message: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!("[{}] {}\n", now.format("%Y-%m-%d %H:%M:%S%.3f"), message)
}

/// `log::Log` wrapper that sends records to the inner terminal logger
/// unchanged and also copies them into the lab log.
pub(crate) struct TeeLogger {
    inner: env_logger::Logger,
}

impl TeeLogger {
    pub(crate) fn new(inner: env_logger::Logger) -> Self {
        Self { inner }
    }

    /// Install as the global logger, keeping the inner logger's level filter.
    pub(crate) fn install(self) -> Result<(), log::SetLoggerError> {
        let max_level = self.inner.filter();
        log::set_boxed_logger(Box::new(self))?;
        log::set_max_level(max_level);
        Ok(())
    }
}

impl log::Log for TeeLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.inner.matches(record) {
            return;
        }
        self.inner.log(record);
        if LAB_LOG.get().is_some() {
            self::record(&format!(
                "{:<5} {}: {}",
                record.level(),
                record.target(),
                record.args()
            ));
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// File names in the logs directory that belong to the given running Minion.
///
/// Worker logs are named `resume-<id>.log` or `[<host>-]<owner>-<repo>-issue-<n>.log`
/// (see `format_log_name` in `commands/lab.rs`). The host prefix is not
/// recorded in the registry, so issue logs are matched by suffix. That can
/// over-match (a running `o/r#1` also protects `x-o-r-issue-1.log`), which is
/// intended: a wrongly kept log costs nothing, a wrongly deleted one is lost.
pub(crate) struct ProtectedLogs {
    exact: HashSet<String>,
    suffixes: Vec<String>,
}

impl ProtectedLogs {
    pub(crate) fn new() -> Self {
        Self {
            exact: HashSet::new(),
            suffixes: Vec::new(),
        }
    }

    pub(crate) fn add_minion(&mut self, minion_id: &str, repo: &str, issue: Option<u64>) {
        self.exact.insert(format!("resume-{}.log", minion_id));
        if let Some(n) = issue {
            self.suffixes
                .push(format!("{}-issue-{}.log", repo.replace('/', "-"), n));
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.exact.contains(name) || self.suffixes.iter().any(|s| name.ends_with(s.as_str()))
    }
}

/// True for the lab log and its rotated copies, which pruning never touches.
fn is_lab_log(name: &str) -> bool {
    name == LAB_LOG_FILE_NAME
        || name
            .strip_prefix(LAB_LOG_FILE_NAME)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// True for names lab gives worker logs: `resume-<id>.log` or
/// `...-issue-<n>.log`. Pruning leaves every other file alone.
fn is_worker_log(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    if stem
        .strip_prefix("resume-")
        .is_some_and(|id| !id.is_empty())
    {
        return true;
    }
    stem.rsplit_once("-issue-").is_some_and(|(prefix, n)| {
        !prefix.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Pick the worker logs to delete: worker log files last modified before
/// `cutoff`, excluding logs of running Minions.
fn select_logs_to_prune(
    entries: &[(String, SystemTime)],
    protected: &ProtectedLogs,
    cutoff: SystemTime,
) -> Vec<String> {
    entries
        .iter()
        .filter(|(name, modified)| {
            // `is_lab_log` can't match a worker log name today; it stays as a
            // guard in case worker log naming changes.
            is_worker_log(name)
                && !is_lab_log(name)
                && !protected.contains(name)
                && *modified < cutoff
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Delete worker logs in `dir` older than `retention`, skipping running
/// Minions' logs, the lab log, and files that aren't worker logs. Returns the number of files removed.
/// A `retention` of zero disables pruning.
pub(crate) fn prune_minion_logs(
    dir: &Path,
    retention: Duration,
    protected: &ProtectedLogs,
    now: SystemTime,
) -> io::Result<usize> {
    if retention.is_zero() {
        return Ok(0);
    }
    let Some(cutoff) = now.checked_sub(retention) else {
        return Ok(0);
    };
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };

    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if let Some(name) = entry.file_name().to_str() {
            entries.push((name.to_string(), modified));
        }
    }

    let candidates = select_logs_to_prune(&entries, protected, cutoff);
    if candidates.is_empty() {
        return Ok(0);
    }

    // Exclusive lock: no lab can open a worker log while we delete. Recheck
    // each file's age under the lock, since another lab may have reopened
    // (and touched) it after the scan above. See `open_worker_log`.
    let _lock = lock_logs_dir(dir, true)?;
    let mut removed = 0;
    for name in candidates {
        let path = dir.join(&name);
        let still_old = fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|modified| modified < cutoff);
        if !still_old {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("⚠️  Failed to remove old log {}: {}", name, e),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn rotating_file_appends_to_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        fs::write(&path, "old\n").unwrap();

        let mut f = RotatingFile::open(path.clone(), 1024, 5).unwrap();
        f.write_all(b"new\n").unwrap();

        assert_eq!(read(&path), "old\nnew\n");
    }

    #[test]
    fn rotating_file_rotates_at_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        let mut f = RotatingFile::open(path.clone(), 10, 5).unwrap();

        f.write_all(b"aaaaaaaa\n").unwrap(); // 9 bytes
        f.write_all(b"bbbbbbbb\n").unwrap(); // would reach 18 > 10: rotate

        assert_eq!(read(&path), "bbbbbbbb\n");
        assert_eq!(read(&dir.path().join("lab.log.1")), "aaaaaaaa\n");
    }

    #[test]
    fn rotating_file_keeps_configured_number_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        let mut f = RotatingFile::open(path.clone(), 2, 3).unwrap();

        for line in ["1\n", "2\n", "3\n", "4\n", "5\n"] {
            f.write_all(line.as_bytes()).unwrap();
        }

        assert_eq!(read(&path), "5\n");
        assert_eq!(read(&dir.path().join("lab.log.1")), "4\n");
        assert_eq!(read(&dir.path().join("lab.log.2")), "3\n");
        assert!(!dir.path().join("lab.log.3").exists());
    }

    #[test]
    fn rotating_file_single_file_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        let mut f = RotatingFile::open(path.clone(), 2, 1).unwrap();

        f.write_all(b"1\n").unwrap();
        f.write_all(b"2\n").unwrap();

        assert_eq!(read(&path), "2\n");
        assert!(!dir.path().join("lab.log.1").exists());
    }

    #[test]
    fn rotating_file_rotates_existing_file_that_is_already_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        fs::write(&path, "0123456789").unwrap();

        let mut f = RotatingFile::open(path.clone(), 10, 2).unwrap();
        f.write_all(b"x\n").unwrap();

        assert_eq!(read(&path), "x\n");
        assert_eq!(read(&dir.path().join("lab.log.1")), "0123456789");
    }

    #[test]
    fn format_line_includes_date_and_newline() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-02T08:09:10.123+00:00").unwrap();
        assert_eq!(
            format_line(&now, "hello"),
            "[2026-12-02 08:09:10.123] hello\n"
        );
    }

    #[test]
    fn is_lab_log_matches_rotated_copies_only() {
        assert!(is_lab_log("lab.log"));
        assert!(is_lab_log("lab.log.1"));
        assert!(is_lab_log("lab.log.12"));
        assert!(!is_lab_log("lab.log."));
        assert!(!is_lab_log("lab.log.bak"));
        assert!(!is_lab_log("owner-lab.log"));
    }

    #[test]
    fn is_worker_log_matches_lab_naming_only() {
        assert!(is_worker_log("resume-M25h.log"));
        assert!(is_worker_log("fotoetienne-gru-issue-271.log"));
        assert!(is_worker_log("ghe-corp-org-app-issue-7.log"));
        assert!(!is_worker_log("resume-.log"));
        assert!(!is_worker_log("-issue-1.log"));
        assert!(!is_worker_log("repo-issue-.log"));
        assert!(!is_worker_log("repo-issue-1.txt"));
        assert!(!is_worker_log("debug.log"));
        assert!(!is_worker_log("lab.log"));
    }

    #[test]
    fn rotating_file_recovers_when_live_file_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        let mut f = RotatingFile::open(path.clone(), 4, 3).unwrap();

        f.write_all(b"aaa\n").unwrap();
        fs::remove_file(&path).unwrap();
        // Triggers rotation: the rename finds no lab.log, so rotation must
        // recreate it rather than keep writing to the unlinked file.
        f.write_all(b"bbb\n").unwrap();
        assert_eq!(read(&path), "bbb\n");

        // Later rotations work normally again.
        f.write_all(b"cc\n").unwrap();
        assert_eq!(read(&path), "cc\n");
        assert_eq!(read(&dir.path().join("lab.log.1")), "bbb\n");
    }

    #[test]
    fn rotating_file_open_removes_archives_beyond_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        for name in [
            "lab.log.1",
            "lab.log.2",
            "lab.log.4",
            "lab.log.bak",
            "other.log.3",
        ] {
            fs::write(dir.path().join(name), "x").unwrap();
        }

        let _f = RotatingFile::open(path, 1024, 2).unwrap();

        assert!(dir.path().join("lab.log.1").exists());
        assert!(!dir.path().join("lab.log.2").exists());
        assert!(!dir.path().join("lab.log.4").exists());
        assert!(dir.path().join("lab.log.bak").exists());
        assert!(dir.path().join("other.log.3").exists());
    }

    #[test]
    fn rotating_file_open_with_one_file_removes_all_archives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        fs::write(&path, "live").unwrap();
        fs::write(dir.path().join("lab.log.1"), "x").unwrap();

        let _f = RotatingFile::open(path.clone(), 1024, 1).unwrap();

        assert_eq!(read(&path), "live");
        assert!(!dir.path().join("lab.log.1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_worker_log_refreshes_mtime_so_pruning_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume-M001.log");
        fs::write(&path, "old\n").unwrap();
        let long_ago = SystemTime::now() - 90 * DAY;
        set_mtime(&File::options().write(true).open(&path).unwrap(), long_ago).unwrap();

        // Another lab reopens the log for a resumed worker.
        let mut f = open_worker_log(dir.path(), "resume-M001.log").unwrap();
        f.write_all(b"new\n").unwrap();

        let removed = prune_minion_logs(
            dir.path(),
            30 * DAY,
            &ProtectedLogs::new(),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(removed, 0);
        assert_eq!(read(&path), "old\nnew\n");
    }

    #[cfg(unix)]
    #[test]
    fn prune_keeps_files_touched_after_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a-issue-1.log"), "x").unwrap();

        let now = SystemTime::now() + 31 * DAY;
        fs::write(dir.path().join("b-issue-2.log"), "x").unwrap();
        let b = File::options()
            .write(true)
            .open(dir.path().join("b-issue-2.log"))
            .unwrap();
        set_mtime(&b, now).unwrap();

        let removed = prune_minion_logs(dir.path(), 30 * DAY, &ProtectedLogs::new(), now).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.path().join("a-issue-1.log").exists());
        assert!(dir.path().join("b-issue-2.log").exists());
    }

    #[test]
    fn rotating_file_reopens_after_handle_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        let mut f = RotatingFile::open(path.clone(), 1024, 2).unwrap();
        f.write_all(b"a\n").unwrap();

        // Simulate a rotation that closed the handle but failed to reopen.
        f.file = None;
        f.write_all(b"b\n").unwrap();

        assert_eq!(read(&path), "a\nb\n");
    }

    #[test]
    fn rotating_file_skips_gaps_in_rotation_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.log");
        fs::write(&path, "live").unwrap();
        fs::write(dir.path().join("lab.log.1"), "one").unwrap();
        fs::write(dir.path().join("lab.log.3"), "three").unwrap();

        let mut f = RotatingFile::open(path.clone(), 4, 5).unwrap();
        f.write_all(b"x").unwrap();

        assert_eq!(read(&path), "x");
        assert_eq!(read(&dir.path().join("lab.log.1")), "live");
        assert_eq!(read(&dir.path().join("lab.log.2")), "one");
        assert!(!dir.path().join("lab.log.3").exists());
        assert_eq!(read(&dir.path().join("lab.log.4")), "three");
    }

    #[test]
    fn select_logs_to_prune_respects_age_running_minions_and_lab_log() {
        let now = SystemTime::now();
        let old = now - 40 * DAY;
        let recent = now - 5 * DAY;
        let cutoff = now - 30 * DAY;

        let mut protected = ProtectedLogs::new();
        protected.add_minion("M0ab", "fotoetienne/gru", Some(271));
        protected.add_minion("M0cd", "corp/svc", None);

        let entries: Vec<(String, SystemTime)> = vec![
            ("resume-M25h.log".into(), old),                        // prune
            ("fotoetienne-gru-issue-100.log".into(), old),          // prune
            ("fotoetienne-gru-issue-101.log".into(), recent),       // too new
            ("fotoetienne-gru-issue-271.log".into(), old),          // running
            ("ghe-corp-fotoetienne-gru-issue-271.log".into(), old), // running (GHE prefix)
            ("resume-M0ab.log".into(), old),                        // running
            ("resume-M0cd.log".into(), old),                        // running
            ("lab.log".into(), old),                                // lab log
            ("lab.log.3".into(), old),                              // lab log
            ("notes.txt".into(), old),                              // not a .log
            ("debug.log".into(), old),                              // not a worker log
            ("x-issue-abc.log".into(), old),                        // not a worker log
        ];

        let mut pruned = select_logs_to_prune(&entries, &protected, cutoff);
        pruned.sort();
        assert_eq!(
            pruned,
            vec!["fotoetienne-gru-issue-100.log", "resume-M25h.log"]
        );
    }

    #[test]
    fn prune_minion_logs_deletes_only_old_unprotected_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "old-issue-7.log",
            "running-issue-1.log",
            "lab.log",
            "lab.log.1",
            "user.log",
        ] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        let mut protected = ProtectedLogs::new();
        protected.add_minion("M001", "running", Some(1));

        // Pretend "now" is 31 days ahead so every freshly written file is old.
        let now = SystemTime::now() + 31 * DAY;
        let removed = prune_minion_logs(dir.path(), 30 * DAY, &protected, now).unwrap();

        assert_eq!(removed, 1);
        assert!(!dir.path().join("old-issue-7.log").exists());
        assert!(dir.path().join("user.log").exists());
        assert!(dir.path().join("running-issue-1.log").exists());
        assert!(dir.path().join("lab.log").exists());
        assert!(dir.path().join("lab.log.1").exists());
    }

    #[test]
    fn prune_minion_logs_keeps_files_newer_than_retention() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fresh-issue-1.log"), "x").unwrap();

        let removed = prune_minion_logs(
            dir.path(),
            30 * DAY,
            &ProtectedLogs::new(),
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(removed, 0);
        assert!(dir.path().join("fresh-issue-1.log").exists());
    }

    #[test]
    fn prune_minion_logs_zero_retention_disables_pruning() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("resume-M001.log"), "x").unwrap();

        let now = SystemTime::now() + 365 * DAY;
        let removed =
            prune_minion_logs(dir.path(), Duration::ZERO, &ProtectedLogs::new(), now).unwrap();

        assert_eq!(removed, 0);
        assert!(dir.path().join("resume-M001.log").exists());
    }

    #[test]
    fn prune_minion_logs_missing_dir_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let removed =
            prune_minion_logs(&missing, 30 * DAY, &ProtectedLogs::new(), SystemTime::now())
                .unwrap();
        assert_eq!(removed, 0);
    }
}
