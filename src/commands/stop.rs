use crate::agent_registry::all_process_names;
use crate::minion_registry::{is_process_alive_with_start_time, with_registry, MinionMode};
use crate::minion_resolver;
use anyhow::Result;
use std::path::Path;
use tokio::process::Command;

/// Sends a signal to a process using libc::kill.
/// Returns true if the signal was delivered successfully.
#[cfg(unix)]
fn send_signal(pid: u32, signal: i32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    unsafe { libc::kill(pid_i32, signal) == 0 }
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _signal: i32) -> bool {
    false
}

/// Escapes POSIX extended regex metacharacters in a string for use with `pgrep -f`.
fn escape_regex(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if matches!(
            c,
            '.' | '[' | ']' | '{' | '}' | '(' | ')' | '*' | '+' | '?' | '^' | '$' | '|' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Handles the stop command to terminate a running Minion.
/// Returns 0 on success, 1 on error.
///
/// Termination strategy:
/// 1. Look up PID from the minion registry (primary path for background workers)
/// 2. Fall back to pgrep scanning for legacy minions without PID in registry
/// 3. Update registry to mark minion as stopped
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

    // Try PID-based termination first (primary path for background workers)
    let pid_terminated = terminate_via_registry_pid(&minion.minion_id, force).await;

    if pid_terminated {
        println!(
            "🔪 Terminated Minion {} worker process{}",
            minion.minion_id,
            if force { " (forced)" } else { "" }
        );
    } else {
        // Fall back to pgrep scanning for legacy minions or if PID wasn't in registry
        let terminated = terminate_agent_in_worktree(&checkout_path, force).await?;

        if terminated > 0 {
            println!(
                "🔪 Terminated {} process(es) in worktree{}",
                terminated,
                if force { " (forced)" } else { "" }
            );
        } else {
            println!("ℹ️  No active processes found for minion");
        }
    }

    // Update registry to mark minion as stopped
    let minion_id = minion.minion_id.clone();
    match with_registry(move |registry| {
        registry.update(&minion_id, |info| {
            info.status = "stopped".to_string();
            info.clear_pid();
            info.mode = MinionMode::Stopped;
        })
    })
    .await
    {
        Ok(()) => {
            println!("📝 Updated registry: status = stopped");
        }
        Err(e) => {
            log::warn!("⚠️  Could not update registry: {:#}", e);
        }
    }

    println!("\n✅ Minion {} stopped", minion.minion_id);
    println!("💡 Worktree preserved at: {}", checkout_path.display());
    println!("   To clean up, run: gru clean");

    Ok(0)
}

/// Terminates a minion's worker process using the PID stored in the registry.
/// Returns true if a process was found and signalled.
pub(crate) async fn terminate_via_registry_pid(minion_id: &str, force: bool) -> bool {
    let mid = minion_id.to_string();
    let (pid, pid_start_time) = match with_registry(move |reg| {
        Ok(reg.get(&mid).map(|info| (info.pid, info.pid_start_time)))
    })
    .await
    {
        Ok(Some((Some(pid), start_time))) => (pid, start_time),
        _ => return false,
    };

    if !is_process_alive_with_start_time(pid, pid_start_time) {
        return false;
    }

    #[cfg(unix)]
    {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };

        if send_signal(pid, signal) {
            log::info!(
                "Sent {} to worker process (PID: {})",
                if force { "SIGKILL" } else { "SIGTERM" },
                pid
            );
            return true;
        }
        log::warn!("Failed to send signal to PID {}", pid);
    }

    #[cfg(not(unix))]
    {
        let _ = (pid, force);
        log::warn!("Process termination not supported on this platform");
    }

    false
}

