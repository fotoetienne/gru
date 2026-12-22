//! Finds the processes that belong to a Minion: its worker, the agent, and
//! everything they started.
//!
//! The registry records one PID, which is the agent's while it implements the
//! issue and the worker's the rest of the time (a rebase, review response or CI
//! fix has an agent too, but its PID isn't recorded). From there:
//!
//! - The worker is the recorded process, its parent, or the `gru` process that
//!   has the Minion's ID in its arguments and its lock file open. (The ID alone
//!   could be that of a Minion in another home directory's `~/.gru`.)
//! - Everything below it in the process tree belongs to the Minion, and stays
//!   in once seen, even if its parent exits and it is reparented.
//! - A background worker leads its own session, so what is left in its process
//!   group belongs to the Minion too.
//! - An agent whose worker is already gone is recognized by its working
//!   directory.
//!
//! Other Minions that this one's agent started, and this `gru` process itself,
//! are left out.

use super::{
    agent_process_match_names, antigravity_match_names, barehand_match_names, cwd_is_within,
    is_agent_command, is_barehand_run, is_cwd_matched_agy, process_cwd,
};
use crate::minion_registry::{is_process_alive, is_process_alive_with_start_time, with_registry};
use crate::process_activity::{process_table, ProcessRow};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A process and its command line (empty if it couldn't be read).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    ppid: u32,
    pgid: u32,
    started: String,
    zombie: bool,
    pub(super) args: String,
}

impl Process {
    fn new(row: ProcessRow, args: String) -> Self {
        Self {
            pid: row.pid,
            ppid: row.ppid,
            pgid: row.pgid,
            started: row.started,
            zombie: row.zombie,
            args,
        }
    }

    pub(super) fn is_gru(&self) -> bool {
        gru_args(&self.args).is_some()
    }

    /// PID and the start of the command line, for messages.
    pub(crate) fn describe(&self) -> String {
        const MAX_CHARS: usize = 100;
        let mut command: String = self.args.chars().take(MAX_CHARS).collect();
        if command.len() < self.args.len() {
            command.push('…');
        }
        if command.is_empty() {
            command.push_str("(unknown command)");
        }
        format!("PID {}: {command}", self.pid)
    }
}

/// The arguments of a `gru` command line, or `None` if it is another program.
/// Only the program itself counts, not a mention of `gru` in a prompt.
fn gru_args(cmdline: &str) -> Option<Vec<&str>> {
    // Our own path is compared as a whole, since it may contain spaces.
    let own = std::env::current_exe().ok();
    let own_args = own
        .as_deref()
        .and_then(Path::to_str)
        .and_then(|exe| cmdline.strip_prefix(exe))
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
    let rest = match own_args {
        Some(rest) => rest,
        None => {
            let (program, rest) = cmdline
                .split_once(char::is_whitespace)
                .unwrap_or((cmdline, ""));
            let name = Path::new(program).file_name()?.to_str()?;
            (name == "gru").then_some(rest)?
        }
    };
    Some(rest.split_whitespace().collect())
}

/// Whose processes a `gru` command runs.
#[derive(Debug, PartialEq)]
enum GruRole<'a> {
    /// The worker of the Minion with this ID.
    Worker(&'a str),
    /// `gru resume` or `gru attach`, with these arguments. One of them names a
    /// Minion, by its ID, issue or PR.
    Resume(Vec<&'a str>),
    /// Starts Minions of its own (`gru do`, `gru adopt`, `gru lab`).
    Launcher,
    /// Runs as part of whatever started it, such as `gru review`.
    Other,
}

fn gru_role(cmdline: &str) -> Option<GruRole<'_>> {
    let args = gru_args(cmdline)?;
    let mut rest = args.iter().skip_while(|arg| arg.starts_with('-'));
    Some(match rest.next().copied() {
        Some("do") => match rest.skip_while(|arg| **arg != "--worker").nth(1) {
            Some(id) => GruRole::Worker(id),
            None => GruRole::Launcher,
        },
        Some("resume" | "attach") => GruRole::Resume(rest.copied().collect()),
        Some("adopt" | "lab") => GruRole::Launcher,
        _ => GruRole::Other,
    })
}

