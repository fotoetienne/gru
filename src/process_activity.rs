//! CPU and disk usage sampling for an agent's process tree.
//!
//! The silence watchdog (`silence_watchdog.rs`) compares two samples to tell
//! an agent waiting on a long, silent build from one that is wedged.
//!
//! Linux reads `/proc`. Other Unixes run `ps`, plus `proc_pid_rusage` for disk
//! I/O on macOS. On other platforms sampling always fails, and callers fall
//! back to judging by output alone.

use std::collections::{HashMap, HashSet};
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
struct ProcessRow {
    pid: u32,
    ppid: u32,
    pgid: u32,
    cpu: Duration,
}

/// Cumulative resource usage of one process.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    cpu: Duration,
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
        let mut cpu = Duration::ZERO;
        let mut io_bytes = 0u64;
        for (pid, now) in &self.processes {
            // A process missing from `previous` started since then, so all of
            // its usage is new. Counters that went backwards mean the PID was
            // reused, which is the same case.
            let before = previous
                .processes
                .get(pid)
                .filter(|b| b.cpu <= now.cpu && b.io_bytes <= now.io_bytes)
                .copied()
                .unwrap_or_default();
            cpu += now.cpu - before.cpu;
            io_bytes = io_bytes.saturating_add(now.io_bytes - before.io_bytes);
        }
        let interval = self.taken_at.saturating_duration_since(previous.taken_at);
        cpu > interval.mul_f64(ACTIVE_CPU_FRACTION) || io_bytes > ACTIVE_IO_BYTES
    }
}

/// Samples the process tree rooted at `root`. Returns `None` if the process
/// table can't be read in time or `root` is gone.
pub(crate) async fn sample_tree(root: u32) -> Option<TreeSample> {
    let task = tokio::task::spawn_blocking(move || sample_tree_blocking(root));
    match tokio::time::timeout(SAMPLE_TIMEOUT, task).await {
        Ok(Ok(sample)) => sample,
        Ok(Err(e)) => {
            log::debug!("Process tree sampling failed: {}", e);
            None
        }
        Err(_) => {
            log::debug!("Process tree sampling timed out");
            None
        }
    }
}

fn sample_tree_blocking(root: u32) -> Option<TreeSample> {
    let rows = platform::process_table()?;
    let members = tree_members(&rows, root, platform::own_process_group());
    if members.is_empty() {
        return None;
    }
    let processes = rows
        .iter()
        .filter(|row| members.contains(&row.pid))
        .map(|row| {
            let usage = Usage {
                cpu: row.cpu,
                io_bytes: platform::disk_io_bytes(row.pid),
            };
            (row.pid, usage)
        })
        .collect();
    Some(TreeSample {
        taken_at: Instant::now(),
        processes,
    })
}

/// PIDs of `root`, its descendants, and the other members of any process
/// group they lead or joined. The groups catch processes whose parent exited
/// and left them reparented to init.
///
/// `own_pgid` is Gru's group. The agent is spawned into it, so it also holds
/// processes that have nothing to do with the agent and is never expanded.
fn tree_members(rows: &[ProcessRow], root: u32, own_pgid: Option<u32>) -> HashSet<u32> {
    let mut members = HashSet::new();
    if !rows.iter().any(|row| row.pid == root) {
        return members;
    }
    members.insert(root);
    let mut groups = HashSet::new();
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
        // Parents can be listed after their children, so repeat until a pass
        // adds nothing.
        if (members.len(), groups.len()) == before {
            return members;
        }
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
    Some(ProcessRow {
        pid: pid.trim().parse().ok()?,
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        cpu: Duration::from_secs_f64((utime + stime) as f64 / ticks_per_sec.max(1) as f64),
    })
}

/// Parses one line of `ps -o pid=,ppid=,pgid=,time=`.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_ps_line(line: &str) -> Option<ProcessRow> {
    let mut fields = line.split_whitespace();
    Some(ProcessRow {
        pid: fields.next()?.parse().ok()?,
        ppid: fields.next()?.parse().ok()?,
        pgid: fields.next()?.parse().ok()?,
        cpu: parse_ps_time(fields.next()?)?,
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
    use super::{parse_proc_stat, ProcessRow};

    pub(super) use super::unix_process_group as own_process_group;

    pub(super) fn process_table() -> Option<Vec<ProcessRow>> {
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

    pub(super) fn disk_io_bytes(pid: u32) -> u64 {
        let Ok(io) = std::fs::read_to_string(format!("/proc/{pid}/io")) else {
            return 0;
        };
        io.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| matches!(*key, "read_bytes" | "write_bytes"))
            .filter_map(|(_, value)| value.trim().parse::<u64>().ok())
            .sum()
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod platform {
    use super::{parse_ps_line, ProcessRow};

    pub(super) use super::unix_process_group as own_process_group;

    pub(super) fn process_table() -> Option<Vec<ProcessRow>> {
        let output = std::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,pgid=,time="])
            // Keeps the decimal separator a '.'.
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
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

    #[cfg(target_os = "macos")]
    pub(super) fn disk_io_bytes(pid: u32) -> u64 {
        let Ok(pid) = libc::c_int::try_from(pid) else {
            return 0;
        };
        // SAFETY: rusage_info_v2 is plain integers, so all-zero is valid, and
        // the buffer is the type RUSAGE_INFO_V2 asks the kernel to fill.
        unsafe {
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            let buffer = (&mut info as *mut libc::rusage_info_v2).cast();
            if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, buffer) != 0 {
                return 0;
            }
            info.ri_diskio_bytesread
                .saturating_add(info.ri_diskio_byteswritten)
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn disk_io_bytes(_pid: u32) -> u64 {
        0
    }
}

#[cfg(not(unix))]
mod platform {
    use super::ProcessRow;

    pub(super) fn process_table() -> Option<Vec<ProcessRow>> {
        None
    }

    pub(super) fn own_process_group() -> Option<u32> {
        None
    }

    pub(super) fn disk_io_bytes(_pid: u32) -> u64 {
        0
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
            cpu: Duration::ZERO,
        }
    }

    fn sample(taken_at: Instant, processes: &[(u32, u64, u64)]) -> TreeSample {
        TreeSample {
            taken_at,
            processes: processes
                .iter()
                .map(|&(pid, cpu_ms, io_bytes)| {
                    let cpu = Duration::from_millis(cpu_ms);
                    (pid, Usage { cpu, io_bytes })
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
    fn test_parse_proc_stat() {
        let stat = "42 (a) (b c) S 7 40 40 0 -1 4194304 1 2 3 4 150 50 9 9 20 0 1 0 100";
        assert_eq!(
            parse_proc_stat(stat, 100),
            Some(ProcessRow {
                pid: 42,
                ppid: 7,
                pgid: 40,
                cpu: Duration::from_secs(2),
            })
        );
        assert_eq!(parse_proc_stat("42 (x) S 7", 100), None);
    }

    #[test]
    fn test_parse_ps_line() {
        let parsed = parse_ps_line("  42     7    40   1:02.50").unwrap();
        assert_eq!((parsed.pid, parsed.ppid, parsed.pgid), (42, 7, 40));
        assert_eq!(parsed.cpu, Duration::from_millis(62_500));
        assert_eq!(parse_ps_line("42 7"), None);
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
        let sample = sample_tree(own).await.expect("own process is sampled");
        assert!(sample.processes.contains_key(&own));
        assert!(sample_tree(u32::MAX).await.is_none());
    }
}
