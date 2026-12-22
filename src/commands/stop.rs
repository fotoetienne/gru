use crate::agent_registry::all_process_names;
use crate::minion_lock::MinionLock;
use crate::minion_registry::{with_registry, MinionMode, StopSurvivor};
use crate::minion_resolver;
use crate::session_claim::SessionClaimError;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;

mod processes;

use processes::{MinionProcesses, Process};

/// Sends a signal to a process using libc::kill.
/// Returns true if the signal was delivered successfully.
#[cfg(unix)]
fn send_signal(pid: u32, signal: i32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    unsafe { libc::kill(pid_i32, signal) == 0 }
}

/// How long processes get to end after SIGTERM.
const TERM_GRACE: Duration = Duration::from_secs(10);
/// How long processes get to end after SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How long the other processes are left alone while the worker ends. A worker
/// that outlives its agent would treat the stop as a failed agent run.
const WORKER_HEAD_START: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Handles the stop command to terminate a running Minion.
/// Returns 0 on success, 1 if something of the Minion is still running.
///
/// The registry says stopped only once the worker and every process it started
/// have ended. From the worker's end until then, `gru stop` holds the Minion's
/// lock, so that
/// `gru lab` and `gru resume` can't start it again in between and `gru clean`
/// leaves its checkout alone.
///
/// The ID argument supports smart resolution:
/// - Exact minion ID (e.g., M0tk)
/// - With M prefix (e.g., 12 -> M12)
/// - Issue number (finds minion working on that issue)
/// - PR number (finds minion via linked issue)
pub(crate) async fn handle_stop(id: String, force: bool) -> Result<i32> {
    // Resolve the minion ID to get the worktree path
    let minion = minion_resolver::resolve_minion(&id).await?;

    println!("🛑 Stopping Minion {}...", minion.minion_id);
    let checkout_path = minion.checkout_path();
    println!("📂 Workspace: {}", checkout_path.display());

    let how = if force { How::Kill } else { How::Terminate };
    let stopped = stop_processes(&minion.minion_id, &minion.worktree_path, how).await?;

    if !stopped.is_complete() {
        report_incomplete(&minion.minion_id, &stopped, force);
        record_survivors(&minion.minion_id, &stopped.remaining).await;
        return Ok(1);
    }

    if stopped.signalled > 0 {
        println!(
            "🔪 Stopped {} process(es){}",
            stopped.signalled,
            if force { " (forced)" } else { "" }
        );
    } else {
        println!("ℹ️  No active processes found for minion");
    }

    // Check if worktree exists
    if !minion.worktree_path.exists() {
        println!(
            "⚠️  Worktree no longer exists: {}",
            minion.worktree_path.display()
        );
        println!("   Removing from registry...");

        let minion_id = minion.minion_id.clone();
        with_registry(move |registry| {
            registry.remove(&minion_id)?;
            Ok(())
        })
        .await?;

        println!("✅ Minion {} removed from registry", minion.minion_id);
        return Ok(0);
    }

    // Update registry to mark minion as stopped
    let minion_id = minion.minion_id.clone();
    let interrupted = with_registry(move |registry| {
        // A Minion that was found by its worktree may have no entry.
        if registry.get(&minion_id).is_none() {
            return Ok(None);
        }
        registry.update(&minion_id, |info| {
            info.status = "stopped".to_string();
            info.clear_pid();
            info.stop_survivors.clear();
            info.mode = MinionMode::Stopped;
        })?;
        Ok(registry
            .get(&minion_id)
            .map(|info| info.orchestration_phase.is_active()))
    })
    .await
    .context("The Minion's processes have ended, but it couldn't be recorded as stopped")?;
    if interrupted.is_some() {
        println!("📝 Updated registry: status = stopped");
    }
    drop(stopped);

    println!("\n✅ Minion {} stopped", minion.minion_id);
    println!("💡 Worktree preserved at: {}", checkout_path.display());
    println!("   To clean up, run: gru clean");
    if interrupted == Some(true) {
        println!(
            "⚠️  It was stopped mid-work, so a running `gru lab` for this repo resumes it on a \
             later poll (unless started with --no-resume)."
        );
    }

    Ok(0)
}

/// Says what is still running after `gru stop` gave up waiting.
fn report_incomplete(minion_id: &str, stopped: &Stopped, force: bool) {
    if !stopped.unplaced.is_empty() {
        eprintln!(
            "❌ Can't tell whether Minion {minion_id} is stopped. These may belong to it, but \
             their working directory couldn't be read:"
        );
        for process in &stopped.unplaced {
            eprintln!("   {}", process.describe());
        }
        eprintln!("   Try again, or stop them by hand if they are the Minion's.");
        if stopped.remaining.is_empty() {
            return;
        }
    }
    if stopped.remaining.is_empty() {
        eprintln!(
            "❌ Minion {minion_id} is not stopped: another gru process holds its lock. \
             Try again in a moment."
        );
        return;
    }
    eprintln!("❌ Minion {minion_id} is not stopped. Still running:");
    for process in &stopped.remaining {
        eprintln!("   {}", process.describe());
    }
    if !force {
        eprintln!("   To kill them, run: gru stop {minion_id} --force");
    }
}

