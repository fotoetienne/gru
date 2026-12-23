//! Limits how much all Minions on this machine compile and test at once.
//!
//! **Builds** share `daemon.build_jobs` slots, whichever process started the
//! Minion. A slot is a lock on a file in `~/.gru/state/build_jobs/`, so the
//! system frees it when the process holding it ends, however it ends.
//!
//! Cargo doesn't know about those locks, but it takes its jobs from a GNU Make
//! jobserver if it inherits one: a named pipe with one byte per job. Each agent
//! run gets a pipe of its own, and a thread in Gru (the [`Broker`]) puts a byte
//! into it for each slot it holds. One pipe for all Minions would be simpler, but
//! a killed build takes its bytes with it, and nobody could tell how many are
//! missing. With a pipe per run, they come back as soon as no process of that run
//! has the pipe open. If another build of the run still has it open, they come back
//! once the run's builds have neither taken nor given back any for a few minutes
//! (`LOST_AFTER`).
//!
//! Every build may run one job without asking the jobserver, so one that gets no
//! slot is slow but doesn't hang, even if Gru is gone. The silence watchdog needs no
//! exception for it: that job keeps it busy, and a build that is idle waits for
//! something else.
//!
//! That job needs a slot too: while a run with a build has none for it, the brokers
//! of the others lend no more slots and take back what they can. So the number of
//! jobs settles at the limit, or at one per run if more runs than that are building.
//!
//! This is per run, not per build: a broker can tell that its pipe is in use, but
//! not by how many builds. Each further build that one run has going at the same
//! time adds a job that isn't counted.
//!
//! **Tests** don't use the jobserver. Each run gets a lower thread limit through
//! the variables of the common test runners, unless the project configures the
//! runner itself: the variables would override that.

use std::path::{Path, PathBuf};
use tokio::process::Command as TokioCommand;

const CARGO_JOBSERVER_ENV: &str = "CARGO_MAKEFLAGS";
const CARGO_JOBS_ENV: &str = "CARGO_BUILD_JOBS";
const NEXTEST_THREADS_ENV: &str = "NEXTEST_TEST_THREADS";
const TEST_THREAD_ENVS: [&str; 2] = ["RUST_TEST_THREADS", NEXTEST_THREADS_ENV];

/// Crates whose build scripts pass Cargo's jobserver on to `make`. A `make` older
/// than 4.4 doesn't know named pipes and stops with "invalid --jobserver-fds
/// string".
const MAKE_CRATES: &[&str] = &[
    "autotools",
    "cmake",
    "jemalloc-sys",
    "krb5-src",
    "openssl-src",
    "rdkafka-sys",
    "sasl2-sys",
    "tikv-jemalloc-sys",
];

/// Limits the builds and tests that `cmd`, an agent about to be started, will
/// run. Keep the returned pool until the agent has ended.
pub(crate) async fn limit(cmd: &mut TokioCommand) -> Option<JobPool> {
    // Tests that run an agent mustn't take slots from the user's Minions.
    #[cfg(test)]
    if !crate::workspace::has_test_workspace() {
        return None;
    }
    let jobs = crate::config::build_jobs();
    let slots_dir = crate::workspace::Workspace::global()
        .map(|ws| ws.state().join("build_jobs"))
        .map_err(|e| log::warn!("⚠️  Can't limit builds: {e}"))
        .ok()?;
    let checkout = cmd.as_std().get_current_dir().map(Path::to_path_buf);
    let limits = tokio::task::spawn_blocking(move || {
        let project = checkout.map(|dir| Project::read(&dir, cargo_home().as_deref()));
        Limits::new(jobs, slots_dir, &project.unwrap_or_default(), |name| {
            std::env::var_os(name).is_some()
        })
    })
    .await
    .ok()?;
    cmd.envs(limits.env);
    limits.pool
}