/// Returns the process-name alternatives `terminate_agent_in_worktree`'s
/// `pgrep -f` pattern should match: every registered agent backend's process
/// name(s) (see `AgentBackend::process_names`) plus the basename of any
/// per-backend binary override when configured (e.g. `[agent.claude] binary =
/// "/opt/tools/cc"` contributes `cc`; likewise `[agent.pi] binary`,
/// `[agent.codex] binary`, `[agent.antigravity] binary`, and
/// `[agent.barehand] binary`). Without these,
/// `gru stop`/`gru attach` would silently fail to find or terminate the agent
/// process when a non-default binary is configured. `binary` overrides on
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
/// than added, since an empty alternative in the `pgrep` pattern below would
/// match every process — `validate_agent` rejects this at config-load time,
/// but this is a defense-in-depth check for callers that bypass it.
fn build_process_match_names(configured_binaries: &[&str]) -> Vec<String> {
    let mut names = all_process_names();
    names.push("gru".to_string());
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

/// Terminates agent backend processes running in the specified worktree (legacy fallback).
///
/// Uses `pgrep -f` with a pattern that matches the `gru` worker process plus every
/// registered agent backend's process name(s) (see `AgentBackend::process_names`),
/// plus any configured `[agent.<name>] binary` basename,
/// whose command line references the worktree path. Each name is regex-escaped
/// and anchored to a path/token boundary (`(^|/)name([[:space:]]|$)`) so it must
/// appear as a whole executable-name token — e.g. a configured binary named `sh`
/// matches only `.../sh` or `sh <args>`, not `bash` or `--shell` — rather than as
/// an arbitrary substring of the command line, which combined with an unanchored
/// match could otherwise cause `gru stop` to terminate unrelated processes. The
/// worktree path is separately regex-escaped for the same reason (metacharacters
/// like `.`, `[`, `]` in the path shouldn't be interpreted as regex syntax).
///
/// Antigravity and Barehand CLI processes are also matched by working directory
/// (cwd inside `worktree_path`), since they get the worktree only as their cwd,
/// not in argv. Every candidate except a recognized Barehand run then goes
/// through the same IDE exclusion before signaling.
///
/// Note: `pgrep -f` interprets the pattern as a POSIX extended regex. Paths containing
/// unusual characters beyond what `escape_regex` handles may still produce unexpected
/// matches, though this is unlikely with standard gru worktree paths.
///
/// Returns the number of processes terminated.
pub(crate) async fn terminate_agent_in_worktree(
    worktree_path: &Path,
    force: bool,
) -> Result<usize> {
    let escaped_path = escape_regex(&worktree_path.to_string_lossy());
    let names = agent_process_match_names();
    let names_alternation = names
        .iter()
        .map(|n| escape_regex(n))
        .collect::<Vec<_>>()
        .join("|");
    // Anchor each name to a path/token boundary so e.g. "sh" doesn't match
    // inside "bash" or an unrelated argument — see doc comment above.
    let exec = format!("(^|/)({names_alternation})([[:space:]]|$)");
    // Match a gru worker or any registered agent backend process referencing
    // this worktree (either order).
    let pattern = worktree_scan_pattern(&exec, &escaped_path);

    let mut pids = pgrep_pids(&pattern).await;

    // Headless `agy` and `barehand` get the worktree only as their working
    // directory, never in argv, so the command-line pattern above can miss
    // them. Also pick up any process with one of their names whose cwd is
    // inside this worktree.
    let agy_names = antigravity_match_names();
    let barehand_names = barehand_match_names();
    let cwd_exec = format!(
        "(^|/)({})([[:space:]]|$)",
        agy_names
            .iter()
            .chain(&barehand_names)
            .map(|n| escape_regex(n))
            .collect::<Vec<_>>()
            .join("|")
    );
    let mut cwd_only_pids = Vec::new();
    for pid in pgrep_pids(&cwd_exec).await {
        if pids.contains(&pid) {
            continue;
        }
        if process_cwd(pid)
            .await
            .is_some_and(|cwd| cwd_is_within(&cwd, worktree_path))
        {
            pids.push(pid);
            cwd_only_pids.push(pid);
        }
    }

    if pids.is_empty() {
        return Ok(0);
    }

    #[cfg(unix)]
    {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        let signal_name = if force { "SIGKILL" } else { "SIGTERM" };
        let mut terminated = 0;

        for pid in pids {
            // `antigravity` is both the headless `agy` CLI's real executable
            // name and (on Linux) the Antigravity IDE binary. Never signal an
            // IDE process that happens to have this worktree open.
            // Fail closed: if the command line can't be read, we can't rule
            // out the IDE, so leave the process alone. (Usually this means it
            // already exited between `pgrep` and here.)
            let Some(cmdline) = process_cmdline(pid).await else {
                eprintln!(
                    "Skipping PID {}: could not read its command line to confirm it's an agent process",
                    pid
                );
                continue;
            };
            // A Barehand run is recognized first: its prompt may mention an
            // `antigravity` path, which would look like the IDE.
            let is_barehand = is_barehand_run(&cmdline, &barehand_names);
            if !is_barehand && is_non_headless_antigravity(&cmdline) {
                eprintln!(
                    "⚠️  Skipped PID {} (looks like the Antigravity IDE or an interactive session, \
                     not a headless agy run). Stop it manually if it belongs to this Minion.",
                    pid
                );
                continue;
            }
            if cwd_only_pids.contains(&pid)
                && !is_barehand
                && !is_cwd_matched_agy(&cmdline, &agy_names)
            {
                eprintln!(
                    "⚠️  Skipped PID {} (runs in the worktree but isn't an agent run). \
                     Stop it manually if it belongs to this Minion.",
                    pid
                );
                continue;
            }

            if send_signal(pid, signal) {
                log::info!("Sent {} to process (PID: {})", signal_name, pid);
                terminated += 1;
            } else {
                log::warn!("Failed to send {} to process {}", signal_name, pid);
            }
        }

        Ok(terminated)
    }

    #[cfg(not(unix))]
    {
        let _ = force;
        log::warn!("Process termination not supported on this platform");
        Ok(0)
    }
}

/// Runs `pgrep -f <pattern>` and returns the matching PIDs. Returns an empty
/// list when nothing matches or `pgrep` is unavailable/fails (logged).
async fn pgrep_pids(pattern: &str) -> Vec<u32> {
    let output = match Command::new("pgrep").args(["-f", pattern]).output().await {
        Ok(o) => o,
        Err(e) => {
            log::warn!("pgrep not available, cannot scan for processes: {}", e);
            return Vec::new();
        }
    };
    // pgrep exits 1 when no processes match, 2+ on error
    match output.status.code() {
        Some(0) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect(),
        Some(1) => Vec::new(),
        code => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!("pgrep exited with code {:?}: {}", code, stderr.trim());
            Vec::new()
        }
    }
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
    let output = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_lsof_cwd(&String::from_utf8_lossy(&output.stdout))
}