/// Records the processes that are still running. If the recorded one has ended,
/// another takes its place, so that the Minion still counts as running: `gru
/// lab` doesn't resume it next to that process, and `gru clean` keeps its
/// checkout.
pub(super) async fn record_survivors(minion_id: &str, remaining: &[Process]) {
    let names = agent_process_match_names();
    let Some(survivor) = remaining
        .iter()
        .find(|p| is_agent_command(&p.args, &names))
        .or(remaining.first())
    else {
        return;
    };
    let survivors: Vec<StopSurvivor> = remaining.iter().map(Process::to_survivor).collect();
    let main = survivor.to_survivor();
    let id = minion_id.to_string();
    let recorded = with_registry(move |registry| {
        if registry.get(&id).is_none() {
            return Ok(());
        }
        registry.update(&id, |info| {
            // A recorded worker that isn't among the survivors has ended, even
            // if its PID is still taken because its parent hasn't waited for
            // it.
            if !survivors.iter().any(|s| Some(s.pid) == info.pid) {
                info.pid = Some(main.pid);
                info.pid_start_time = main.start_time;
            }
            // A Minion that was recorded as stopped before.
            if info.mode == MinionMode::Stopped {
                info.mode = MinionMode::Autonomous;
                info.status = "active".to_string();
            }
            info.stop_survivors = survivors;
        })
    })
    .await;
    if let Err(e) = recorded {
        log::warn!("⚠️  Could not record in the registry what is still running: {e:#}");
    }
}

/// How [`stop_processes`] ends processes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    /// SIGTERM.
    Terminate,
    /// SIGKILL.
    Kill,
    /// SIGTERM, then SIGKILL for those that don't end in time.
    TerminateThenKill,
}

/// What [`stop_processes`] achieved.
pub(crate) struct Stopped {
    pub(crate) signalled: usize,
    /// Processes that didn't end in time.
    pub(crate) remaining: Vec<Process>,
    /// Processes that may be the Minion's, but whose working directory couldn't
    /// be read until the end. They weren't signalled.
    pub(crate) unplaced: Vec<Process>,
    /// Another process held the lock until the end.
    lock_missing: bool,
    /// The Minion's lock. Keep it until the registry is up to date.
    pub(crate) lock: Option<MinionLock>,
}

impl Stopped {
    /// Whether nothing of the Minion is running any more.
    pub(crate) fn is_complete(&self) -> bool {
        self.remaining.is_empty() && self.unplaced.is_empty() && !self.lock_missing
    }
}

