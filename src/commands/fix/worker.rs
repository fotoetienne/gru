use super::agent::{build_fresh_start_prompt, resume_agent_session, run_agent_session};
use super::helpers::{
    label_eagerly_on_failure, try_mark_issue_blocked, try_mark_issue_failed,
    try_preserve_branch_work, update_orchestration_phase,
};
use super::monitor::{monitor_ci_after_fix, monitor_pr_lifecycle};
use super::pr::handle_pr_creation;
use super::types::{AgentResult, IssueContext, WorktreeContext};
use crate::agent::AgentBackend;
use crate::agent_runner::EXIT_CODE_SIGNAL_TERMINATED;
use crate::minion_registry::{is_session_established, OrchestrationPhase};
use crate::pr_monitor;
use anyhow::Result;
use tokio::time::Duration;

/// Inputs `run_agent_phase` uses to pick the prompt for the agent run.
pub(crate) struct AgentPhasePrompts<'a> {
    /// Command that created the minion (`"do"`, `"prompt"`, ...). Decides how a
    /// fresh-start prompt is rebuilt — see `build_fresh_start_prompt`.
    pub(crate) command: &'a str,
    /// Overrides the default continuation prompt when resuming; appended to
    /// the original prompt when the run has to start fresh instead.
    pub(crate) resume_prompt: Option<&'a str>,
    /// The registry's stored prompt, used as a fallback when a `prompt`
    /// minion's `prompt.txt` is missing.
    pub(crate) stored_prompt: Option<&'a str>,
}

/// Normalizes the phase a minion resumes from when its agent session was
/// never established.
///
/// A crash or failure before the backend reported its session ID leaves the
/// minion at `RunningAgent` (hard kill) or `Failed` (handled failure) with
/// only Gru's placeholder ID on disk. Both phases would otherwise skip or
/// resume the agent with that placeholder, so they are rewound to `Setup` to
/// force a fresh start. Callers must use the result for every phase check
/// (agent, PR creation, and failed short-circuits) so a recovered run
/// continues into PR creation.
///
/// `Failed` is also written by post-agent phases (PR creation errors, CI
/// escalation), and the registry doesn't record which phase failed. A
/// session can be unestablished yet past the agent phase (the CLI exited 0
/// without reporting an ID, or the entry predates session tracking), so a
/// `Failed` minion that already has a PR (`has_pr`) is left alone rather
/// than rerunning the whole task on a branch with an open PR. A `Failed`
/// minion that failed during PR creation before any PR existed is still
/// rewound; that rerun is accepted, since the fresh agent starts from the
/// existing branch and its commits.
pub(crate) fn effective_start_phase(
    backend: &dyn AgentBackend,
    start_phase: &OrchestrationPhase,
    session_established: Option<bool>,
    has_pr: bool,
) -> OrchestrationPhase {
    if is_session_established(backend, session_established) {
        return start_phase.clone();
    }
    match start_phase {
        OrchestrationPhase::RunningAgent => OrchestrationPhase::Setup,
        OrchestrationPhase::Failed if !has_pr => OrchestrationPhase::Setup,
        _ => start_phase.clone(),
    }
}

/// Whether the agent phase should resume the stored session rather than
/// start a fresh one: only if the agent already ran past `Setup` and the
/// stored session ID is a real, established conversation.
pub(crate) fn should_resume_session(
    backend: &dyn AgentBackend,
    start_phase: &OrchestrationPhase,
    session_established: Option<bool>,
) -> bool {
    *start_phase > OrchestrationPhase::Setup && is_session_established(backend, session_established)
}

