use crate::agent::AgentBackend;
use crate::agent_registry;
use crate::minion_lock::{LockState, MinionLock};
use crate::minion_registry::{
    is_process_alive_with_start_time, is_session_established, revert_to_stopped, with_registry,
    MinionMode, MinionRegistry,
};
use crate::minion_resolver;
use crate::session_claim::{self, SessionClaimError};
use crate::tmux::TmuxGuard;
use anyhow::{Context, Result};
use chrono::Utc;
use std::process::Stdio;
use tokio::process::Command;
use uuid::Uuid;

/// Whether a Minion looks like it is still starting: not registered yet, no
/// PID recorded, or (on Unix) a recorded PID that isn't alive. Any live PID
/// goes through the normal claim / auto-stop path. On non-Unix `is_running()`
/// is always false, so, like `check_and_claim_session`, a recorded PID is
/// trusted there.
fn is_starting_up(info: Option<&crate::minion_registry::MinionInfo>) -> bool {
    match info {
        None => true,
        Some(info) => match info.pid {
            None => true,
            Some(_) => cfg!(unix) && !info.is_running(),
        },
    }
}

/// Handles the attach command to interactively attach to a Minion's agent session.
/// Returns 0 on success, 1 on error.
///
/// Reads the `agent_name` / `agent_profile` from the minion registry and
/// resolves the correct backend via `agent_registry::resolve_recorded_agent`. The backend's
/// `build_interactive_resume_command` method builds the CLI invocation.
/// Backends that don't support interactive mode (e.g. Codex) return `None`,
/// producing a clear error suggesting `gru resume` for autonomous mode.
///
/// For the default Claude backend this is equivalent to:
/// ```bash
/// cd $(gru path <id>) && claude --resume <session-id>
/// ```
///
/// The ID argument supports smart resolution (same as gru path):
/// 1. Try as exact minion ID (e.g., M0tk)
/// 2. Try with M prefix (e.g., 12 -> M12)
/// 3. Parse as number, search local minions by issue number
/// 4. Fallback to GitHub API for PRs (if online)
///
/// Registry integration:
/// - Before attaching: atomically checks mode and claims the session as Interactive
/// - During attach: updates registry with PID after spawn
/// - After exit: updates registry with mode=Stopped and clears PID
/// - Signal handling: Ctrl-C is caught to ensure registry cleanup runs
/// - On error: registry is reverted to Stopped via [`revert_to_stopped`],
///   but only when we actually claimed the registry. Under `graceful=true`,
///   `check_and_claim_session` returns `Ok(None)` for both "not in registry"
///   and "transient registry failure" — in either case no write happened, so
///   reverting could clobber another live process's entry.
pub(crate) async fn handle_attach(
    id: String,
    yolo: bool,
    no_auto_resume: bool,
    quiet: bool,
) -> Result<i32> {
    // Reuse exact same resolution as gru path
    let minion = minion_resolver::resolve_minion(&id).await?;

    // Verify minion directory still exists
    if !minion.worktree_path.exists() {
        anyhow::bail!(
            "Minion directory no longer exists: {}\n\
             The worktree may have been removed. Try 'gru status' to see active minions.",
            minion.worktree_path.display()
        );
    }

    let checkout_path = minion.checkout_path();

    // Refuse before claiming (or auto-stopping a running worker) when the
    // backend never reported its own session ID — e.g. an Antigravity run that
    // crashed before `init`. Best-effort: an unreadable registry falls through
    // to the claim, and the post-claim check below still applies.
    let mid = minion.minion_id.clone();
    if let Ok(Some(msg)) =
        with_registry(move |reg| Ok(unestablished_session_message(reg, &mid))).await
    {
        anyhow::bail!(msg);
    }

    // A process that holds the owner lock but has no live PID recorded yet
    // (a launcher, `gru prompt` or `gru review` still starting up) is not
    // something the claim below can stop. Claiming and then losing the lock
    // race would roll the entry back to Stopped under the real owner, so
    // refuse up front instead (issue #977).
    let mid = minion.minion_id.clone();
    let starting_up = with_registry(move |reg| Ok(is_starting_up(reg.get(&mid))))
        .await
        .with_context(|| {
            format!(
            "Could not read Minion {} from the registry to check whether it is still starting up",
            minion.minion_id
        )
        })?;
    if starting_up && crate::minion_lock::lock_state(&minion.minion_id) == LockState::Owner {
        anyhow::bail!(
            "Minion {} is still starting up (it holds its lock but has no running agent yet). \
             Try again in a moment.",
            minion.minion_id
        );
    }

    // Atomically check registry state, get session_id + agent_name, and claim as Interactive.
    // This prevents TOCTOU races where two `gru attach` calls could both see
    // mode=Stopped and proceed simultaneously.
    //
    // If the minion is already running autonomously, auto-stop it first so the
    // user can take over interactively without a separate `gru stop` step.
    let registry_data = match session_claim::check_and_claim_session(
        &minion.minion_id,
        MinionMode::Interactive,
        None, // PID is stamped after spawn() below via a separate registry update
        true, // graceful: allow attach without registry
    )
    .await
    {
        Ok(data) => data,
        Err(e) => {
            if let Some(SessionClaimError::AlreadyRunning { mode, .. }) = e.downcast_ref() {
                if *mode != MinionMode::Autonomous {
                    // Don't auto-stop interactive sessions — only autonomous ones
                    return Err(e);
                }
                // Refuse before stopping anything if this Minion's backend
                // can't attach interactively — otherwise we'd kill the
                // running autonomous work and then fail.
                let mid = minion.minion_id.clone();
                // Fail closed: if we can't confirm attach support, leave the
                // worker running rather than risk stopping it for nothing.
                let agent_name =
                    with_registry(move |reg| Ok(reg.get(&mid).map(|info| info.agent_name.clone())))
                        .await
                        .with_context(|| {
                            format!(
                                "Could not read Minion {} from the registry to check attach \
                                 support; it was left running",
                                minion.minion_id
                            )
                        })?
                        .with_context(|| {
                            format!(
                                "Minion {} disappeared from the registry before attach support \
                                 could be checked; it was left running",
                                minion.minion_id
                            )
                        })?;
                if let Some(msg) = unsupported_attach_message(&agent_name, &minion.minion_id) {
                    anyhow::bail!(msg);
                }

                // Auto-stop the running autonomous minion, then retry the claim
                auto_stop_minion(&minion.minion_id, &minion.worktree_path).await?;

                // Retry the claim now that the process is stopped
                session_claim::check_and_claim_session(
                    &minion.minion_id,
                    MinionMode::Interactive,
                    None,
                    true,
                )
                .await?
            } else {
                return Err(e);
            }
        }
    };

    // Track whether we actually claimed the registry. `Ok(None)` from
    // check_and_claim_session can mean either "minion not in registry" or
    // (because `graceful=true`) "transient registry failure". In both cases
    // no write happened, so we must NOT call revert_to_stopped on a later
    // error — doing so could clobber the entry of a live process that owns
    // the minion, briefly misreporting it as Stopped to observers (lab
    // polling, gru status). See PR #872 Copilot review.
    let claimed_registry = registry_data.is_some();
    let revert_if_claimed = || {
        let mid = minion.minion_id.clone();
        async move {
            if claimed_registry {
                revert_to_stopped(&mid).await;
            }
        }
    };

    // Extract session_id, agent_name, and repo; default to "claude" when not in registry
    let (session_id, session_established, agent_name, agent_profile, repo_str) = match registry_data
    {
        Some(info) => (
            Some(info.session_id),
            info.session_established,
            info.agent_name,
            info.agent_profile,
            Some(info.repo),
        ),
        None => (
            None,
            None,
            agent_registry::DEFAULT_AGENT.to_string(),
            None,
            None,
        ),
    };

    // Resolve the agent backend from the stored backend/profile (recorded
    // identity wins over current config defaults).
    let backend =
        match agent_registry::resolve_recorded_agent(&agent_name, agent_profile.as_deref()) {
            Ok(r) => r.backend,
            Err(e) => {
                revert_if_claimed().await;
                return Err(e).context(format!(
                    "Failed to resolve agent backend '{}' for attach",
                    agent_name
                ));
            }
        };

    // Re-checked on the claimed entry: the pre-claim read above is best-effort.
    if !is_session_established(&*backend, session_established) {
        revert_if_claimed().await;
        // Any worker was stopped by the claim, so it can no longer report an ID.
        anyhow::bail!(unestablished_session_text(
            &*backend,
            &minion.minion_id,
            session_established,
            false
        ));
    }

    // Rename tmux window for the attach session
    let _tmux_guard = TmuxGuard::new(&format!("gru:{}", minion.minion_id));

    println!("🔌 Attaching to Minion {}...", minion.minion_id);
    if yolo {
        println!("⚡ YOLO mode: skipping permission prompts");
    }
    println!("📂 Workspace: {}", checkout_path.display());

    // Resolve the GitHub host from the worktree's git remote so spawned
    // processes can target the correct GHE instance without discovery.
    let owner_hint = repo_str
        .as_deref()
        .and_then(|r| r.split('/').next())
        .unwrap_or("");
    let github_host = super::resume::resolve_host_from_worktree(&checkout_path, owner_hint).await;

    // Build command for interactive mode via the resolved backend
    let mut cmd = match &session_id {
        Some(sid) => {
            let session_uuid = match Uuid::parse_str(sid) {
                Ok(uuid) => uuid,
                Err(e) => {
                    revert_if_claimed().await;
                    return Err(
                        anyhow::anyhow!(e).context("Failed to parse session ID from registry")
                    );
                }
            };
            match backend.build_interactive_resume_command(
                &checkout_path,
                &session_uuid,
                &github_host,
            ) {
                Some(c) => c,
                None => {
                    revert_if_claimed().await;
                    anyhow::bail!(
                        "Agent backend '{}' does not support interactive mode. \
                         Use 'gru resume {}' for autonomous mode instead.",
                        agent_name,
                        minion.minion_id
                    );
                }
            }
        }
        None => {
            // No session_id — legacy fallback only makes sense for Claude.
            // For any other backend we cannot safely guess at the session.
            // This path predates agent profiles and intentionally uses only
            // the base [agent.claude] binary/model, ignoring any profile.
            if agent_name != agent_registry::DEFAULT_AGENT {
                anyhow::bail!(
                    "Cannot attach to Minion with agent '{}': no session ID in registry",
                    agent_name
                );
            }
            let mut c = Command::new(agent_registry::configured_claude_binary());
            c.arg("-r");
            if let Some(model) = agent_registry::configured_claude_model() {
                c.arg("--model").arg(model);
            }
            c.current_dir(&checkout_path)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .env("GH_HOST", crate::github::gh_endpoint(&github_host));
            c
        }
    };
    if let Err(e) = backend.preflight(&cmd) {
        revert_if_claimed().await;
        return Err(e);
    }
    if yolo {
        cmd.args(backend.yolo_args());
    }

    // Acquire the per-minion advisory lock just before spawning. This is the
    // defence-in-depth layer for issue #865: even if the registry claim above
    // silently races (stale PID not detected, mode transition bug, concurrent
    // write), the kernel-level lock makes a second live agent structurally
    // impossible. Held until this function returns (normal exit or panic).
    //
    // Placed after the auto-stop retry path so that, when `check_and_claim_session`
    // dislodged a running autonomous minion, the child process has had time to
    // exit and release its own lock fd.
    let _minion_lock = match MinionLock::try_acquire(&minion.minion_id) {
        Ok(lock) => lock,
        Err(e) => {
            // Unified error path: if we mutated the registry to Interactive
            // during `check_and_claim_session` above, we must roll that claim
            // back — otherwise the registry reports mode=Interactive for a
            // minion no agent will actually run.
            //
            // `revert_if_claimed` is a no-op when `claimed_registry == false`
            // (graceful `Ok(None)` from the initial claim), which covers the
            // case where another live process owns the minion and we never
            // wrote anything to clobber. When we *did* claim, reverting to
            // Stopped is strictly better than leaving a stale Interactive
            // entry — the true lock-holder's `pid_callback` during agent
            // spawn rewrites the authoritative mode/PID, so the brief
            // Stopped window self-heals. See PR #872 Copilot review.
            revert_if_claimed().await;
            return Err(e);
        }
    };

    // Spawn agent process (not exec - we need to update registry after exit)
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            revert_if_claimed().await;
            return Err(e).context(format!(
                "Failed to start agent '{agent_name}' binary '{program}'. Check that it's \
                 installed and in your PATH, or if you've overridden [agent.{agent_name}] \
                 binary in config.toml, that the path is correct and executable."
            ));
        }
    };

    // Update registry with PID and ensure mode=Interactive.
    // Setting mode here is idempotent when check_and_claim_session already claimed,
    // but covers the edge case where the claim fell back to Ok(None) due to a
    // transient registry failure while the registry is now available again.
    let pid_at_spawn = child.id();
    let mid = minion.minion_id.clone();
    let _ = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.mode = MinionMode::Interactive;
            // The answer to its question may be given in there.
            info.input_since_question |= info.has_open_question();
            if let Some(question) = &mut info.pr_question {
                question.other_input = true;
            }
            info.pid = pid_at_spawn;
            info.pid_start_time =
                pid_at_spawn.and_then(crate::minion_registry::get_process_start_time);
            info.last_activity = Utc::now();
        })
    })
    .await;

    // Wait for agent to exit, handling Ctrl-C gracefully.
    // Without this select!, SIGINT would kill gru immediately (default OS behavior),
    // skipping registry cleanup. By catching ctrl_c(), we ensure the "mode=Stopped"
    // update always runs.
    let status = super::child_process::wait_with_ctrlc_handling(&mut child).await?;

    // Update registry: mode=Stopped, pid=None
    let mid = minion.minion_id.clone();
    let _ = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.mode = MinionMode::Stopped;
            info.clear_pid();
            info.last_activity = Utc::now();
        })
    })
    .await;

    // On successful exit, offer to resume autonomous monitoring
    if status.success() && !no_auto_resume && !quiet && prompt_auto_resume().await {
        println!("Resuming autonomous monitoring...");
        // Release our advisory lock before handing off to the resume pipeline;
        // `handle_resume` acquires its own lock on the same minion and would
        // otherwise deadlock against this process's fd (fs2 locks are
        // per-fd — reopening the same path in the same process still blocks).
        drop(_minion_lock);
        return crate::commands::resume::handle_resume(minion.minion_id, None, None, quiet).await;
    }

    Ok(if status.success() { 0 } else { 1 })
}