/// Signals a Minion's worker and all processes it started, and waits for them
/// to end.
///
/// Takes the Minion's lock as soon as its worker is gone, before the agent is
/// signalled, so that nothing else can start the Minion meanwhile.
///
/// Looks again until nothing is left, so a process that was started while the
/// worker was ending is stopped too. Fails if the processes can't be listed.
pub(crate) async fn stop_processes(
    minion_id: &str,
    minion_dir: &Path,
    how: How,
) -> Result<Stopped> {
    if !cfg!(unix) {
        anyhow::bail!("Gru can't stop a Minion's processes on this platform");
    }
    let mut kill = how == How::Kill;
    let mut processes = MinionProcesses::new(minion_id, minion_dir.to_path_buf());
    let mut stopped = HashSet::new();
    // When each process got the current signal.
    let mut signalled: HashMap<u32, Instant> = HashMap::new();
    let mut held_lock = None;
    // Starts after the first look, which can be slow.
    let mut clock = None;
    loop {
        // A look can be slow, and shows the processes as they were at its
        // start. So time counts only up to here.
        let looked_at = Instant::now();
        let live = processes.refresh().await?;
        let started = *clock.get_or_insert_with(Instant::now);
        let nothing_left = live.is_empty() && processes.unplaced().is_empty();

        if nothing_left && held_lock.is_some() {
            return Ok(Stopped {
                signalled: stopped.len(),
                remaining: live,
                unplaced: Vec::new(),
                lock_missing: false,
                lock: held_lock,
            });
        }
        // While the worker runs, it holds the lock.
        if held_lock.is_none() && !live.iter().any(|p| p.is_gru()) {
            match MinionLock::try_acquire(minion_id) {
                Ok(taken) => {
                    held_lock = Some(taken);
                    // Look once more: a new owner may have started and be gone
                    // again, leaving an agent.
                    if nothing_left {
                        continue;
                    }
                }
                Err(e) if e.downcast_ref::<SessionClaimError>().is_none() => return Err(e),
                Err(_) => {}
            }
        }
        let grace = if kill { KILL_GRACE } else { TERM_GRACE };
        let is_overdue = |since: Instant| looked_at.saturating_duration_since(since) >= grace;
        // Each process has the whole time from its own signal on.
        let out_of_time = if live.is_empty() {
            is_overdue(started)
        } else {
            live.iter()
                .any(|p| signalled.get(&p.pid).is_some_and(|at| is_overdue(*at)))
        };
        if out_of_time {
            if kill || how != How::TerminateThenKill || live.is_empty() {
                return Ok(Stopped {
                    signalled: stopped.len(),
                    lock_missing: held_lock.is_none(),
                    unplaced: processes.unplaced().to_vec(),
                    remaining: live,
                    lock: held_lock,
                });
            }
            println!("Killing what is left of Minion {minion_id}: it didn't stop in time.");
            kill = true;
            signalled.clear();
            clock = Some(Instant::now());
        }

        let worker_ending =
            live.iter()
                .filter(|p| p.is_gru())
                .any(|worker| match signalled.get(&worker.pid) {
                    Some(at) => looked_at.saturating_duration_since(*at) < WORKER_HEAD_START,
                    None => true,
                });
        for process in &live {
            if (!process.is_gru() && worker_ending) || signalled.contains_key(&process.pid) {
                continue;
            }
            // Also if it fails, so that this process can't hold up the stop.
            signalled.insert(process.pid, Instant::now());
            if send_stop_signal(process.pid, kill) {
                log::info!("Signalled {}", process.describe());
                stopped.insert(process.pid);
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(unix)]
fn send_stop_signal(pid: u32, kill: bool) -> bool {
    send_signal(pid, if kill { libc::SIGKILL } else { libc::SIGTERM })
}

#[cfg(not(unix))]
fn send_stop_signal(_pid: u32, _kill: bool) -> bool {
    false
}

/// Returns the names that identify an agent process: every registered agent
/// backend's process name(s) (see `AgentBackend::process_names`) plus the basename of any
/// per-backend binary override when configured (e.g. `[agent.claude] binary =
/// "/opt/tools/cc"` contributes `cc`; likewise `[agent.pi] binary`,
/// `[agent.codex] binary`, `[agent.antigravity] binary`, and
/// `[agent.barehand] binary`). Without these,
/// `gru stop`/`gru attach` would silently miss an agent process that outlived
/// its worker when a non-default binary is configured. `binary` overrides on
/// `[agent.profiles.*]` entries are included for the same reason.
fn agent_process_match_names() -> Vec<String> {
    let mut binaries = vec![
        crate::agent_registry::configured_claude_binary(),
        crate::agent_registry::configured_pi_binary(),
        crate::agent_registry::configured_codex_binary(),
        crate::agent_registry::configured_antigravity_binary(),
        crate::agent_registry::configured_barehand_binary(),
    ];
    binaries.extend(
        crate::agent_registry::configured_profile_binaries(None)
            .into_iter()
            .map(|(_, _, binary)| binary),
    );
    let refs: Vec<&str> = binaries.iter().map(String::as_str).collect();
    build_process_match_names(&refs)
}

/// Pure helper behind `agent_process_match_names`, parameterized on the
/// configured binary strings so the empty/whitespace-only skip logic is
/// unit-testable without going through real config resolution.
///
/// A basename that is empty (or all-whitespace, e.g. from a stray
/// `binary = "   "` that slipped past config validation) is skipped rather
/// than added, since an empty name would
/// match every process — `validate_agent` rejects this at config-load time,
/// but this is a defense-in-depth check for callers that bypass it.
fn build_process_match_names(configured_binaries: &[&str]) -> Vec<String> {
    let mut names = all_process_names();
    for configured_binary in configured_binaries {
        let basename = Path::new(configured_binary)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(configured_binary)
            .trim()
            .to_string();
        if !basename.is_empty() && !names.contains(&basename) {
            names.push(basename);
        }
    }
    names
}

/// Process names that identify an Antigravity CLI run: the backend's
/// `process_names()` plus the basename of any `[agent.antigravity] binary`
/// and of any `binary` on an `antigravity`-backed `[agent.profiles.*]` entry.
fn antigravity_match_names() -> Vec<String> {
    backend_match_names(
        "antigravity",
        crate::agent_registry::configured_antigravity_binary(),
    )
}

/// Like `antigravity_match_names`, for Barehand.
fn barehand_match_names() -> Vec<String> {
    backend_match_names(
        "barehand",
        crate::agent_registry::configured_barehand_binary(),
    )
}

/// Names of `backend`'s processes: the built-in ones plus the basenames of
/// `binary` and of the backend's profile binaries.
fn backend_match_names(backend: &str, binary: String) -> Vec<String> {
    let process_names = crate::agent_registry::builtin_process_names(backend);
    let mut configured = vec![binary];
    configured.extend(
        crate::agent_registry::configured_profile_binaries(Some(backend))
            .into_iter()
            .map(|(_, _, binary)| binary),
    );
    build_backend_match_names(process_names, &configured)
}

/// Pure helper behind `backend_match_names`: appends the trimmed,
/// non-empty basename of each configured binary, skipping duplicates.
fn build_backend_match_names(mut names: Vec<String>, configured: &[String]) -> Vec<String> {
    for binary in configured {
        if let Some(base) = Path::new(binary).file_name().and_then(|n| n.to_str()) {
            let base = base.trim();
            if !base.is_empty() && !names.iter().any(|n| n == base) {
                names.push(base.to_string());
            }
        }
    }
    names
}

/// Returns true when `cwd` is `worktree_path` or inside it, comparing both
/// as given and canonicalized (e.g. macOS `/var` vs `/private/var`).
fn cwd_is_within(cwd: &Path, worktree_path: &Path) -> bool {
    if cwd.starts_with(worktree_path) {
        return true;
    }
    match std::fs::canonicalize(worktree_path) {
        Ok(canonical) => cwd.starts_with(canonical),
        Err(_) => false,
    }
}

/// Returns the current working directory of `pid`: `/proc/<pid>/cwd` on
/// Linux, falling back to `lsof` (macOS). `None` if it can't be determined.
async fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
        return Some(path);
    }
    let mut lsof = Command::new("lsof");
    lsof.args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"]);
    let output = output_in_time(lsof).await?;
    if !output.status.success() {
        return None;
    }
    parse_lsof_cwd(&String::from_utf8_lossy(&output.stdout))
}

/// Runs a helper command such as `lsof`. `None` if it fails to start or hangs.
async fn output_in_time(mut command: Command) -> Option<std::process::Output> {
    command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()
}

/// Extracts the path from `lsof -Fn` output (the line starting with `n`).
fn parse_lsof_cwd(output: &str) -> Option<std::path::PathBuf> {
    output
        .lines()
        .find_map(|l| l.strip_prefix('n'))
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
}

/// Normalizes `ps -o args=` output. macOS `ps` sometimes renders the NUL
/// separators between arguments as a literal `\012` (and appends environment
/// entries), e.g. `.../antigravity --output-format\012stream-json ...`.
/// Without this, `--output-format` wouldn't be seen as its own token and a
/// real headless `agy` run would be mistaken for the IDE and skipped.
#[cfg(any(not(target_os = "linux"), test))]
fn normalize_ps_args(raw: &str) -> String {
    raw.replace("\\012", " ").trim().to_string()
}

/// Flags of which Gru always passes at least one to `agy`: `--output-format` on every headless invocation, `--conversation` on
/// interactive attach. The Antigravity IDE uses neither.
const HEADLESS_AGY_FLAGS: &[&str] = &["--output-format", "--conversation"];

/// Returns true when `cmdline` carries one of `HEADLESS_AGY_FLAGS`.
fn has_headless_agy_flag(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .any(|t| is_flag(t, HEADLESS_AGY_FLAGS))
}

/// Whether `token` is one of `flags`, as `--flag` or `--flag=value`.
fn is_flag(token: &str, flags: &[&str]) -> bool {
    flags.contains(&token.split_once('=').map_or(token, |(flag, _)| flag))
}

/// Returns true when `name` appears in `cmdline` as a whole path component
/// token: preceded by start-of-string, `/` or whitespace, and followed by
/// end-of-string or whitespace. Works on the raw string rather than splitting
/// on whitespace, so executable paths containing spaces
/// (`/opt/My Apps/antigravity/antigravity`) are still recognized.
fn contains_name_token(cmdline: &str, name: &str) -> bool {
    cmdline.match_indices(name).any(|(i, _)| {
        let before_ok = cmdline[..i]
            .chars()
            .next_back()
            .map_or(true, |c| c == '/' || c.is_whitespace());
        let after_ok = cmdline[i + name.len()..]
            .chars()
            .next()
            .map_or(true, char::is_whitespace);
        before_ok && after_ok
    })
}

/// Returns true when `cmdline` mentions an `antigravity` path token anywhere
/// but carries none of the flags Gru passes to `agy`, which means it is most
/// likely the Antigravity IDE (e.g. `/usr/share/antigravity/antigravity
/// <worktree>`) rather than a Minion's agent process.
///
/// Deliberately matches the token anywhere (not just argv[0]) so a space in
/// the IDE's install path can't hide it. The cost is that an unrelated
/// flagless command mentioning `.../antigravity` is also skipped, which is the
/// safe direction.
fn is_non_headless_antigravity(cmdline: &str) -> bool {
    contains_name_token(cmdline, "antigravity") && !has_headless_agy_flag(cmdline)
}

/// Returns the part of `cmdline` before the first of `flags`, i.e. the
/// launcher plus the binary, possibly behind an interpreter and its options
/// (`python -u /x/agy`).
fn prefix_before_flag<'a>(cmdline: &'a str, flags: &[&str]) -> &'a str {
    let mut offset = 0;
    for token in cmdline.split_inclusive(char::is_whitespace) {
        if is_flag(token.trim_end(), flags) {
            return cmdline[..offset].trim_end();
        }
        offset += token.len();
    }
    cmdline.trim_end()
}

