//! CPU and disk usage sampling for an agent's process tree.
//!
//! The silence watchdog (`silence_watchdog.rs`) compares two samples to tell
//! an agent waiting on a long, silent build from one that is wedged.
//!
//! Linux reads `/proc`. Other Unixes run `ps`, plus `proc_pid_rusage` on macOS
//! for disk I/O and the CPU time of exited children. On other platforms
//! sampling always fails, and callers fall back to judging by output alone.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::{Duration, Instant};

/// Share of one CPU core, averaged between two samples, above which a tree
/// counts as active. An idle agent CLI's timers use under 1%.
const ACTIVE_CPU_FRACTION: f64 = 0.05;

/// Disk bytes read and written between two samples above which a tree counts
/// as active. High enough to ignore an idle agent's own log writes.
const ACTIVE_IO_BYTES: u64 = 1024 * 1024;

/// How long to wait for one sample.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);

/// One row of the system process table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProcessRow {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) pgid: u32,
    /// Start time in the platform's own format, only compared for equality.
    pub(crate) started: String,
    /// Exited, but its parent hasn't waited for it yet.
    pub(crate) zombie: bool,
    usage: Usage,
}

/// Reads the system process table. `None` if that fails or takes too long.
pub(crate) async fn process_table() -> Option<Vec<ProcessRow>> {
    with_sample_timeout(platform::process_table()).await
}

/// Cumulative resource usage of one process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
    cpu: Duration,
    /// CPU time of child processes that have exited and been waited for.
    reaped_cpu: Duration,
    io_bytes: u64,
}

/// Resource usage of every process in an agent's tree at one moment.
#[derive(Debug)]
pub(crate) struct TreeSample {
    taken_at: Instant,
    processes: HashMap<u32, Usage>,
}

impl TreeSample {
    /// Whether the tree used a meaningful amount of CPU or disk since
    /// `previous`.
    pub(crate) fn is_active_since(&self, previous: &TreeSample) -> bool {
        self.is_active(previous, platform::IO_INCLUDES_REAPED)
    }

    /// `io_includes_reaped` says whether a process's I/O count takes in its
    /// children's when they are reaped.
    fn is_active(&self, previous: &TreeSample, io_includes_reaped: bool) -> bool {
        let mut cpu = Duration::ZERO;
        let mut reaped_cpu = Duration::ZERO;
        let mut io_bytes = 0u64;
        for (pid, now) in &self.processes {
            // A process missing from `previous` started since then, so all of
            // its usage is new. Counters that went backwards mean the PID was
            // reused, which is the same case.
            let before = previous
                .processes
                .get(pid)
                .filter(|b| {
                    b.cpu <= now.cpu && b.reaped_cpu <= now.reaped_cpu && b.io_bytes <= now.io_bytes
                })
                .copied()
                .unwrap_or_default();
            cpu += now.cpu - before.cpu;
            reaped_cpu += now.reaped_cpu - before.reaped_cpu;
            io_bytes = io_bytes.saturating_add(now.io_bytes - before.io_bytes);
        }
        // Reaped time is how a build made of many short processes shows up:
        // few of them are alive at any sample. A process that was in
        // `previous` and has exited since brings its older usage along with
        // it, so take that part out.
        let exited = || {
            previous
                .processes
                .iter()
                .filter(|(pid, _)| !self.processes.contains_key(pid))
                .map(|(_, usage)| usage)
        };
        let seen_cpu: Duration = exited().map(|u| u.cpu + u.reaped_cpu).sum();
        cpu += reaped_cpu.saturating_sub(seen_cpu);
        if io_includes_reaped {
            let seen_io: u64 = exited().map(|u| u.io_bytes).sum();
            io_bytes = io_bytes.saturating_sub(seen_io);
        }
        let interval = self.taken_at.saturating_duration_since(previous.taken_at);
        cpu > interval.mul_f64(ACTIVE_CPU_FRACTION) || io_bytes > ACTIVE_IO_BYTES
    }
}

