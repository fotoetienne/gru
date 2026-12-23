//! Questions the agent asks while it handles reviews, comments and CI.
//!
//! The question goes on the PR, which is labelled `gru:waiting`. Until a
//! maintainer replies, the monitor handles nothing else on the PR and the merge
//! judge holds it. If nobody does in time (`[agent] question_timeout`), the agent
//! goes ahead with its default. The question is kept in the registry, so a
//! restarted monitor goes on waiting; if the monitor's time runs out first, the
//! Lab wakes the Minion once there is an answer or the question timed out.

use super::*;
use crate::commands::fix::agent::{invoke_agent_for_reviews, ReviewRun};
use crate::minion_registry::{with_registry, PrQuestion};
use crate::pr_monitor::PrWakeState;
use question::Replies;

/// How often to look for an answer.
const ANSWER_POLL_UNITS: u32 = 60;

/// How many questions the Minion may still ask; none if the registry can't be
/// read.
pub(super) async fn questions_left(ctx: &MonitorContext<'_>) -> u32 {
    match question::load_info(&ctx.wt_ctx.minion_id).await {
        Ok(info) => info.questions_left(),
        Err(e) => {
            log::warn!("⚠️  Failed to read the Minion's questions: {e:#}");
            0
        }
    }
}

/// [`questions_left`] for a CI fix. It runs in a session of its own, but the
/// answer goes to the Minion's, so without that one it may not ask. Nor may it
/// after a question couldn't be posted: the fix would be repeated without end.
pub(super) async fn questions_left_for_ci(
    state: &MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> u32 {
    let (_, established) = state.active_session(ctx.wt_ctx);
    if state.ci_question_failed
        || !minion_registry::is_session_established(ctx.backend, established)
    {
        return 0;
    }
    questions_left(ctx).await
}

/// What the registry knows about the Minion's questions on its PR.
pub(super) struct Questions {
    pub(super) open: Option<PrQuestion>,
    answered_comments: Vec<String>,
    waiting_label_left: bool,
}

impl Questions {
    pub(super) fn put_into(self, state: &mut MonitorLoopState) {
        state.question = self.open;
        state.answered_comments = self.answered_comments;
        state.waiting_label_left = self.waiting_label_left;
    }
}

/// Reads [`Questions`], with a few attempts. An error means that a question may
/// be open.
pub(super) async fn load(minion_id: &str) -> Result<Questions> {
    let failure = "Failed to check for an open question";
    let info = question::with_attempts(failure, || question::load_info(minion_id)).await?;
    Ok(Questions {
        open: info.pr_question,
        answered_comments: info.answered_comments,
        waiting_label_left: info.waiting_label_left,
    })
}

/// Runs the agent on `prompt` about the PR. If it ends its turn with a question,
/// posts that on the PR and sets `state.question`. If it may not ask (any more)
/// or posting fails, tells it once to go on without.
///
/// Returns the session ID the backend reported, if any.
pub(super) async fn respond(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    mut prompt: String,
) -> Result<Option<Uuid>> {
    let left = questions_left(ctx).await;
    prompt.push_str(&question::pr_prompt_section(left));
    let ReviewRun { captured, question } = run_agent(state, ctx, &prompt).await?;
    let Some(text) = question else {
        return Ok(captured);
    };
    state.record_session_id(ctx.wt_ctx, captured);
    if left > 0 {
        match ask(state, ctx, &text).await {
            Ok(()) => return Ok(captured),
            Err(e) => log::warn!("⚠️  Continuing without an answer: {e:#}"),
        }
    } else {
        println!("❓ Ignoring the agent's question: it may not ask (any more)");
    }
    let again = run_agent(state, ctx, question::PR_REFUSAL_PROMPT).await?;
    Ok(again.captured.or(captured))
}

async fn run_agent(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    prompt: &str,
) -> Result<ReviewRun> {
    let (session_id, session_established) = state.active_session(ctx.wt_ctx);
    let result = invoke_agent_for_reviews(
        ctx.backend,
        ctx.wt_ctx,
        &session_id,
        session_established,
        prompt,
        ctx.timeout_opt,
        &ctx.issue_ctx.host,
    )
    .await;
    if result.is_err() {
        // The loop may go on, and the backend may have replaced the session
        // before it failed. The registry has the new ID.
        match question::load_info(&ctx.wt_ctx.minion_id).await {
            Ok(info) => {
                let id = Uuid::parse_str(&info.session_id).ok();
                state.record_session_id(ctx.wt_ctx, id.filter(|id| *id != session_id));
            }
            Err(e) => log::warn!("⚠️  Failed to read the Minion's session ID: {e:#}"),
        }
    }
    result
}

/// Posts the agent's question on the PR; the monitor then waits for the answer.
pub(super) async fn ask(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    text: &str,
) -> Result<()> {
    let pr_num = pr_num(ctx)?;
    let issue = ctx.issue_ctx;
    // GitHub's own merge ignores the label, so it is cancelled first. If that
    // fails, `push_agent_commits`, which follows every question, tries again and
    // otherwise stops monitoring and holds the PR for a person.
    merge_judge::cancel_merge_with_retries(
        &issue.host,
        &issue.owner,
        &issue.repo,
        ctx.pr_number,
        "an unfinished response",
    )
    .await;
    state.question = Some(question::ask_on_pr(ctx.issue_ctx, pr_num, ctx.wt_ctx, text).await?);
    label_waiting(ctx).await;
    Ok(())
}

fn pr_num(ctx: &MonitorContext<'_>) -> Result<u64> {
    let pr = ctx.pr_number;
    pr.parse().with_context(|| format!("Bad PR number '{pr}'"))
}

/// Labels the PR `gru:waiting`. A failure is only a warning:
/// [`wait_for_answer`] puts a missing label back.
async fn label_waiting(ctx: &MonitorContext<'_>) {
    if let Err(e) = set_label(ctx, true).await {
        log::warn!("⚠️  {e:#}");
    }
}

async fn set_label(ctx: &MonitorContext<'_>, waiting: bool) -> Result<()> {
    let issue = ctx.issue_ctx;
    pr_monitor::set_waiting_label(
        &issue.host,
        &issue.owner,
        &issue.repo,
        ctx.pr_number,
        waiting,
    )
    .await
}

/// What a look at the PR found.
enum Look {
    /// The PR was merged or closed.
    Over(PrWakeState),
    /// The question's comment is gone.
    QuestionGone,
    /// There is an answer, or none came in time and the PR says so. The agent
    /// can run.
    GoOn(Replies),
    Nothing,
}

/// While a question is open: looks for an answer once and either hands it to the
/// agent or sleeps until the next look. `None` if no question is open.
pub(super) async fn wait_for_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    if state.question_unsaved {
        // Until this is saved, a restart would repeat what was done already.
        if let Err(e) = save(state, ctx).await {
            return Some(handle_monitor_error(state, ctx, e).await);
        }
    }
    let left = ctx
        .monitor_timeout
        .saturating_sub(state.monitor_start.elapsed());
    let Some(question) = state.question.clone() else {
        return bounded(ctx, left, clear_label(state, ctx)).await.err();
    };
    let look = match bounded(ctx, left, look_for_answer(state, ctx, &question)).await {
        Ok(Ok(look)) => look,
        Ok(Err(e)) => return Some(handle_monitor_error(state, ctx, e).await),
        Err(action) => return Some(action),
    };
    state.consecutive_errors = 0;
    Some(match look {
        Look::Over(pr_state) => {
            drop_question(state, ctx).await;
            match pr_state {
                PrWakeState::Merged => handle_merged(state, ctx),
                _ => handle_closed(state, ctx),
            }
        }
        Look::QuestionGone => {
            log::warn!("⚠️  The question on PR #{} is gone", ctx.pr_number);
            drop_question(state, ctx).await;
            let comment = question::missing_on_pr_comment(&ctx.wt_ctx.minion_id, question.n);
            post_comment(ctx, &comment).await;
            LoopAction::Continue
        }
        Look::GoOn(replies) => pass_on_answer(state, ctx, question, &replies).await,
        Look::Nothing => {
            refund_attempts(&ctx.wt_ctx.minion_id).await;
            sleep_until_next_look(state, ctx).await
        }
    })
}