/// For a PID found only because its cwd is inside the worktree, confirms it is
/// really a Gru-launched `agy`: it must carry a headless `agy` flag and its
/// launcher (everything before that flag, so interpreter-launched binaries
/// count) must contain one of `names` as a path token. Rejects things like
/// `less ~/notes/agy` or `tail -f /tmp/antigravity` run from inside the
/// worktree, which merely mention the name.
fn is_cwd_matched_agy(cmdline: &str, names: &[String]) -> bool {
    if !has_headless_agy_flag(cmdline) {
        return false;
    }
    let launcher = prefix_before_flag(cmdline, HEADLESS_AGY_FLAGS);
    names.iter().any(|n| contains_name_token(launcher, n))
}

/// Whether `cmdline` looks like an agent CLI: one of `names` appears before the
/// first option, or it has the flags of a headless Claude run, whose process
/// name can be a bare version number. Only for processes that are known to be
/// orphans in the worktree. The Antigravity IDE doesn't count.
fn is_agent_command(cmdline: &str, names: &[String]) -> bool {
    if is_non_headless_antigravity(cmdline) && !is_barehand_run(cmdline, names) {
        return false;
    }
    let launcher = cmdline.split(" -").next().unwrap_or(cmdline);
    let has = |flag: &str| cmdline.split_whitespace().any(|t| is_flag(t, &[flag]));
    names.iter().any(|n| contains_name_token(launcher, n))
        || (has("--print") && has("--output-format"))
}