/// Extracts the path from `lsof -Fn` output (the line starting with `n`).
fn parse_lsof_cwd(output: &str) -> Option<std::path::PathBuf> {
    output
        .lines()
        .find_map(|l| l.strip_prefix('n'))
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
}

/// Returns the full command line of `pid` via `ps -o args=`, or `None` if it
/// can't be read (e.g. the process already exited).
#[cfg(unix)]
async fn process_cmdline(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(normalize_ps_args(&String::from_utf8_lossy(&output.stdout))).filter(|c| !c.is_empty())
}

/// Normalizes `ps -o args=` output. macOS `ps` sometimes renders the NUL
/// separators between arguments as a literal `\012` (and appends environment
/// entries), e.g. `.../antigravity --output-format\012stream-json ...`.
/// Without this, `--output-format` wouldn't be seen as its own token and a
/// real headless `agy` run would be mistaken for the IDE and skipped.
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
/// safe direction for a fallback kill.
fn is_non_headless_antigravity(cmdline: &str) -> bool {
    contains_name_token(cmdline, "antigravity") && !has_headless_agy_flag(cmdline)
}

/// Builds the `pgrep -f` pattern matching `exec` (an anchored process-name
/// alternation) together with the escaped worktree path, in either order.
/// The path must end at a component boundary (`/`, whitespace or end of
/// line), so stopping `.../issue-1-M001` can't match another Minion's
/// `.../issue-1-M0012/checkout`.
fn worktree_scan_pattern(exec: &str, escaped_path: &str) -> String {
    let path = format!("{escaped_path}(/|[[:space:]]|$)");
    format!("{exec}.*{path}|{path}.*{exec}")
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
/// worktree, which the name-anywhere `pgrep` pattern would otherwise match.
fn is_cwd_matched_agy(cmdline: &str, names: &[String]) -> bool {
    if !has_headless_agy_flag(cmdline) {
        return false;
    }
    let launcher = prefix_before_flag(cmdline, HEADLESS_AGY_FLAGS);
    names.iter().any(|n| contains_name_token(launcher, n))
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

    #[tokio::test]
    async fn test_terminate_agent_in_worktree_nonexistent() {
        let temp_path = std::env::temp_dir().join("gru-stop-test-sigterm-no-match");
        let result = terminate_agent_in_worktree(&temp_path, false).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_terminate_agent_in_worktree_force() {
        let temp_path = std::env::temp_dir().join("gru-stop-test-sigkill-no-match");
        let result = terminate_agent_in_worktree(&temp_path, true).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_all_process_names_covers_registered_backends() {
        let names = all_process_names();
        assert!(names.contains(&"claude".to_string()));
        assert!(names.contains(&"codex".to_string()));
        assert!(names.contains(&"agy".to_string()));
        assert!(names.contains(&"antigravity".to_string()));
    }

    #[test]
    fn test_escape_regex_metacharacters() {
        assert_eq!(escape_regex("/tmp/foo.bar"), "/tmp/foo\\.bar");
        assert_eq!(escape_regex("path[0]"), "path\\[0\\]");
        assert_eq!(escape_regex("a(b)c"), "a\\(b\\)c");
        assert_eq!(escape_regex("no+meta*chars?"), "no\\+meta\\*chars\\?");
        // Normal worktree path should only escape dots
        assert_eq!(
            escape_regex("/Users/me/.gru/work/owner/repo/minion/issue-42-M001/checkout"),
            "/Users/me/\\.gru/work/owner/repo/minion/issue-42-M001/checkout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_send_signal_nonexistent_pid() {
        // High PID that doesn't exist
        assert!(!send_signal(4_194_304, libc::SIGTERM));
    }

    /// Spawns real processes named `antigravity` (a symlink to `yes`, which runs
    /// forever and accepts any arguments) and checks which ones the fallback
    /// scan terminates. Covers the headless agy shape (flags, worktree only as
    /// cwd), an IDE-like launch (no flags, worktree as an argument, install
    /// path containing a space), and a bare interactive session.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_fallback_scan_against_real_antigravity_processes() {
        use std::process::{Child, Command as StdCommand, Stdio};

        if StdCommand::new("pgrep").arg("-V").output().is_err()
            || StdCommand::new("ps").arg("-p").arg("1").output().is_err()
        {
            eprintln!("skipping: needs pgrep and ps");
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

        let terminated = terminate_agent_in_worktree(&worktree, false).await.unwrap();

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
    async fn test_fallback_scan_against_real_barehand_processes() {
        use std::process::{Child, Command as StdCommand, Stdio};

        if StdCommand::new("pgrep").arg("-V").output().is_err()
            || StdCommand::new("ps").arg("-p").arg("1").output().is_err()
        {
            eprintln!("skipping: needs pgrep and ps");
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

        let terminated = terminate_agent_in_worktree(&worktree, false).await.unwrap();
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
    fn test_worktree_scan_pattern_requires_path_boundary() {
        let path = escape_regex("/home/me/.gru/work/o/r/minion/issue-1-M001");
        let re = regex::Regex::new(&worktree_scan_pattern(
            "(^|/)(gru|agy)([[:space:]]|$)",
            &path,
        ))
        .unwrap();
        assert!(re.is_match(
            "/usr/local/bin/gru do 1 /home/me/.gru/work/o/r/minion/issue-1-M001/checkout"
        ));
        assert!(re.is_match("gru resume /home/me/.gru/work/o/r/minion/issue-1-M001"));
        assert!(!re.is_match(
            "/usr/local/bin/gru do 12 /home/me/.gru/work/o/r/minion/issue-1-M0012/checkout"
        ));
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
            vec![
                "agy",
                "antigravity",
                "barehand",
                "claude",
                "codex",
                "pi",
                "gru"
            ]
        );
    }

    #[test]
    fn test_build_process_match_names_adds_custom_binary_basename() {
        let names = build_process_match_names(&["/opt/tools/cc", "pi"]);
        assert!(names.contains(&"cc".to_string()));
        assert_eq!(names.len(), 8);
    }

    #[test]
    fn test_build_process_match_names_adds_custom_pi_binary_basename() {
        let names = build_process_match_names(&["claude", "/opt/tools/pi-launcher"]);
        assert!(names.contains(&"pi-launcher".to_string()));
        assert_eq!(names.len(), 8);
    }

    #[test]
    fn test_build_process_match_names_adds_custom_antigravity_binary_basename() {
        let names =
            build_process_match_names(&["claude", "pi", "codex", "/opt/tools/agy-launcher"]);
        assert!(names.contains(&"agy-launcher".to_string()));
        assert_eq!(names.len(), 8);
    }

    #[test]
    fn test_build_process_match_names_skips_empty_binary() {
        // An empty `[agent.claude] binary`/`[agent.pi] binary` should never
        // contribute an empty alternative to the pgrep pattern — that would
        // match every process. validate_agent() already rejects this at
        // config-load time; this is the defense-in-depth check for callers
        // that bypass it.
        let names = build_process_match_names(&["", ""]);
        assert_eq!(
            names,
            vec![
                "agy",
                "antigravity",
                "barehand",
                "claude",
                "codex",
                "pi",
                "gru"
            ]
        );
    }

    #[test]
    fn test_build_process_match_names_skips_whitespace_only_binary() {
        let names = build_process_match_names(&["   ", "   "]);
        assert_eq!(
            names,
            vec![
                "agy",
                "antigravity",
                "barehand",
                "claude",
                "codex",
                "pi",
                "gru"
            ]
        );
    }

    #[test]
    fn test_build_process_match_names_no_duplicate_for_default_name() {
        // Configured binary resolving to a name already in the default list
        // shouldn't produce a duplicate alternative.
        let names = build_process_match_names(&["/usr/local/bin/gru", "pi"]);
        assert_eq!(
            names,
            vec![
                "agy",
                "antigravity",
                "barehand",
                "claude",
                "codex",
                "pi",
                "gru"
            ]
        );
    }

    /// The anchored `(^|/)(names)([[:space:]]|$)` pattern this module builds
    /// must match a configured binary only as a whole executable-name token —
    /// not as a substring of an unrelated command or argument. Exercises the
    /// regex directly (via the `regex` crate, standing in for `pgrep`'s POSIX
    /// ERE engine) rather than spawning a real process.
    #[test]
    fn test_exec_boundary_pattern_matches_token_not_substring() {
        let names = build_process_match_names(&["sh", "pi"]).join("|");
        let pattern = format!(r"(^|/)({names})([[:space:]]|$)");
        let re = regex::Regex::new(&pattern).unwrap();

        assert!(re.is_match("/bin/sh -c foo"), "should match a full path");
        assert!(re.is_match("sh -c foo"), "should match a bare token");
        assert!(!re.is_match("bash -c foo"), "should not match inside bash");
        assert!(
            !re.is_match("/usr/bin/ssh user@host"),
            "should not match inside ssh"
        );
        assert!(
            !re.is_match("echo --shell"),
            "should not match inside --shell"
        );
    }

    /// Regression test for a relative `binary = "./codex-wrapper"`-style
    /// override: `file_name()` only strips through the *last* `/` in a path,
    /// so whatever remains before the basename either ends in `/` (any path
    /// with a directory component, including `./x`, `../x`, `bin/x`) or is
    /// empty (a bare name, covered by the `^` anchor) — there's no relative
    /// form where the character immediately preceding the basename is
    /// neither `/` nor start-of-string. Confirmed against a real `pgrep -f`
    /// invocation against a script literally named `./codex-wrapper`.
    #[test]
    fn test_exec_boundary_pattern_matches_relative_dot_slash_override() {
        let names = build_process_match_names(&["claude", "/tmp/wt/./codex-wrapper"]).join("|");
        let pattern = format!(r"(^|/)({names})([[:space:]]|$)");
        let re = regex::Regex::new(&pattern).unwrap();

        assert!(
            re.is_match("./codex-wrapper exec --json --dangerously-bypass-approvals-and-sandbox fix the bug"),
            "should match the literal ./-prefixed relative binary as invoked"
        );
        assert!(
            re.is_match("../codex-wrapper exec --json --dangerously-bypass-approvals-and-sandbox fix the bug"),
            "should match a ../-prefixed relative binary the same way"
        );
    }
}