/// Waiting for an answer isn't a failed attempt. Without this, the Lab might not
/// wake the Minion for an answer after this monitor ends. Attempts that don't get
/// this far still count.
pub(super) async fn refund_attempts(minion_id: &str) {
    // Usually done already, which saves writing the registry at each look.
    if !matches!(question::load_info(minion_id).await, Ok(info) if info.attempt_count == 0) {
        reset_attempt_count(minion_id).await;
    }
}

/// Runs `fut`, which only talks to GitHub, unless monitoring is interrupted or
/// its time (`left`) runs out: such calls can wait long for a rate limit. The
/// error says how the loop goes on; it notices by itself that time is up.
pub(super) async fn bounded<T>(
    ctx: &MonitorContext<'_>,
    left: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, LoopAction> {
    tokio::select! {
        biased;
        _ = crate::shutdown::global().wait() => Err(handle_interrupted(ctx)),
        Ok(()) = tokio::signal::ctrl_c() => Err(handle_interrupted(ctx)),
        result = tokio::time::timeout(left, fut) => result.map_err(|_| LoopAction::Continue),
    }
}

async fn look_for_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    question: &PrQuestion,
) -> Result<Look> {
    let issue = ctx.issue_ctx;
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let (pr_state, labelled) =
        pr_monitor::get_waiting_state(repo.0, repo.1, repo.2, ctx.pr_number).await?;
    if !pr_state.is_open() {
        return Ok(Look::Over(pr_state));
    }
    if !labelled {
        label_waiting(ctx).await;
    }
    pending_merge_upkeep(state, ctx).await;
    let reconciled = state.question_reconciled;
    if !reconciled.is_some_and(|at| at.elapsed() < QUIET_RECONCILE_INTERVAL) {
        quiet_reconcile(state, ctx).await;
        state.question_reconciled = Some(tokio::time::Instant::now());
    }

    let minion_id = &ctx.wt_ctx.minion_id;
    let pr_num = pr_num(ctx)?;
    let fetch = || Replies::fetch_on_pr(repo, pr_num, minion_id, question);
    let Some(replies) = fetch().await? else {
        return Ok(Look::QuestionGone);
    };
    // An answer waits for the agent's quota too.
    if crate::agent_quota::backend_paused_until(ctx.backend).is_some() {
        return Ok(Look::Nothing);
    }
    let failed = question.failed_answer;
    if replies.latest_answer(failed).is_some() {
        return Ok(go_on(ctx, pr_num, replies).await);
    }
    let timeout = crate::config::question_timeout();
    let Some(question_id) = replies.timed_out(failed, timeout, Utc::now()) else {
        return Ok(Look::Nothing);
    };
    // Read now, because `gru resume --timeout` may have moved the deadline.
    if question::load_info(minion_id).await?.deadline_passed() {
        report_expired(state, ctx, question_id, &replies).await;
        return Ok(Look::Nothing);
    }
    if let Err(e) = replies
        .report_no_answer_on_pr(repo, pr_num, minion_id)
        .await
    {
        log::warn!(
            "⚠️  Not going on without an answer yet, because PR #{pr_num} doesn't say so: {e:#}"
        );
        return Ok(Look::Nothing);
    }
    // All of this may have taken a while. An answer that came in counts, and
    // without one, the deadline does.
    let Some(mut replies) = fetch().await? else {
        return Ok(Look::QuestionGone);
    };
    // Gru's own comment may not be listed yet.
    replies.no_answer_reported = true;
    if !replies.is_answered() && question::load_info(minion_id).await?.deadline_passed() {
        report_expired(state, ctx, question_id, &replies).await;
        return Ok(Look::Nothing);
    }
    Ok(go_on(ctx, pr_num, replies).await)
}

/// [`Look::GoOn`], after correcting the PR if it wrongly says that nobody
/// answered. The answer doesn't wait for that, so a failure is only a warning.
async fn go_on(ctx: &MonitorContext<'_>, pr_num: u64, replies: Replies) -> Look {
    let issue = ctx.issue_ctx;
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let minion_id = &ctx.wt_ctx.minion_id;
    if let Err(e) = replies
        .report_late_answer_on_pr(repo, pr_num, minion_id)
        .await
    {
        log::warn!("⚠️  Failed to say on PR #{pr_num} that there is an answer: {e:#}");
    }
    Look::GoOn(replies)
}

/// Says on the PR that the Minion doesn't go ahead with its default, because its
/// `--timeout` deadline has passed. If that can't be posted, the next look tries
/// again, unless the comment is there anyway. The monitor still waits for an
/// answer.
async fn report_expired(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    question_id: u64,
    replies: &Replies,
) {
    if !replies.expiry_reported {
        let n = state.question.as_ref().map(|q| q.n);
        let comment = question::expired_on_pr_comment(&ctx.wt_ctx.minion_id, n);
        if !post_comment(ctx, &comment).await {
            return;
        }
    }
    if let Some(question) = &mut state.question {
        question.failed_answer = Some(question_id);
    }
    save_or_warn(state, ctx).await;
}

/// Stops waiting for an answer.
async fn drop_question(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    state.question = None;
    state.waiting_label_left = true;
    save_or_warn(state, ctx).await;
    clear_label(state, ctx).await;
}

/// Takes `gru:waiting` off the PR once nothing waits for an answer and the
/// registry says so. If that fails, the next pass of the loop tries again.
async fn clear_label(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    if !state.waiting_label_left || state.question.is_some() || state.question_unsaved {
        return;
    }
    match set_label(ctx, false).await {
        Ok(()) => {
            state.waiting_label_left = false;
            save_or_warn(state, ctx).await;
        }
        Err(e) => log::warn!("⚠️  {e:#}"),
    }
}

