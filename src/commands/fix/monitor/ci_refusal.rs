//! CI jobs that GitHub refuses to start because of the account's billing.
//!
//! No agent can fix that, so the PR gets one comment with GitHub's reason, and it
//! and the issue are labelled `gru:blocked`. The monitor then looks now and then
//! whether the jobs have been rerun; it doesn't rerun them itself. Once they pass,
//! the labels go away, and if they really fail, the usual CI fix starts. If the
//! monitor's time runs out first, the Lab does this (see [`settle_unmonitored`]).

use super::*;
use crate::ci::{CiRefused, PrChecks};
use crate::minion_registry::with_registry;

/// How long to wait before the next look, in [`MONITOR_SLEEP_UNIT`]s. People fix
/// billing, and it stops every PR of the account, so there's no hurry.
const REFUSED_POLL_UNITS: u32 = 300;

/// Whether the registry says that a refusal was reported and isn't over.
pub(super) async fn load(minion_id: &str) -> bool {
    match question::load_info(minion_id).await {
        Ok(info) => info.ci_refused,
        Err(e) => {
            log::warn!("⚠️  Failed to check for refused CI jobs: {e:#}");
            false
        }
    }
}

async fn save(minion_id: &str, refused: bool) -> Result<()> {
    // Usually done already, which saves writing the registry at each look.
    if matches!(question::load_info(minion_id).await, Ok(info) if info.ci_refused == refused) {
        return Ok(());
    }
    let mid = minion_id.to_string();
    with_registry(move |reg| reg.update(&mid, |info| info.ci_refused = refused))
        .await
        .context("Failed to record refused CI jobs in the registry")
}

fn refusal_comment(refusal: &CiRefused, minion_id: &str) -> String {
    let quoted: String = refusal
        .message
        .lines()
        .map(|line| format!("> {line}\n"))
        .collect();
    let detail = format!(
        "GitHub didn't start the CI job **{}**:\n\n{quoted}\n\
         This isn't a problem with the code, so Gru isn't trying to fix it. The billing \
         settings of the account that owns this repository need attention.\n\n\
         Once that is done, rerun the failed checks. Gru then continues by itself and \
         removes `{}`.\n",
        refusal.check,
        crate::labels::BLOCKED
    );
    crate::progress_comments::format_escalation_comment(
        "GitHub refused to run CI",
        &detail,
        minion_id,
    )
}

/// Posts the comment on the PR.
async fn report(
    issue: &IssueContext,
    pr_num: u64,
    minion_id: &str,
    refusal: &CiRefused,
) -> Result<()> {
    let body = refusal_comment(refusal, minion_id);
    ci::post_pr_comment(&issue.host, &issue.owner, &issue.repo, pr_num, &body).await
}

/// Labels the PR and the issue `gru:blocked`. Can be repeated.
async fn label(issue: &IssueContext, pr_num: u64) -> Result<()> {
    let (host, owner, repo) = (&*issue.host, &*issue.owner, &*issue.repo);
    let pr = ci::add_blocked_label(host, owner, repo, pr_num).await;
    if let Some(issue_num) = issue.issue_num {
        github::mark_issue_blocked_via_cli(host, owner, repo, issue_num).await?;
    }
    pr
}

/// [`report`]s and [`label`]s a refusal for a Minion without a PR monitor, unless it
/// was already. Nothing here tries again if the labels fail.
pub(super) async fn report_unmonitored(
    issue: &IssueContext,
    pr_num: u64,
    minion_id: &str,
    refusal: &CiRefused,
) {
    if load(minion_id).await {
        return;
    }
    let reported = async {
        report(issue, pr_num, minion_id, refusal).await?;
        save(minion_id, true).await?;
        label(issue, pr_num).await
    };
    if let Err(e) = reported.await {
        log::warn!("⚠️  Failed to report refused CI jobs on PR #{pr_num}: {e:#}");
    }
}