impl GruRole<'_> {
    /// Whether the command has the ID of this Minion in its arguments.
    fn names(&self, minion_id: &str) -> bool {
        match self {
            GruRole::Worker(id) => id.eq_ignore_ascii_case(minion_id),
            GruRole::Resume(args) => args.iter().any(|arg| {
                // `gru resume 2z` means M2z.
                arg.eq_ignore_ascii_case(minion_id)
                    || minion_id
                        .get(1..)
                        .is_some_and(|counter| arg.eq_ignore_ascii_case(counter))
            }),
            GruRole::Launcher | GruRole::Other => false,
        }
    }
}

/// What the registry says about the Minion and the others.
#[derive(Debug, Default)]
struct Recorded {
    pid: Option<u32>,
    /// Whether `pid` is still the recorded process.
    alive: bool,
    /// Whether `alive` rests on the PID alone, because no start time was
    /// recorded. It could be anybody's by now.
    unverified: bool,
    /// Where `gru prompt` runs its agent, if not in the Minion's directory.
    run_dir: Option<PathBuf>,
    /// What an earlier `gru stop` left running.
    survivors: HashSet<u32>,
    /// The PIDs of all other Minions.
    others: HashSet<u32>,
    other_ids: Vec<String>,
    /// `gru prompt` runs in this directory, but it isn't the Minion's own.
    borrowed_dir: bool,
}

impl Recorded {
    async fn load(minion_id: &str) -> Result<Self> {
        let id = minion_id.to_string();
        with_registry(move |registry| {
            let mut recorded = Recorded::default();
            for (other, info) in registry.list() {
                if other != id {
                    recorded.others.extend(info.pid);
                    recorded.other_ids.push(other);
                    continue;
                }
                recorded.pid = info.pid;
                recorded.alive = info
                    .pid
                    .is_some_and(|pid| is_process_alive_with_start_time(pid, info.pid_start_time));
                recorded.unverified = recorded.alive && info.pid_start_time.is_none();
                recorded.run_dir = info.run_dir.clone();
                recorded.survivors = info
                    .stop_survivors
                    .iter()
                    // Without a start time, the PID could be anybody's by now.
                    .filter(|s| s.start_time.is_some())
                    .filter(|s| is_process_alive_with_start_time(s.pid, s.start_time))
                    .map(|s| s.pid)
                    .collect();
                recorded.borrowed_dir = info.managed_checkout == Some(false);
            }
            Ok(recorded)
        })
        .await
        .context("Failed to read the Minion's PID from the registry")
    }
}

/// Follows one Minion's processes across looks at the process table.
pub(super) struct MinionProcesses {
    minion_id: String,
    /// The Minion's directory, to find agents whose worker is gone.
    dir: PathBuf,
    /// Start time of each process seen so far, by PID. A different start time
    /// means the PID was reused.
    known: HashMap<u32, String>,
    /// Process groups of background workers seen so far.
    groups: HashSet<u32>,
    /// Working directories found so far. Looking them up can be slow.
    cwds: HashMap<(u32, String), PathBuf>,
    /// Processes of the last look that may be the Minion's, but whose working
    /// directory couldn't be read.
    unplaced: Vec<Process>,
}

impl MinionProcesses {
    pub(super) fn new(minion_id: &str, dir: PathBuf) -> Self {
        Self {
            minion_id: minion_id.to_string(),
            dir,
            known: HashMap::new(),
            groups: HashSet::new(),
            cwds: HashMap::new(),
            unplaced: Vec::new(),
        }
    }

    /// Processes of the last [`refresh`](Self::refresh) that may be the
    /// Minion's, but couldn't be told apart from others'.
    pub(super) fn unplaced(&self) -> &[Process] {
        &self.unplaced
    }