async fn with_sample_timeout<T>(sampling: impl Future<Output = Option<T>>) -> Option<T> {
    match tokio::time::timeout(SAMPLE_TIMEOUT, sampling).await {
        Ok(sample) => sample,
        Err(_) => {
            log::debug!("Process tree sampling timed out");
            None
        }
    }
}

/// Follows one agent's processes across samples.
///
/// A process stays in the tree once seen, even if its parent exits and it is
/// reparented to init. That includes processes in Gru's own group, which can't
/// be traced by group.
#[derive(Debug, Default)]
pub(crate) struct ProcessTree {
    /// Start time of each live process seen in the tree, by PID. A different
    /// start time means the PID was reused.
    known: HashMap<u32, String>,
    /// Start time of the leader of each process group seen in the tree, by
    /// group ID. `None` if the leader had already exited. A PID isn't reused
    /// while its group has members, so a new process with the group's ID means
    /// the group seen earlier is gone.
    groups: HashMap<u32, Option<String>>,
}

impl ProcessTree {
    /// Samples the process tree rooted at `root`. Returns `None` if the
    /// process table can't be read in time or `root` is gone.
    pub(crate) async fn sample(&mut self, root: u32) -> Option<TreeSample> {
        let sampling = async {
            let rows = self.live_members(root).await?;
            // Reading per-process usage can touch `/proc`, so keep it off the
            // runtime's worker threads.
            tokio::task::spawn_blocking(move || TreeSample {
                processes: rows
                    .iter()
                    .map(|row| (row.pid, platform::complete_usage(row)))
                    .collect(),
                taken_at: Instant::now(),
            })
            .await
            .ok()
        };
        with_sample_timeout(sampling).await
    }

    /// Notes which processes are in the tree now, without reading their usage.
    pub(crate) async fn track(&mut self, root: u32) {
        with_sample_timeout(self.live_members(root)).await;
    }

    async fn live_members(&mut self, root: u32) -> Option<Vec<ProcessRow>> {
        let mut rows = platform::process_table().await?;
        let members = self.update(&rows, root, platform::own_process_group());
        rows.retain(|row| members.contains(&row.pid));
        (!rows.is_empty()).then_some(rows)
    }

    /// Returns the PIDs of `root`, every process seen in the tree before, all
    /// their descendants, and the other members of their process groups, and
    /// remembers them for the next call.
    ///
    /// `own_pgid` is Gru's group. The agent is spawned into it, so it also
    /// holds processes that have nothing to do with the agent and is never
    /// expanded.
    fn update(&mut self, rows: &[ProcessRow], root: u32, own_pgid: Option<u32>) -> HashSet<u32> {
        let started: HashMap<u32, &String> =
            rows.iter().map(|row| (row.pid, &row.started)).collect();
        if !started.contains_key(&root) {
            return HashSet::new();
        }
        self.known
            .retain(|pid, seen| started.get(pid).is_some_and(|now| *now == seen));
        self.groups.retain(|pgid, leader| match started.get(pgid) {
            Some(now) => leader.as_ref() == Some(*now),
            None => true,
        });

        let mut members: HashSet<u32> = self.known.keys().copied().collect();
        members.insert(root);
        let mut groups: HashSet<u32> = self.groups.keys().copied().collect();
        loop {
            let before = (members.len(), groups.len());
            for row in rows {
                if members.contains(&row.ppid) || groups.contains(&row.pgid) {
                    members.insert(row.pid);
                }
                if members.contains(&row.pid) && Some(row.pgid) != own_pgid {
                    groups.insert(row.pgid);
                }
            }
            // Parents can be listed after their children, so repeat until a
            // pass adds nothing.
            if (members.len(), groups.len()) == before {
                break;
            }
        }

        // Rebuilding from live rows also forgets groups with no members left.
        let live = || rows.iter().filter(|row| members.contains(&row.pid));
        self.known = live().map(|row| (row.pid, row.started.clone())).collect();
        self.groups = live()
            .filter(|row| Some(row.pgid) != own_pgid)
            .map(|row| (row.pgid, started.get(&row.pgid).map(|s| s.to_string())))
            .collect();
        members
    }
}