#[derive(Default)]
struct Limits {
    env: Vec<(&'static str, String)>,
    pool: Option<JobPool>,
}

impl Limits {
    /// `is_set` tells whether the user has set a variable. Those are left alone.
    fn new(
        jobs: usize,
        slots_dir: PathBuf,
        project: &Project,
        is_set: impl Fn(&str) -> bool,
    ) -> Self {
        let mut limits = Self::default();
        if jobs == 0 {
            return limits;
        }
        let per_run = jobs.div_ceil(2);
        // It would raise the number of threads in that profile.
        let raises_nextest = project.other_profile_threads.is_some_and(|n| n < per_run);
        let per_run = per_run.to_string();
        for name in TEST_THREAD_ENVS {
            if !is_set(name)
                && !project.test_threads.contains(&name)
                && !(name == NEXTEST_THREADS_ENV && raises_nextest)
            {
                limits.env.push((name, per_run.clone()));
            }
        }
        // Cargo takes a jobserver from any of these, and ignores its own job
        // limit once it has one.
        if [CARGO_JOBSERVER_ENV, "MAKEFLAGS", "MFLAGS", CARGO_JOBS_ENV]
            .iter()
            .any(|name| is_set(name))
        {
            return limits;
        }
        if project.uses_make && !make_knows_named_pipes() {
            log::info!(
                "Builds here may run `make` from Cargo, which needs GNU Make 4.4 to share \
                 build_jobs; limiting each build separately instead"
            );
        } else {
            match JobPool::start(jobs, slots_dir) {
                Ok(pool) => {
                    // Not in MAKEFLAGS: a plain `make`, which runs one job at a
                    // time, would turn parallel, and older ones would fail.
                    let auth = format!("-j --jobserver-auth=fifo:{}", pool.pipe().display());
                    limits.env.push((CARGO_JOBSERVER_ENV, auth));
                    limits.pool = Some(pool);
                    return limits;
                }
                Err(e) => log::warn!(
                    "⚠️  Can't share build_jobs between Minions ({e}); \
                     limiting each build separately instead"
                ),
            }
        }
        if !project.build_jobs {
            limits.env.push((CARGO_JOBS_ENV, per_run));
        }
        limits
    }
}

/// What the files of a project say about its builds and tests.
#[derive(Default)]
struct Project {
    /// Cargo may run `make`: a `Cargo.lock` names one of [`MAKE_CRATES`], or might
    /// once there is one, as libraries often don't commit it.
    uses_make: bool,
    /// Those of [`TEST_THREAD_ENVS`] that would override a setting for that runner.
    /// It is often 1, for tests that can't run at the same time.
    test_threads: Vec<&'static str>,
    /// Lowest number of test threads in a nextest profile that isn't the default
    /// one. Those are often for CI only, with more threads than Gru allows.
    other_profile_threads: Option<usize>,
    /// Whether Cargo's config sets `build.jobs`, which [`CARGO_JOBS_ENV`] overrides.
    build_jobs: bool,
}

impl Project {
    fn read(checkout: &Path, cargo_home: Option<&Path>) -> Self {
        let mut project = Self::default();
        // Cargo also reads the config of each parent directory.
        for dir in checkout.ancestors().skip(1) {
            project.read_cargo_config(&dir.join(".cargo"));
        }
        if let Some(dir) = cargo_home {
            project.read_cargo_config(dir);
        }
        project.read_dir(checkout, 3, false);
        project
    }

    /// `locked`: whether a parent directory in the checkout has a `Cargo.lock`.
    fn read_dir(&mut self, dir: &Path, depth: u32, mut locked: bool) {
        if let Ok(lock) = std::fs::read_to_string(dir.join("Cargo.lock")) {
            locked = true;
            self.uses_make |= lock.lines().any(|line| {
                line.strip_prefix("name = \"")
                    .and_then(|rest| rest.strip_suffix('"'))
                    .is_some_and(|name| MAKE_CRATES.contains(&name))
            });
        } else if dir.join("Cargo.toml").exists() {
            // With a lock file above, this is most likely a member of that
            // workspace, unless it is a workspace itself.
            let own_workspace =
                || read_toml(&dir.join("Cargo.toml")).is_some_and(|m| m.contains_key("workspace"));
            self.uses_make |= !locked || own_workspace();
        }
        self.read_cargo_config(&dir.join(".cargo"));
        self.read_nextest_config(&dir.join(".config/nextest.toml"));

        let entries = std::fs::read_dir(dir).ok().filter(|_| depth > 0);
        for entry in entries.into_iter().flatten().flatten() {
            let name = entry.file_name();
            // file_type doesn't follow symlinks, so this can't go in circles.
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && name != "target"
                && name != "node_modules"
                && !name.to_string_lossy().starts_with('.')
            {
                self.read_dir(&entry.path(), depth - 1, locked);
            }
        }
    }

    fn read_cargo_config(&mut self, dir: &Path) {
        // Without the extension is the old name.
        for config in ["config.toml", "config"].map(|name| read_toml(&dir.join(name))) {
            let has = |table: &str, key: &str| {
                let table = config.as_ref().and_then(|config| config.get(table));
                table.is_some_and(|table| table.get(key).is_some())
            };
            self.build_jobs |= has("build", "jobs");
            let set = TEST_THREAD_ENVS.into_iter().filter(|name| has("env", name));
            self.test_threads.extend(set);
        }
    }