/// Reports `refusal` unless that was done already, and waits before the next look.
pub(super) async fn hold(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    refusal: &CiRefused,
) -> LoopAction {
    println!("💳 PR #{}: {refusal}", ctx.pr_number);
    let Ok(pr_num) = ctx.pr_number.parse() else {
        return wait(state, ctx).await;
    };
    if !state.ci_refused {
        match report(ctx.issue_ctx, pr_num, &ctx.wt_ctx.minion_id, refusal).await {
            Ok(()) => state.ci_refused = true,
            Err(e) => log::warn!("⚠️  Failed to report that, trying again later: {e:#}"),
        }
    }
    if state.ci_refused && !state.ci_refusal_labelled {
        match label(ctx.issue_ctx, pr_num).await {
            Ok(()) => state.ci_refusal_labelled = true,
            Err(e) => log::warn!("⚠️  Failed to set the labels, trying again later: {e:#}"),
        }
    }
    if state.ci_refused {
        if let Err(e) = save(&ctx.wt_ctx.minion_id, true).await {
            log::warn!("⚠️  {e:#}; trying again");
        }
        pr_question::refund_attempts(&ctx.wt_ctx.minion_id).await;
    }
    wait(state, ctx).await
}

async fn wait(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    sleep_with_timeout(MONITOR_SLEEP_UNIT * REFUSED_POLL_UNITS, state, ctx)
        .await
        .unwrap_or(LoopAction::Continue)
}