/// Confirms that `cmdline` is a Gru-launched Barehand run, the way
/// `is_cwd_matched_agy` does for `agy`. Headless runs carry `--json` and
/// `--prompt=<prompt>`; resumes and `gru attach` carry `--resume`.
fn is_barehand_run(cmdline: &str, names: &[String]) -> bool {
    let has = |flag: &str| cmdline.split_whitespace().any(|t| is_flag(t, &[flag]));
    if !(has("--resume") || (has("--json") && has("--prompt"))) {
        return false;
    }
    let launcher = prefix_before_flag(cmdline, &["--json", "--resume"]);
    names.iter().any(|n| contains_name_token(launcher, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_handle_stop_with_invalid_id() {
        let result = handle_stop("nonexistent-minion-xyz".to_string(), false).await;
        assert!(result.is_err());

        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
        assert!(err_msg.contains("gru status"));
    }

    #[test]
    fn test_all_process_names_covers_registered_backends() {
        let names = all_process_names();
        assert!(names.contains(&"claude".to_string()));
        assert!(names.contains(&"codex".to_string()));
        assert!(names.contains(&"agy".to_string()));
        assert!(names.contains(&"antigravity".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn test_send_signal_nonexistent_pid() {
        // High PID that doesn't exist
        assert!(!send_signal(4_194_304, libc::SIGTERM));
    }

    /// Stops the agents in `worktree` that no worker leads to. Returns how
    /// many there were.
    #[cfg(unix)]
    async fn signal_agents_in(worktree: &Path) -> usize {
        let mut processes = MinionProcesses::new("TEST-no-such-minion", worktree.into());
        let strays = processes.strays_without_gru().await;
        for pid in &strays {
            assert!(send_signal(*pid, libc::SIGTERM));
        }
        strays.len()
    }

    /// Spawns real processes named `antigravity` (a symlink to `yes`, which runs
    /// forever and accepts any arguments) and checks which ones the search
    /// for stray agents finds. Covers the headless agy shape (flags, worktree only as
    /// cwd), an IDE-like launch (no flags, worktree as an argument, install
    /// path containing a space), and a bare interactive session.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_stray_agents_against_real_antigravity_processes() {
        use std::process::{Child, Command as StdCommand, Stdio};

        if StdCommand::new("ps").arg("-p").arg("1").output().is_err() {
            eprintln!("skipping: needs ps");
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("minion/issue-1-M001/checkout");
        std::fs::create_dir_all(&worktree).unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let bin_dir = root.path().join("My Apps/antigravity");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let agy = bin_dir.join("antigravity");
        let fixture = make_long_running_fixture(&agy);
        eprintln!("fixture: {fixture}");

        let spawn = |args: &[&str], cwd: &Path| -> Child {
            StdCommand::new(&agy)
                .args(args)
                .current_dir(cwd)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let worktree_arg = worktree.to_string_lossy().into_owned();
        let mut headless = spawn(
            &["--output-format", "stream-json", "--print=fix the bug"],
            &worktree,
        );
        let mut ide = spawn(&[worktree_arg.as_str()], &elsewhere);
        let mut ide_in_worktree = spawn(&[], &worktree);
        let mut headless_elsewhere = spawn(&["--output-format", "stream-json"], &elsewhere);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // Guard against a fixture that exits on its own, which would make
        // "exited" meaningless and "alive" assertions fail for the wrong reason.
        for (name, child) in [
            ("headless", &mut headless),
            ("ide", &mut ide),
            ("ide_in_worktree", &mut ide_in_worktree),
            ("headless_elsewhere", &mut headless_elsewhere),
        ] {
            assert!(
                child.try_wait().unwrap().is_none(),
                "{fixture} fixture process '{name}' exited before the scan"
            );
        }

        let terminated = signal_agents_in(&worktree).await;

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let headless_exited = headless.try_wait().unwrap().is_some();
        let ide_alive = ide.try_wait().unwrap().is_none();
        let ide_in_worktree_alive = ide_in_worktree.try_wait().unwrap().is_none();
        let headless_elsewhere_alive = headless_elsewhere.try_wait().unwrap().is_none();
        for child in [
            &mut headless,
            &mut ide,
            &mut ide_in_worktree,
            &mut headless_elsewhere,
        ] {
            let _ = child.kill();
            let _ = child.wait();
        }

        assert!(
            headless_exited,
            "headless agy with cwd in the worktree should be stopped"
        );
        assert!(
            ide_alive,
            "IDE-like launch with the worktree as an argument must survive"
        );
        assert!(
            ide_in_worktree_alive,
            "flagless session with cwd in the worktree must survive"
        );
        assert!(
            headless_elsewhere_alive,
            "agy run for another worktree must survive"
        );
        assert_eq!(terminated, 1);
    }

    /// Same as the Antigravity scan test, for Barehand: the worktree is only
    /// the cwd, and the prompt mentions an Antigravity path.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_stray_agents_against_real_barehand_processes() {
        use std::process::{Child, Command as StdCommand, Stdio};

        if StdCommand::new("ps").arg("-p").arg("1").output().is_err() {
            eprintln!("skipping: needs ps");
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("minion/issue-1-M001/checkout");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let barehand = root.path().join("barehand");
        make_long_running_fixture(&barehand);

        let spawn = |args: &[&str], cwd: &Path| -> Child {
            StdCommand::new(&barehand)
                .args(args)
                .current_dir(cwd)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let headless: &[&str] = &["--json", "--prompt=look at /opt/antigravity please"];
        // (process, should be stopped)
        let mut children = [
            (spawn(headless, &worktree), true),
            (
                spawn(&["--resume", "20261219-053045-6a118d"], &worktree),
                true,
            ),
            (spawn(headless, &elsewhere), false),
            (spawn(&["--model", "m"], &worktree), false),
        ];
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        for (child, _) in &mut children {
            assert!(child.try_wait().unwrap().is_none(), "fixture exited early");
        }

        let terminated = signal_agents_in(&worktree).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let stopped = children
            .iter_mut()
            .map(|(child, _)| child.try_wait().unwrap().is_some())
            .collect::<Vec<_>>();
        for (child, _) in &mut children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let expected = children.iter().map(|(_, stop)| *stop).collect::<Vec<_>>();
        assert_eq!(stopped, expected);
        assert_eq!(terminated, 2);
    }

    #[test]
    fn test_is_barehand_run() {
        let names = vec!["barehand".to_string(), "bh-low".to_string()];
        for cmdline in [
            "barehand --json --prompt=fix it",
            "/opt/My Tools/bh-low --json --model m --prompt=x",
            "/bin/sh /opt/barehand --resume 20261219-053045-6a118d --json --prompt=x",
            "/opt/barehand --resume 20261219-053045-6a118d --model m",
        ] {
            assert!(is_barehand_run(cmdline, &names), "{cmdline}");
        }
        for cmdline in [
            "barehand",
            "barehand --append-system-prompt x",
            "rg barehand --json",
            "less /notes/barehand",
            "claude --resume x /notes/barehand",
            "/opt/other --json --prompt=ask /opt/barehand",
            "/usr/share/antigravity/antigravity .",
        ] {
            assert!(!is_barehand_run(cmdline, &names), "{cmdline}");
        }
    }

    #[test]
    fn test_barehand_match_names_includes_profile_binaries() {
        let f = profile_binary_config();
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        assert_eq!(barehand_match_names(), ["barehand", "bh-low"]);
    }

    #[test]
    fn test_normalize_ps_args_handles_macos_escaped_separators() {
        let raw = "/opt/x/antigravity --output-format\\012stream-json --print=fix AGENT_X=1\n";
        let norm = normalize_ps_args(raw);
        assert_eq!(
            norm,
            "/opt/x/antigravity --output-format stream-json --print=fix AGENT_X=1"
        );
        assert!(has_headless_agy_flag(&norm));
        assert!(!is_non_headless_antigravity(&norm));
    }

    /// Creates an executable at `path` (named `antigravity`) that runs until
    /// killed and ignores its arguments. Prefers a symlink to `yes`, which
    /// matches how Homebrew installs `agy` (argv[0] is the symlink path). Some
    /// systems ship a multicall coreutils (uutils, busybox) that dispatches on
    /// argv[0] and exits when invoked as `antigravity`, and macOS kills copied
    /// system binaries, so the symlink is probed first and a `/bin/sh` script
    /// is used if it doesn't stay alive. Returns which fixture was chosen.
    #[cfg(unix)]
    fn make_long_running_fixture(path: &Path) -> &'static str {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command as StdCommand, Stdio};

        if let Some(yes) = ["/usr/bin/yes", "/bin/yes"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.exists())
        {
            std::os::unix::fs::symlink(yes, path).unwrap();
            let mut probe = StdCommand::new(path)
                .args(["--output-format", "probe"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            let alive = probe.try_wait().unwrap().is_none();
            let _ = probe.kill();
            let _ = probe.wait();
            if alive {
                return "yes-symlink";
            }
            std::fs::remove_file(path).unwrap();
        }

        // argv[0] becomes `/bin/sh`, with the script path as the next token;
        // the name-token, cwd and executable-basename checks still apply.
        std::fs::write(path, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        "sh-script"
    }

    #[test]
    fn test_parse_lsof_cwd() {
        let out = "p4242\nfcwd\nn/Users/me/.gru/work/o/r/minion/issue-1-M001/checkout\n";
        assert_eq!(
            parse_lsof_cwd(out),
            Some(std::path::PathBuf::from(
                "/Users/me/.gru/work/o/r/minion/issue-1-M001/checkout"
            ))
        );
        assert_eq!(parse_lsof_cwd("p4242\nfcwd\n"), None);
        assert_eq!(parse_lsof_cwd(""), None);
    }

    #[test]
    fn test_cwd_is_within() {
        let wt = Path::new("/tmp/gru-test/minion/issue-1-M001");
        assert!(cwd_is_within(wt, wt));
        assert!(cwd_is_within(&wt.join("checkout"), wt));
        assert!(cwd_is_within(&wt.join("checkout/src"), wt));
        // Component-wise, so a sibling with a shared prefix doesn't match.
        assert!(!cwd_is_within(
            Path::new("/tmp/gru-test/minion/issue-1-M0012/checkout"),
            wt
        ));
        assert!(!cwd_is_within(Path::new("/tmp"), wt));
    }

    #[tokio::test]
    async fn test_process_cwd_of_current_process() {
        let me = std::process::id();
        let expected = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let Some(cwd) = process_cwd(me).await else {
            // Linux reads /proc and must succeed; elsewhere this needs `lsof`.
            if cfg!(target_os = "linux") {
                panic!("should read own cwd from /proc");
            }
            eprintln!("skipping: could not read cwd (is lsof installed?)");
            return;
        };
        assert_eq!(std::fs::canonicalize(cwd).unwrap(), expected);
    }

    #[test]
    fn test_antigravity_match_names_includes_defaults() {
        let names = antigravity_match_names();
        assert!(names.contains(&"agy".to_string()));
        assert!(names.contains(&"antigravity".to_string()));
    }

    fn profile_binary_config() -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(
            b"[agent.profiles.agy-high]\nbackend = \"antigravity\"\nbinary = \"/opt/tools/agy-hi\"\n\n\
              [agent.profiles.bh-low]\nbackend = \"barehand\"\nbinary = \"/opt/tools/bh-low\"\n\n\
              [agent.profiles.cc]\nbackend = \"claude\"\nbinary = \"/opt/tools/cc-sonnet\"\n",
        )
        .unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn test_agent_process_match_names_includes_profile_binaries() {
        let f = profile_binary_config();
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let names = agent_process_match_names();
        assert!(names.contains(&"agy-hi".to_string()), "{names:?}");
        assert!(names.contains(&"cc-sonnet".to_string()), "{names:?}");
        assert!(names.contains(&"claude".to_string()), "{names:?}");
    }

    #[test]
    fn test_antigravity_match_names_includes_only_antigravity_profile_binaries() {
        let f = profile_binary_config();
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let names = antigravity_match_names();
        assert!(names.contains(&"agy".to_string()), "{names:?}");
        assert!(names.contains(&"agy-hi".to_string()), "{names:?}");
        assert!(!names.contains(&"cc-sonnet".to_string()), "{names:?}");
    }

    #[test]
    fn test_build_backend_match_names_skips_blank_and_duplicates() {
        let names = build_backend_match_names(
            vec!["agy".to_string()],
            &["agy".to_string(), "  ".to_string(), "/x/agy2".to_string()],
        );
        assert_eq!(names, vec!["agy", "agy2"]);
    }

    #[test]
    fn test_is_non_headless_antigravity_handles_spaces_in_path() {
        assert!(is_non_headless_antigravity(
            "/opt/My Apps/antigravity/antigravity /home/me/.gru/work/o/r/minion/issue-1-M001/checkout"
        ));
        assert!(!is_non_headless_antigravity(
            "/opt/My Apps/antigravity/antigravity --output-format stream-json --print=hi"
        ));
    }

    #[test]
    fn test_contains_name_token_boundaries() {
        assert!(contains_name_token("antigravity", "antigravity"));
        assert!(contains_name_token("/a b/antigravity .", "antigravity"));
        assert!(!contains_name_token("antigravity-cli .", "antigravity"));
        assert!(!contains_name_token("/x/myantigravity .", "antigravity"));
    }

    #[test]
    fn test_is_cwd_matched_agy_interpreter_launched() {
        let names = vec!["agy".to_string(), "antigravity".to_string()];
        assert!(is_cwd_matched_agy(
            "python3 -u /opt/agy/bin/agy --output-format stream-json --print=x",
            &names
        ));
        assert!(is_cwd_matched_agy(
            "node /usr/lib/node_modules/agy/bin/agy --output-format text",
            &names
        ));
        // The name must appear before the flag, not after it.
        assert!(!is_cwd_matched_agy(
            "python3 -u tool.py --output-format json /notes/agy",
            &names
        ));
    }

    #[test]
    fn test_is_cwd_matched_agy() {
        let names: Vec<String> = ["agy", "antigravity", "agy-wrapper"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // Real headless runs, including a path with spaces and a custom binary.
        assert!(is_cwd_matched_agy(
            "/opt/homebrew/Caskroom/antigravity-cli/1.5.18/antigravity --output-format stream-json --print=x",
            &names
        ));
        assert!(is_cwd_matched_agy(
            "/opt/My Tools/agy --output-format text --input-format text",
            &names
        ));
        assert!(is_cwd_matched_agy(
            "/opt/tools/agy-wrapper --conversation 7f0c6a2e-0000-0000-0000-000000000000",
            &names
        ));
        // Unrelated processes that merely mention the name, run from the worktree.
        assert!(!is_cwd_matched_agy("less /home/me/notes/agy", &names));
        assert!(!is_cwd_matched_agy("tail -f /tmp/antigravity", &names));
        assert!(!is_cwd_matched_agy("vim --output-format notes/agy", &names));
        // IDE has no headless flag.
        assert!(!is_cwd_matched_agy(
            "/usr/share/antigravity/antigravity .",
            &names
        ));
    }

    #[test]
    fn test_is_non_headless_antigravity_skips_ide() {
        assert!(is_non_headless_antigravity(
            "/usr/share/antigravity/antigravity /home/me/.gru/work/o/r/minion/issue-1-M001/checkout"
        ));
        assert!(is_non_headless_antigravity("antigravity ."));
        assert!(is_non_headless_antigravity("/opt/antigravity/antigravity"));
    }

    #[test]
    fn test_is_non_headless_antigravity_keeps_agent_processes() {
        // Homebrew `agy` symlinks to `.../antigravity`, so a headless run shows
        // up under that name with Gru's flags.
        assert!(!is_non_headless_antigravity(
            "/opt/homebrew/Caskroom/antigravity-cli/1.5.18/antigravity --output-format stream-json \
             --dangerously-skip-permissions --print=fix the bug"
        ));
        assert!(!is_non_headless_antigravity(
            "antigravity --output-format=text --input-format text"
        ));
        assert!(!is_non_headless_antigravity(
            "antigravity --conversation 7f0c6a2e-0000-0000-0000-000000000000"
        ));
        assert!(!is_non_headless_antigravity("agy ."));
        assert!(!is_non_headless_antigravity("claude --print --verbose"));
        assert!(!is_non_headless_antigravity(""));
        // Known tradeoff: a flagless command that merely mentions an
        // `antigravity` path token is also skipped (the safe direction).
        assert!(is_non_headless_antigravity(
            "/usr/local/bin/gru do 42 /tmp/antigravity"
        ));
    }

    #[test]
    fn test_build_process_match_names_defaults() {
        let names = build_process_match_names(&["claude", "pi"]);
        assert_eq!(
            names,
            vec!["agy", "antigravity", "barehand", "claude", "codex", "pi"]
        );
    }

    #[test]
    fn test_build_process_match_names_adds_custom_binary_basename() {
        let names = build_process_match_names(&["/opt/tools/cc", "pi"]);
        assert!(names.contains(&"cc".to_string()));
        assert_eq!(names.len(), 7);
    }

    #[test]
    fn test_build_process_match_names_adds_custom_pi_binary_basename() {
        let names = build_process_match_names(&["claude", "/opt/tools/pi-launcher"]);
        assert!(names.contains(&"pi-launcher".to_string()));
        assert_eq!(names.len(), 7);
    }

    #[test]
    fn test_build_process_match_names_adds_custom_antigravity_binary_basename() {
        let names =
            build_process_match_names(&["claude", "pi", "codex", "/opt/tools/agy-launcher"]);
        assert!(names.contains(&"agy-launcher".to_string()));
        assert_eq!(names.len(), 7);
    }

    #[test]
    fn test_build_process_match_names_skips_empty_binary() {
        // An empty `[agent.claude] binary`/`[agent.pi] binary` should never
        // contribute an empty name — that would
        // match every process. validate_agent() already rejects this at
        // config-load time; this is the defense-in-depth check for callers
        // that bypass it.
        let names = build_process_match_names(&["", ""]);
        assert_eq!(
            names,
            vec!["agy", "antigravity", "barehand", "claude", "codex", "pi"]
        );
    }

    #[test]
    fn test_build_process_match_names_skips_whitespace_only_binary() {
        let names = build_process_match_names(&["   ", "   "]);
        assert_eq!(
            names,
            vec!["agy", "antigravity", "barehand", "claude", "codex", "pi"]
        );
    }

    #[test]
    fn test_build_process_match_names_no_duplicate_for_default_name() {
        // Configured binary resolving to a name already in the default list
        // shouldn't produce a duplicate alternative.
        let names = build_process_match_names(&["/usr/local/bin/claude", "pi"]);
        assert_eq!(
            names,
            vec!["agy", "antigravity", "barehand", "claude", "codex", "pi"]
        );
    }
}
