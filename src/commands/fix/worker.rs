use super::agent::{
    build_fresh_start_prompt, continuation_prompt, resume_agent_session, run_agent_session,
    AgentNotStarted,
};
use super::helpers::{
    label_eagerly_on_failure, try_mark_issue_blocked, try_mark_issue_failed,
    try_preserve_branch_work, update_orchestration_phase,
};
use super::monitor::{monitor_ci_after_fix, monitor_pr_lifecycle};
use super::pr::{
    ensure_changes_committed, format_changes, handle_pr_creation, has_unpushed_branch,
    is_already_blocked, is_branch_pushed, needs_agent, report_held_back_branch,
};
use super::question;
use super::types::{AgentResult, IssueContext, WorktreeContext};
use crate::agent::AgentBackend;
use crate::agent_runner::EXIT_CODE_SIGNAL_TERMINATED;
use crate::minion_registry::{
    is_pr_monitoring_command, is_session_established, MinionInfo, OrchestrationPhase,
};
use crate::pr_monitor;
use anyhow::Result;
use tokio::time::{Duration, Instant};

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
    /// The minion never pushed its commits (see [`stopped_before_push`]): run
    /// the agent although its phase is over, and tell it what is missing.
    pub(crate) unpushed: bool,
}

/// Works out the phase a minion resumes from.
///
/// `Failed` is only an outcome, so it is replaced by the phase the minion was
/// in when it failed (`failed_phase`). Entries that failed before that was
/// recorded rerun the agent if they have no PR (`has_pr`): nothing shows that
/// the agent finished. With a PR they stay `Failed`, which skips ahead to
/// monitoring rather than redoing the task on a branch with an open PR.
///
/// A minion that stopped in the agent phase before the backend reported its
/// session ID has only Gru's placeholder ID on disk, so it is rewound to
/// `Setup` to force a fresh start.
///
/// A minion waiting for an answer goes back to the agent phase.
///
/// Callers must use the result for every phase check (agent, PR creation, and
/// failed short-circuits) so a recovered run continues into PR creation.
pub(crate) fn effective_start_phase(
    backend: &dyn AgentBackend,
    start_phase: &OrchestrationPhase,
    failed_phase: Option<&OrchestrationPhase>,
    session_established: Option<bool>,
    has_pr: bool,
) -> OrchestrationPhase {
    let phase = match (start_phase, failed_phase) {
        (OrchestrationPhase::Failed, Some(failed_in)) => failed_in.clone(),
        (OrchestrationPhase::Failed, None) if !has_pr => OrchestrationPhase::RunningAgent,
        _ => start_phase.clone(),
    };
    // A Minion that asked a question continues in the agent phase.
    let phase = match phase {
        OrchestrationPhase::Waiting => OrchestrationPhase::RunningAgent,
        phase => phase,
    };
    if phase == OrchestrationPhase::RunningAgent
        && !is_session_established(backend, session_established)
    {
        return OrchestrationPhase::Setup;
    }
    phase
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

/// Whether a minion whose agent phase is over must go back to its agent
/// session: PR creation has nothing to work with, because the agent finished
/// with commits on a branch that isn't on GitHub (any more: someone may have
/// pushed it since).
///
/// `start_phase` should already be normalized via [`effective_start_phase`].
pub(crate) async fn stopped_before_push(
    backend: &dyn AgentBackend,
    start_phase: &OrchestrationPhase,
    info: &MinionInfo,
    host: &str,
) -> bool {
    let Some((owner, repo)) = info.repo.split_once('/') else {
        return false;
    };
    *start_phase == OrchestrationPhase::CreatingPr
        && is_pr_monitoring_command(&info.command)
        // With a PR, a missing branch was deleted rather than never pushed.
        && info.pr.is_none()
        && is_session_established(backend, info.session_established)
        && has_unpushed_branch(host, owner, repo, &info.checkout_path(), &info.branch).await
}

/// Runs the agent session phase (Phase 3).
///
/// Returns `Ok(Some(AgentResult))` when the agent ran (the result may indicate
/// a non-zero exit — callers must check `result.status.success()`).
/// Returns `Ok(None)` if the phase was already completed (resume skip). A
/// minion that never pushed its commits isn't skipped (`prompts.unpushed`).
/// Returns `Err` on stuck/timeout or other failures that should stop the pipeline.
///
/// `start_phase` should already be normalized via [`effective_start_phase`].
/// When the session is resumed, `prompts.resume_prompt` overrides the default
/// continuation prompt; on a fresh start the prompt is rebuilt from
/// `prompts` (see `build_fresh_start_prompt`).
///
/// If the backend reports its own session ID during the run, `wt_ctx` is
/// updated to use it (the registry write happens in the stream runner).
///
/// If the agent ends its turn with a question, Gru posts it on the issue and
/// the result has `question` set: the Minion is now waiting, and callers must
/// stop there. If the Minion may not ask (any more), the agent is told once to
/// go on without an answer.
///
/// A Minion with an open question gets the replies in its prompt, or is told to
/// go ahead with its default, which Gru then says on the issue. If that run
/// fails, the Minion goes back to waiting instead of being marked failed.
///
/// One-shot commands (`review`, `prompt`) don't own the issue or the branch, so
/// for them the issue is never commented on or relabeled and the branch is
/// never pushed.
pub(crate) async fn run_agent_phase(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &mut WorktreeContext,
    start_phase: &OrchestrationPhase,
    quiet: bool,
    timeout_opt: Option<&str>,
    prompts: AgentPhasePrompts<'_>,
) -> Result<Option<AgentResult>> {
    if *start_phase > OrchestrationPhase::RunningAgent && !prompts.unpushed {
        println!("⏭️  Skipping agent session (already completed)");
        return Ok(None);
    }

    let implements = is_pr_monitoring_command(prompts.command);
    let info = question::load_info(&wt_ctx.minion_id).await;
    if let Err(e) = &info {
        log::warn!("⚠️  Failed to read the Minion's questions: {e:#}");
    }
    // Also true if an earlier resume was interrupted before the agent could
    // read the answer.
    let answer_pending = implements && info.as_ref().is_ok_and(|i| i.answer_pending);
    let questions_left = match &info {
        Ok(info) if implements => info.questions_left(),
        _ => 0,
    };

    // Resume only if the agent has already run and its session is real.
    // Interrupted during Setup, or never established: start fresh.
    let use_resume = should_resume_session(backend, start_phase, wt_ctx.session_established);
    let has_user_prompt = answer_pending && prompts.resume_prompt.is_some();
    // A session continued with the user's own prompt isn't told to look for the
    // answer.
    let told_of_answer = answer_pending && !(use_resume && has_user_prompt);

    // Before anything changes: the agent must not go ahead with its default
    // unless the issue says so. Stopping here leaves the Minion as it was.
    let mut replies = None;
    if let (true, Ok(info), Some(issue_num)) = (answer_pending, &info, issue_ctx.issue_num) {
        match question::Replies::fetch_for_run(issue_ctx, issue_num, &wt_ctx.minion_id, info).await
        {
            Ok(question::QuestionThread::Found(mut found)) => {
                found.other_input |= has_user_prompt;
                if told_of_answer {
                    if let Err(e) = found.record(issue_ctx, issue_num, wt_ctx).await {
                        crate::minion_registry::revert_to_stopped(&wt_ctx.minion_id).await;
                        return Err(e.context(format!(
                            "Failed to say on issue #{issue_num} that nobody answered, so Minion \
                             {} was not continued",
                            wt_ctx.minion_id
                        )));
                    }
                }
                replies = Some(found);
            }
            Ok(question::QuestionThread::Missing { .. }) => {
                log::warn!("⚠️  The question is gone from issue #{issue_num}")
            }
            Err(e) if has_user_prompt => {
                log::warn!("⚠️  Failed to read the replies to the question: {e:#}")
            }
            Err(e) => {
                crate::minion_registry::revert_to_stopped(&wt_ctx.minion_id).await;
                return Err(e.context(format!(
                    "Failed to read the replies on issue #{issue_num}, so Minion {} was not \
                     continued",
                    wt_ctx.minion_id
                )));
            }
        }
    }

    // Before the agent starts: with `gru:waiting` left on it, the Lab would
    // never retry the issue. Stopping here leaves the Minion as it was.
    if let Some(issue_num) = issue_ctx.issue_num.filter(|_| answer_pending) {
        if let Err(e) = crate::github::mark_issue_resumed_via_cli(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            issue_num,
        )
        .await
        {
            crate::minion_registry::revert_to_stopped(&wt_ctx.minion_id).await;
            return Err(e.context(format!(
                "Failed to replace '{}' on issue #{issue_num}, so Minion {} was not continued",
                crate::labels::WAITING,
                wt_ctx.minion_id
            )));
        }
    }

    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::RunningAgent).await;
    set_quota_paused_until(&wt_ctx.minion_id, None).await;

    let detached_ctx;
    let issue_ctx = if implements {
        issue_ctx
    } else {
        // Every issue comment and label change below needs an issue number.
        detached_ctx = IssueContext {
            owner: issue_ctx.owner.clone(),
            repo: issue_ctx.repo.clone(),
            host: issue_ctx.host.clone(),
            issue_num: None,
            details: None,
        };
        &detached_ctx
    };

    // Recorded first, in case this run is interrupted: a later one, without the
    // prompt, must not claim that nobody answered.
    if has_user_prompt {
        question::note_input(&wt_ctx.minion_id, true).await;
    }

    let started = Instant::now();

    // The agent held its branch back in this or an earlier `gru` process.
    let mut held_back = if prompts.unpushed {
        set_branch_held_back(&wt_ctx.minion_id, true).await;
        true
    } else {
        implements
            && info.as_ref().is_ok_and(|i| i.branch_held_back)
            && still_held_back(issue_ctx, wt_ctx).await
    };

    let mut result = if use_resume {
        let mut prompt = match (prompts.resume_prompt, issue_ctx.issue_num) {
            (Some(prompt), _) => prompt.to_string(),
            (None, Some(n)) if answer_pending => {
                question::waiting_continuation_prompt(n, replies.as_ref())
            }
            (None, issue_num) => continuation_prompt(prompts.command, issue_num),
        };
        if held_back {
            println!("📤 The branch was never pushed — telling the agent");
            prompt.push_str("\n\n");
            prompt.push_str(&unpushed_prompt(wt_ctx));
        }
        // The session may have been told that it can ask.
        if implements && questions_left == 0 {
            prompt.push_str("\n\n");
            prompt.push_str(question::NO_QUESTIONS_NOTE);
        }
        resume_agent_session(backend, issue_ctx, wt_ctx, quiet, timeout_opt, &prompt).await
    } else {
        let mut prompt = build_fresh_start_prompt(
            prompts.command,
            issue_ctx,
            wt_ctx,
            prompts.stored_prompt,
            prompts.resume_prompt,
            questions_left,
        );
        if let Some(issue_num) = issue_ctx.issue_num.filter(|_| answer_pending) {
            let note = question::fresh_start_note(
                &wt_ctx.minion_id,
                issue_num,
                replies.as_ref(),
                info.as_ref().ok().and_then(|i| i.question_comment_id),
                prompt.len(),
            );
            prompt.push_str(&note);
        }
        run_agent_session(backend, issue_ctx, wt_ctx, &prompt, quiet, timeout_opt).await
    };

    adopt_session_of(wt_ctx, &result);

    // The agent never got the user's prompt.
    if has_user_prompt
        && matches!(&result, Err(e) if e.is::<AgentNotStarted>())
        && !info.as_ref().is_ok_and(|i| i.input_since_question)
    {
        question::note_input(&wt_ctx.minion_id, false).await;
    }

    // Only commands that own an issue can ask. Otherwise the caller would stop
    // as if the Minion were waiting, without marking it completed.
    if !implements {
        if let Ok(result) = &mut result {
            result.question = None;
        }
    }

    if told_of_answer && matches!(&result, Ok(r) if r.status.success()) {
        question::clear_answer_pending(&wt_ctx.minion_id).await;
    }

    // The question is still open if this run failed.
    let failed_with_question = match &result {
        _ if !answer_pending => None,
        Ok(r) if r.status.success() || r.quota.is_some() => None,
        Ok(r) => Some(format!("The agent stopped with {}", r.status)),
        Err(e) => Some(format!("{e:#}")),
    };

    // Before the PR phase, a successful run may need follow-up runs: the agent
    // asked a question it isn't allowed to ask, left uncommitted changes (which
    // the PR phase refuses), or didn't push its commits. It gets one chance to
    // deal with each.
    let mut handback_failure = None;
    let (mut refused, mut handed_back) = (false, false);
    // This run may already have been the chance to push.
    let mut told_unpushed = held_back;
    while matches!(&result, Ok(r) if r.status.success()) && implements {
        let asked = result.as_mut().ok().and_then(|r| r.question.take());
        if let (Some(text), Some(issue_num)) = (&asked, issue_ctx.issue_num) {
            if questions_left > 0 {
                if let Err(e) = question::ask(issue_ctx, issue_num, wt_ctx, text).await {
                    // Failed in the agent phase, so a resume continues there.
                    crate::minion_registry::mark_minion_failed(&wt_ctx.minion_id).await;
                    return Err(e);
                }
                return result.map(|r| {
                    Some(AgentResult {
                        question: asked,
                        ..r
                    })
                });
            }
        }
        if !is_session_established(backend, wt_ctx.session_established) {
            break;
        }
        // Before any follow-up run: if one fails, Gru must not push commits
        // that the agent held back when it ended its turn.
        if !held_back
            && has_unpushed_branch(
                &issue_ctx.host,
                &issue_ctx.owner,
                &issue_ctx.repo,
                &wt_ctx.checkout_path,
                &wt_ctx.branch_name,
            )
            .await
        {
            held_back = true;
            set_branch_held_back(&wt_ctx.minion_id, true).await;
        }
        if asked.is_some() && !refused {
            refused = true;
            println!("❓ Ignoring the agent's question: it may not ask (any more)");
            if let Some(follow_up) = run_follow_up(
                backend,
                issue_ctx,
                wt_ctx,
                quiet,
                timeout_opt,
                started,
                question::REFUSAL_PROMPT,
            )
            .await
            {
                result = follow_up;
                adopt_session_of(wt_ctx, &result);
                continue;
            }
        }
        if !handed_back {
            if let Some(handback) = hand_back_uncommitted_changes(
                backend,
                issue_ctx,
                wt_ctx,
                quiet,
                timeout_opt,
                started,
            )
            .await
            {
                handed_back = true;
                handback_failure = match &handback {
                    Ok(r) if r.status.success() || r.quota.is_some() => None,
                    Ok(r) => Some(format!("the agent stopped with {}", r.status)),
                    Err(e) => Some(format!("{e:#}")),
                };
                result = handback;
                adopt_session_of(wt_ctx, &result);
                continue;
            }
        }
        if told_unpushed || !held_back {
            break;
        }
        told_unpushed = true;
        let Some(follow_up) =
            continue_unpushed_work(backend, issue_ctx, wt_ctx, quiet, timeout_opt, started).await
        else {
            break;
        };
        result = follow_up;
        adopt_session_of(wt_ctx, &result);
    }

    // Preserve any committed work BEFORE any failure-path bookkeeping — a
    // concurrent `gru resume` could otherwise spawn a new agent session on the
    // same branch and force-push over the commits we're trying to rescue. All
    // three failure arms below (non-zero exit, stuck/timeout, other error) hit
    // the same user-visible #847 symptom when the branch has committed work,
    // so preservation runs for all three.
    //
    // Not if the agent held the branch back, though (see
    // `MinionInfo::branch_held_back`): once it is on GitHub, a later run that
    // succeeds leads to a PR, whether or not the review was finished.
    let agent_failed = match &result {
        Ok(r) => !r.status.success(),
        Err(_) => true,
    };
    if agent_failed && held_back && still_held_back(issue_ctx, wt_ctx).await {
        report_held_back_branch(issue_ctx, wt_ctx).await;
    } else if agent_failed && implements {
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

    // Not a failed Minion: it goes back to waiting, and another reply or resume
    // continues it.
    if let (Some(reason), Some(issue_num)) = (failed_with_question, issue_ctx.issue_num) {
        log::error!("🚨 Minion {} is waiting again: {reason}", wt_ctx.minion_id);
        // Replies the agent wasn't given are still to be tried. The question
        // counts as tried in any case, so it doesn't time out any more.
        let latest = replies
            .as_ref()
            .filter(|_| told_of_answer)
            .map(question::Replies::latest_id)
            .or_else(|| info.as_ref().ok()?.question_comment_id);
        question::wait_again(issue_ctx, issue_num, &wt_ctx.minion_id, latest, &reason).await;
        return result.map(Some);
    }

    // A failed hand-back that left changes behind gets the uncommitted-changes
    // report instead of the generic failure comment and label.
    let mut reported = false;
    if let Some(failure) = handback_failure {
        if let Err(e) = ensure_changes_committed(issue_ctx, wt_ctx, Some(&failure)).await {
            log::error!("🚨 {:#}", e);
            reported = is_already_blocked(&e);
        }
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
                if reported {
                    // Already commented on and marked gru:blocked.
                } else if label_eagerly_on_failure() {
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
            if let Some(issue_num) = issue_ctx.issue_num.filter(|_| !reported) {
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

/// Switches `wt_ctx` to the session ID the backend assigned in a run, if any.
fn adopt_session_of(wt_ctx: &mut WorktreeContext, result: &Result<AgentResult>) {
    if let Ok(AgentResult {
        captured_session_id: Some(sid),
        ..
    }) = result
    {
        wt_ctx.adopt_captured_session_id(sid);
    }
}

/// Resumes the agent's session to commit or discard the changes to tracked
/// files it left uncommitted. Returns `None` if there was nothing to hand
/// back, or no time (see [`run_follow_up`]).
async fn hand_back_uncommitted_changes(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    quiet: bool,
    timeout_opt: Option<&str>,
    started: Instant,
) -> Option<Result<AgentResult>> {
    // On a git error, let the PR phase's own check report it.
    let changes = crate::git::uncommitted_tracked_changes(&wt_ctx.checkout_path)
        .await
        .ok()
        .filter(|changes| !changes.is_empty())?;
    println!("📝 Uncommitted changes to tracked files — handing them back to the agent");
    let prompt = format!(
        "You ended your turn with uncommitted changes to tracked files:\n\n{}\n\n\
         Gru won't create a PR while they are there. If the work isn't finished, finish it \
         first. Commit the changes that belong to this work and push the branch. Revert only \
         edits you are certain you made yourself and no longer need. Leave everything else as \
         it is: someone may have edited files while you were stopped, and Gru will ask a human \
         about whatever is left.",
        format_changes(&changes)
    );
    run_follow_up(
        backend,
        issue_ctx,
        wt_ctx,
        quiet,
        timeout_opt,
        started,
        &prompt,
    )
    .await
}

/// Records whether the agent held its branch back
/// (see [`MinionInfo::branch_held_back`]).
async fn set_branch_held_back(minion_id: &str, held_back: bool) {
    let mid = minion_id.to_string();
    if let Err(e) = crate::minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| info.branch_held_back = held_back)
    })
    .await
    {
        log::warn!("⚠️  Failed to record whether {minion_id} pushed its branch: {e:#}");
    }
}

/// Whether a branch the agent held back is still missing on GitHub. Clears the
/// record if not. If GitHub can't be asked, the branch counts as held back.
async fn still_held_back(issue_ctx: &IssueContext, wt_ctx: &WorktreeContext) -> bool {
    match is_branch_pushed(
        &issue_ctx.owner,
        &issue_ctx.repo,
        &issue_ctx.host,
        &wt_ctx.branch_name,
    )
    .await
    {
        Ok(true) => {
            set_branch_held_back(&wt_ctx.minion_id, false).await;
            false
        }
        Ok(false) => true,
        Err(e) => {
            log::warn!("⚠️  Failed to check if the branch was pushed: {e:#}");
            true
        }
    }
}

/// Tells the agent that its branch isn't on GitHub. Gru doesn't push it itself:
/// the agent may have held it back because its review wasn't finished.
fn unpushed_prompt(wt_ctx: &WorktreeContext) -> String {
    format!(
        "You ended your turn with commits on branch `{}`, but the branch hasn't been pushed, so \
         Gru can't create a PR. Any background task you were waiting for (such as a review \
         subagent) may have been stopped before it finished. If your review isn't finished, \
         finish it now, running it again if needed, and address its findings. Don't end your \
         turn while a background task is still running: that stops it. Then push the branch and \
         write the PR description to `{}`.",
        wt_ctx.branch_name,
        wt_ctx.minion_dir.join("PR_DESCRIPTION.md").display()
    )
}

/// Resumes the agent's session to finish and push the commits it left unpushed.
/// Returns `None` if there are none, if uncommitted changes would keep Gru from
/// creating a PR anyway, or if no time is left (see [`run_follow_up`]).
async fn continue_unpushed_work(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    quiet: bool,
    timeout_opt: Option<&str>,
    started: Instant,
) -> Option<Result<AgentResult>> {
    crate::git::uncommitted_tracked_changes(&wt_ctx.checkout_path)
        .await
        .ok()
        .filter(|changes| changes.is_empty())?;
    if !has_unpushed_branch(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        &wt_ctx.checkout_path,
        &wt_ctx.branch_name,
    )
    .await
    {
        return None;
    }
    println!("📤 The agent didn't push its commits — asking it to finish");
    run_follow_up(
        backend,
        issue_ctx,
        wt_ctx,
        quiet,
        timeout_opt,
        started,
        &unpushed_prompt(wt_ctx),
    )
    .await
}

/// Resumes the agent's session with `prompt`, within what is left of
/// `timeout_opt` since `started`. Returns `None` if no time is left. The usage
/// of this run and the earlier ones is added up in the registry.
async fn run_follow_up(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    quiet: bool,
    timeout_opt: Option<&str>,
    started: Instant,
    prompt: &str,
) -> Option<Result<AgentResult>> {
    let remaining = match timeout_opt {
        Some(t) => {
            let left = crate::agent_runner::parse_timeout(t)
                .ok()?
                .saturating_sub(started.elapsed())
                .as_secs();
            if left == 0 {
                return None;
            }
            Some(format!("{left}s"))
        }
        None => None,
    };
    // Each run overwrites the stored usage with its own.
    let mid = wt_ctx.minion_id.clone();
    let main_usage = crate::minion_registry::with_registry(move |registry| {
        Ok(registry.get(&mid).and_then(|info| info.token_usage.clone()))
    })
    .await
    .unwrap_or_default();
    let result = resume_agent_session(
        backend,
        issue_ctx,
        wt_ctx,
        quiet,
        remaining.as_deref(),
        prompt,
    )
    .await;
    // A run that returned an error stored no usage of its own.
    if let (Ok(_), Some(main_usage)) = (&result, main_usage) {
        let mid = wt_ctx.minion_id.clone();
        if let Err(e) = crate::minion_registry::with_registry(move |registry| {
            registry.update(&mid, |info| {
                info.token_usage
                    .get_or_insert_with(Default::default)
                    .add(&main_usage);
            })
        })
        .await
        {
            log::warn!(
                "Failed to add up token usage for {}: {e:#}",
                wt_ctx.minion_id
            );
        }
    }
    Some(result)
}

/// Records a PR creation failure. If the agent has more to do, the minion is
/// recorded as having failed in the agent phase, so a resume continues its
/// session instead of hitting the same PR creation error.
async fn record_pr_failure(minion_id: &str, error: &anyhow::Error) {
    if needs_agent(error) {
        update_orchestration_phase(minion_id, OrchestrationPhase::RunningAgent).await;
    }
    update_orchestration_phase(minion_id, OrchestrationPhase::Failed).await;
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
pub(crate) async fn record_quota_exit(
    minion_id: &str,
    until: chrono::DateTime<chrono::Utc>,
    targets: Vec<crate::agent_quota::QuotaTarget>,
) {
    let mid = minion_id.to_string();
    if let Err(e) = crate::minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| info.record_quota_exit(until, targets))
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
    let target = crate::agent_quota::QuotaTarget::of(backend);
    record_quota_exit(&wt_ctx.minion_id, until, vec![target.clone()]).await;
    let when = crate::agent_quota::format_until(until);
    println!(
        "⏸️  Agent {} quota exhausted; Minion {} paused until {}",
        target, wt_ctx.minion_id, when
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
                record_pr_failure(&wt_ctx.minion_id, &e).await;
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
                    record_pr_failure(&wt_ctx.minion_id, &e).await;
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
            question: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 0);
    }

    #[test]
    fn test_agent_exit_code_failure() {
        let result = AgentResult {
            status: exit_status(1),
            captured_session_id: None,
            quota: None,
            question: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 1);
    }

    #[test]
    fn test_agent_exit_code_custom_code() {
        let result = AgentResult {
            status: exit_status(42),
            captured_session_id: None,
            quota: None,
            question: None,
        };
        assert_eq!(agent_exit_code(&Some(result)), 42);
    }

    // --- Resume phase ---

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
            None,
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
            None,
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
            let phase = effective_start_phase(
                &assigning(),
                &OrchestrationPhase::Failed,
                None,
                established,
                true,
            );
            assert_eq!(phase, OrchestrationPhase::Failed);
        }
        // A hard kill mid-agent is still rewound regardless of a PR.
        assert_eq!(
            effective_start_phase(
                &assigning(),
                &OrchestrationPhase::RunningAgent,
                None,
                Some(false),
                true
            ),
            OrchestrationPhase::Setup
        );
    }

    #[test]
    fn test_effective_phase_treats_legacy_none_as_unestablished_for_assigning_backend() {
        let phase = effective_start_phase(
            &assigning(),
            &OrchestrationPhase::RunningAgent,
            None,
            None,
            false,
        );
        assert_eq!(phase, OrchestrationPhase::Setup);
    }

    #[test]
    fn test_effective_phase_resumes_established_session_after_agent_failure() {
        // Recorded agent failure (with or without a PR), and a legacy entry
        // with nothing to show the agent finished.
        for backend in [assigning(), preassigned()] {
            for (failed_phase, has_pr) in [
                (Some(OrchestrationPhase::RunningAgent), false),
                (Some(OrchestrationPhase::RunningAgent), true),
                (None, false),
            ] {
                let phase = effective_start_phase(
                    &backend,
                    &OrchestrationPhase::Failed,
                    failed_phase.as_ref(),
                    Some(true),
                    has_pr,
                );
                assert_eq!(phase, OrchestrationPhase::RunningAgent);
                assert!(should_resume_session(&backend, &phase, Some(true)));
            }
        }
    }

    #[test]
    fn test_effective_phase_keeps_recorded_post_agent_failures() {
        for failed_phase in [
            OrchestrationPhase::CreatingPr,
            OrchestrationPhase::MonitoringPr,
        ] {
            for established in [Some(true), Some(false)] {
                assert_eq!(
                    effective_start_phase(
                        &assigning(),
                        &OrchestrationPhase::Failed,
                        Some(&failed_phase),
                        established,
                        false,
                    ),
                    failed_phase
                );
            }
        }
    }

    #[test]
    fn test_effective_phase_keeps_established_running_agent() {
        for backend in [assigning(), preassigned()] {
            assert_eq!(
                effective_start_phase(
                    &backend,
                    &OrchestrationPhase::RunningAgent,
                    None,
                    Some(true),
                    false
                ),
                OrchestrationPhase::RunningAgent
            );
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
                effective_start_phase(&assigning(), &phase, None, Some(false), false),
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