/// Runs the agent session phase (Phase 3).
///
/// Returns `Ok(Some(AgentResult))` when the agent ran (the result may indicate
/// a non-zero exit — callers must check `result.status.success()`).
/// Returns `Ok(None)` if the phase was already completed (resume skip).
/// Returns `Err` on stuck/timeout or other failures that should stop the pipeline.
///
/// `start_phase` should already be normalized via [`effective_start_phase`].
/// When the session is resumed, `prompts.resume_prompt` overrides the default
/// continuation prompt; on a fresh start the prompt is rebuilt from
/// `prompts` (see `build_fresh_start_prompt`).
///
/// If the backend reports its own session ID during the run, `wt_ctx` is
/// updated to use it (the registry write happens in the stream runner).
pub(crate) async fn run_agent_phase(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &mut WorktreeContext,
    start_phase: &OrchestrationPhase,
    quiet: bool,
    timeout_opt: Option<&str>,
    prompts: AgentPhasePrompts<'_>,
) -> Result<Option<AgentResult>> {
    if *start_phase > OrchestrationPhase::RunningAgent {
        println!("⏭️  Skipping agent session (already completed)");
        return Ok(None);
    }

    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::RunningAgent).await;
    set_quota_paused_until(&wt_ctx.minion_id, None).await;

    // Resume only if the agent has already run and its session is real.
    // Interrupted during Setup, or never established: start fresh.
    let use_resume = should_resume_session(backend, start_phase, wt_ctx.session_established);
    let result = if use_resume {
        resume_agent_session(
            backend,
            issue_ctx,
            wt_ctx,
            quiet,
            timeout_opt,
            prompts.resume_prompt,
        )
        .await
    } else {
        let prompt = build_fresh_start_prompt(
            prompts.command,
            issue_ctx,
            wt_ctx,
            prompts.stored_prompt,
            prompts.resume_prompt,
        );
        run_agent_session(backend, issue_ctx, wt_ctx, &prompt, quiet, timeout_opt).await
    };

    if let Ok(AgentResult {
        captured_session_id: Some(ref sid),
        ..
    }) = result
    {
        wt_ctx.adopt_captured_session_id(sid);
    }

    // Preserve any committed work BEFORE any failure-path bookkeeping — a
    // concurrent `gru resume` could otherwise spawn a new agent session on the
    // same branch and force-push over the commits we're trying to rescue. All
    // three failure arms below (non-zero exit, stuck/timeout, other error) hit
    // the same user-visible #847 symptom when the branch has committed work,
    // so preservation runs for all three.
    let agent_failed = match &result {
        Ok(r) => !r.status.success(),
        Err(_) => true,
    };
    if agent_failed {
        try_preserve_branch_work(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            issue_ctx.issue_num,
            &wt_ctx.checkout_path,
            &wt_ctx.branch_name,
            &wt_ctx.minion_id,
        )
        .await;
    }

    match result {
        Ok(result) if !result.status.success() && result.quota.is_some() => {
            // Quota exhausted: not a task failure. Leave the phase at
            // RunningAgent so `gru do`/`gru resume`/Lab pick the same
            // worktree and session back up once the quota resets.
            if let Some(quota) = &result.quota {
                handle_quota_pause(backend, wt_ctx, quota).await;
            }
            Ok(Some(result))
        }
        Ok(result) => {
            if !result.status.success() {
                update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
                if label_eagerly_on_failure() {
                    if let Some(issue_num) = issue_ctx.issue_num {
                        try_mark_issue_failed(
                            &issue_ctx.host,
                            &issue_ctx.owner,
                            &issue_ctx.repo,
                            issue_num,
                        )
                        .await;
                    }
                } else if let Some(issue_num) = issue_ctx.issue_num {
                    log::debug!(
                        "GRU_RETRY_PARENT=lab: deferring gru:failed for issue #{} — \
                         lab's retry queue will decide",
                        issue_num
                    );
                }
            }
            Ok(Some(result))
        }
        Err(e) if crate::agent_runner::is_stuck_or_timeout_error(&e) => {
            // Stuck/timeout always applies gru:blocked immediately, regardless of
            // GRU_RETRY_PARENT. Unlike transient exit failures (which lab can retry),
            // a stuck minion needs human intervention — deferring the label would leave
            // the issue in gru:in-progress with no live process.
            update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
            log::error!("🚨 {:#}", e);
            if let Some(issue_num) = issue_ctx.issue_num {
                let description = e
                    .downcast_ref::<crate::agent_runner::AgentRunnerError>()
                    .map(|err| err.to_string())
                    .unwrap_or_else(|| "stopped responding".to_string());
                try_mark_issue_blocked(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                    issue_num,
                    &format!(
                        "Minion `{}` stopped: {}. Human intervention required.",
                        wt_ctx.minion_id, description
                    ),
                )
                .await;
            }
            Err(e)
        }
        Err(e) => {
            update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
            Err(e)
        }
    }
}