/// Runs `fut` to its end. Also returns whether Ctrl-C was pressed meanwhile,
/// which reaches the agent too and makes its run fail.
async fn watch_interrupt<T>(fut: impl std::future::Future<Output = T>) -> (T, bool) {
    // The signal may arrive just after the agent's exit was noticed.
    const GRACE: Duration = Duration::from_millis(200);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(fut, ctrl_c);
    tokio::select! {
        biased;
        signal = &mut ctrl_c => (fut.await, signal.is_ok()),
        output = &mut fut => {
            let signal = tokio::time::timeout(GRACE, ctrl_c).await;
            (output, matches!(signal, Ok(Ok(()))))
        }
    }
}

async fn sleep_until_next_look(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    sleep_with_timeout(MONITOR_SLEEP_UNIT * ANSWER_POLL_UNITS, state, ctx)
        .await
        .unwrap_or(LoopAction::Continue)
}

/// Continues the agent's work with the replies to its question, or with its
/// default if no maintainer answered in time. If that run fails, the question
/// stays open, and the agent gets another try once there is a newer reply (or, if
/// its quota ran out, after the reset; or, if it was interrupted, when monitoring
/// starts again).
async fn pass_on_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    mut question: PrQuestion,
    replies: &Replies,
) -> LoopAction {
    let pr_number = ctx.pr_number;
    replies.log(&ctx.wt_ctx.minion_dir).await;
    let run = if replies.is_answered() {
        println!("💬 The question on PR #{pr_number} was answered; continuing...\n");
        "the answer to its question"
    } else {
        println!("⏱️  No answer on PR #{pr_number}, going with the default...\n");
        replies.log_no_answer(&ctx.wt_ctx.minion_dir).await;
        "its unanswered question"
    };
    let minion_id = &ctx.wt_ctx.minion_id;
    let mut prompt = question::pr_answer_prompt(ctx.pr_number, minion_id, replies);
    prompt.push_str(&pr_monitor::format_push_safety_note(
        &ctx.wt_ctx.branch_name,
    ));
    let session_start = Utc::now() - chrono::Duration::minutes(1);
    // The run may ask another question.
    state.question = None;
    let (result, interrupted) = watch_interrupt(respond(state, ctx, prompt)).await;
    remove_duplicate_replies(ctx, session_start).await;

    let result = match result {
        Ok(captured) => {
            state.record_session_id(ctx.wt_ctx, captured);
            state.answered_comments.extend(replies.answer_node_ids());
            state.waiting_label_left = state.question.is_none();
            save_or_warn(state, ctx).await;
            reset_attempt_count(minion_id).await;
            Ok(())
        }
        Err(e) => {
            if !interrupted && e.downcast_ref::<ResponseQuotaPaused>().is_none() {
                log::warn!("⚠️  The agent couldn't continue after its question: {e:#}");
                question.failed_answer = Some(replies.latest_id());
                // Each further try needs a person, as for a question on an issue.
                refund_attempts(minion_id).await;
                let comment = question::failed_pr_answer_comment(minion_id, &format!("{e:#}"));
                post_comment(ctx, &comment).await;
            }
            state.question = Some(question);
            save_or_warn(state, ctx).await;
            Err(e)
        }
    };
    let pushed = push_agent_commits(ctx).await;
    if pushed {
        // Only now: the label holds the PR until the work is on it.
        clear_label(state, ctx).await;
    }

    match result {
        _ if interrupted && pushed => handle_interrupted(ctx),
        Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some() => {
            handle_response_quota(state, ctx, &e, pushed, run).await
        }
        _ if !pushed => {
            println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            LoopAction::Break
        }
        Err(_) => sleep_until_next_look(state, ctx).await,
        Ok(()) => LoopAction::Continue,
    }
}

/// Posts a PR comment. Returns whether that worked.
async fn post_comment(ctx: &MonitorContext<'_>, body: &str) -> bool {
    let Ok(pr_num) = pr_num(ctx) else {
        return false;
    };
    let (host, owner, repo) = (
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
    );
    let posted = github::post_comment_via_cli(host, owner, repo, pr_num, body).await;
    if let Err(e) = &posted {
        log::warn!("⚠️  Failed to comment on PR #{pr_num}: {e:#}");
    }
    posted.is_ok()
}

/// Writes `state`'s question fields to the registry. On failure they count as
/// unsaved, and the loop tries again before it does anything else.
async fn save(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) -> Result<()> {
    state.question_unsaved = true;
    let mid = ctx.wt_ctx.minion_id.clone();
    let open = state.question.clone();
    let answered = state.answered_comments.clone();
    let label_left = state.waiting_label_left;
    with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.pr_question = open;
            info.answered_comments = answered;
            info.waiting_label_left = label_left;
            info.last_activity = Utc::now();
        })
    })
    .await
    .context("Failed to update the open question in the registry")?;
    state.question_unsaved = false;
    Ok(())
}

async fn save_or_warn(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    if let Err(e) = save(state, ctx).await {
        log::warn!("⚠️  {e:#}; trying again");
    }
}