    fn read_nextest_config(&mut self, path: &Path) {
        let config = read_toml(path);
        let profiles = config.as_ref().and_then(|c| c.get("profile")?.as_table());
        for (profile, settings) in profiles.into_iter().flatten() {
            let Some(threads) = settings.get("test-threads") else {
                continue;
            };
            if profile == "default" {
                self.test_threads.push(NEXTEST_THREADS_ENV);
            } else if let Some(threads) = threads.as_integer().and_then(|n| n.try_into().ok()) {
                let lowest = self.other_profile_threads.unwrap_or(threads);
                self.other_profile_threads = Some(lowest.min(threads));
            }
        }
    }
}

fn read_toml(path: &Path) -> Option<toml::Table> {
    toml::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn cargo_home() -> Option<PathBuf> {
    let dir = std::env::var_os("CARGO_HOME").map(PathBuf::from);
    dir.or_else(|| Some(dirs::home_dir()?.join(".cargo")))
}

fn make_knows_named_pipes() -> bool {
    std::process::Command::new("make")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|out| version_knows_named_pipes(&String::from_utf8_lossy(&out.stdout)))
}

fn version_knows_named_pipes(output: &str) -> bool {
    let version = || {
        let version = output.lines().next()?.strip_prefix("GNU Make ")?;
        let mut parts = version.split('.').map(|part| part.trim().parse().ok());
        Some((parts.next()??, parts.next()??))
    };
    version().is_some_and(|version: (u32, u32)| version >= (4, 4))
}

#[cfg(unix)]
pub(crate) use pool::JobPool;

/// Named pipes are Unix-only. Elsewhere, only the limits per run apply.
#[cfg(not(unix))]
pub(crate) struct JobPool;

#[cfg(not(unix))]
impl JobPool {
    fn start(_: usize, _: PathBuf) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn pipe(&self) -> &Path {
        Path::new("")
    }
}

#[cfg(unix)]
mod pool {
    use fs2::FileExt;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant, SystemTime};

    /// How often the broker looks at its pipe.
    const TICK: Duration = Duration::from_millis(100);

    /// Longest pause, in ticks, before offering a slot again after nobody took
    /// the last one.
    const MAX_PAUSE: u32 = 5;

    /// The broker gives up after this many failed ticks in a row, about a minute.
    /// Fewer can pass, such as a system that is out of file descriptors.
    const MAX_FAILURES: u32 = 600;

    /// If builds have slots, but took none and gave none back for this long, the
    /// slots were lost with a killed build. If they weren't, because all jobs take
    /// that long, there are more jobs than there should be until they end.
    const LOST_AFTER: Duration = Duration::from_secs(180);

    const DIR_PREFIX: &str = "gru-build-jobs-";

    /// One agent run's share of the slots.
    pub(crate) struct JobPool {
        /// Holds the pipe. Outside `~/.gru`, because the path mustn't have spaces,
        /// and because agents with a sandbox can write there.
        dir: tempfile::TempDir,
        /// Lock on `dir`, which tells other processes that it is in use.
        _dir_lock: File,
        /// Dropped to stop the broker.
        stop: Option<mpsc::Sender<()>>,
        broker: Option<std::thread::JoinHandle<()>>,
    }

    impl JobPool {
        pub(super) fn start(jobs: usize, slots_dir: PathBuf) -> io::Result<Self> {
            std::fs::create_dir_all(&slots_dir)?;
            let mut parent = std::env::temp_dir();
            if parent.to_string_lossy().contains(char::is_whitespace) {
                parent = "/tmp".into();
            }
            remove_abandoned(&parent);
            let dir = tempfile::Builder::new()
                .prefix(DIR_PREFIX)
                .tempdir_in(parent)?;
            let dir_lock = File::open(dir.path())?;
            dir_lock.try_lock_exclusive()?;
            let pipe = pipe_in(dir.path());
            create_pipe(&pipe)?;

            let mut broker = Broker::new(pipe, Slots::new(slots_dir, jobs))?;
            let (stop, stopped) = mpsc::channel::<()>();
            let thread = std::thread::Builder::new()
                .name("build-jobs".into())
                .spawn(move || {
                    let mut failures = 0;
                    while stopped.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
                        match broker.tick() {
                            Ok(()) => failures = 0,
                            Err(e) => {
                                failures += 1;
                                if failures == 1 {
                                    log::warn!("⚠️  Can't hand out build jobs, trying again: {e}");
                                } else if failures == MAX_FAILURES {
                                    log::warn!("⚠️  Stopped handing out build jobs: {e}");
                                    break;
                                }
                            }
                        }
                    }
                })?;
            Ok(Self {
                dir,
                _dir_lock: dir_lock,
                stop: Some(stop),
                broker: Some(thread),
            })
        }