/// The outer error says how the loop goes on if monitoring is interrupted or its
/// time runs out: a look can wait long for a rate limit.
async fn look(
    state: &MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Result<Result<PrChecks>, LoopAction> {
    let left = ctx
        .monitor_timeout
        .saturating_sub(state.monitor_start.elapsed());
    pr_question::bounded(ctx, left, async {
        let issue = ctx.issue_ctx;
        let pr_num = ctx.pr_number.parse().context("Bad PR number")?;
        ci::look_at_pr_checks(&issue.host, &issue.owner, &issue.repo, pr_num).await
    })
    .await
}

/// For failed checks: [`hold`]s the PR if GitHub refused to start one. `None` if
/// they need a fix, or if that can't be told.
pub(super) async fn hold_if_refused(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    let checks = match look(state, ctx).await {
        Ok(checks) => checks,
        Err(action) => return Some(action),
    };
    match checks {
        Ok(PrChecks::Refused(refusal)) => Some(hold(state, ctx, &refusal).await),
        Ok(PrChecks::Failed) => {
            if state.ci_refused && !state.ci_escalated {
                clear(state, ctx).await;
            } else if state.ci_refused {
                // The labels stay for the failure that was escalated before.
                match save(&ctx.wt_ctx.minion_id, false).await {
                    Ok(()) => {
                        state.ci_refused = false;
                        state.ci_refusal_labelled = false;
                    }
                    Err(e) => log::warn!("⚠️  {e:#}; trying again"),
                }
            }
            None
        }
        // Being rerun, or passed meanwhile.
        Ok(PrChecks::Pending | PrChecks::Passed) if state.ci_refused => {
            Some(wait(state, ctx).await)
        }
        Ok(_) => None,
        Err(e) => {
            log::warn!("⚠️  Failed to check why CI failed: {e:#}");
            // Without news, the refusal stands.
            if state.ci_refused {
                Some(wait(state, ctx).await)
            } else {
                None
            }
        }
    }
}

/// Ends a reported refusal if the checks pass now. `Some` if monitoring was
/// interrupted or its time ran out.
pub(super) async fn clear_if_passed(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    if !state.ci_refused {
        return None;
    }
    match look(state, ctx).await {
        Ok(Ok(PrChecks::Passed)) => clear(state, ctx).await,
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!("⚠️  Failed to look for rerun checks: {e:#}"),
        Err(action) => return Some(action),
    }
    None
}

/// Ends a reported refusal. If the labels can't be removed, `state` keeps it, and a
/// later look tries again.
pub(super) async fn clear(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    let issue = ctx.issue_ctx;
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let cleared = async {
        let pr_num = ctx.pr_number.parse().context("Bad PR number")?;
        unblock(repo, pr_num, issue.issue_num, &ctx.wt_ctx.minion_id).await
    };
    match cleared.await {
        Ok(()) => {
            println!(
                "✅ PR #{} no longer waits for refused CI jobs",
                ctx.pr_number
            );
            state.ci_refused = false;
            state.ci_refusal_labelled = false;
            // These go with the labels.
            state.ci_escalated = false;
            state.issue_was_blocked = false;
        }
        Err(e) => log::warn!("⚠️  Failed to unblock PR #{}: {e:#}", ctx.pr_number),
    }
}

/// Removes `gru:blocked` and forgets the refusal. The issue goes back to
/// `gru:done`, which it had since the PR was opened.
async fn unblock(
    repo: (&str, &str, &str),
    pr_num: u64,
    issue_num: Option<u64>,
    minion_id: &str,
) -> Result<()> {
    let (host, owner, name) = repo;
    github::remove_blocked_label_from_pr(host, owner, name, pr_num).await?;
    if let Some(issue_num) = issue_num {
        github::mark_issue_done_via_cli(host, owner, name, issue_num).await?;
    }
    save(minion_id, false).await
}

/// For a Minion with a reported refusal and no running monitor: removes
/// `gru:blocked` if the checks pass now or the PR is `merged`. Returns whether they
/// really failed, so that the Minion has something to fix.
pub(crate) async fn settle_unmonitored(
    repo: (&str, &str, &str),
    pr_number: &str,
    issue_num: Option<u64>,
    minion_id: &str,
    merged: bool,
) -> Result<bool> {
    let pr_num = pr_number.parse().context("Bad PR number")?;
    if merged {
        unblock(repo, pr_num, issue_num, minion_id).await?;
        return Ok(false);
    }
    let checks = ci::look_at_pr_checks(repo.0, repo.1, repo.2, pr_num).await?;
    if checks == PrChecks::Passed {
        unblock(repo, pr_num, issue_num, minion_id).await?;
    }
    Ok(checks == PrChecks::Failed)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::pr_question::tests::{new_state, Fixture};
    use super::*;

    /// A `gh` where the PR's check is as the file `ci` says.
    const GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
read -r ci < "$HOME/ci"
case "$*" in
    "pr comment"*) if [ -f "$HOME/offline" ]; then echo "HTTP 403" >&2; exit 1; fi ;;
    *--add-label" "gru:blocked*) if [ -f "$HOME/no_labels" ]; then echo "HTTP 403" >&2; exit 1; fi ;;
    *--remove-label*) if [ -f "$HOME/offline" ]; then echo "HTTP 403" >&2; exit 1; fi ;;
    "pr view"*headRefOid*) echo abc ;;
    "issue view"*) echo '{"title":"t","body":"","state":"OPEN","labels":[{"name":"gru:blocked"}]}' ;;
    *check-runs/5/annotations*)
        case "$ci" in
            refused) echo '[{"message":"The job was not started because of a billing issue."}]' ;;
            unreadable) echo "HTTP 403" >&2; exit 1 ;;
            *) echo '[]' ;;
        esac ;;
    *check-runs*)
        status=completed; result=failure
        at=2026-01-01T00:00:00Z
        [ "$ci" = passed ] && result=success
        [ "$ci" = just_passed ] && result=success && at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
        [ "$ci" = rerunning ] && status=in_progress
        echo '{"id":5,"name":"test","status":"'$status'","conclusion":"'$result'","completed_at":"'$at'"}' ;;
    *statusCheckRollup*) echo '{}' ;;
    *pulls/9*) echo '{"state":"open","merged":false,"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z","labels":[]}' ;;