    /// Returns the Minion's processes that are running now.
    pub(super) async fn refresh(&mut self) -> Result<Vec<Process>> {
        self.unplaced.clear();
        let mut recorded = Recorded::load(&self.minion_id).await?;
        let table = snapshot()
            .await
            .context("Failed to list the running processes")?;

        if recorded.unverified {
            recorded.alive = self.is_recorded_process(&table, &recorded).await;
        }
        let mut roots = recorded_owners(&table, &self.minion_id, &recorded);
        roots.extend(&recorded.survivors);
        roots.remove(&std::process::id());
        for process in named_owners(&table, &self.minion_id) {
            if process.pid != std::process::id()
                && !roots.contains(&process.pid)
                && self.has_lock_open(process).await
            {
                roots.insert(process.pid);
            }
        }
        for process in &table {
            if roots.contains(&process.pid) && process.is_gru() && leads_session(process.pid) {
                self.groups.insert(process.pid);
            }
        }
        if !recorded.borrowed_dir {
            let strays = self.strays_in_dir(&table, &roots, &recorded).await;
            roots.extend(strays);
        }
        Ok(self.update(&table, &roots))
    }

    async fn strays_in_dir(
        &mut self,
        table: &[Process],
        owners: &HashSet<u32>,
        recorded: &Recorded,
    ) -> Vec<u32> {
        let mut found = Vec::new();
        for process in stray_agents(table, owners, recorded) {
            let cwd = self.cwd(process).await;
            if self.is_placed_in(process, cwd, None) {
                found.push(process.pid);
            }
        }
        found
    }

    /// The stray agents in the directory, as if no `gru` process existed:
    /// tests spawn them as their own children, and may run inside a Minion.
    #[cfg(test)]
    pub(super) async fn strays_without_gru(&mut self) -> Vec<u32> {
        let mut table = snapshot().await.unwrap();
        table.retain(|p| !p.is_gru());
        self.strays_in_dir(&table, &HashSet::new(), &Recorded::default())
            .await
    }

    /// Whether the recorded PID, which has no start time, is really the
    /// Minion's: a `gru` process with its lock, or one that runs in its
    /// directory.
    async fn is_recorded_process(&mut self, table: &[Process], recorded: &Recorded) -> bool {
        let Some(process) = table.iter().find(|p| Some(p.pid) == recorded.pid) else {
            return false;
        };
        if self.known.get(&process.pid) == Some(&process.started)
            || (process.is_gru() && self.has_lock_open(process).await)
        {
            return true;
        }
        let cwd = self.cwd(process).await;
        self.is_placed_in(process, cwd, recorded.run_dir.as_deref())
    }

    async fn has_lock_open(&mut self, process: &Process) -> bool {
        // Seen before, so it is this Minion's.
        if self.known.get(&process.pid) == Some(&process.started) {
            return true;
        }
        match crate::minion_lock::lock_file(&self.minion_id) {
            Ok(path) => has_file_open(process.pid, &path).await,
            Err(e) => {
                log::warn!("Can't tell whose process {} is: {e:#}", process.pid);
                false
            }
        }
    }

    /// The working directory of `process`. Only a found one is remembered, so a
    /// failed lookup is repeated at the next look.
    async fn cwd(&mut self, process: &Process) -> Option<PathBuf> {
        let key = (process.pid, process.started.clone());
        if let Some(cwd) = self.cwds.get(&key) {
            return Some(cwd.clone());
        }
        let cwd = process_cwd(process.pid).await?;
        self.cwds.insert(key, cwd.clone());
        Some(cwd)
    }

    /// Whether `cwd` is in the Minion's directory or in `other_dir`. If it is
    /// unknown, `process` counts as unplaced, unless it has exited or belongs
    /// to another user.
    fn is_placed_in(
        &mut self,
        process: &Process,
        cwd: Option<PathBuf>,
        other_dir: Option<&Path>,
    ) -> bool {
        match cwd {
            Some(cwd) => {
                cwd_is_within(&cwd, &self.dir)
                    || other_dir.is_some_and(|dir| cwd_is_within(&cwd, dir))
            }
            None => {
                if is_process_alive(process.pid) {
                    self.unplaced.push(process.clone());
                }
                false
            }
        }
    }