/// Records `until` (or clears it with `None`) as the Minion's quota pause.
pub(crate) async fn set_quota_paused_until(
    minion_id: &str,
    until: Option<chrono::DateTime<chrono::Utc>>,
) {
    let mid = minion_id.to_string();
    let result = crate::minion_registry::with_registry(move |registry| {
        // Skip the write (and the registry save) when nothing changes.
        if registry
            .get(&mid)
            .is_some_and(|info| info.quota_paused_until == until)
        {
            return Ok(());
        }
        registry.update(&mid, |info| info.quota_paused_until = until)
    })
    .await;
    if let Err(e) = result {
        log::warn!(
            "⚠️  Failed to update quota pause for {}: {:#}",
            minion_id,
            e
        );
    }
}

/// Records a quota stop on the Minion: sets the pause and gives back the
/// resume attempt this run used (see `MinionInfo::record_quota_exit`).
pub(crate) async fn record_quota_exit(minion_id: &str, until: chrono::DateTime<chrono::Utc>) {
    let mid = minion_id.to_string();
    if let Err(e) = crate::minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| info.record_quota_exit(until))
    })
    .await
    {
        log::warn!(
            "⚠️  Failed to record quota pause for {}: {:#}",
            minion_id,
            e
        );
    }
}

/// Handles an agent run that stopped on an exhausted usage quota: records
/// the pause on the Minion and tells the user when it resets. (The run's
/// final progress comment already tells the issue.) Labels are left alone:
/// standalone `gru do` keeps the issue claimed for the resume, and Lab
/// restores the ready label itself when it requeues the issue.
async fn handle_quota_pause(
    backend: &dyn AgentBackend,
    wt_ctx: &WorktreeContext,
    quota: &crate::agent_quota::QuotaExhausted,
) {
    let until = quota.pause_until(chrono::Utc::now());
    record_quota_exit(&wt_ctx.minion_id, until).await;
    let when = crate::agent_quota::format_until(until);
    println!(
        "⏸️  Agent '{}' quota exhausted; Minion {} paused until {}",
        backend.config_key(),
        wt_ctx.minion_id,
        when
    );
    println!(
        "   Resume afterwards with `gru resume {}` (a running `gru lab` does this automatically).",
        wt_ctx.minion_id
    );
}