/// The last chance to save before monitoring ends.
pub(super) async fn save_leftovers(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    if state.question_unsaved {
        save_or_warn(state, ctx).await;
    }
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use crate::agent::test_support::ScriptBackend;
    use crate::minion_registry::{test_support::minion_info, MinionInfo};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const ASK: &str = r"printf '%s\n' 'say:Hm.\n<gru-question>\nA or B?\n</gru-question>'";
    const COMMIT: &str = "echo more >> file.txt; git commit -qam work";

    /// PR #9 of `o/r` with M001's branch checked out and pushed to a local
    /// remote. Runs only in the child of `run_in_child`, which has its own HOME.
    pub(in super::super) struct Fixture {
        pub(in super::super) home: PathBuf,
        backend: ScriptBackend,
        issue_ctx: IssueContext,
        wt_ctx: WorktreeContext,
    }

    impl Fixture {
        pub(in super::super) async fn new(change: fn(&mut MinionInfo)) -> Self {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
            for role in ["AUTHOR", "COMMITTER"] {
                std::env::set_var(format!("GIT_{role}_NAME"), "t");
                std::env::set_var(format!("GIT_{role}_EMAIL"), "t@example.com");
            }
            std::fs::write(
                home.join("gh"),
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue comment"*)
        if [ -f "$HOME/break_registry_once" ]; then
            rm "$HOME/break_registry_once"
            registry="$HOME/.gru/state/minions.json"
            mv "$registry" "$HOME/minions.bak"; echo broken > "$registry"
            (sleep 0.1; mv "$HOME/minions.bak" "$registry") > /dev/null 2>&1 &
        fi
        [ -f "$HOME/break_registry" ] && echo broken > "$HOME/.gru/state/minions.json"
        if [ -f "$HOME/offline" ]; then echo "HTTP 403" >&2; exit 1; fi
        [ -f "$HOME/late" ] && mv "$HOME/late" "$HOME/comments"
        [ -f "$HOME/late_registry" ] && mv "$HOME/late_registry" "$HOME/.gru/state/minions.json"
        echo "https://github.com/o/r/pull/9#issuecomment-10" ;;
    *issues/9/labels*DELETE*)
        if [ -f "$HOME/keep_label" ]; then echo "HTTP 403" >&2; exit 1; fi
        rm -f "$HOME/waiting" ;;
    *issues/9/labels*) : > "$HOME/waiting" ;;
    *check-runs*)
        echo '{"name":"test","status":"completed","conclusion":"failure","output_text":"boom"}' ;;
    *statusCheckRollup*) echo "{}" ;;
    *issues/9/comments*)
        cat "$HOME/comments"
        [ -f "$HOME/after_list" ] && mv "$HOME/after_list" "$HOME/comments"
        : ;;
    *autoMergeRequest*)
        echo '{"data":{"repository":{"pullRequest":{"id":"PR_1","isInMergeQueue":false,"autoMergeRequest":{"enabledAt":"2026-01-01T00:00:00Z"},"mergeQueueEntry":null,"labels":{"nodes":[]},"timelineItems":{"nodes":[]}}}}}' ;;
    *pulls/9" "*)
        [ -f "$HOME/slow" ] && exec sleep 60
        labels=; [ -f "$HOME/waiting" ] && labels='{"name":"gru:waiting"}'
        merged=false; [ -f "$HOME/merged" ] && merged=true
        state=open; [ -f "$HOME/closed" ] && state=closed
        echo '{"state":"'$state'","merged":'$merged',"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z","labels":['"$labels"']}' ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(home.join("gh"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::fs::write(home.join("comments"), "").unwrap();

            let minion_dir = home.join("minion");
            let checkout = minion_dir.join("checkout");
            std::fs::create_dir_all(&checkout).unwrap();
            std::fs::write(checkout.join("file.txt"), "one\n").unwrap();
            let info = MinionInfo {
                repo: "o/r".to_string(),
                pr: Some("9".to_string()),
                worktree: minion_dir.clone(),
                ..minion_info()
            };
            let branch = info.branch.clone();
            let remote = home.join("remote.git");
            let remote = remote.to_str().unwrap();
            for args in [
                &["init", "-q", "--bare", remote][..],
                &["init", "-q"],
                &["checkout", "-qb", &branch],
                &["add", "file.txt"],
                &["commit", "-qm", "init"],
                &["remote", "add", "origin", remote],
                &["push", "-q", "origin", &branch],
            ] {
                let out = crate::git::git_output(&checkout, args).await.unwrap();
                assert!(out.status.success(), "{args:?}: {out:?}");
            }
            with_registry(move |reg| {
                reg.register("M001".to_string(), info)?;
                reg.update("M001", change)
            })
            .await
            .unwrap();
            Self {
                backend: ScriptBackend::new(
                    &format!(
                        "printf '%s\\n' \"$PROMPT\" >> \"$HOME/prompts\"; cd '{}'; . \"$HOME/agent.sh\"",
                        checkout.display()
                    ),
                    false,
                ),
                home,
                issue_ctx: IssueContext {
                    owner: "o".to_string(),
                    repo: "r".to_string(),
                    host: "github.com".to_string(),
                    issue_num: Some(42),
                    details: None,
                },
                wt_ctx: WorktreeContext {
                    minion_id: "M001".to_string(),
                    branch_name: branch,
                    minion_dir,
                    checkout_path: checkout,
                    session_id: Uuid::new_v4(),
                    session_established: None,
                },
            }
        }

        pub(in super::super) fn ctx(&self) -> MonitorContext<'_> {
            MonitorContext {
                backend: &self.backend,
                judge_backend: None,
                issue_ctx: &self.issue_ctx,
                wt_ctx: &self.wt_ctx,
                pr_number: "9",
                timeout_opt: None,
                monitor_timeout: Duration::from_secs(7200),
            }
        }

        pub(in super::super) fn agent(&self, script: &str) {
            std::fs::write(self.home.join("agent.sh"), script).unwrap();
        }

        /// The prompts the agent got since the last call.
        pub(in super::super) fn prompts(&self) -> String {
            let path = self.home.join("prompts");
            let prompts = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = std::fs::remove_file(path);
            prompts
        }

        pub(in super::super) fn gh_calls(&self) -> String {
            std::fs::read_to_string(self.home.join("gh.calls")).unwrap_or_default()
        }

        fn labelled(&self) -> bool {
            self.home.join("waiting").exists()
        }

        fn add_comment(&self, id: u64, association: &str, body: &str) {
            let comment = serde_json::json!({
                "id": id, "node_id": format!("IC_{id}"), "body": body, "author": "alice",
                "author_type": "User", "association": association,
            });
            let path = self.home.join("comments");
            let comments = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, format!("{comments}{comment}\n")).unwrap();
        }

        pub(in super::super) async fn info(&self) -> MinionInfo {
            question::load_info("M001").await.unwrap()
        }

        /// Whether the remote branch has everything the checkout has committed.
        async fn pushed(&self) -> bool {
            let mut tips = Vec::new();
            for rev in ["HEAD".to_string(), self.wt_ctx.branch_name.clone()] {
                let dir = match rev.as_str() {
                    "HEAD" => self.wt_ctx.checkout_path.clone(),
                    _ => self.home.join("remote.git"),
                };
                let out = crate::git::git_output(&dir, &["rev-parse", &rev]).await;
                tips.push(out.unwrap().stdout);
            }
            tips[0] == tips[1]
        }

        fn events(&self) -> String {
            let path = self.wt_ctx.minion_dir.join("events.jsonl");
            std::fs::read_to_string(path).unwrap_or_default()
        }

        /// Asks, and makes that look like it was `mins` minutes ago.
        async fn asked(&self, state: &mut MonitorLoopState, mins: i64) {
            let text = "A or B?\n\n**Default:** A";
            ask(state, &self.ctx(), text).await.unwrap();
            let question = state.question.as_mut().unwrap();
            question.asked_at = Some(Utc::now() - chrono::Duration::minutes(mins));
            save(state, &self.ctx()).await.unwrap();
        }

        async fn look(&self, state: &mut MonitorLoopState) -> Option<LoopAction> {
            wait_for_answer(state, &self.ctx()).await
        }

        /// Hands the PR comment `node_id` to the agent like the monitor does.
        async fn handle_comment(&self, state: &mut MonitorLoopState, node_id: &str) {
            let comment = serde_json::json!({
                "id": 0, "node_id": node_id, "body": "Please rename it",
                "user": {"login": "alice"}, "created_at": Utc::now(),
            });
            let comments = vec![serde_json::from_value(comment).unwrap()];
            let now = Utc::now();
            let action = handle_new_issue_comments(state, &self.ctx(), comments, now).await;
            assert!(matches!(action, LoopAction::Continue));
            assert_eq!(state.review_baseline, Some(now));
        }
    }

    pub(in super::super) fn new_state() -> MonitorLoopState {
        MonitorLoopState::new(Utc::now(), 8, PolicyMode::Observe)
    }

    fn ran_in_child(test: &str) -> bool {
        let test = format!("commands::fix::monitor::pr_question::tests::{test}");
        github::fake_gh::run_in_child(&test, &[]).is_some()
    }

    #[tokio::test]
    async fn test_question_pauses_pr_until_answered() {
        if ran_in_child("test_question_pauses_pr_until_answered") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent(&format!("{COMMIT}; {ASK}"));
        fx.handle_comment(&mut state, "IC_1").await;

        assert!(fx.prompts().contains("Questions you can still ask: 3"));
        let gh = fx.gh_calls();
        assert!(
            gh.contains("issue comment 9 --repo o/r --body <!-- gru:question minion_id=M001 n=1"),
            "{gh}"
        );
        assert!(gh.contains("\nA or B?\n"), "{gh}");
        let cancelled = gh.find("disablePullRequestAutoMerge").unwrap();
        assert!(cancelled < gh.find("gru:question ").unwrap(), "{gh}");
        assert!(fx.labelled());
        assert!(fx.pushed().await, "finished commits don't wait");
        let info = fx.info().await;
        assert_eq!(info.questions_asked, 1);
        assert_eq!(info.question_comment_id, None, "nothing asked on the issue");
        assert_eq!(info.pr_question, state.question);
        assert_eq!(state.question.as_ref().unwrap().comment_id, Some(10));

        // A restarted monitor goes on waiting, and puts a missing label back.
        let mut state = new_state();
        load("M001").await.unwrap().put_into(&mut state);
        std::fs::remove_file(fx.home.join("waiting")).unwrap();
        fx.add_comment(9, "OWNER", "Before the question");
        fx.add_comment(11, "NONE", "I'd say A");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert_eq!(fx.prompts(), "", "no maintainer answered");
        assert!(fx.labelled());

        // The agent fails on the answer: it waits for another one.
        fx.agent("echo draft >> file.txt; exit 7");
        fx.add_comment(12, "OWNER", "Take B");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert!(fx.prompts().contains("alice (OWNER) wrote:\n\n> Take B"));
        assert!(fx.gh_calls().contains("gru:resume-failed"));
        assert!(fx.labelled());
        let failed = fx.info().await.pr_question.unwrap().failed_answer;
        assert_eq!(failed, Some(12));
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert_eq!(fx.prompts(), "", "not again for the same answer");

        fx.agent(COMMIT);
        fx.add_comment(13, "OWNER", "B, and try again");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        let prompt = fx.prompts();
        assert!(prompt.contains("Your question was:\n\n> A or B?"));
        assert!(prompt.contains("> B, and try again"), "{prompt}");
        assert!(!prompt.contains("Before the question"), "{prompt}");
        assert!(!fx.labelled());
        assert!(fx.pushed().await);
        assert_eq!(state.question, None);
        assert!(fx.look(&mut state).await.is_none());
        let info = fx.info().await;
        assert_eq!(info.pr_question, None);
        assert_eq!(info.answered_comments, ["IC_12", "IC_13"]);

        // The answer isn't handled again as a new comment.
        fx.handle_comment(&mut state, "IC_13").await;
        assert_eq!(fx.prompts(), "");
        // Only maintainers answer; this one was background and is still to do.
        fx.handle_comment(&mut state, "IC_11").await;
        assert!(fx.prompts().contains("Please rename it"));
    }

    /// The answer can lead to another question, which counts too.
    #[tokio::test]
    async fn test_answer_can_lead_to_another_question() {
        if ran_in_child("test_answer_can_lead_to_another_question") {
            return;
        }
        let fx = Fixture::new(|info| info.questions_asked = 1).await;
        let mut state = new_state();
        fx.agent(ASK);
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");
        fx.look(&mut state).await;
        let info = fx.info().await;
        assert_eq!(info.questions_asked, 3);
        assert_eq!(info.pr_question.as_ref().unwrap().text, "A or B?");
        assert_eq!(info.pr_question, state.question);
        assert_eq!(info.answered_comments, ["IC_11"]);
        assert!(fx.labelled());

        // Merged by hand meanwhile.
        std::fs::write(fx.home.join("merged"), "").unwrap();
        let action = fx.look(&mut state).await;
        assert!(matches!(action, Some(LoopAction::Break)));
        assert!(matches!(state.terminal_result, Some(MonitorResult::Merged)));
        assert_eq!(fx.info().await.pr_question, None);
        assert!(!fx.labelled());
    }

    #[tokio::test]
    async fn test_question_over_the_limit_is_refused_once() {
        if ran_in_child("test_question_over_the_limit_is_refused_once") {
            return;
        }
        let fx = Fixture::new(|info| info.questions_asked = 3).await;
        let mut state = new_state();
        fx.agent(ASK);
        fx.handle_comment(&mut state, "IC_1").await;
        let prompts = fx.prompts();
        assert!(prompts.contains("Don't end your turn with a question"));
        assert_eq!(
            prompts
                .matches("You won't get an answer to your question")
                .count(),
            1
        );
        assert_eq!(state.question, None);
        assert!(!fx.gh_calls().contains("gru:question"));
        assert!(!fx.labelled());
    }

    fn goes_on(action: Option<LoopAction>) -> bool {
        matches!(action, Some(LoopAction::Continue))
    }

    /// Commits something to the remote branch that the checkout doesn't have.
    async fn push_from_elsewhere(fx: &Fixture, amend: bool) {
        let other = fx.home.join("other");
        let (dir, branch) = (other.to_str().unwrap(), &*fx.wt_ctx.branch_name);
        let remote = fx.home.join("remote.git");
        let clone = ["clone", "-q", "-b", branch, remote.to_str().unwrap(), dir];
        let out = crate::git::git_output(&fx.home, &clone).await.unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::write(other.join("other.txt"), "x").unwrap();
        let commit: &[&str] = match amend {
            true => &["commit", "-q", "--amend", "-m", "rewritten"],
            false => &["commit", "-qm", "other"],
        };
        for args in [&["add", "other.txt"][..], commit, &["push", "-qf"]] {
            let out = crate::git::git_output(&other, args).await.unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        }
    }

    #[tokio::test]
    async fn test_ci_fix_question_waits_for_answer() {
        if ran_in_child("test_ci_fix_question_waits_for_answer") {
            return;
        }
        let mut fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent(&format!("{COMMIT}; {ASK}"));
        let action = handle_failed_checks(&mut state, &fx.ctx(), 1).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.question.as_ref().unwrap().text, "A or B?");
        assert!(fx.labelled());
        assert!(fx.pushed().await);

        // The answer goes to the Minion's own session.
        fx.prompts();
        fx.agent(COMMIT);
        fx.add_comment(11, "OWNER", "Take B");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("> Take B"));
        assert_eq!(state.question, None);

        // Without that session nobody could use an answer.
        assert_eq!(questions_left_for_ci(&state, &fx.ctx()).await, 2);
        fx.wt_ctx.session_established = Some(false);
        assert_eq!(questions_left_for_ci(&state, &fx.ctx()).await, 0);
    }

    #[tokio::test]
    async fn test_unposted_question_is_not_asked_forever() {
        if ran_in_child("test_unposted_question_is_not_asked_forever") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        std::fs::write(fx.home.join("offline"), "").unwrap();
        fx.agent(ASK);

        // A response goes on without an answer.
        let mut state = new_state();
        fx.handle_comment(&mut state, "IC_1").await;
        let prompts = fx.prompts();
        assert_eq!(
            prompts
                .matches("You won't get an answer to your question")
                .count(),
            1
        );
        assert_eq!(state.question, None);
        assert!(!fx.labelled());

        // The next CI fix may not ask, so its attempts are limited as usual.
        handle_failed_checks(&mut state, &fx.ctx(), 1).await;
        assert!(state.ci_question_failed && !state.ci_escalated);
        handle_failed_checks(&mut state, &fx.ctx(), 1).await;
        assert!(state.ci_escalated);
        assert_eq!(state.question, None);
        assert_eq!(fx.info().await.questions_asked, 0);
    }

    /// Neither is the answer's fault, so the same one is passed on again.
    #[tokio::test]
    async fn test_interrupted_answer_is_kept() {
        if ran_in_child("test_interrupted_answer_is_kept") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");

        let test_pid = std::process::id();
        fx.agent(&format!("kill -INT {test_pid}; exit 130"));
        let action = fx.look(&mut state).await;
        assert!(matches!(action, Some(LoopAction::Break)));
        let info = fx.info().await;
        assert_eq!(info.pr_question.as_ref().unwrap().failed_answer, None);
        assert_eq!(info.pr_question, state.question);
        assert!(info.answered_comments.is_empty());
        assert!(fx.labelled());
        assert!(!fx.gh_calls().contains("gru:resume-failed"));
        fx.prompts();

        let target = crate::agent_quota::QuotaTarget::of(&fx.backend);
        let until = Utc::now() + chrono::Duration::hours(1);
        crate::agent_quota::record_pause(&target, until, "limit");
        fx.agent("");
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "", "the answer waits for the quota");
        assert!(state.question.is_some() && fx.labelled());
        let pauses = fx.home.join(".gru/state/agent_quota");
        std::fs::remove_dir_all(pauses).unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("> The first"));
        assert_eq!(state.question, None);
    }

    #[tokio::test]
    async fn test_failed_answer_run_keeps_replaced_session() {
        if ran_in_child("test_failed_answer_run_keeps_replaced_session") {
            return;
        }
        let mut fx = Fixture::new(|_| {}).await;
        fx.backend.assigns_session_id = true;
        fx.wt_ctx.session_established = Some(true);
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");
        let id = Uuid::new_v4();
        fx.agent(&format!("echo init:{id}; exit 7"));
        assert!(goes_on(fx.look(&mut state).await));
        assert!(state.question.is_some());
        assert_eq!(state.active_session(&fx.wt_ctx), (id, Some(true)));
    }

    #[tokio::test]
    async fn test_push_with_uncommitted_changes_and_open_question() {
        if ran_in_child("test_push_with_uncommitted_changes_and_open_question") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent(&format!("{COMMIT}; echo draft >> file.txt; {ASK}"));
        fx.handle_comment(&mut state, "IC_1").await;
        assert!(state.question.is_some());
        assert!(fx.pushed().await, "drafts don't hold back commits");

        // Others' commits can't be integrated underneath the draft.
        push_from_elsewhere(&fx, false).await;
        fx.agent(&format!(
            "git commit -qam work; echo draft >> file.txt; {ASK}"
        ));
        fx.add_comment(11, "OWNER", "The first");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(state.question.is_some());
        assert!(!fx.pushed().await);
        assert!(state.terminal_result.is_none());

        fx.agent("git commit -qam rest");
        fx.add_comment(12, "OWNER", "Yes");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.pushed().await);
    }

    /// The answer continues the work, so the comment isn't delivered again.
    #[tokio::test]
    async fn test_refused_push_with_question_keeps_comment_handled() {
        if ran_in_child("test_refused_push_with_question_keeps_comment_handled") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        push_from_elsewhere(&fx, true).await;
        fx.agent(&format!("{COMMIT}; {ASK}"));
        let comment = serde_json::json!({
            "id": 0, "node_id": "IC_1", "body": "Please rename it",
            "user": {"login": "alice"}, "created_at": Utc::now(),
        });
        let comments = vec![serde_json::from_value(comment).unwrap()];
        let now = Utc::now();
        let action = handle_new_issue_comments(&mut state, &fx.ctx(), comments, now).await;
        assert!(matches!(action, LoopAction::Break));
        let result = &state.terminal_result;
        assert!(matches!(result, Some(MonitorResult::PushRefused)));
        let info = fx.info().await;
        assert!(info.pr_question.is_some());
        assert_eq!(info.last_review_check_time, Some(now));
        assert_eq!(state.review_baseline, Some(now), "saved again on exit");
        let gh = fx.gh_calls();
        assert!(
            gh.contains("an answer alone doesn't continue the work"),
            "{gh}"
        );
    }

    /// The comment says that work is paused, so it has to be taken back.
    #[tokio::test]
    async fn test_unsaved_question_is_taken_back() {
        if ran_in_child("test_unsaved_question_is_taken_back") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        std::fs::write(fx.home.join("break_registry"), "").unwrap();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap_err();
        assert_eq!(state.question, None);
        assert!(!fx.labelled());
        let gh = fx.gh_calls();
        let (_, after) = gh.split_once("gru:question minion_id=M001").unwrap();
        assert!(after.contains("goes on without an answer"), "{gh}");
    }

    /// Looking for the answer every minute must not cost much.
    #[tokio::test]
    async fn test_waiting_polls_sparingly() {
        if ran_in_child("test_waiting_polls_sparingly") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        let mut calls = Vec::new();
        for _ in 0..3 {
            let _ = std::fs::remove_file(fx.home.join("gh.calls"));
            assert!(goes_on(fx.look(&mut state).await));
            calls.push(fx.gh_calls());
        }
        assert!(calls[0].lines().count() > 2, "{calls:?}");
        for later in &calls[1..] {
            let later: Vec<_> = later.lines().collect();
            assert_eq!(later.len(), 2, "the PR and the comments: {later:?}");
            assert!(
                later[1].contains("/comments?per_page=100&since=20"),
                "{later:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_waiting_ends_without_question_or_pr() {
        if ran_in_child("test_waiting_ends_without_question_or_pr") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        // Its ID isn't known, and its comment was deleted.
        state.question.as_mut().unwrap().comment_id = None;
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(state.question, None);
        assert_eq!(fx.info().await.pr_question, None);
        assert!(!fx.labelled());
        assert!(fx.gh_calls().contains("gru:question-missing"));

        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        std::fs::write(fx.home.join("closed"), "").unwrap();
        let action = fx.look(&mut state).await;
        assert!(matches!(action, Some(LoopAction::Break)));
        assert!(matches!(state.terminal_result, Some(MonitorResult::Closed)));
        assert_eq!(fx.info().await.pr_question, None);
        assert!(!fx.labelled());
    }

    #[tokio::test]
    async fn test_label_stays_until_answer_is_pushed() {
        if ran_in_child("test_label_stays_until_answer_is_pushed") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");
        fx.agent(&format!(
            "[ -f \"$HOME/waiting\" ] && : > \"$HOME/held\"; {COMMIT}"
        ));
        // Removing it fails at first, so the loop has to come back to it.
        std::fs::write(fx.home.join("keep_label"), "").unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.home.join("held").exists(), "labelled during the run");
        assert_eq!(state.question, None);
        assert!(fx.labelled() && fx.info().await.waiting_label_left);
        std::fs::remove_file(fx.home.join("keep_label")).unwrap();

        // Also after a restart.
        let mut state = new_state();
        load("M001").await.unwrap().put_into(&mut state);
        assert!(fx.look(&mut state).await.is_none());
        assert!(!fx.labelled() && !fx.info().await.waiting_label_left);

        // A refused push keeps it.
        ask(&mut state, &fx.ctx(), "And now?").await.unwrap();
        push_from_elsewhere(&fx, true).await;
        fx.add_comment(12, "OWNER", "The second");
        let action = fx.look(&mut state).await;
        assert!(matches!(action, Some(LoopAction::Break)));
        assert_eq!(fx.info().await.pr_question, None);
        assert!(fx.labelled() && fx.info().await.waiting_label_left);
    }

    /// An answer that was dealt with isn't dealt with again after a restart, so
    /// nothing else happens until that is saved.
    #[tokio::test]
    async fn test_handled_answer_is_saved_first() {
        if ran_in_child("test_handled_answer_is_saved_first") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");
        let registry = fx.home.join(".gru/state/minions.json");
        let saved = std::fs::read(&registry).unwrap();
        fx.agent("echo broken > \"$HOME/.gru/state/minions.json\"");
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(state.question, None);
        assert!(state.question_unsaved && fx.labelled());

        // Not known whether a question is open.
        std::fs::write(&registry, "broken").unwrap();
        assert!(load("M001").await.is_err());

        std::fs::write(&registry, saved).unwrap();
        assert!(fx.info().await.pr_question.is_some());
        assert!(fx.look(&mut state).await.is_none());
        let info = fx.info().await;
        assert_eq!(info.pr_question, None);
        assert_eq!(info.answered_comments, ["IC_11"]);
        assert!(!state.question_unsaved && !fx.labelled());
    }

    /// Without knowing whether a question is open, nothing is done on the PR.
    #[tokio::test]
    async fn test_unreadable_registry_stops_monitoring() {
        if ran_in_child("test_unreadable_registry_stops_monitoring") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        std::fs::write(fx.home.join(".gru/state/minions.json"), "broken").unwrap();
        fx.agent("");
        let budget = Duration::from_secs(20);
        let monitor = monitor_pr_lifecycle(
            &fx.backend,
            &fx.issue_ctx,
            &fx.wt_ctx,
            "9",
            None,
            None,
            Duration::from_secs(7200),
        );
        let result = tokio::time::timeout(budget, monitor).await;
        assert!(result.expect("stops").is_none());
        assert_eq!(fx.prompts(), "");
    }

    #[tokio::test]
    async fn test_slow_look_can_be_interrupted() {
        if ran_in_child("test_slow_look_can_be_interrupted") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        std::fs::write(fx.home.join("slow"), "").unwrap();
        let limit = Duration::from_secs(20);

        // Monitoring time runs out during the look.
        let mut ctx = fx.ctx();
        ctx.monitor_timeout = state.monitor_start.elapsed() + Duration::from_millis(300);
        let look = tokio::time::timeout(limit, wait_for_answer(&mut state, &ctx)).await;
        assert!(goes_on(look.expect("bounded")));

        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let pid = std::process::id().to_string();
            let mut kill = tokio::process::Command::new("kill");
            kill.args(["-INT", &pid]).status().await.unwrap();
        });
        let look = tokio::time::timeout(limit, fx.look(&mut state)).await;
        assert!(matches!(
            look.expect("interrupted"),
            Some(LoopAction::Break)
        ));
        assert!(state.question.is_some());
        assert_eq!(fx.info().await.pr_question, state.question);
    }

    #[tokio::test]
    async fn test_saving_a_posted_question_is_retried() {
        if ran_in_child("test_saving_a_posted_question_is_retried") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        std::fs::write(fx.home.join("break_registry_once"), "").unwrap();
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        assert!(state.question.is_some());
        assert_eq!(fx.info().await.pr_question, state.question);
        assert!(!fx.gh_calls().contains("goes on without an answer"));
    }

    #[tokio::test]
    async fn test_unanswered_question_times_out() {
        if ran_in_child("test_unanswered_question_times_out") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent(&format!(
            "[ -f \"$HOME/waiting\" ] && : > \"$HOME/held\"; {COMMIT}"
        ));
        fx.asked(&mut state, 29).await;
        assert!(fx.gh_calls().contains("within 30 min"));
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "", "not yet");

        fx.asked(&mut state, 31).await;
        fx.add_comment(11, "NONE", "I'd say B");
        let config = fx.home.join(".gru/config.toml");
        std::fs::write(&config, "[agent]\nquestion_timeout = \"none\"\n").unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "", "turned off");
        std::fs::remove_file(&config).unwrap();

        // The answer may have been given in `gru attach`.
        state.question.as_mut().unwrap().other_input = true;
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "");
        state.question.as_mut().unwrap().other_input = false;
        assert!(!fx.gh_calls().contains("gru:no-answer"));

        // Not without saying so on the PR.
        std::fs::write(fx.home.join("offline"), "").unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "");
        assert!(state.question.is_some() && fx.labelled());
        assert!(!fx.events().contains("no_answer"));
        std::fs::remove_file(fx.home.join("offline")).unwrap();
        std::fs::remove_file(fx.home.join("gh.calls")).unwrap();

        assert!(goes_on(fx.look(&mut state).await));
        let prompt = fx.prompts();
        assert!(prompt.contains("Nobody answered it. Go ahead"), "{prompt}");
        assert!(prompt.contains("the decision in a reply on the PR."));
        assert!(!prompt.contains("I'd say B"), "by an outsider: {prompt}");
        let gh = fx.gh_calls();
        assert_eq!(gh.matches("<!-- gru:no-answer").count(), 1, "{gh}");
        assert!(gh.contains("No answer after 31 min; proceeding with the default:\n\n> A\n"));
        assert!(gh.contains("comment on this PR"), "{gh}");
        assert_eq!(fx.events().matches("no_answer").count(), 1);
        assert!(fx.home.join("held").exists(), "labelled during the run");
        assert!(!fx.labelled());
        assert!(fx.pushed().await);
        let info = fx.info().await;
        assert_eq!((info.pr_question, state.question), (None, None));
        assert!(info.answered_comments.is_empty(), "nobody answered");
    }

    #[tokio::test]
    async fn test_question_times_out_once() {
        if ran_in_child("test_question_times_out_once") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.asked(&mut state, 31).await;
        // An earlier run was interrupted after it said so on the PR.
        fx.add_comment(11, "OWNER", "<!-- gru:no-answer minion_id=M001 n=1 -->\n");
        fx.agent("exit 7");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("Nobody answered it. Go ahead"));
        let gh = fx.gh_calls();
        assert!(!gh.contains("gru:no-answer"), "{gh}");
        assert!(gh.contains("gru:resume-failed") && fx.labelled());
        let failed = fx.info().await.pr_question.unwrap().failed_answer;
        assert_eq!(failed, Some(10), "the question");
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "");

        fx.agent("");
        fx.add_comment(12, "OWNER", "Take B");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("> Take B"));
        assert_eq!(state.question, None);
        assert_eq!(fx.gh_calls().matches("gru:late-answer").count(), 1);
    }

    /// The PR says so only once, also if the agent needs a second answer.
    #[tokio::test]
    async fn test_late_answer_is_reported_once() {
        if ran_in_child("test_late_answer_is_reported_once") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.asked(&mut state, 31).await;
        fx.add_comment(11, "OWNER", "<!-- gru:no-answer minion_id=M001 n=1 -->\n");
        fx.add_comment(12, "OWNER", "Take B");
        fx.add_comment(13, "OWNER", "<!-- gru:late-answer minion_id=M001 n=1 -->\n");
        fx.agent("");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("> Take B"));
        assert!(!fx.gh_calls().contains("gru:late-answer"));
    }

    #[tokio::test]
    async fn test_answer_beats_timed_out_run() {
        if ran_in_child("test_answer_beats_timed_out_run") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        fx.agent("");
        // Posted while Gru posts its own comment, or before that.
        for (n, late) in [true, false].into_iter().enumerate() {
            let mut state = new_state();
            std::fs::write(fx.home.join("comments"), "").unwrap();
            fx.asked(&mut state, 31).await;
            fx.add_comment(11, "OWNER", "Take B");
            if late {
                std::fs::rename(fx.home.join("comments"), fx.home.join("late")).unwrap();
                std::fs::write(fx.home.join("comments"), "").unwrap();
            }
            assert!(goes_on(fx.look(&mut state).await));
            let prompt = fx.prompts();
            assert!(prompt.contains("> Take B"), "{prompt}");
            assert!(!prompt.contains("Nobody answered"), "{prompt}");
            assert_eq!(state.question, None);
            assert_eq!(state.answered_comments, ["IC_11"], "{n}");
            assert!(!fx.events().contains("no_answer"));
            // The first round's comments: the assumption, and its correction.
            let gh = fx.gh_calls();
            assert_eq!(gh.matches("gru:no-answer").count(), 1, "{gh}");
            assert_eq!(gh.matches("gru:late-answer").count(), 1, "{gh}");
        }
    }

    #[tokio::test]
    async fn test_no_default_after_the_deadline() {
        if ran_in_child("test_no_default_after_the_deadline") {
            return;
        }
        let fx = Fixture::new(|info| {
            info.timeout_deadline = Some(Utc::now() - chrono::Duration::minutes(1));
        })
        .await;
        let mut state = new_state();
        fx.agent("");
        fx.asked(&mut state, 31).await;
        assert!(!fx.gh_calls().contains("within 30 min"));
        for _ in 0..2 {
            assert!(goes_on(fx.look(&mut state).await));
        }
        assert_eq!(fx.prompts(), "");
        let gh = fx.gh_calls();
        assert_eq!(gh.matches("has run out of time").count(), 1, "{gh}");
        assert!(!gh.contains("gru:no-answer"), "{gh}");
        assert!(fx.labelled());
        assert_eq!(fx.info().await.pr_question, state.question);

        fx.add_comment(11, "OWNER", "Take B");
        assert!(goes_on(fx.look(&mut state).await));
        assert!(fx.prompts().contains("> Take B"));
    }

    /// Posting the assumption can take long.
    #[tokio::test]
    async fn test_deadline_passes_while_posting() {
        if ran_in_child("test_deadline_passes_while_posting") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.asked(&mut state, 31).await;
        // The registry as it is after the deadline, put in place by the post.
        let registry = fx.home.join(".gru/state/minions.json");
        let before = std::fs::read(&registry).unwrap();
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.timeout_deadline = Some(Utc::now() - chrono::Duration::minutes(1));
            })
        })
        .await
        .unwrap();
        std::fs::rename(&registry, fx.home.join("late_registry")).unwrap();
        std::fs::write(&registry, before).unwrap();

        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(fx.prompts(), "");
        let gh = fx.gh_calls();
        assert_eq!(gh.matches("<!-- gru:no-answer").count(), 1, "{gh}");
        assert_eq!(gh.matches("gru:question-expired").count(), 1, "{gh}");
        assert!(state.question.is_some() && fx.labelled());
    }

    /// The PR has the assumption already, and an answer comes in after the first
    /// look at the comments.
    #[tokio::test]
    async fn test_answer_beats_repeated_run() {
        if ran_in_child("test_answer_beats_repeated_run") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent("");
        fx.asked(&mut state, 31).await;
        fx.add_comment(11, "OWNER", "<!-- gru:no-answer minion_id=M001 n=1 -->\n");
        let comments = fx.home.join("comments");
        let before = std::fs::read(&comments).unwrap();
        fx.add_comment(12, "OWNER", "Take B");
        std::fs::rename(&comments, fx.home.join("after_list")).unwrap();
        std::fs::write(&comments, before).unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        let prompt = fx.prompts();
        assert!(prompt.contains("> Take B"), "{prompt}");
        assert!(!prompt.contains("Nobody answered"), "{prompt}");
    }

    /// The Lab may wake the Minion again after an attempt that ended in waiting.
    #[tokio::test]
    async fn test_waiting_gives_back_attempts() {
        if ran_in_child("test_waiting_gives_back_attempts") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent("exit 7");
        fx.asked(&mut state, 31).await;
        // First the assumption can't be posted, then the agent fails.
        for offline in [true, false] {
            let path = fx.home.join("offline");
            if offline {
                std::fs::write(&path, "").unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            with_registry(|reg| reg.update("M001", |info| info.attempt_count = 1))
                .await
                .unwrap();
            assert!(goes_on(fx.look(&mut state).await));
            assert_eq!(fx.prompts().is_empty(), offline);
            let mut info = fx.info().await;
            assert!(info.pr_question.is_some());
            info.set_phase(minion_registry::OrchestrationPhase::Completed);
            let minions = [("M001".to_string(), info)];
            let candidates = crate::commands::lab::find_wake_candidates(&minions, 1);
            assert_eq!(candidates, ["M001"], "offline: {offline}");
        }
    }

    /// GitHub may accept a comment although posting it seems to fail.
    #[tokio::test]
    async fn test_deadline_notice_is_not_repeated_after_an_error() {
        if ran_in_child("test_deadline_notice_is_not_repeated_after_an_error") {
            return;
        }
        let fx = Fixture::new(|info| {
            info.timeout_deadline = Some(Utc::now() - chrono::Duration::minutes(1));
        })
        .await;
        let mut state = new_state();
        fx.asked(&mut state, 31).await;
        let attempts = || fx.gh_calls().matches("gru:question-expired").count();
        std::fs::write(fx.home.join("offline"), "").unwrap();
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(attempts(), 1);
        assert_eq!(state.question.as_ref().unwrap().failed_answer, None);
        std::fs::remove_file(fx.home.join("offline")).unwrap();

        let notice = question::expired_on_pr_comment("M001", Some(1));
        fx.add_comment(11, "OWNER", &notice);
        assert!(goes_on(fx.look(&mut state).await));
        assert_eq!(attempts(), 1, "it is there");
        let info = fx.info().await;
        assert_eq!(info.pr_question.unwrap().failed_answer, Some(10));
        assert_eq!(fx.prompts(), "");
    }
}