/// Parses `/proc/<pid>/stat`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(stat: &str, ticks_per_sec: u64) -> Option<ProcessRow> {
    // The command name is parenthesized and may itself contain spaces and
    // parentheses, so split around the outermost pair.
    let (pid, rest) = stat.split_once('(')?;
    let (_, rest) = rest.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // `fields[0]` is field 3 (state) in proc(5) numbering.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let cutime: u64 = fields.get(13)?.parse().ok()?;
    let cstime: u64 = fields.get(14)?.parse().ok()?;
    let to_duration =
        |ticks: u64| Duration::from_secs_f64(ticks as f64 / ticks_per_sec.max(1) as f64);
    Some(ProcessRow {
        pid: pid.trim().parse().ok()?,
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.to_string(),
        zombie: matches!(*fields.first()?, "Z" | "X"),
        usage: Usage {
            cpu: to_duration(utime + stime),
            reaped_cpu: to_duration(cutime + cstime),
            io_bytes: 0,
        },
    })
}

/// Parses one line of `ps -o pid=,ppid=,pgid=,stat=,time=,lstart=`.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_ps_line(line: &str) -> Option<ProcessRow> {
    let mut fields = line.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgid = fields.next()?.parse().ok()?;
    let zombie = fields.next()?.starts_with('Z');
    let cpu = parse_ps_time(fields.next()?)?;
    // `lstart` is the rest of the line, like `Fri Dec 18 23:02:01 2026`.
    let started = fields.collect::<Vec<_>>().join(" ");
    (!started.is_empty()).then(|| ProcessRow {
        pid,
        ppid,
        pgid,
        started,
        zombie,
        usage: Usage {
            cpu,
            ..Usage::default()
        },
    })
}

/// Parses a `ps` CPU time: `[[dd-]hh:]mm:ss[.cc]`.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_ps_time(time: &str) -> Option<Duration> {
    let (days, clock) = match time.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, time),
    };
    let (whole, seconds) = clock.rsplit_once(':')?;
    let mut minutes = 0u64;
    for part in whole.split(':') {
        minutes = minutes
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)?;
    }
    let seconds = Duration::try_from_secs_f64(seconds.parse().ok()?).ok()?;
    let whole_secs = days
        .checked_mul(86_400)?
        .checked_add(minutes.checked_mul(60)?)?;
    Duration::from_secs(whole_secs).checked_add(seconds)
}