/// Runs the PR creation phase (Phase 4).
///
/// Creates the PR (or looks it up if already created) and optionally applies
/// the `gru:auto-merge` label when either the CLI flag is set or the source
/// issue carries the label. Returns the PR number if one was created.
pub(crate) async fn create_pr_phase(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    start_phase: &OrchestrationPhase,
    auto_merge: bool,
) -> Result<Option<String>> {
    let pr_number = if *start_phase <= OrchestrationPhase::CreatingPr {
        update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::CreatingPr).await;
        match handle_pr_creation(issue_ctx, wt_ctx).await {
            Ok(Some(pr)) => Some(pr),
            Ok(None) => {
                // PR creation was attempted but no PR was created (e.g., branch not
                // pushed, creation failed with no recovery). Keep the phase at
                // CreatingPr so that `gru resume` can retry.
                log::warn!(
                    "⚠️  PR creation did not produce a PR — phase stays at CreatingPr for retry"
                );
                return Err(anyhow::anyhow!(
                    "PR creation failed: no PR was created for branch '{}'. \
                     Use `gru resume` to retry.",
                    wt_ctx.branch_name
                ));
            }
            Err(e) => {
                update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
                return Err(e);
            }
        }
    } else {
        println!("⏭️  Skipping PR creation (already completed)");
        let minion_id_owned = wt_ctx.minion_id.clone();
        let existing_pr = match crate::minion_registry::with_registry(move |registry| {
            Ok(registry
                .get(&minion_id_owned)
                .and_then(|info| info.pr.clone()))
        })
        .await
        {
            Ok(pr) => pr,
            Err(e) => {
                update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
                return Err(e);
            }
        };

        if existing_pr.is_some() {
            existing_pr
        } else {
            log::info!("ℹ️  PR not found in registry, retrying PR creation");
            match handle_pr_creation(issue_ctx, wt_ctx).await {
                Ok(Some(pr)) => Some(pr),
                Ok(None) => {
                    log::warn!("⚠️  PR retry did not produce a PR — reverting phase to CreatingPr");
                    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::CreatingPr)
                        .await;
                    return Err(anyhow::anyhow!(
                        "PR creation failed: no PR was created for branch '{}'. \
                         Use `gru resume` to retry.",
                        wt_ctx.branch_name
                    ));
                }
                Err(e) => {
                    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
                    return Err(e);
                }
            }
        }
    };

    // Add gru:auto-merge label if --auto-merge flag was set or issue has the label
    let issue_has_auto_merge = issue_ctx
        .details
        .as_ref()
        .map(|d| crate::labels::has_label(&d.labels, crate::labels::AUTO_MERGE))
        .unwrap_or(false);
    if auto_merge || issue_has_auto_merge {
        if !auto_merge && issue_has_auto_merge {
            println!(
                "🏷️  Issue #{} has gru:auto-merge label — propagating to PR",
                issue_ctx
                    .issue_num
                    .map_or("?".to_string(), |n| n.to_string())
            );
        }
        if let Some(ref pr_num) = pr_number {
            if let Err(e) = pr_monitor::ensure_auto_merge_label(
                &issue_ctx.host,
                &issue_ctx.owner,
                &issue_ctx.repo,
            )
            .await
            {
                log::warn!("⚠️  Failed to ensure gru:auto-merge label: {:#}", e);
            }
            match pr_monitor::add_auto_merge_label(
                &issue_ctx.host,
                &issue_ctx.owner,
                &issue_ctx.repo,
                pr_num,
            )
            .await
            {
                Ok(()) => println!("🏷️  Added gru:auto-merge label to PR #{}", pr_num),
                Err(e) => log::warn!("⚠️  Failed to add gru:auto-merge label: {:#}", e),
            }
        }
    }

    Ok(pr_number)
}