    /// Returns `roots`, what was seen before, and everything below them or in
    /// their groups, and remembers it for the next call.
    fn update(&mut self, table: &[Process], roots: &HashSet<u32>) -> Vec<Process> {
        // They stay the Minion's, whoever adopts them.
        let seen: HashSet<u32> = table
            .iter()
            .filter(|p| self.known.get(&p.pid) == Some(&p.started))
            .map(|p| p.pid)
            .collect();
        let left_out = other_minions(table, roots, &seen);
        let mut members: HashSet<u32> = roots.union(&seen).copied().collect();
        members.extend(
            table
                .iter()
                .filter(|p| self.groups.contains(&p.pgid))
                .map(|p| p.pid),
        );
        members.retain(|pid| !left_out.contains(pid));
        add_descendants(table, &mut members, &left_out);

        let live: Vec<Process> = table
            .iter()
            .filter(|p| members.contains(&p.pid) && !p.zombie)
            .cloned()
            .collect();
        self.known = live.iter().map(|p| (p.pid, p.started.clone())).collect();
        live
    }
}

/// Adds the descendants of `members`, except `left_out` and what is below it.
fn add_descendants(table: &[Process], members: &mut HashSet<u32>, left_out: &HashSet<u32>) {
    // Parents can be listed after their children, so repeat until a pass adds
    // nothing.
    loop {
        let before = members.len();
        for process in table {
            if members.contains(&process.ppid) && !left_out.contains(&process.pid) {
                members.insert(process.pid);
            }
        }
        if members.len() == before {
            return;
        }
    }
}

/// This process, `gru` commands that run other Minions, and everything below
/// them. Doesn't go below `ours`, which a `gru do` or `gru lab` may have
/// started or adopted.
fn other_minions(table: &[Process], roots: &HashSet<u32>, ours: &HashSet<u32>) -> HashSet<u32> {
    let own = std::process::id();
    let commands: Vec<&Process> = table
        .iter()
        .filter(|p| p.pid == own || (!roots.contains(&p.pid) && runs_minions(p)))
        .collect();
    // What is directly below a process that adopts orphans says nothing about
    // whose it is. Its own Minions are `gru` commands too.
    let mut others: HashSet<u32> = commands
        .iter()
        .filter(|p| !adopts_orphans(p))
        .map(|p| p.pid)
        .collect();
    let mut stop_at: HashSet<u32> = roots.union(ours).copied().collect();
    stop_at.remove(&own);
    add_descendants(table, &mut others, &stop_at);
    others.extend(commands.iter().map(|p| p.pid));
    others
}

/// Whether `process` is a `gru` command that runs or starts Minions.
fn runs_minions(process: &Process) -> bool {
    matches!(
        gru_role(&process.args),
        Some(GruRole::Worker(_) | GruRole::Resume(_) | GruRole::Launcher)
    )
}

/// The `gru` processes with the Minion's ID in their arguments.
fn named_owners<'a>(table: &'a [Process], minion_id: &str) -> Vec<&'a Process> {
    table
        .iter()
        .filter(|p| !p.zombie)
        .filter(|p| gru_role(&p.args).is_some_and(|role| role.names(minion_id)))
        .collect()
}

/// The recorded process and, if that is the agent, the worker above it.
fn recorded_owners(table: &[Process], minion_id: &str, recorded: &Recorded) -> HashSet<u32> {
    let find = |pid: u32| table.iter().find(|p| p.pid == pid);
    let mut owners = HashSet::new();
    if let Some(process) = recorded.pid.filter(|_| recorded.alive).and_then(find) {
        owners.insert(process.pid);
        if !process.is_gru() {
            let worker = find(process.ppid).filter(|parent| match gru_role(&parent.args) {
                Some(role @ GruRole::Worker(_)) => role.names(minion_id),
                // It may name the issue or PR instead of the Minion.
                Some(role @ GruRole::Resume(_)) => {
                    role.names(minion_id) || !recorded.other_ids.iter().any(|id| role.names(id))
                }
                Some(GruRole::Other) => true,
                Some(GruRole::Launcher) | None => false,
            });
            owners.extend(worker.map(|p| p.pid));
        }
    }
    owners
}