        pub(super) fn pipe(&self) -> PathBuf {
            pipe_in(self.dir.path())
        }
    }

    impl Drop for JobPool {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(broker) = self.broker.take() {
                let _ = broker.join();
            }
        }
    }

    /// Removes the directories of workers that were killed, for example by
    /// `gru stop`.
    pub(super) fn remove_abandoned(parent: &Path) {
        // Its owner may not have locked a new one yet.
        const MIN_AGE: Duration = Duration::from_secs(60);
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let named = entry.file_name().to_string_lossy().starts_with(DIR_PREFIX);
            if !named || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let modified = entry.metadata().and_then(|m| m.modified()).ok();
            let age = modified.and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age >= MIN_AGE)
                && File::open(entry.path()).is_ok_and(|dir| dir.try_lock_exclusive().is_ok())
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn pipe_in(dir: &Path) -> PathBuf {
        dir.join("jobs")
    }

    fn create_pipe(path: &Path) -> io::Result<()> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `path` is a valid C string that outlives the call.
        match unsafe { libc::mkfifo(path.as_ptr(), 0o600) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// The slots that all Minions share, as lock files `0.lock`, `1.lock`, ...
    pub(super) struct Slots {
        dir: PathBuf,
        count: usize,
    }

    impl Slots {
        pub(super) fn new(dir: PathBuf, count: usize) -> Self {
            Self { dir, count }
        }

        /// Takes a free slot, held until the file is closed.
        pub(super) fn take(&self) -> Option<File> {
            (0..self.count).find_map(|i| {
                let file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(self.dir.join(format!("{i}.lock")))
                    .ok()?;
                file.try_lock_exclusive().ok().map(|()| file)
            })
        }

        fn open_wanted(&self) -> io::Result<File> {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(self.dir.join("wanted.lock"))
        }

        /// Tells the other brokers that this run's build has no slot at all, until the file
        /// is closed. `None` if one of them is just looking.
        fn ask(&self) -> Option<File> {
            let file = self.open_wanted().ok()?;
            FileExt::try_lock_shared(&file).ok().map(|()| file)
        }

        /// Whether a run with a build has no slot at all. Looking takes the lock for
        /// a moment, so two brokers that look at the same time can both see a request
        /// that isn't there. That costs one skipped offer.
        fn wanted(&self) -> bool {
            self.open_wanted()
                .is_ok_and(|file| file.try_lock_exclusive().is_err())
        }
    }

    /// Moves slots into and out of one run's pipe.
    pub(super) struct Broker {
        path: PathBuf,
        /// `None` only while [`Self::in_use`] looks for other readers.
        reader: Option<File>,
        writer: File,
        slots: Slots,
        /// Slot for the job that a build runs without asking for one. Only one, even
        /// if the run has several builds going.
        pub(super) own_job: Option<File>,
        /// Held while there is none for it.
        asking: Option<File>,
        /// Slots whose byte is in the pipe or with a build.
        pub(super) lent: Vec<File>,
        /// How many slots to offer next: doubles while builds take them all.
        offer: usize,
        /// Ticks to wait before the next offer.
        pause: u32,
        backoff: u32,
        /// When the builds last took a slot or gave one back, as far as Gru saw.
        last_used: Instant,
        /// When something was last put into the pipe. Taking doesn't change it.
        last_write: SystemTime,
        /// Whether the last tick offered slots.
        offered: bool,
        /// [`LOST_AFTER`], except in tests.
        pub(super) lost_after: Duration,
    }

    fn open_reader(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    fn open_writer(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    impl Broker {
        pub(super) fn new(path: PathBuf, slots: Slots) -> io::Result<Self> {
            // In this order: without a reader, a writer can't be opened.
            let reader = open_reader(&path)?;
            let writer = open_writer(&path)?;
            Ok(Self {
                path,
                reader: Some(reader),
                writer,
                slots,
                own_job: None,
                asking: None,
                lent: Vec::new(),
                offer: 1,
                pause: 0,
                backoff: 1,
                last_used: Instant::now(),
                last_write: SystemTime::UNIX_EPOCH,
                offered: false,
                lost_after: LOST_AFTER,
            })
        }

        pub(super) fn tick(&mut self) -> io::Result<()> {
            // What is still in the pipe isn't wanted, or a build would have taken
            // it. Another Minion may need it.
            let unused = self.drain()?;
            self.lent.truncate(self.lent.len().saturating_sub(unused));
            let taken = std::mem::take(&mut self.offered) && unused == 0;
            if self.written()? || taken || self.lent.is_empty() {
                self.last_used = Instant::now();
            } else if self.last_used.elapsed() >= self.lost_after {
                self.lent.clear();
            }

            if !self.in_use()? {
                // Bytes that a killed build had are gone, so nothing is lent.
                self.lent.clear();
                self.own_job = None;
                self.asking = None;
                self.offer = 1;
                self.pause = 0;
                self.backoff = 1;
                return Ok(());
            }
            if self.own_job.is_none() {
                self.own_job = self.slots.take();
                if self.own_job.is_none() {
                    self.asking = self.asking.take().or_else(|| self.slots.ask());
                    return Ok(());
                }
                self.asking = None;
            }

            if unused > 0 {
                // Cargo keeps the pipe open while it runs tests, so nobody may
                // want a slot for a long time.
                self.offer = 1;
                self.pause = self.backoff;
                self.backoff = (self.backoff * 2).min(MAX_PAUSE);
            } else if !self.lent.is_empty() {
                self.backoff = 1;
            }
            if self.slots.wanted() {
                return self.take_back();
            }
            if self.pause > 0 {
                self.pause -= 1;
                return Ok(());
            }
            self.offer_slots()
        }

        fn offer_slots(&mut self) -> io::Result<()> {
            let mut offered = 0;
            while offered < self.offer {
                let Some(slot) = self.slots.take() else { break };
                self.writer.write_all(b"+")?;
                self.lent.push(slot);
                offered += 1;
            }
            if offered == 0 {
                self.pause = 1;
            } else {
                self.offer = (offered * 2).min(self.slots.count);
                self.offered = true;
                // Only what the builds write says something about them.
                self.written()?;
            }
            Ok(())
        }

        /// Whether something was put into the pipe since the last call.
        fn written(&mut self) -> io::Result<bool> {
            let at = self.writer.metadata()?.modified()?;
            Ok(std::mem::replace(&mut self.last_write, at) != at)
        }

        /// Waits a moment for a job to end, to get its slot before the build uses
        /// it for the next one. The build often wins, but there are many jobs.
        fn take_back(&mut self) -> io::Result<()> {
            let Some(reader) = self.reader.as_ref().filter(|_| !self.lent.is_empty()) else {
                return Ok(());
            };
            let mut fd = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` is one valid pollfd, and its file is open during the call.
            unsafe { libc::poll(&mut fd, 1, TICK.as_millis() as libc::c_int) };
            let returned = self.drain()?;
            self.lent.truncate(self.lent.len().saturating_sub(returned));
            Ok(())
        }

        /// Takes all bytes out of the pipe.
        fn drain(&mut self) -> io::Result<usize> {
            let Some(reader) = &mut self.reader else {
                return Ok(0);
            };
            let mut total = 0;
            let mut buf = [0; 64];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => return Ok(total),
                    Ok(n) => total += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(total),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }

        /// Whether a build has the pipe open. Opening it for writing fails if it
        /// has no reader, so Gru's own is closed for that moment.
        ///
        /// Gru keeps it open otherwise, because the bytes in a pipe that nobody
        /// has open are lost: those that one build gave back would be missing for
        /// the next one, if that started within the same tick.
        fn in_use(&mut self) -> io::Result<bool> {
            self.reader = None;
            let probe = open_writer(&self.path);
            self.reader = Some(open_reader(&self.path)?);
            match probe {
                Ok(_) => Ok(true),
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(false),
                Err(e) => Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(limits: &Limits, name: &str) -> Option<String> {
        let var = limits.env.iter().find(|(n, _)| *n == name);
        var.map(|(_, value)| value.clone())
    }

    #[test]
    fn test_zero_turns_everything_off() {
        let tmp = tempfile::tempdir().unwrap();
        let slots = tmp.path().join("slots");
        let limits = Limits::new(0, slots.clone(), &Project::default(), |_| false);
        assert!(limits.env.is_empty());
        assert!(limits.pool.is_none());
        assert!(!slots.exists());
    }

    #[test]
    fn test_test_threads_are_half_the_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        for (jobs, threads) in [(1, "1"), (2, "1"), (5, "3"), (10, "5")] {
            let limits = Limits::new(jobs, tmp.path().into(), &Project::default(), |_| false);
            for name in TEST_THREAD_ENVS {
                assert_eq!(env_of(&limits, name).as_deref(), Some(threads));
            }
        }
    }

    #[test]
    fn test_user_values_win() {
        let tmp = tempfile::tempdir().unwrap();
        let project = Project::default();
        let limits = |set: &'static str| Limits::new(4, tmp.path().into(), &project, |n| n == set);

        let l = limits("NEXTEST_TEST_THREADS");
        assert_eq!(env_of(&l, "NEXTEST_TEST_THREADS"), None);
        assert_eq!(env_of(&l, "RUST_TEST_THREADS").as_deref(), Some("2"));

        for name in ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS", "CARGO_BUILD_JOBS"] {
            let l = limits(name);
            assert!(l.pool.is_none(), "{name}");
            assert_eq!(env_of(&l, CARGO_JOBSERVER_ENV), None, "{name}");
            assert_eq!(env_of(&l, CARGO_JOBS_ENV), None, "{name}");
        }
    }

    #[test]
    fn test_uses_make() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |path: &str, name: &str| {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("[[package]]\nname = \"{name}\"\n")).unwrap();
        };
        assert!(!Project::read(tmp.path(), None).uses_make);
        std::fs::write(tmp.path().join("Cargo.toml"), "").unwrap();
        assert!(
            Project::read(tmp.path(), None).uses_make,
            "not known without a lock file"
        );
        write("Cargo.lock", "cmake-parser");
        write("target/package/x/Cargo.lock", "cmake");
        assert!(!Project::read(tmp.path(), None).uses_make);
        // Without its own lock file, it is a member, or has none yet.
        let native = tmp.path().join("crates/native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("Cargo.toml"), "[package]\n").unwrap();
        assert!(!Project::read(tmp.path(), None).uses_make);
        assert!(Project::read(&tmp.path().join("crates"), None).uses_make);
        std::fs::write(native.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert!(Project::read(tmp.path(), None).uses_make);
        write("crates/native/Cargo.lock", "serde");
        assert!(!Project::read(tmp.path(), None).uses_make);
        write("crates/native/Cargo.lock", "openssl-src");
        assert!(Project::read(tmp.path(), None).uses_make);
    }

    #[test]
    fn test_project_settings_win() {
        // Relative to the checkout, whose parent is the temp directory.
        let read = |path: &str, contents: &str| {
            let tmp = tempfile::tempdir().unwrap();
            let checkout = tmp.path().join("repo");
            std::fs::create_dir_all(&checkout).unwrap();
            let path = checkout.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
            Project::read(&checkout, Some(&tmp.path().join("cargo-home")))
        };
        let (rust, nextest) = ("RUST_TEST_THREADS", "NEXTEST_TEST_THREADS");
        let env = "[env]\nRUST_TEST_THREADS = \"1\"\n";
        for path in [
            ".cargo/config.toml",
            ".cargo/config",
            "crates/a/.cargo/config.toml",
            "../.cargo/config.toml",
            "../cargo-home/config.toml",
        ] {
            assert_eq!(read(path, env).test_threads, [rust], "{path}");
        }
        let forced = "env.RUST_TEST_THREADS = { value = \"1\", force = true }\n";
        assert_eq!(read(".cargo/config.toml", forced).test_threads, [rust]);
        let config = "[profile.default]\ntest-threads = 8\n";
        let project = read(".config/nextest.toml", config);
        assert_eq!(project.test_threads, [nextest]);
        // Other profiles only count if the limit, here 2, is higher.
        for (threads, expected) in [(1, None), (2, Some("2")), (12, Some("2"))] {
            let config = format!("[profile.ci]\ntest-threads = {threads}\n");
            let project = read(".config/nextest.toml", &config);
            let tmp = tempfile::tempdir().unwrap();
            let limits = Limits::new(4, tmp.path().into(), &project, |_| false);
            assert_eq!(env_of(&limits, nextest).as_deref(), expected, "{threads}");
            assert_eq!(env_of(&limits, rust).as_deref(), Some("2"));
        }
        let unrelated = read(".config/nextest.toml", "[profile.default]\nretries = 1\n");
        assert!(unrelated.test_threads.is_empty());
        let unrelated = read(".cargo/config.toml", "[env]\nFOO = \"1\"\n");
        assert!(unrelated.test_threads.is_empty() && !unrelated.build_jobs);
        assert!(read(".cargo/config.toml", "[build]\njobs = 2\n").build_jobs);

        // The other runner is still limited, and so are builds.
        let tmp = tempfile::tempdir().unwrap();
        let project = read(".cargo/config.toml", env);
        let limits = Limits::new(4, tmp.path().into(), &project, |_| false);
        assert_eq!(env_of(&limits, rust), None);
        assert_eq!(env_of(&limits, nextest).as_deref(), Some("2"));
        assert_eq!(limits.pool.is_some(), cfg!(unix));
    }

    #[test]
    fn test_builds_are_limited_separately_without_a_pool() {
        let tmp = tempfile::tempdir().unwrap();
        // The slots can't be created under a file, so there is no pool.
        let file = tmp.path().join("file");
        std::fs::write(&file, "").unwrap();
        for (build_jobs, expected) in [(false, Some("2")), (true, None)] {
            let project = Project {
                build_jobs,
                ..Project::default()
            };
            let limits = Limits::new(4, file.join("slots"), &project, |_| false);
            assert!(limits.pool.is_none());
            assert_eq!(env_of(&limits, CARGO_JOBS_ENV).as_deref(), expected);
        }
    }

    #[test]
    fn test_make_version() {
        for (output, expected) in [
            ("GNU Make 3.81\nCopyright", false),
            ("GNU Make 4.3\n", false),
            ("GNU Make 4.4\n", true),
            ("GNU Make 4.4.1\n", true),
            ("GNU Make 5.0\n", true),
            ("bmake 20240101\n", false),
            ("", false),
        ] {
            assert_eq!(version_knows_named_pipes(output), expected, "{output}");
        }
    }

    #[cfg(unix)]
    mod pool {
        use super::super::pool::*;
        use super::*;
        use std::fs::{File, OpenOptions};
        use std::io::{Read, Write};
        use std::os::unix::fs::OpenOptionsExt;

        struct Fixture {
            tmp: tempfile::TempDir,
            count: usize,
        }

        impl Fixture {
            fn new(count: usize) -> Self {
                let tmp = tempfile::tempdir().unwrap();
                Self { tmp, count }
            }

            fn slots(&self) -> Slots {
                Slots::new(self.tmp.path().into(), self.count)
            }

            fn broker(&self, name: &str) -> (Broker, PathBuf) {
                let pipe = self.tmp.path().join(name);
                let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
                // SAFETY: `path` is a valid C string that outlives the call.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                (Broker::new(pipe.clone(), self.slots()).unwrap(), pipe)
            }

            fn free(&self) -> usize {
                let slots = self.slots();
                std::iter::from_fn(|| slots.take())
                    .collect::<Vec<_>>()
                    .len()
            }
        }

        /// Opens the pipe the way Cargo does.
        fn build(pipe: &Path) -> File {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(pipe)
                .unwrap()
        }

        /// Takes all jobs on offer.
        fn take_jobs(build: &mut File) -> usize {
            build.read(&mut [0; 64]).unwrap_or(0)
        }

        /// Ticks until the build has taken all it can get.
        fn fill(broker: &mut Broker, build: &mut File) -> usize {
            let mut jobs = 0;
            for _ in 0..20 {
                broker.tick().unwrap();
                jobs += take_jobs(build);
            }
            jobs
        }

        #[test]
        fn test_no_slots_held_without_a_build() {
            let f = Fixture::new(3);
            let (mut broker, _) = f.broker("a");
            for _ in 0..5 {
                broker.tick().unwrap();
            }
            assert_eq!(f.free(), 3);
        }

        #[test]
        fn test_builds_share_the_slots() {
            let f = Fixture::new(4);
            let (mut a, pipe_a) = f.broker("a");
            let (mut b, pipe_b) = f.broker("b");
            let mut build_a = build(&pipe_a);
            let mut build_b = build(&pipe_b);

            // One slot is for the job a build runs without asking.
            assert_eq!(fill(&mut a, &mut build_a), 3);
            assert_eq!(fill(&mut b, &mut build_b), 0);
            assert!(b.own_job.is_none());

            // The next job that ends makes room for b's own, although there are
            // more to do in a.
            build_a.write_all(b"+").unwrap();
            a.tick().unwrap();
            b.tick().unwrap();
            assert!(b.own_job.is_some());
            assert_eq!((a.lent.len(), b.lent.len()), (2, 0));

            // What a doesn't need any more goes to b.
            build_a.write_all(b"++").unwrap();
            a.tick().unwrap();
            assert_eq!(fill(&mut b, &mut build_b), 2);
        }

        #[test]
        fn test_slots_are_taken_back_for_a_build_without_any() {
            let f = Fixture::new(4);
            let (mut a, pipe_a) = f.broker("a");
            let (mut b, pipe_b) = f.broker("b");
            let mut build_a = build(&pipe_a);
            let _build_b = build(&pipe_b);
            assert_eq!(fill(&mut a, &mut build_a), 3);
            b.tick().unwrap();

            // The job ends while a is waiting for that.
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    build_a.write_all(b"+").unwrap();
                });
                a.tick().unwrap();
            });
            // Slow machines may need another look.
            a.tick().unwrap();
            assert_eq!(a.lent.len(), 2);
            b.tick().unwrap();
            assert!(b.own_job.is_some());

            // A build that ends stops asking.
            let (mut c, pipe_c) = f.broker("c");
            let build_c = build(&pipe_c);
            assert_eq!(fill(&mut a, &mut build_a), 0);
            c.tick().unwrap();
            assert!(c.own_job.is_none());
            assert_eq!(fill(&mut a, &mut build_a), 0);
            build_a.write_all(b"+").unwrap();
            drop(build_c);
            c.tick().unwrap();
            // So a may use the slot of the job that ended again.
            assert_eq!(fill(&mut a, &mut build_a), 1);
        }

        #[test]
        fn test_killed_build_gives_its_slots_back() {
            let f = Fixture::new(4);
            let (mut broker, pipe) = f.broker("a");
            let mut killed = build(&pipe);
            assert_eq!(fill(&mut broker, &mut killed), 3);
            assert_eq!(f.free(), 0);

            drop(killed);
            broker.tick().unwrap();
            assert_eq!(f.free(), 4);
            assert_eq!(fill(&mut broker, &mut build(&pipe)), 3);
        }

        #[test]
        fn test_slots_of_killed_build_come_back_during_another_one() {
            let f = Fixture::new(4);
            let (mut broker, pipe) = f.broker("a");
            broker.lost_after = std::time::Duration::from_millis(200);
            let mut killed = build(&pipe);
            broker.tick().unwrap();
            assert_eq!(take_jobs(&mut killed), 1);
            // Runs tests: has the pipe open, but wants no slots. What Gru offers
            // in vain mustn't look as if slots were in use.
            let _running_tests = build(&pipe);
            drop(killed);
            let start = std::time::Instant::now();
            while !broker.lent.is_empty() || f.free() < 3 {
                assert!(start.elapsed().as_secs() < 10);
                std::thread::sleep(std::time::Duration::from_millis(5));
                broker.tick().unwrap();
            }
            assert!(start.elapsed() >= broker.lost_after);
        }

        #[test]
        fn test_slots_in_use_are_not_taken_for_lost() {
            let f = Fixture::new(4);
            let (mut broker, pipe) = f.broker("a");
            let mut build = build(&pipe);
            assert_eq!(fill(&mut broker, &mut build), 3);
            broker.lost_after = std::time::Duration::from_millis(100);
            for _ in 0..30 {
                // A job ends, and the next one starts.
                std::thread::sleep(std::time::Duration::from_millis(10));
                build.write_all(b"+").unwrap();
                assert_eq!(take_jobs(&mut build), 1);
                broker.tick().unwrap();
                assert_eq!(broker.lent.len(), 3);
            }
        }

        #[test]
        fn test_next_build_within_a_tick_loses_nothing() {
            let f = Fixture::new(4);
            let (mut broker, pipe) = f.broker("a");
            let mut first = build(&pipe);
            assert_eq!(fill(&mut broker, &mut first), 3);
            first.write_all(b"+++").unwrap();
            drop(first);

            let mut next = build(&pipe);
            broker.tick().unwrap();
            assert_eq!(broker.lent.len(), 0);
            assert_eq!(fill(&mut broker, &mut next), 3);
        }

        #[test]
        fn test_build_that_wants_nothing_leaves_slots_to_others() {
            let f = Fixture::new(4);
            let (mut broker, pipe) = f.broker("a");
            let _running_tests = build(&pipe);
            let mut offered = 0;
            for _ in 0..60 {
                broker.tick().unwrap();
                offered += broker.lent.len();
                assert!(broker.lent.len() <= 1);
            }
            assert!((1..=15).contains(&offered), "{offered}");
        }

        /// The broker of a worker that dies runs no cleanup; closing its files,
        /// as the system does, is enough.
        #[test]
        fn test_ended_worker_frees_its_slots() {
            let f = Fixture::new(2);
            let (mut broker, pipe) = f.broker("a");
            let mut orphan = build(&pipe);
            assert_eq!(fill(&mut broker, &mut orphan), 1);
            drop(broker);
            assert_eq!(f.free(), 2);
        }

        #[test]
        fn test_pool_serves_and_cleans_up() {
            let f = Fixture::new(2);
            let limits = Limits::new(2, f.tmp.path().into(), &Project::default(), |_| false);
            let flags = env_of(&limits, CARGO_JOBSERVER_ENV).unwrap();
            let pipe = PathBuf::from(flags.split("fifo:").nth(1).unwrap());
            let pool = limits.pool.unwrap();

            let mut build = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe)
                .unwrap();
            build.read_exact(&mut [0]).unwrap();
            assert_eq!(f.free(), 0);
            drop(pool);
            assert_eq!(f.free(), 2);
            assert!(!pipe.exists());
        }

        #[test]
        fn test_pool_goes_on_after_an_error() {
            let f = Fixture::new(2);
            let limits = Limits::new(2, f.tmp.path().into(), &Project::default(), |_| false);
            let flags = env_of(&limits, CARGO_JOBSERVER_ENV).unwrap();
            let pipe = PathBuf::from(flags.split("fifo:").nth(1).unwrap());
            let away = pipe.with_extension("away");
            std::fs::rename(&pipe, &away).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(500));
            std::fs::rename(&away, &pipe).unwrap();

            let mut build = build(&pipe);
            let start = std::time::Instant::now();
            while take_jobs(&mut build) == 0 {
                assert!(start.elapsed().as_secs() < 10);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        #[test]
        fn test_remove_abandoned() {
            let tmp = tempfile::tempdir().unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
            let dir = |name: &str, modified| {
                let path = tmp.path().join(name);
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("jobs"), "").unwrap();
                let file = File::open(&path).unwrap();
                crate::lab_log::set_mtime(&file, modified).unwrap();
                (path, file)
            };
            let (abandoned, _) = dir("gru-build-jobs-a", old);
            let (used, lock) = dir("gru-build-jobs-b", old);
            fs2::FileExt::lock_exclusive(&lock).unwrap();
            let (new, _) = dir("gru-build-jobs-c", std::time::SystemTime::now());
            let (other, _) = dir("other", old);

            remove_abandoned(tmp.path());
            assert!(!abandoned.exists());
            assert!(used.exists() && new.exists() && other.exists());
        }
    }
}