/// Runs the PR monitoring phase (Phase 5).
///
/// Monitors the PR lifecycle (reviews, CI, merge state) or falls back to
/// standalone CI monitoring when no PR exists. Returns `Ok(())` on normal
/// completion and `Err` only for failures (for example, CI-failure fallback
/// when no PR exists).
pub(crate) async fn monitor_pr_phase(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    pr_number: &Option<String>,
    timeout_opt: Option<&str>,
    review_timeout: Option<Duration>,
    monitor_timeout: Duration,
) -> Result<()> {
    if let Some(ref pr_num) = pr_number {
        update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::MonitoringPr).await;
        // A pause recorded when an earlier monitor exited is handled now.
        set_quota_paused_until(&wt_ctx.minion_id, None).await;
        let result = monitor_pr_lifecycle(
            backend,
            issue_ctx,
            wt_ctx,
            pr_num,
            timeout_opt,
            review_timeout,
            monitor_timeout,
        )
        .await;
        if matches!(result, Some(pr_monitor::MonitorResult::PushRefused)) {
            // Blocked on a human (the PR has the details). Failed keeps lab
            // from waking it and re-posting; `gru resume` retries the push.
            update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
            // Keep the lab's auto-merge sweep (which handles `gru:auto-merge`
            // PRs with no live Minion) from merging the PR without the fix.
            let label_result = async {
                crate::merge_judge::ensure_needs_human_review_label(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                )
                .await?;
                crate::merge_judge::add_needs_human_review_label(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                    pr_num,
                )
                .await
            }
            .await;
            if let Err(e) = label_result {
                log::warn!(
                    "⚠️  Failed to add {} to PR #{}: {:#}",
                    crate::labels::NEEDS_HUMAN_REVIEW,
                    pr_num,
                    e
                );
            }
            if let Some(issue_num) = issue_ctx.issue_num {
                try_mark_issue_blocked(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                    issue_num,
                    &format!(
                        "Minion `{}` could not push its changes to PR #{}. See the PR for \
                         details; run `gru resume {}` once the branch is sorted out.",
                        wt_ctx.minion_id, pr_num, wt_ctx.minion_id
                    ),
                )
                .await;
            }
            return Err(anyhow::anyhow!(
                "Could not push local commits to PR #{}",
                pr_num
            ));
        }
    } else {
        log::warn!(
            "⚠️  No PR number available — skipping PR lifecycle monitoring. \
             Branch may not have been pushed, or PR lookup failed."
        );

        // CI monitoring fallback — only when no PR exists, since
        // monitor_pr_lifecycle handles CI internally when a PR is present.
        let ci_passed = monitor_ci_after_fix(
            backend,
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            &wt_ctx.branch_name,
            &wt_ctx.checkout_path,
            &wt_ctx.minion_dir,
            &wt_ctx.minion_id,
        )
        .await;
        match ci_passed {
            Ok(true) => log::info!("✅ CI checks passed"),
            Ok(false) => {
                log::warn!("⚠️  CI checks failed or were escalated");
                update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Failed).await;
                if let Some(issue_num) = issue_ctx.issue_num {
                    try_mark_issue_blocked(
                        &issue_ctx.host,
                        &issue_ctx.owner,
                        &issue_ctx.repo,
                        issue_num,
                        "CI checks failed and could not be auto-fixed. Human intervention required.",
                    )
                    .await;
                }
                return Err(anyhow::anyhow!("CI checks failed"));
            }
            Err(e) => log::warn!("⚠️  CI monitoring error (non-fatal): {:#}", e),
        }
    }

    Ok(())
}

