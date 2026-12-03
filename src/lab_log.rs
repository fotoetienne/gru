//! Persistent log for `gru lab` and pruning of old per-Minion worker logs.
//!
//! `gru lab` mirrors everything it prints (`tprintln!` output and `log::`
//! records that pass the terminal filter) into `~/.gru/state/logs/lab.log`.
//! The file rotates when it reaches a size limit, keeping `lab.log`,
//! `lab.log.1`, ... `lab.log.<max_files - 1>`.
//!
//! The file sink is process-global and inactive until [`init`] is called, so
//! other commands are unaffected.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use chrono::Local;

/// Base filename of the lab log inside the logs directory.
pub(crate) const LAB_LOG_NAME: &str = "lab.log";

/// A log file that rotates once it exceeds `max_bytes`.
pub(crate) struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    file: File,
    size: u64,
}

impl RotatingFile {
    /// Opens (or creates) `path` in append mode. `max_files` counts the
    /// active file, so `max_files = 5` keeps `lab.log` plus `.1` through `.4`.
    pub(crate) fn open(path: PathBuf, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1),
            max_files: max_files.max(1),
            file,
            size,
        })
    }

    /// Appends `line` plus a newline, rotating first if the write would push
    /// a non-empty file past the size limit.
    pub(crate) fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.follow_path();
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        let len = buf.len() as u64;
        if self.size > 0 && self.size + len > self.max_bytes {
            if let Err(e) = self.rotate() {
                // Whatever step failed, write to `path` from here on rather
                // than a half-rotated file, and retry rotation next time.
                self.reopen();
                return Err(e);
            }
        }
        // One write per line so lines from another process sharing the file
        // don't interleave mid-line.
        self.file.write_all(buf.as_bytes())?;
        self.size += len;
        Ok(())
    }

    /// Makes sure `self.file` is the file currently at `path`, and refreshes
    /// the tracked size. Another process (e.g. an overlapping lab restart)
    /// may have appended to or rotated the file.
    fn follow_path(&mut self) {
        match fs::metadata(&self.path) {
            Ok(meta) if self.is_current(&meta) => self.size = meta.len(),
            _ => self.reopen(),
        }
    }

    #[cfg(unix)]
    fn is_current(&self, path_meta: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        match self.file.metadata() {
            Ok(m) => m.dev() == path_meta.dev() && m.ino() == path_meta.ino(),
            Err(_) => false,
        }
    }

    #[cfg(not(unix))]
    fn is_current(&self, _path_meta: &fs::Metadata) -> bool {
        true
    }

    /// Best-effort reopen of `path`. On failure the old handle is kept.
    fn reopen(&mut self) {
        if let Ok(file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
            self.file = file;
        }
    }

    fn rotated_path(&self, n: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        if self.max_files == 1 {
            // No history kept: just start over.
            self.file.set_len(0)?;
            self.size = 0;
            return Ok(());
        }
        ignore_not_found(fs::remove_file(self.rotated_path(self.max_files - 1)))?;
        for n in (1..self.max_files - 1).rev() {
            ignore_not_found(fs::rename(self.rotated_path(n), self.rotated_path(n + 1)))?;
        }
        // NotFound here means another process just rotated the file.
        ignore_not_found(fs::rename(&self.path, self.rotated_path(1)))?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.size = self.file.metadata()?.len();
        Ok(())
    }
}