/// Agents that may be the Minion's although no worker leads to them. They are
/// only if they also run in its directory.
///
/// Most have to be orphans, so that a session the user started there is left
/// alone. Headless `agy` and `barehand` runs are recognized by their flags.
fn stray_agents<'a>(
    table: &'a [Process],
    owners: &HashSet<u32>,
    recorded: &Recorded,
) -> Vec<&'a Process> {
    let names = agent_process_match_names();
    let agy_names = antigravity_match_names();
    let barehand_names = barehand_match_names();
    let others = other_minions(table, owners, &HashSet::new());
    let parents: HashMap<u32, &Process> = table.iter().map(|p| (p.pid, p)).collect();
    // What a dead worker left in its process group, such as its review of the
    // PR (which is a Minion of its own). The PID isn't reused while the group
    // has members, so a running process with it means that the group is gone.
    let dead_worker = recorded.pid.filter(|pid| {
        table
            .iter()
            .find(|p| p.pid == *pid)
            .map_or(true, |p| p.zombie)
    });

    table
        .iter()
        .filter(|p| {
            let parent = parents.get(&p.ppid);
            if p.zombie || owners.contains(&p.pid) || others.contains(&p.pid) {
                return false;
            }
            if Some(p.pgid) == dead_worker {
                return true;
            }
            if p.is_gru()
                || recorded.others.contains(&p.pid)
                || recorded.others.contains(&p.pgid)
                || parent.is_some_and(|parent| runs_own_agent(parent))
            {
                return false;
            }
            let orphaned = p.ppid == 1 || parent.is_some_and(|parent| adopts_orphans(parent));
            (orphaned && is_agent_command(&p.args, &names))
                || is_barehand_run(&p.args, &barehand_names)
                || is_cwd_matched_agy(&p.args, &agy_names)
        })
        .collect()
}

/// Whether `process` is a `gru` command that the user ran in the Minion's
/// directory. Its agent isn't this Minion's.
fn runs_own_agent(process: &Process) -> bool {
    gru_args(&process.args).is_some_and(|args| {
        let command = args.iter().find(|arg| !arg.starts_with('-'));
        matches!(command, Some(&("prompt" | "review" | "rebase")))
    })
}

/// Whether `process` becomes the parent of orphans: PID 1, a per-user
/// `systemd`, or a Lab, which can be PID 1 or a subreaper in a container. (A
/// Lab runs no agent in a Minion's directory itself.)
fn adopts_orphans(process: &Process) -> bool {
    let program = process.args.split_whitespace().next().unwrap_or_default();
    process.pid == 1
        || Path::new(program)
            .file_name()
            .is_some_and(|n| n == "systemd")
        || gru_args(&process.args)
            .is_some_and(|args| args.iter().find(|arg| !arg.starts_with('-')) == Some(&"lab"))
}

/// Whether `pid` has `path` open. `false` if that can't be determined.
#[cfg(target_os = "linux")]
async fn has_file_open(pid: u32, path: &Path) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    fds.flatten()
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == path))
}

/// Whether `pid` has `path` open. `false` if that can't be determined.
#[cfg(not(target_os = "linux"))]
async fn has_file_open(pid: u32, path: &Path) -> bool {
    let mut lsof = tokio::process::Command::new("lsof");
    lsof.args(["-a", "-t", "-p", &pid.to_string(), "--"])
        .arg(path);
    super::output_in_time(lsof)
        .await
        .is_some_and(|output| !output.stdout.is_empty())
}

#[cfg(unix)]
fn leads_session(pid: u32) -> bool {
    // SAFETY: getsid only reads the session ID of a process.
    libc::pid_t::try_from(pid).is_ok_and(|pid| unsafe { libc::getsid(pid) } == pid)
}

#[cfg(not(unix))]
fn leads_session(_pid: u32) -> bool {
    false
}

async fn snapshot() -> Option<Vec<Process>> {
    let rows = process_table().await?;
    // Read after the table, so a process in it is only missing here if it has
    // exited.
    let mut args = command_lines(&rows).await?;
    Some(
        rows.into_iter()
            .map(|row| {
                let args = args.remove(&row.pid).unwrap_or_default();
                Process::new(row, args)
            })
            .collect(),
    )
}