/// Returns an error message when `minion_id`'s registry entry uses a backend
/// that assigns its own session ID but never reported one, so there is no
/// conversation to attach to. `None` when attach may proceed (including when
/// the minion or its backend is unknown — later steps report those).
fn unestablished_session_message(reg: &MinionRegistry, minion_id: &str) -> Option<String> {
    let info = reg.get(minion_id)?;
    // Session-ID handling is a backend property, so the profile (which only
    // changes binary/model/effort settings) doesn't matter here.
    let backend = agent_registry::resolve_backend(&info.agent_name).ok()?;
    if is_session_established(&*backend, info.session_established) {
        return None;
    }
    let running = info
        .pid
        .is_some_and(|pid| is_process_alive_with_start_time(pid, info.pid_start_time));
    Some(unestablished_session_text(
        &*backend,
        minion_id,
        info.session_established,
        running,
    ))
}

/// Explains why there is no session to attach to. `None` means the entry
/// predates session capture; `Some(false)` means the agent hasn't reported
/// its ID — still starting if `running`, otherwise it exited first.
fn unestablished_session_text(
    backend: &dyn AgentBackend,
    minion_id: &str,
    session_established: Option<bool>,
    running: bool,
) -> String {
    let agent = backend.name();
    let reason = match (session_established, running) {
        (None, _) => format!(
            "it was started before Gru recorded {agent} session IDs, so there is no \
             conversation to attach to. Start a new Minion."
        ),
        (_, true) => format!(
            "its {agent} agent is still starting and hasn't reported its session ID. \
             Retry in a moment."
        ),
        (_, false) => format!(
            "its {agent} agent exited before reporting its session ID, so there is no \
             conversation to attach to. Check 'gru logs {minion_id}' or start a new Minion."
        ),
    };
    format!("Cannot attach to Minion {minion_id}: {reason}")
}