#[cfg(unix)]
fn unix_process_group() -> Option<u32> {
    // SAFETY: getpgrp takes no arguments and cannot fail.
    u32::try_from(unsafe { libc::getpgrp() }).ok()
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{parse_proc_stat, ProcessRow, Usage};

    /// `/proc/<pid>/io` adds a child's counts to its parent's on reaping.
    pub(super) const IO_INCLUDES_REAPED: bool = true;

    pub(super) use super::unix_process_group as own_process_group;

    pub(super) async fn process_table() -> Option<Vec<ProcessRow>> {
        tokio::task::spawn_blocking(read_proc).await.ok()?
    }

    fn read_proc() -> Option<Vec<ProcessRow>> {
        // SAFETY: sysconf only reads a system constant.
        let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let rows = std::fs::read_dir("/proc")
            .ok()?
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                name.to_string_lossy().bytes().all(|b| b.is_ascii_digit())
            })
            // Processes can exit between the listing and the read.
            .filter_map(|entry| std::fs::read(entry.path().join("stat")).ok())
            .filter_map(|stat| parse_proc_stat(&String::from_utf8_lossy(&stat), ticks))
            .collect();
        Some(rows)
    }

    /// Adds the disk I/O that `/proc/<pid>/stat` doesn't report.
    pub(super) fn complete_usage(row: &ProcessRow) -> Usage {
        let io = std::fs::read_to_string(format!("/proc/{}/io", row.pid)).unwrap_or_default();
        Usage {
            io_bytes: io
                .lines()
                .filter_map(|line| line.split_once(':'))
                .filter(|(key, _)| matches!(*key, "read_bytes" | "write_bytes"))
                .filter_map(|(_, value)| value.trim().parse::<u64>().ok())
                .sum(),
            ..row.usage
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod platform {
    use super::{parse_ps_line, ProcessRow, Usage};

    pub(super) const IO_INCLUDES_REAPED: bool = false;

    pub(super) use super::unix_process_group as own_process_group;

    pub(super) async fn process_table() -> Option<Vec<ProcessRow>> {
        let output = tokio::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,pgid=,stat=,time=,lstart="])
            // Keeps the decimal separator a '.'.
            .env("LC_ALL", "C")
            // Keeps start times the same across a clock change.
            .env("TZ", "UTC")
            .stdin(std::process::Stdio::null())
            // A hung `ps` is killed when the sampling timeout drops this.
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let rows = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(parse_ps_line)
            .collect();
        Some(rows)
    }

    /// Adds the disk I/O and reaped children's CPU time that `ps` doesn't
    /// report.
    #[cfg(target_os = "macos")]
    pub(super) fn complete_usage(row: &ProcessRow) -> Usage {
        let Ok(pid) = libc::c_int::try_from(row.pid) else {
            return row.usage;
        };
        // SAFETY: rusage_info_v2 is plain integers, so all-zero is valid, and
        // the buffer is the type RUSAGE_INFO_V2 asks the kernel to fill.
        let info = unsafe {
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            let buffer = (&mut info as *mut libc::rusage_info_v2).cast();
            if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, buffer) != 0 {
                return row.usage;
            }
            info
        };
        Usage {
            reaped_cpu: mach_ticks_to_duration(
                info.ri_child_user_time
                    .saturating_add(info.ri_child_system_time),
            ),
            io_bytes: info
                .ri_diskio_bytesread
                .saturating_add(info.ri_diskio_byteswritten),
            ..row.usage
        }
    }

    /// `proc_pid_rusage` reports times in mach ticks, which are nanoseconds on
    /// Intel but not on Apple silicon.
    #[cfg(target_os = "macos")]
    #[allow(deprecated)] // libc points to the `mach2` crate for these.
    fn mach_ticks_to_duration(ticks: u64) -> std::time::Duration {
        let mut timebase = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: the pointer is to a valid, writable timebase struct.
        let status = unsafe { libc::mach_timebase_info(&mut timebase) };
        if status != 0 || timebase.denom == 0 {
            return std::time::Duration::ZERO;
        }
        let nanos = u128::from(ticks) * u128::from(timebase.numer) / u128::from(timebase.denom);
        std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn complete_usage(row: &ProcessRow) -> Usage {
        row.usage
    }
}

#[cfg(not(unix))]
mod platform {
    use super::{ProcessRow, Usage};

    pub(super) const IO_INCLUDES_REAPED: bool = false;

    pub(super) async fn process_table() -> Option<Vec<ProcessRow>> {
        None
    }

    pub(super) fn own_process_group() -> Option<u32> {
        None
    }

    pub(super) fn complete_usage(row: &ProcessRow) -> Usage {
        row.usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, ppid: u32, pgid: u32) -> ProcessRow {
        ProcessRow {
            pid,
            ppid,
            pgid,
            started: "t0".to_string(),
            zombie: false,
            usage: Usage::default(),
        }
    }

    fn started(mut row: ProcessRow, started: &str) -> ProcessRow {
        row.started = started.to_string();
        row
    }

    /// Members found by a tree with no history.
    fn tree_members(rows: &[ProcessRow], root: u32, own_pgid: Option<u32>) -> HashSet<u32> {
        ProcessTree::default().update(rows, root, own_pgid)
    }

    fn sample(taken_at: Instant, processes: &[(u32, u64, u64)]) -> TreeSample {
        TreeSample {
            taken_at,
            processes: processes
                .iter()
                .map(|&(pid, cpu_ms, io_bytes)| {
                    let cpu = Duration::from_millis(cpu_ms);
                    let usage = Usage {
                        cpu,
                        io_bytes,
                        ..Usage::default()
                    };
                    (pid, usage)
                })
                .collect(),
        }
    }

    #[test]
    fn test_tree_members_finds_descendants_in_any_order() {
        let rows = [row(30, 20, 5), row(20, 10, 5), row(10, 1, 5), row(40, 1, 5)];
        assert_eq!(
            tree_members(&rows, 10, Some(5)),
            HashSet::from([10, 20, 30])
        );
    }

    #[test]
    fn test_tree_members_includes_reparented_group_members() {
        // 21 was started by 20's group, then its parent exited. 22 is its
        // child in yet another group, which 23 also belongs to.
        let rows = [
            row(23, 1, 22),
            row(22, 21, 22),
            row(21, 1, 20),
            row(20, 10, 20),
            row(10, 1, 5),
        ];
        assert_eq!(
            tree_members(&rows, 10, Some(5)),
            HashSet::from([10, 20, 21, 22, 23])
        );
    }

    #[test]
    fn test_tree_members_expands_root_group_found_late() {
        let rows = [row(20, 1, 10), row(10, 1, 10)];
        assert_eq!(tree_members(&rows, 10, Some(5)), HashSet::from([10, 20]));
    }

    #[test]
    fn test_tree_members_empty_when_root_is_gone() {
        assert!(tree_members(&[row(20, 10, 10)], 10, None).is_empty());
    }

    #[test]
    fn test_tree_keeps_seen_processes_after_reparenting() {
        // 30 is in Gru's own group (5) and 31 is in the launcher's (20).
        let mut tree = ProcessTree::default();
        let launcher = [
            row(10, 1, 5),
            row(20, 10, 20),
            row(30, 20, 5),
            row(31, 20, 20),
        ];
        assert_eq!(
            tree.update(&launcher, 10, Some(5)),
            HashSet::from([10, 20, 30, 31])
        );

        // The launcher exits. New children, and new members of its group, are
        // still found; an unrelated process in Gru's group is not.
        let reparented = [
            row(10, 1, 5),
            row(30, 1, 5),
            row(31, 1, 20),
            row(32, 30, 5),
            row(33, 1, 20),
            row(40, 1, 5),
        ];
        let expected = HashSet::from([10, 30, 31, 32, 33]);
        assert_eq!(tree.update(&reparented, 10, Some(5)), expected);
        assert_eq!(tree.update(&reparented, 10, Some(5)), expected);
    }

    #[test]
    fn test_tree_finds_new_group_members_after_seen_ones_exit() {
        let mut tree = ProcessTree::default();
        tree.update(&[row(10, 1, 5), row(20, 10, 20)], 10, Some(5));
        assert_eq!(
            tree.update(&[row(10, 1, 5), row(21, 1, 20)], 10, Some(5)),
            HashSet::from([10, 21])
        );
    }

    #[test]
    fn test_tree_drops_reused_pids_and_groups() {
        let mut tree = ProcessTree::default();
        let first = [row(10, 1, 5), row(20, 10, 20), row(30, 20, 5)];
        tree.update(&first, 10, Some(5));

        // 30 is now another process, and so is 20, leading a new group.
        let reused = [
            row(10, 1, 5),
            started(row(20, 1, 20), "t1"),
            started(row(21, 20, 20), "t1"),
            started(row(30, 1, 5), "t1"),
        ];
        assert_eq!(tree.update(&reused, 10, Some(5)), HashSet::from([10]));

        // The same when the leader was already gone when the group was seen.
        let mut tree = ProcessTree::default();
        tree.update(&[row(10, 1, 5), row(21, 10, 20)], 10, Some(5));
        assert_eq!(tree.update(&reused, 10, Some(5)), HashSet::from([10]));
    }

    #[test]
    fn test_is_active_since() {
        let start = Instant::now();
        let before = sample(start, &[(1, 5_000, 0), (2, 90_000, 0)]);
        let later = start + Duration::from_secs(30);

        // 5% of 30s is 1.5s.
        assert!(!sample(later, &[(1, 5_300, 4096), (2, 90_000, 0)]).is_active_since(&before));
        assert!(sample(later, &[(1, 5_300, 0), (2, 92_000, 0)]).is_active_since(&before));
        // All of a new process's usage counts; an exited one's doesn't.
        assert!(sample(later, &[(1, 5_000, 0), (3, 2_000, 0)]).is_active_since(&before));
        assert!(!sample(later, &[(1, 5_000, 0)]).is_active_since(&before));
        // Disk I/O alone is enough.
        assert!(sample(later, &[(1, 5_000, 2 * ACTIVE_IO_BYTES)]).is_active_since(&before));
        // A reused PID starts from zero.
        assert!(sample(later, &[(2, 2_000, 0)]).is_active_since(&before));
    }

    #[test]
    fn test_is_active_since_counts_reaped_children_once() {
        let start = Instant::now();
        let later = start + Duration::from_secs(30);
        let with_reaped = |mut sample: TreeSample, reaped_secs| {
            sample.processes.get_mut(&1).unwrap().reaped_cpu = Duration::from_secs(reaped_secs);
            sample
        };

        // Children that started and exited between the samples.
        let before = with_reaped(sample(start, &[(1, 0, 0)]), 10);
        assert!(with_reaped(sample(later, &[(1, 0, 0)]), 12).is_active_since(&before));
        assert!(!with_reaped(sample(later, &[(1, 0, 0)]), 11).is_active_since(&before));

        // Process 2 had already used 60s, then sat idle and exited.
        let before = with_reaped(sample(start, &[(1, 0, 0), (2, 60_000, 0)]), 10);
        assert!(!with_reaped(sample(later, &[(1, 0, 0)]), 70).is_active_since(&before));
        assert!(with_reaped(sample(later, &[(1, 0, 0)]), 72).is_active_since(&before));
    }

    #[test]
    fn test_is_active_counts_inherited_io_once() {
        let start = Instant::now();
        let later = start + Duration::from_secs(30);
        let mib = 1024 * 1024;
        let before = sample(start, &[(1, 0, 0), (2, 0, 2 * mib)]);

        // Process 2 exited without further I/O, and 1 inherited its count.
        let inherited = sample(later, &[(1, 0, 2 * mib)]);
        assert!(!inherited.is_active(&before, true));
        // Where counts aren't inherited, those bytes are 1's own.
        assert!(inherited.is_active(&before, false));
        // New I/O on top of the inherited count is still seen.
        assert!(sample(later, &[(1, 0, 4 * mib)]).is_active(&before, true));
    }

    #[test]
    fn test_parse_proc_stat() {
        let stat = "42 (a) (b c) S 7 40 40 0 -1 4194304 1 2 3 4 150 50 9 9 20 0 1 0 777 100";
        assert_eq!(
            parse_proc_stat(stat, 100),
            Some(ProcessRow {
                pid: 42,
                ppid: 7,
                pgid: 40,
                started: "777".to_string(),
                zombie: false,
                usage: Usage {
                    cpu: Duration::from_secs(2),
                    reaped_cpu: Duration::from_millis(180),
                    io_bytes: 0,
                },
            })
        );
        assert!(
            parse_proc_stat(&stat.replace(") S", ") Z"), 100)
                .unwrap()
                .zombie
        );
        assert_eq!(parse_proc_stat("42 (x) S 7", 100), None);
    }

    #[test]
    fn test_parse_ps_line() {
        let parsed =
            parse_ps_line("  42     7    40 Ss    1:02.50 Fri Dec 18 23:02:01 2026 ").unwrap();
        assert!(!parsed.zombie);
        assert!(
            parse_ps_line("42 7 40 Z 0:00.00 Fri Dec 18 23:02:01 2026")
                .unwrap()
                .zombie
        );
        assert_eq!((parsed.pid, parsed.ppid, parsed.pgid), (42, 7, 40));
        assert_eq!(parsed.usage.cpu, Duration::from_millis(62_500));
        assert_eq!(parsed.started, "Fri Dec 18 23:02:01 2026");
        assert_eq!(parse_ps_line("42 7"), None);
        assert_eq!(parse_ps_line("42 7 40 S 1:02.50"), None);
    }

    #[test]
    fn test_parse_ps_time() {
        assert_eq!(
            parse_ps_time("825:43.00"),
            Some(Duration::from_secs(49_543))
        );
        assert_eq!(parse_ps_time("01:00:05"), Some(Duration::from_secs(3_605)));
        assert_eq!(
            parse_ps_time("2-01:00:05"),
            Some(Duration::from_secs(176_405))
        );
        assert_eq!(parse_ps_time("5"), None);
        assert_eq!(parse_ps_time("a:b"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sample_tree_reads_live_processes() {
        let own = std::process::id();
        let sample = ProcessTree::default()
            .sample(own)
            .await
            .expect("own process is sampled");
        assert!(sample.processes.contains_key(&own));
        assert!(ProcessTree::default().sample(u32::MAX).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sample_keeps_worker_whose_launcher_exited() {
        use std::io::{BufRead, Write};

        // The inner shell starts a worker in this test's own process group,
        // then exits once it reads a line.
        let script = "sh -c 'sleep 60 >/dev/null 2>&1 & echo $!; read x'; echo exited; read y";
        let mut shell = std::process::Command::new("sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = shell.stdin.take().unwrap();
        let mut lines = std::io::BufReader::new(shell.stdout.take().unwrap()).lines();
        let worker: u32 = lines.next().unwrap().unwrap().trim().parse().unwrap();

        let mut tree = ProcessTree::default();
        let before = tree.sample(shell.id()).await;
        stdin.write_all(b"\n").unwrap();
        let exited = lines.next().unwrap().unwrap();
        let after = tree.sample(shell.id()).await;

        // Clean up before asserting, so a failure leaves nothing running.
        // SAFETY: signals the worker started above, which is still asleep.
        unsafe { libc::kill(worker as libc::pid_t, libc::SIGKILL) };
        drop(stdin);
        shell.wait().unwrap();

        assert_eq!(exited, "exited");
        assert!(before.unwrap().processes.contains_key(&worker));
        assert!(after.unwrap().processes.contains_key(&worker));
    }

    /// Checks the platform's reaped-children counter, including its units,
    /// against what the shell's `times` reports for the same children.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn test_reaped_children_cpu_matches_shell_times() {
        use std::io::BufRead;

        let script = "sh -c 'i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done'; times; read x";
        let mut shell = std::process::Command::new("sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The second line of `times` is the children's user and system time,
        // each like `0m0.930s`.
        let lines = std::io::BufReader::new(shell.stdout.take().unwrap()).lines();
        let children = lines.map(Result::unwrap).nth(1).unwrap();
        let expected: f64 = children
            .split_whitespace()
            .map(|time| {
                let (minutes, seconds) = time.trim_end_matches('s').split_once('m').unwrap();
                minutes.parse::<f64>().unwrap() * 60.0 + seconds.parse::<f64>().unwrap()
            })
            .sum();

        let sample = ProcessTree::default().sample(shell.id()).await.unwrap();
        let reaped = sample.processes[&shell.id()].reaped_cpu.as_secs_f64();
        drop(shell.stdin.take());
        shell.wait().unwrap();

        assert!(expected > 0.05, "the child used measurable CPU: {children}");
        assert!(
            (reaped - expected).abs() < 0.05 + expected * 0.1,
            "sampled {reaped}s, shell reported {expected}s"
        );
    }
}