#[cfg(target_os = "linux")]
async fn command_lines(rows: &[ProcessRow]) -> Option<HashMap<u32, String>> {
    let args = rows
        .iter()
        .filter_map(|row| {
            let raw = std::fs::read(format!("/proc/{}/cmdline", row.pid)).ok()?;
            let joined = raw
                .split(|b| *b == 0)
                .map(String::from_utf8_lossy)
                .collect::<Vec<_>>()
                .join(" ");
            Some((row.pid, joined.trim().to_string()))
        })
        .collect();
    Some(args)
}

#[cfg(not(target_os = "linux"))]
async fn command_lines(_rows: &[ProcessRow]) -> Option<HashMap<u32, String>> {
    let mut ps = tokio::process::Command::new("ps");
    ps.args(["-axww", "-o", "pid=,args="]);
    let output = super::output_in_time(ps).await?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (pid, args) = line.trim_start().split_once(' ')?;
                Some((pid.parse().ok()?, super::normalize_ps_args(args)))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = "/opt/claude/versions/2.1.0 --print --output-format stream-json x";

    fn process(pid: u32, ppid: u32, pgid: u32, args: &str) -> Process {
        Process {
            pid,
            ppid,
            pgid,
            started: "t0".to_string(),
            zombie: false,
            args: args.to_string(),
        }
    }

    fn recorded(pid: u32, alive: bool) -> Recorded {
        Recorded {
            pid: Some(pid),
            alive,
            ..Recorded::default()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_has_file_open() {
        let dir = tempfile::tempdir().unwrap();
        let (open, closed) = (dir.path().join("open"), dir.path().join("closed"));
        let _file = std::fs::File::create(&open).unwrap();
        std::fs::File::create(&closed).unwrap();
        let own = std::process::id();
        assert!(has_file_open(own, &open).await);
        assert!(!has_file_open(own, &closed).await);
        assert!(!has_file_open(u32::MAX, &open).await);
    }

    fn pids(processes: &[Process]) -> Vec<u32> {
        processes.iter().map(|p| p.pid).collect()
    }

    /// The Minion M001's processes in `table`.
    fn found(table: &[Process], recorded: &Recorded) -> Vec<u32> {
        let mut owners = recorded_owners(table, "M001", recorded);
        owners.extend(named_owners(table, "M001").iter().map(|p| p.pid));
        pids(&MinionProcesses::new("M001", PathBuf::new()).update(table, &owners))
    }

    #[test]
    fn test_gru_role() {
        let resume = |args: &[&'static str]| Some(GruRole::Resume(args.to_vec()));
        assert_eq!(
            gru_role("/x/gru do 42 --worker M001 --quiet"),
            Some(GruRole::Worker("M001"))
        );
        assert_eq!(gru_role("gru --quiet resume M001"), resume(&["M001"]));
        assert_eq!(gru_role("gru attach 42"), resume(&["42"]));
        assert_eq!(gru_role("gru do 42"), Some(GruRole::Launcher));
        assert_eq!(gru_role("gru lab"), Some(GruRole::Launcher));
        assert_eq!(gru_role("gru review 7"), Some(GruRole::Other));
        assert_eq!(gru_role("gru"), Some(GruRole::Other));
        assert_eq!(gru_role("claude -p 'run /x/gru do 1 --worker M001'"), None);
        assert_eq!(gru_role("/x/gru-old do 42"), None);
        assert_eq!(gru_role(""), None);
    }

    #[test]
    fn test_worker_is_found_from_recorded_agent_or_worker() {
        let table = [
            process(10, 1, 10, "gru lab"),
            process(20, 10, 20, "gru do 42"),
            // Listed before its parent.
            process(32, 31, 32, "cargo test"),
            process(30, 20, 30, "gru do 42 --worker M001"),
            process(31, 30, 30, CLAUDE),
            process(40, 10, 40, "gru resume M002"),
            process(41, 40, 40, CLAUDE),
        ];
        for recorded in [
            recorded(31, true),
            recorded(30, true),
            // Neither: found by its arguments.
            recorded(99, false),
        ] {
            assert_eq!(found(&table, &recorded), [32, 30, 31], "{recorded:?}");
        }
    }

    #[test]
    fn test_agents_parent_is_only_a_worker_if_it_runs_this_minion() {
        for (parent, expected) in [
            ("gru resume 42", vec![2, 3]),
            ("gru resume --timeout 10m M001", vec![2, 3]),
            ("gru resume 001 --prompt like M002 did", vec![2, 3]),
            ("gru review 7", vec![2, 3]),
            ("gru resume M002", vec![3]),
            ("gru lab", vec![3]),
            ("zsh", vec![3]),
        ] {
            let table = [process(2, 1, 2, parent), process(3, 2, 2, CLAUDE)];
            let mut recorded = recorded(3, true);
            recorded.other_ids.push("M002".to_string());
            assert_eq!(found(&table, &recorded), expected, "{parent}");
        }
    }

    #[test]
    fn test_other_minions_started_by_the_agent_are_left_out() {
        let table = [
            process(30, 1, 30, "gru do 42 --worker M001"),
            process(31, 30, 30, CLAUDE),
            process(32, 31, 32, "zsh -c 'gru do 7'"),
            process(33, 32, 32, "gru do 7"),
            process(34, 33, 34, "gru do 7 --worker M002"),
            process(35, 34, 34, CLAUDE),
            // The worker's own review of its PR belongs to it.
            process(36, 30, 30, "gru review 8"),
            process(37, 36, 30, CLAUDE),
            process(std::process::id(), 32, 32, "gru stop M001"),
        ];
        assert_eq!(found(&table, &recorded(30, true)), [30, 31, 32, 36, 37]);
    }

    #[test]
    fn test_processes_stay_known_after_the_worker_exits() {
        let mut processes = MinionProcesses::new("M001", PathBuf::new());
        processes.groups.insert(30);
        let table = [
            process(30, 1, 30, "gru do 42 --worker M001"),
            process(31, 30, 31, CLAUDE),
        ];
        assert_eq!(
            pids(&processes.update(&table, &HashSet::from([30]))),
            [30, 31]
        );

        let none = HashSet::new();
        let mut zombie = table[0].clone();
        zombie.zombie = true;
        let after = [
            zombie,
            process(31, 1, 31, CLAUDE),
            // Started just before the worker ended, and never seen below it.
            process(33, 1, 30, CLAUDE),
            process(34, 1, 34, CLAUDE),
        ];
        assert_eq!(pids(&processes.update(&after, &none)), [31, 33]);

        // Another process got the PID.
        let mut reused = process(31, 1, 31, "vim");
        reused.started = "t1".to_string();
        assert!(processes.update(&[reused], &none).is_empty());
    }

    #[test]
    fn test_processes_adopted_by_a_lab_stay_the_minions() {
        for lab_pid in [1, 10] {
            let lab = process(lab_pid, 0, lab_pid, "gru lab");
            let mut processes = MinionProcesses::new("M001", PathBuf::new());
            processes.groups.insert(30);
            let before = [
                lab.clone(),
                process(30, lab_pid, 30, "gru do 42 --worker M001"),
                process(31, 30, 31, CLAUDE),
            ];
            assert_eq!(
                pids(&processes.update(&before, &HashSet::from([30]))),
                [30, 31]
            );

            let after = [
                lab,
                process(31, lab_pid, 31, CLAUDE),
                process(32, 31, 32, "cargo test"),
                // Only known by the worker's group.
                process(33, lab_pid, 30, CLAUDE),
                // The Lab's own, and another Minion.
                process(34, lab_pid, lab_pid, "gh api"),
                process(40, lab_pid, 40, "gru resume M002"),
                process(41, 40, 40, CLAUDE),
            ];
            let none = HashSet::new();
            assert_eq!(pids(&processes.update(&after, &none)), [31, 32, 33]);

            // Adopted before the first look.
            let strays = stray_agents(&after, &none, &recorded(30, false));
            assert_eq!(
                strays.iter().map(|p| p.pid).collect::<Vec<_>>(),
                [31, 33],
                "{lab_pid}"
            );
        }
    }

    #[test]
    fn test_known_process_that_becomes_another_minions_is_left_out() {
        let mut processes = MinionProcesses::new("M001", PathBuf::new());
        let worker = process(30, 1, 30, "gru do 42 --worker M001");
        let roots = HashSet::from([30]);
        processes.update(&[worker.clone(), process(31, 30, 30, "sh")], &roots);
        // The shell replaced itself.
        let table = [
            worker,
            process(31, 30, 30, "gru do 7"),
            process(32, 31, 32, CLAUDE),
        ];
        assert_eq!(pids(&processes.update(&table, &roots)), [30]);
    }

    #[cfg(unix)]
    #[test]
    fn test_unknown_cwd_is_not_an_answer() {
        let mut processes = MinionProcesses::new("M001", PathBuf::from("/minion"));
        let agent = process(std::process::id(), 1, 1, CLAUDE);
        assert!(!processes.is_placed_in(&agent, None, None));
        assert_eq!(processes.unplaced(), std::slice::from_ref(&agent));

        processes.unplaced.clear();
        assert!(processes.is_placed_in(&agent, Some("/minion/checkout".into()), None));
        assert!(!processes.is_placed_in(&agent, Some("/else".into()), None));
        assert!(processes.is_placed_in(&agent, Some("/else".into()), Some(Path::new("/else"))));
        // Exited meanwhile.
        assert!(!processes.is_placed_in(&process(u32::MAX, 1, 1, CLAUDE), None, None));
        assert!(processes.unplaced().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_recorded_pid_without_start_time_has_to_be_the_minions() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let table = [process(child.id(), 1, 1, "sleep 60")];
        let recorded = recorded(child.id(), true);
        let mut answers = Vec::new();
        for minion_dir in [dir.path().to_path_buf(), dir.path().join("other")] {
            let mut processes = MinionProcesses::new("TEST-no-such-minion", minion_dir);
            answers.push(processes.is_recorded_process(&table, &recorded).await);
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(answers, [true, false]);
    }

    #[test]
    fn test_stray_agents() {
        let agy = "/opt/agy --output-format stream-json --print=x";
        let table = [
            process(1, 0, 1, "/sbin/launchd"),
            process(5, 1, 5, "/usr/lib/systemd/systemd --user"),
            process(6, 1, 6, "zsh"),
            process(10, 1, 9, CLAUDE),
            process(11, 5, 9, "/usr/bin/codex exec --json fix"),
            // Left in the dead worker's group.
            process(12, 1, 99, "/opt/custom fix"),
            process(13, 6, 13, agy),
            // The user's own, or not an agent.
            process(20, 6, 20, "claude"),
            process(21, 6, 21, CLAUDE),
            process(22, 1, 22, "/usr/bin/sccache"),
            process(23, 1, 23, "/usr/share/antigravity/antigravity ."),
            // Other Minions'.
            process(30, 1, 30, CLAUDE),
            process(31, 1, 77, CLAUDE),
            process(32, 1, 32, "gru do 7 --worker M002"),
            process(33, 32, 32, agy),
            process(34, 6, 34, "gru prompt hello"),
            process(35, 34, 34, agy),
            // The dead worker's review of its PR, a Minion of its own.
            process(40, 1, 99, "gru review 8"),
            process(41, 40, 99, CLAUDE),
            // Started by the dead worker's agent.
            process(42, 1, 99, "gru do 7 --worker M002"),
        ];
        let recorded = Recorded {
            others: HashSet::from([30, 41, 77]),
            ..recorded(99, false)
        };
        let strays: Vec<u32> = stray_agents(&table, &HashSet::new(), &recorded)
            .iter()
            .map(|p| p.pid)
            .collect();
        assert_eq!(strays, [10, 11, 12, 13, 40, 41]);

        // Another process has the worker's PID, so this is another group.
        let mut table = table.to_vec();
        table.push(process(99, 6, 99, "vim"));
        let strays = stray_agents(&table, &HashSet::new(), &recorded);
        assert!(!strays.iter().any(|p| [12, 40, 41].contains(&p.pid)));
    }
}