fn ignore_not_found(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

static LAB_LOG: OnceLock<Mutex<RotatingFile>> = OnceLock::new();

/// Returns the directory holding the lab log and worker logs
/// (`~/.gru/state/logs`).
pub(crate) fn logs_dir() -> io::Result<PathBuf> {
    Ok(crate::workspace::Workspace::global()?.state().join("logs"))
}

/// Activates the process-wide lab log at `dir/lab.log`. Returns the log path.
/// Calling it again after a successful init is a no-op.
pub(crate) fn init(dir: &Path, max_bytes: u64, max_files: usize) -> io::Result<PathBuf> {
    let path = dir.join(LAB_LOG_NAME);
    if LAB_LOG.get().is_none() {
        let file = RotatingFile::open(path.clone(), max_bytes, max_files)?;
        let _ = LAB_LOG.set(Mutex::new(file));
    }
    Ok(path)
}

/// Returns `true` once [`init`] has succeeded.
pub(crate) fn is_active() -> bool {
    LAB_LOG.get().is_some()
}

/// Writes a timestamped line to the lab log. No-op when the log is inactive.
/// Write errors are swallowed: the terminal stays the primary output and a
/// full disk must not take the daemon down.
pub(crate) fn write_line(msg: &str) {
    let Some(lock) = LAB_LOG.get() else {
        return;
    };
    let line = format!("[{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
    if let Ok(mut file) = lock.lock() {
        if let Err(e) = file.write_line(&line) {
            // Warn once on stderr (not via `log`, which would recurse here).
            if !WRITE_ERROR_REPORTED.swap(true, Ordering::Relaxed) {
                eprintln!("⚠️  Failed to write lab log: {e}");
            }
        }
    }
}

static WRITE_ERROR_REPORTED: AtomicBool = AtomicBool::new(false);

/// Wraps the terminal logger so records it prints are also written to the
/// lab log (when active). Terminal output is untouched.
pub(crate) struct TeeLogger {
    inner: env_logger::Logger,
}

impl TeeLogger {
    /// Installs `inner` (wrapped) as the global logger.
    pub(crate) fn install(inner: env_logger::Logger) -> Result<(), log::SetLoggerError> {
        let max_level = inner.filter();
        log::set_boxed_logger(Box::new(TeeLogger { inner }))?;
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
        if is_active() {
            write_line(&format!(
                "{} {}: {}",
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

/// Log filenames belonging to Minions that are currently running and must
/// never be pruned.
#[derive(Debug, Default)]
pub(crate) struct ProtectedLogs {
    /// Exact filenames (e.g. `resume-M001.log`).
    names: HashSet<String>,
    /// Filename suffixes (e.g. `owner-repo-issue-42.log`), which match with or
    /// without a host prefix.
    suffixes: Vec<String>,
}

impl ProtectedLogs {
    /// Protects the logs a running Minion may be writing to.
    pub(crate) fn add_minion(&mut self, minion_id: &str, repo: &str, issue: Option<u64>) {
        self.names.insert(format!("resume-{minion_id}.log"));
        if let Some(issue) = issue {
            self.suffixes
                .push(format!("{}-issue-{}.log", repo.replace('/', "-"), issue));
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.names.contains(name) || self.suffixes.iter().any(|s| name.ends_with(s.as_str()))
    }
}

/// Builds the protected set from Minions in the registry that are running.
pub(crate) fn running_minion_logs() -> anyhow::Result<ProtectedLogs> {
    let registry = crate::minion_registry::MinionRegistry::load(None)?;
    let mut protected = ProtectedLogs::default();
    for (id, info) in registry.list() {
        if info.is_running() {
            protected.add_minion(&id, &info.repo, info.issue);
        }
    }
    Ok(protected)
}

/// Returns `true` for filenames the lab gives worker logs:
/// `resume-<id>.log` and `[<host>-]<owner>-<repo>-issue-<n>.log`.
fn is_worker_log_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    if let Some(id) = stem.strip_prefix("resume-") {
        return !id.is_empty();
    }
    match stem.rsplit_once("-issue-") {
        Some((prefix, num)) => {
            !prefix.is_empty() && !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Deletes worker logs in `dir` whose modification time is older than
/// `retention`, skipping anything that isn't a worker log (including the lab
/// log) and any protected file. Returns the number of files deleted.
pub(crate) fn prune_worker_logs(
    dir: &Path,
    retention: Duration,
    protected: &ProtectedLogs,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_worker_log_name(name) || protected.contains(name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if age <= retention {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => log::warn!("⚠️  Failed to delete old log {}: {}", name, e),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_mtime(path: &Path, time: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn rotating_file_rotates_and_caps_file_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        // Each line is 10 bytes ("123456789\n"), limit 25 → 2 lines per file.
        let mut file = RotatingFile::open(path.clone(), 25, 3).unwrap();
        for i in 0..10 {
            file.write_line(&format!("line{i:05}")).unwrap();
        }
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current, "line00008\nline00009\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("lab.log.1")).unwrap(),
            "line00006\nline00007\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("lab.log.2")).unwrap(),
            "line00004\nline00005\n"
        );
        assert!(!dir.path().join("lab.log.3").exists());
    }

    #[test]
    fn rotating_file_appends_to_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        fs::write(&path, "old\n").unwrap();
        let mut file = RotatingFile::open(path.clone(), 1024, 5).unwrap();
        file.write_line("new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "old\nnew\n");
    }

    #[test]
    fn rotating_file_counts_existing_size_toward_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        fs::write(&path, "0123456789\n").unwrap();
        let mut file = RotatingFile::open(path.clone(), 15, 2).unwrap();
        file.write_line("next").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "next\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("lab.log.1")).unwrap(),
            "0123456789\n"
        );
    }

    #[test]
    fn rotating_file_single_file_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        let mut file = RotatingFile::open(path.clone(), 10, 1).unwrap();
        file.write_line("aaaaaaaa").unwrap();
        file.write_line("bbbbbbbb").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "bbbbbbbb\n");
        assert!(!dir.path().join("lab.log.1").exists());
    }

    #[test]
    fn rotating_file_oversized_line_still_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        let mut file = RotatingFile::open(path.clone(), 4, 2).unwrap();
        file.write_line("much longer than four bytes").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "much longer than four bytes\n"
        );
    }

    #[test]
    fn prune_removes_only_old_logs() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(31 * 86_400);
        let recent = now - Duration::from_secs(29 * 86_400);

        for (name, mtime) in [
            ("owner-repo-issue-1.log", old),
            ("resume-M001.log", old),
            ("owner-repo-issue-2.log", recent),
            ("lab.log", old),
            ("notes.txt", old),
            ("my-notes.log", old),
            ("owner-repo-issue-x.log", old),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, "x").unwrap();
            set_mtime(&p, mtime);
        }

        let removed = prune_worker_logs(
            dir.path(),
            Duration::from_secs(30 * 86_400),
            &ProtectedLogs::default(),
            now,
        )
        .unwrap();

        assert_eq!(removed, 2);
        assert!(!dir.path().join("owner-repo-issue-1.log").exists());
        assert!(!dir.path().join("resume-M001.log").exists());
        assert!(dir.path().join("owner-repo-issue-2.log").exists());
        assert!(dir.path().join("lab.log").exists());
        assert!(dir.path().join("notes.txt").exists());
        assert!(dir.path().join("my-notes.log").exists());
        assert!(dir.path().join("owner-repo-issue-x.log").exists());
    }

    #[test]
    fn prune_keeps_log_exactly_at_retention() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let retention = Duration::from_secs(30 * 86_400);
        let p = dir.path().join("resume-M001.log");
        fs::write(&p, "x").unwrap();
        set_mtime(&p, now - retention);

        let removed =
            prune_worker_logs(dir.path(), retention, &ProtectedLogs::default(), now).unwrap();
        assert_eq!(removed, 0);
        assert!(p.exists());
    }

    #[test]
    fn worker_log_name_patterns() {
        assert!(is_worker_log_name("resume-M00a.log"));
        assert!(is_worker_log_name("owner-repo-issue-42.log"));
        assert!(is_worker_log_name("ghe-example-com-org-app-issue-7.log"));
        assert!(!is_worker_log_name("lab.log"));
        assert!(!is_worker_log_name("resume-.log"));
        assert!(!is_worker_log_name("-issue-1.log"));
        assert!(!is_worker_log_name("owner-repo-issue-.log"));
        assert!(!is_worker_log_name("owner-repo-issue-42.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn rotating_file_follows_rotation_by_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAB_LOG_NAME);
        let mut a = RotatingFile::open(path.clone(), 1024, 3).unwrap();
        a.write_line("from-a").unwrap();
        // Simulate another process rotating the file underneath us.
        fs::rename(&path, dir.path().join("lab.log.1")).unwrap();
        a.write_line("after").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("lab.log.1")).unwrap(),
            "from-a\n"
        );
    }

    #[test]
    fn prune_skips_running_minion_logs() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(90 * 86_400);

        for name in [
            "resume-M00a.log",
            "owner-repo-issue-42.log",
            "ghe-example-com-owner-repo-issue-42.log",
            "owner-repo-issue-420.log",
            "resume-M00b.log",
        ] {
            let p = dir.path().join(name);
            fs::write(&p, "x").unwrap();
            set_mtime(&p, old);
        }

        let mut protected = ProtectedLogs::default();
        protected.add_minion("M00a", "owner/repo", Some(42));

        let removed =
            prune_worker_logs(dir.path(), Duration::from_secs(86_400), &protected, now).unwrap();

        assert_eq!(removed, 2);
        assert!(dir.path().join("resume-M00a.log").exists());
        assert!(dir.path().join("owner-repo-issue-42.log").exists());
        assert!(dir
            .path()
            .join("ghe-example-com-owner-repo-issue-42.log")
            .exists());
        assert!(!dir.path().join("owner-repo-issue-420.log").exists());
        assert!(!dir.path().join("resume-M00b.log").exists());
    }

    #[test]
    fn prune_missing_dir_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let removed = prune_worker_logs(
            &dir.path().join("nope"),
            Duration::from_secs(1),
            &ProtectedLogs::default(),
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(removed, 0);
    }
}