esac
"#;

    fn ran_in_child(test: &str) -> bool {
        let test = format!("commands::fix::monitor::ci_refusal::tests::{test}");
        github::fake_gh::run_in_child(&test, &[]).is_some()
    }

    async fn fixture() -> Fixture {
        let fx = Fixture::new(|info| info.attempt_count = 2).await;
        std::fs::write(fx.home.join("gh"), GH).unwrap();
        fx.agent("exit 0");
        fx
    }

    fn set_ci(fx: &Fixture, ci: &str) {
        std::fs::write(fx.home.join("ci"), format!("{ci}\n")).unwrap();
    }

    async fn failed_checks(fx: &Fixture, state: &mut MonitorLoopState) {
        let action = handle_failed_checks(state, &fx.ctx(), 1).await;
        assert!(matches!(action, LoopAction::Continue));
    }

    fn comments(fx: &Fixture) -> usize {
        fx.gh_calls().matches("pr comment 9 ").count()
    }

    #[tokio::test]
    async fn test_refusal_is_reported_once_and_cleared_when_checks_pass() {
        if ran_in_child("test_refusal_is_reported_once_and_cleared_when_checks_pass") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        set_ci(&fx, "refused");

        // Tries again if the comment can't be posted.
        std::fs::write(fx.home.join("offline"), "").unwrap();
        failed_checks(&fx, &mut state).await;
        assert!(!state.ci_refused && !fx.info().await.ci_refused);
        std::fs::remove_file(fx.home.join("offline")).unwrap();
        std::fs::remove_file(fx.home.join("gh.calls")).unwrap();

        failed_checks(&fx, &mut state).await;
        failed_checks(&fx, &mut state).await;
        let info = fx.info().await;
        assert!(info.ci_refused);
        assert_eq!(info.attempt_count, 0, "the Lab may still wake the Minion");
        // Nor does a restarted monitor repeat it.
        let mut state = new_state();
        state.ci_refused = load("M001").await;
        for ci in ["refused", "unreadable", "rerunning", "just_passed"] {
            set_ci(&fx, ci);
            failed_checks(&fx, &mut state).await;
            clear_if_passed(&mut state, &fx.ctx()).await;
            assert!(state.ci_refused, "{ci}");
        }
        assert_eq!(comments(&fx), 1);
        let gh = fx.gh_calls();
        assert!(
            gh.contains("\n> The job was not started because of a billing issue.\n"),
            "{gh}"
        );
        assert!(gh.contains("The billing settings of the account"), "{gh}");
        assert!(gh.contains("pr edit 9 --repo o/r --add-label gru:blocked"));
        assert!(gh.contains("issue edit 42 --repo o/r --add-label gru:blocked"));
        for rerun in ["run rerun", "/rerun", "/rerequest"] {
            assert!(!gh.contains(rerun), "{gh}");
        }
        assert_eq!(fx.prompts(), "");
        assert!(!state.ci_escalated);

        // The labels have to go, so that is tried again too.
        set_ci(&fx, "passed");
        std::fs::write(fx.home.join("offline"), "").unwrap();
        clear_if_passed(&mut state, &fx.ctx()).await;
        assert!(state.ci_refused && fx.info().await.ci_refused);
        std::fs::remove_file(fx.home.join("offline")).unwrap();
        clear_if_passed(&mut state, &fx.ctx()).await;
        assert!(!state.ci_refused && !fx.info().await.ci_refused);
        let gh = fx.gh_calls();
        assert!(gh.contains("pr edit 9 --repo o/r --remove-label gru:blocked"));
        assert!(
            gh.contains("issue edit 42 --repo o/r --add-label gru:done --remove-label gru:blocked"),
            "{gh}"
        );

        // A later refusal is a new one.
        set_ci(&fx, "refused");
        failed_checks(&fx, &mut state).await;
        assert_eq!(comments(&fx), 2);
    }

    #[tokio::test]
    async fn test_real_failure_after_refusal_is_fixed() {
        if ran_in_child("test_real_failure_after_refusal_is_fixed") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        set_ci(&fx, "refused");
        failed_checks(&fx, &mut state).await;
        assert_eq!(fx.prompts(), "");

        set_ci(&fx, "failed");
        failed_checks(&fx, &mut state).await;
        assert_ne!(fx.prompts(), "");
        assert!(!state.ci_refused && !fx.info().await.ci_refused);
        assert!(state.ci_escalated, "the agent used up its attempts");
    }

    /// A person pushes a fix after an escalation, and GitHub refuses to run CI.
    #[tokio::test]
    async fn test_refusal_after_escalated_failure() {
        if ran_in_child("test_refusal_after_escalated_failure") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        state.ci_escalated = true;
        state.issue_was_blocked = true;
        for _ in 0..2 {
            set_ci(&fx, "refused");
            failed_checks(&fx, &mut state).await;
            assert!(state.ci_refused);
            // Still that failure: it stays escalated and labelled.
            set_ci(&fx, "failed");
            failed_checks(&fx, &mut state).await;
            assert!(!state.ci_refused && state.ci_escalated);
        }
        assert!(!fx.gh_calls().contains("--remove-label gru:blocked"));

        set_ci(&fx, "refused");
        failed_checks(&fx, &mut state).await;
        set_ci(&fx, "passed");
        clear_if_passed(&mut state, &fx.ctx()).await;
        assert!(!state.ci_refused && !state.ci_escalated && !state.issue_was_blocked);
        assert!(fx
            .gh_calls()
            .contains("pr edit 9 --repo o/r --remove-label gru:blocked"));
        assert_eq!(fx.prompts(), "");
    }

    /// The comment is posted only once, but missing labels are tried again.
    #[tokio::test]
    async fn test_failed_labels_are_retried() {
        if ran_in_child("test_failed_labels_are_retried") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        set_ci(&fx, "refused");
        std::fs::write(fx.home.join("no_labels"), "").unwrap();
        failed_checks(&fx, &mut state).await;
        assert!(state.ci_refused && !state.ci_refusal_labelled);
        std::fs::remove_file(fx.home.join("no_labels")).unwrap();
        for _ in 0..2 {
            failed_checks(&fx, &mut state).await;
            assert!(state.ci_refusal_labelled);
        }
        let gh = fx.gh_calls();
        for target in ["pr edit 9", "issue edit 42"] {
            let add = format!("{target} --repo o/r --add-label gru:blocked");
            assert_eq!(gh.matches(&add).count(), 2, "{gh}");
        }
        assert_eq!(comments(&fx), 1);
    }

    /// As after a fix was pushed: the fix loop itself runs into the refusal.
    #[tokio::test]
    async fn test_refusal_in_fix_loop_is_reported() {
        if ran_in_child("test_refusal_in_fix_loop_is_reported") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        set_ci(&fx, "refused");
        let action = fix_ci(&mut state, &fx.ctx()).await;
        assert!(matches!(action, LoopAction::Continue));
        assert!(state.ci_refused && !state.ci_escalated);
        assert_eq!(comments(&fx), 1);
        assert_eq!(fx.prompts(), "");
    }

    #[tokio::test]
    async fn test_refusal_without_monitor_is_reported_once() {
        if ran_in_child("test_refusal_without_monitor_is_reported_once") {
            return;
        }
        let fx = fixture().await;
        set_ci(&fx, "refused");
        let refusal = CiRefused {
            check: "test".to_string(),
            message: "The job was not started because of billing.".to_string(),
        };
        for _ in 0..2 {
            report_unmonitored(fx.ctx().issue_ctx, 9, "M001", &refusal).await;
        }
        assert!(fx.info().await.ci_refused);
        assert_eq!(comments(&fx), 1);
    }
}