/// Computes the agent exit code from an optional `AgentResult`.
pub(crate) fn agent_exit_code(agent_result: &Option<AgentResult>) -> i32 {
    agent_result
        .as_ref()
        .map(|r| r.status.code().unwrap_or(EXIT_CODE_SIGNAL_TERMINATED))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        // On Unix, the raw wait status encodes the exit code in the high byte.
        ExitStatusExt::from_raw((code & 0xff) << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(code as u32)
    }

    #[test]
    fn test_agent_exit_code_none_returns_zero() {
        assert_eq!(agent_exit_code(&None), 0);
    }

    #[test]
    fn test_agent_exit_code_success() {
        let result = AgentResult {
            status: exit_status(0),
            captured_session_id: None,
            quota: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 0);
    }

    #[test]
    fn test_agent_exit_code_failure() {
        let result = AgentResult {
            status: exit_status(1),
            captured_session_id: None,
            quota: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 1);
    }

    #[test]
    fn test_agent_exit_code_custom_code() {
        let result = AgentResult {
            status: exit_status(42),
            captured_session_id: None,
            quota: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 42);
    }

    // --- Pre-init crash recovery ---

    use crate::agent::test_support::ScriptBackend;

    fn assigning() -> ScriptBackend {
        ScriptBackend::new("", true)
    }

    fn preassigned() -> ScriptBackend {
        ScriptBackend::new("", false)
    }

    #[test]
    fn test_effective_phase_rewinds_unestablished_running_agent() {
        // Hard-killed before the backend reported its session ID.
        let phase = effective_start_phase(
            &assigning(),
            &OrchestrationPhase::RunningAgent,
            Some(false),
            false,
        );
        assert_eq!(phase, OrchestrationPhase::Setup);
        assert!(!should_resume_session(&assigning(), &phase, Some(false)));
    }

    #[test]
    fn test_effective_phase_rewinds_unestablished_failed_and_continues_to_pr() {
        // Handled pre-init failure (non-zero exit / timeout) marks Failed.
        // Without normalization, Failed > RunningAgent would skip the agent
        // phase and Failed > CreatingPr would skip PR creation.
        let phase = effective_start_phase(
            &assigning(),
            &OrchestrationPhase::Failed,
            Some(false),
            false,
        );
        assert_eq!(phase, OrchestrationPhase::Setup);
        assert!(
            phase <= OrchestrationPhase::RunningAgent,
            "agent phase must run"
        );
        assert!(
            phase <= OrchestrationPhase::CreatingPr,
            "PR creation must run"
        );
        assert!(!should_resume_session(&assigning(), &phase, Some(false)));
    }

    #[test]
    fn test_effective_phase_keeps_failed_with_pr() {
        // `Failed` after PR creation/CI escalation: the agent phase already
        // finished, so don't rerun the task from scratch on a branch with an
        // open PR, even if the session ID was never captured.
        for established in [None, Some(false)] {
            let phase =
                effective_start_phase(&assigning(), &OrchestrationPhase::Failed, established, true);
            assert_eq!(phase, OrchestrationPhase::Failed);
        }
        // A hard kill mid-agent is still rewound regardless of a PR.
        assert_eq!(
            effective_start_phase(
                &assigning(),
                &OrchestrationPhase::RunningAgent,
                Some(false),
                true
            ),
            OrchestrationPhase::Setup
        );
    }

    #[test]
    fn test_effective_phase_treats_legacy_none_as_unestablished_for_assigning_backend() {
        let phase =
            effective_start_phase(&assigning(), &OrchestrationPhase::RunningAgent, None, false);
        assert_eq!(phase, OrchestrationPhase::Setup);
    }

    #[test]
    fn test_effective_phase_keeps_established_sessions() {
        for backend in [assigning(), preassigned()] {
            for phase in [OrchestrationPhase::RunningAgent, OrchestrationPhase::Failed] {
                assert_eq!(
                    effective_start_phase(&backend, &phase, Some(true), false),
                    phase,
                    "established {:?} must not be rewound",
                    phase
                );
            }
        }
        assert!(should_resume_session(
            &assigning(),
            &OrchestrationPhase::RunningAgent,
            Some(true)
        ));
    }

    #[test]
    fn test_effective_phase_keeps_legacy_preassigned_entries() {
        // Claude/Codex/Pi entries written before session tracking existed.
        let phase = effective_start_phase(
            &preassigned(),
            &OrchestrationPhase::RunningAgent,
            None,
            false,
        );
        assert_eq!(phase, OrchestrationPhase::RunningAgent);
        assert!(should_resume_session(&preassigned(), &phase, None));
    }

    #[test]
    fn test_effective_phase_leaves_later_phases_alone() {
        // Unestablished MonitoringPr entries are guarded in
        // `invoke_agent_for_reviews` instead of rerunning the task.
        for phase in [
            OrchestrationPhase::Setup,
            OrchestrationPhase::CreatingPr,
            OrchestrationPhase::MonitoringPr,
            OrchestrationPhase::Completed,
        ] {
            assert_eq!(
                effective_start_phase(&assigning(), &phase, Some(false), false),
                phase
            );
        }
    }

    #[test]
    fn test_should_resume_session_false_at_setup() {
        assert!(!should_resume_session(
            &preassigned(),
            &OrchestrationPhase::Setup,
            None
        ));
    }
}