/// Returns an error message when `agent_name`'s backend has no interactive
/// resume entry point (e.g. Codex), or `None` when attach is
/// supported. Unknown agent names also return an error message, since attach
/// would fail on them anyway.
///
/// Probes `build_interactive_resume_command` with a placeholder session, which
/// only builds a command and never spawns it, so support is defined by the
/// same method the real attach path uses.
fn unsupported_attach_message(agent_name: &str, minion_id: &str) -> Option<String> {
    let backend = match agent_registry::resolve_backend(agent_name) {
        Ok(b) => b,
        Err(e) => {
            return Some(format!(
                "Cannot attach to Minion {minion_id}: {e}. It was left running."
            ))
        }
    };
    let supported = backend
        .build_interactive_resume_command(std::path::Path::new("."), &Uuid::nil(), "github.com")
        .is_some();
    if supported {
        return None;
    }
    Some(format!(
        "Agent backend '{agent_name}' does not support interactive mode, so Minion \
         {minion_id} was left running. Follow it with 'gru tail {minion_id}', or stop it \
         with 'gru stop {minion_id}'."
    ))
}

/// Graceful stop timeout before escalating to hard kill.
const AUTO_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Auto-stops a running Minion so `attach` can take over interactively.
///
/// Strategy: send SIGTERM via the registry PID (or fall back to pgrep), then
/// wait up to 10 seconds for the process to exit. If it's still alive after
/// the timeout, hard-kill it.
async fn auto_stop_minion(minion_id: &str, worktree_path: &std::path::Path) -> Result<()> {
    println!("Stopping Minion {}... attaching.", minion_id);

    // Try graceful termination first
    let pid_terminated = super::stop::terminate_via_registry_pid(minion_id, false).await;

    if !pid_terminated {
        // Legacy fallback: scan for processes via pgrep
        super::stop::terminate_agent_in_worktree(worktree_path, false).await?;
    }

    // Wait for the process to actually exit (up to 10s), then hard-kill
    let mid = minion_id.to_string();
    let deadline = tokio::time::Instant::now() + AUTO_STOP_TIMEOUT;
    loop {
        // Check if process is still alive via registry PID
        let mid_clone = mid.clone();
        let still_alive = match with_registry(move |reg| {
            Ok(reg.get(&mid_clone).map(|info| {
                info.pid
                    .map(|pid| is_process_alive_with_start_time(pid, info.pid_start_time))
                    .unwrap_or(false)
            }))
        })
        .await
        {
            Ok(Some(alive)) => alive,
            _ => false,
        };

        if !still_alive {
            break;
        }

        if tokio::time::Instant::now() >= deadline {
            // Hard-kill after timeout
            println!("Force-killing Minion {} after 10s timeout.", minion_id);
            let killed = super::stop::terminate_via_registry_pid(minion_id, true).await;
            if !killed {
                log::warn!(
                    "Failed to hard-kill Minion {}; proceeding with attach anyway",
                    minion_id
                );
            }
            // Brief pause for the kill to take effect
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            break;
        }

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // Don't update the registry here — check_and_claim_session's retry will
    // atomically detect the dead PID and reset to Stopped before claiming as
    // Interactive, avoiding a race window between two separate registry writes.

    Ok(())
}

/// Prompts the user whether to auto-resume autonomous monitoring.
///
/// Returns `true` if the user confirmed (Enter, "y", or "yes"), `false` otherwise
/// (including "n", Ctrl+C, Ctrl+D, or any read error).
async fn prompt_auto_resume() -> bool {
    use std::io::Write;
    use tokio::io::AsyncBufReadExt;

    print!("Auto-resume autonomous monitoring? [Y/n] ");
    if std::io::stdout().flush().is_err() {
        return false;
    }

    let mut input = String::new();
    let stdin = tokio::io::stdin();
    let mut reader = tokio::io::BufReader::new(stdin);

    // Race stdin against Ctrl+C so the user isn't stuck at the prompt
    // if SIGINT is caught by Tokio instead of killing the process.
    tokio::select! {
        result = reader.read_line(&mut input) => {
            match result {
                Ok(0) | Err(_) => false, // EOF (Ctrl+D) or error
                Ok(_) => crate::prompt_utils::is_affirmative(&input),
            }
        }
        _ = tokio::signal::ctrl_c() => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minion_registry::MinionInfo;

    #[tokio::test]
    async fn test_handle_attach_with_invalid_id() {
        // Test that handle_attach returns an error for an invalid ID
        // This verifies the minion_resolver integration works correctly
        let result = handle_attach("nonexistent-minion-xyz".to_string(), false, false, false).await;
        assert!(result.is_err());

        // Verify the error message suggests using gru status
        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
        assert!(err_msg.contains("gru status"));
    }

    #[tokio::test]
    async fn test_handle_attach_yolo_with_invalid_id() {
        // Test that handle_attach with yolo=true still validates the ID
        let result = handle_attach("nonexistent-minion-xyz".to_string(), true, false, false).await;
        assert!(result.is_err());

        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
    }

    #[tokio::test]
    async fn test_handle_attach_no_auto_resume_with_invalid_id() {
        // Test that handle_attach with no_auto_resume=true still validates the ID
        let result = handle_attach("nonexistent-minion-xyz".to_string(), false, true, false).await;
        assert!(result.is_err());

        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
    }

    #[test]
    fn test_unsupported_attach_message_for_backend_without_interactive_resume() {
        let msg = unsupported_attach_message("codex", "M001").expect("codex should be rejected");
        assert!(msg.contains("codex"), "{msg}");
        assert!(msg.contains("left running"), "{msg}");
    }

    #[test]
    fn test_unsupported_attach_message_allows_interactive_backends() {
        assert!(unsupported_attach_message("claude", "M001").is_none());
        assert!(unsupported_attach_message("pi", "M001").is_none());
        assert!(unsupported_attach_message("antigravity", "M001").is_none());
    }

    #[test]
    fn test_unsupported_attach_message_rejects_unknown_agent() {
        let msg = unsupported_attach_message("unknown-agent", "M001")
            .expect("unknown agents should be rejected before auto-stop");
        assert!(msg.contains("unknown-agent"), "{msg}");
        assert!(msg.contains("left running"), "{msg}");
    }

    fn registry_entry(agent_name: &str, session_established: Option<bool>) -> MinionInfo {
        MinionInfo {
            agent_name: agent_name.to_string(),
            session_established,
            ..crate::minion_registry::test_support::minion_info()
        }
    }

    /// An Antigravity Minion that crashed before `init` (or predates session
    /// capture) is refused by the pre-claim check. It takes `&MinionRegistry`,
    /// so it cannot claim the Minion as Interactive; `handle_attach` runs it
    /// before `check_and_claim_session`.
    #[test]
    fn test_unestablished_backend_assigned_session_refused_without_claim() {
        for established in [Some(false), None] {
            let dir = tempfile::tempdir().unwrap();
            let mut reg = MinionRegistry::load(Some(dir.path())).unwrap();
            reg.register(
                "M001".to_string(),
                registry_entry("antigravity", established),
            )
            .unwrap();

            let msg = unestablished_session_message(&reg, "M001")
                .unwrap_or_else(|| panic!("{established:?} should be refused"));
            assert!(msg.contains("M001"), "{msg}");
            assert!(msg.contains("antigravity"), "{msg}");
        }
    }

    #[test]
    fn test_unestablished_session_text_matches_cause() {
        let b = agent_registry::resolve_backend("antigravity").unwrap();
        let legacy = unestablished_session_text(&*b, "M001", None, true);
        assert!(legacy.contains("started before"), "{legacy}");
        let starting = unestablished_session_text(&*b, "M001", Some(false), true);
        assert!(starting.contains("Retry in a moment"), "{starting}");
        let exited = unestablished_session_text(&*b, "M001", Some(false), false);
        assert!(exited.contains("exited before"), "{exited}");
        assert!(exited.contains("gru logs M001"), "{exited}");
        assert!(!exited.contains("Retry"), "{exited}");
    }

    #[test]
    fn test_established_or_preassigned_sessions_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = MinionRegistry::load(Some(dir.path())).unwrap();
        reg.register(
            "M001".to_string(),
            registry_entry("antigravity", Some(true)),
        )
        .unwrap();
        reg.register("M002".to_string(), registry_entry("claude", None))
            .unwrap();
        reg.register("M003".to_string(), registry_entry("unknown-agent", None))
            .unwrap();
        for id in ["M001", "M002", "M003", "M404"] {
            assert_eq!(unestablished_session_message(&reg, id), None, "{id}");
        }
    }

    #[tokio::test]
    async fn test_auto_stop_minion_no_process() {
        // When no process is running, auto_stop_minion should succeed
        // (the registry won't have this minion, so it gracefully exits)
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
        let minion_id = format!("TEST_{}", Uuid::new_v4().simple());
        let result = auto_stop_minion(&minion_id, temp_dir.path()).await;
        assert!(result.is_ok());
    }

    #[test]
    fn starting_up_guard_decisions() {
        assert!(is_starting_up(None), "unregistered counts as starting");
        let mut info = registry_entry("claude", None);
        info.pid = None;
        assert!(is_starting_up(Some(&info)), "no PID counts as starting");
        #[cfg(unix)]
        {
            info.pid = Some(std::process::id());
            info.pid_start_time =
                crate::minion_registry::get_process_start_time(std::process::id());
            assert!(!is_starting_up(Some(&info)), "live PID is not starting");
            // A PID that is certainly not alive.
            info.pid = Some(u32::MAX - 1);
            info.pid_start_time = None;
            assert!(is_starting_up(Some(&info)), "dead PID counts as starting");
        }
    }
}
