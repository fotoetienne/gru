//! CI jobs that GitHub refuses to start because of the account's billing.
//!
//! No agent can fix that, so the PR gets one comment with GitHub's reason, and it
//! and the issue are labelled `gru:blocked`. The monitor then looks now and then
//! whether the jobs have been rerun; it doesn't rerun them itself. Once they pass,
//! the labels go away, and if they really fail, the usual CI fix starts. If no
//! monitor runs, the Lab does this (see [`settle_unmonitored`]).
//!
//! The refusal is in the registry ([`CiRefusal`]) before anything is posted, along
//! with what was done about it, so whoever looks next does what is missing.

use super::*;
use crate::ci::{CiRefused, PrChecks};
use crate::minion_registry::{with_registry, CiRefusal};

/// How long to wait before the next look, in [`MONITOR_SLEEP_UNIT`]s. People fix
/// billing, and it stops every PR of the account, so there's no hurry.
const REFUSED_POLL_UNITS: u32 = 300;

/// The refusal in the registry that isn't over, if there is one.
pub(super) async fn load(minion_id: &str) -> Option<CiRefusal> {
    match question::load_info(minion_id).await {
        Ok(info) => info.ci_refusal,
        Err(e) => {
            log::warn!("⚠️  Failed to check for refused CI jobs: {e:#}");
            None
        }
    }
}

async fn save(minion_id: &str, refusal: Option<&CiRefusal>) -> Result<()> {
    // Usually done already, which saves writing the registry at each look.
    if matches!(question::load_info(minion_id).await, Ok(info) if info.ci_refusal.as_ref() == refusal)
    {
        return Ok(());
    }
    let mid = minion_id.to_string();
    let refusal = refusal.cloned();
    with_registry(move |reg| reg.update(&mid, |info| info.ci_refusal = refusal))
        .await
        .context("Failed to record refused CI jobs in the registry")
}

fn refusal_comment(refusal: &CiRefusal, minion_id: &str) -> String {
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

/// The refusal to go on with: `known` or the one in the registry if there is one,
/// as it says what was done already. An error if the registry can't be read.
async fn open(
    known: Option<CiRefusal>,
    minion_id: &str,
    refusal: &CiRefused,
    fix_runs: u32,
) -> Result<CiRefusal> {
    let known = match known {
        Some(known) => Some(known),
        None => question::load_info(minion_id).await?.ci_refusal,
    };
    let mut open = known.unwrap_or_else(|| CiRefusal {
        check: refusal.check.clone(),
        message: refusal.message.clone(),
        ..Default::default()
    });
    open.fix_runs = open.fix_runs.max(fix_runs);
    open.failed = false;
    Ok(open)
}

/// Records the refusal, and comments on the PR and sets the labels unless that was
/// done already. After an error, calling it again does the rest.
async fn report(
    repo: (&str, &str, &str),
    pr_num: u64,
    issue_num: Option<u64>,
    minion_id: &str,
    refusal: &mut CiRefusal,
) -> Result<()> {
    let (host, owner, name) = repo;
    // First, so that the Lab can go on if this process ends.
    save(minion_id, Some(refusal)).await?;
    if !refusal.commented {
        let body = refusal_comment(refusal, minion_id);
        ci::post_pr_comment(host, owner, name, pr_num, &body)
            .await
            .context("Failed to comment on the PR")?;
        refusal.commented = true;
        save(minion_id, Some(refusal)).await?;
    }
    if !refusal.labelled {
        let pr = ci::add_blocked_label(host, owner, name, pr_num).await;
        if let Some(issue_num) = issue_num {
            if !has_newer_minion(minion_id).await? {
                github::mark_issue_blocked_via_cli(host, owner, name, issue_num).await?;
            }
        }
        pr?;
        refusal.labelled = true;
        save(minion_id, Some(refusal)).await?;
    }
    Ok(())
}

/// Whether another Minion was started on the same issue later. Its state is the
/// issue's then, not this Minion's.
async fn has_newer_minion(minion_id: &str) -> Result<bool> {
    let mid = minion_id.to_string();
    with_registry(move |reg| {
        let Some(this) = reg.get(&mid).cloned() else {
            return Ok(false);
        };
        Ok(reg.list().iter().any(|(id, info)| {
            *id != mid
                && info.repo == this.repo
                && info.issue.is_some()
                && info.issue == this.issue
                && crate::minion_registry::is_pr_monitoring_command(&info.command)
                && info.started_at > this.started_at
        }))
    })
    .await
}

/// [`report`]s a refusal for a Minion without a PR monitor. What fails is left to
/// the Lab. The agent had `fix_runs` CI fix runs before.
pub(super) async fn report_unmonitored(
    issue: &IssueContext,
    pr_num: u64,
    minion_id: &str,
    refusal: &CiRefused,
    fix_runs: u32,
) {
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let reported = async {
        let mut refusal = open(None, minion_id, refusal, fix_runs).await?;
        report(repo, pr_num, issue.issue_num, minion_id, &mut refusal).await
    };
    if let Err(e) = reported.await {
        log::warn!("⚠️  Failed to report refused CI jobs on PR #{pr_num}: {e:#}");
    }
    // This run did nothing about CI, and the Lab may have to wake the Minion.
    pr_question::refund_attempts(minion_id).await;
}

/// [`report`]s `refusal`, or what is missing of that.
async fn report_monitored(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    refusal: &CiRefused,
) {
    let issue = ctx.issue_ctx;
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let minion_id = &ctx.wt_ctx.minion_id;
    let reported = async {
        let pr_num = ctx.pr_number.parse().context("Bad PR number")?;
        let refusal = open(
            state.ci_refusal.take(),
            minion_id,
            refusal,
            state.ci_fix_runs,
        )
        .await?;
        let refusal = state.ci_refusal.insert(refusal);
        report(repo, pr_num, issue.issue_num, minion_id, refusal).await
    };
    if let Err(e) = reported.await {
        log::warn!("⚠️  Failed to report that, trying again later: {e:#}");
    }
}

/// Reports `refusal` unless that was done already, and waits before the next look.
pub(super) async fn hold(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    refusal: &CiRefused,
) -> LoopAction {
    println!("💳 PR #{}: {refusal}", ctx.pr_number);
    report_monitored(state, ctx, refusal).await;
    pr_question::refund_attempts(&ctx.wt_ctx.minion_id).await;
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
            if state.ci_refusal.is_some() && !state.ci_escalated {
                clear(state, ctx).await;
            } else if state.ci_refusal.is_some() {
                // The labels stay for the failure that was escalated before.
                match save(&ctx.wt_ctx.minion_id, None).await {
                    Ok(()) => state.ci_refusal = None,
                    Err(e) => log::warn!("⚠️  {e:#}; trying again"),
                }
            }
            None
        }
        // Being rerun, or passed meanwhile.
        Ok(PrChecks::Pending | PrChecks::Passed) if state.ci_refusal.is_some() => {
            Some(wait(state, ctx).await)
        }
        Ok(PrChecks::Pending | PrChecks::Passed) => None,
        // The next poll ends monitoring.
        Ok(PrChecks::Merged | PrChecks::Closed) => Some(LoopAction::Continue),
        Err(e) => {
            log::warn!("⚠️  Failed to check why CI failed: {e:#}");
            // Without news, the refusal stands.
            if state.ci_refusal.is_some() {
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
    state.ci_refusal.as_ref()?;
    match look(state, ctx).await {
        Ok(Ok(PrChecks::Passed)) => {
            clear(state, ctx).await;
            state.ci_fix_runs = 0;
        }
        // Something may be missing of the report. No event comes for that while
        // other checks run.
        Ok(Ok(PrChecks::Refused(refusal))) => report_monitored(state, ctx, &refusal).await,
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
            state.ci_refusal = None;
            // These go with the labels.
            state.ci_escalated = false;
            state.issue_was_blocked = false;
        }
        Err(e) => log::warn!("⚠️  Failed to unblock PR #{}: {e:#}", ctx.pr_number),
    }
}

/// Removes `gru:blocked` and forgets the refusal. The issue goes back to
/// `gru:done`, which it had since the PR was opened, unless it isn't blocked any
/// more, was put back to work, or belongs to a newer Minion.
async fn unblock(
    repo: (&str, &str, &str),
    pr_num: u64,
    issue_num: Option<u64>,
    minion_id: &str,
) -> Result<()> {
    use crate::labels::{BLOCKED, FAILED, IN_PROGRESS, TODO, WAITING};
    let (host, owner, name) = repo;
    github::remove_blocked_label_from_pr(host, owner, name, pr_num).await?;
    if let Some(issue_num) = issue_num {
        let issue = github::get_issue_via_cli(owner, name, host, issue_num)
            .await
            .with_context(|| format!("Failed to read the labels of issue #{issue_num}"))?;
        let has = |label: &str| {
            let mut labels = issue.labels.iter();
            labels.any(|l| l.name.eq_ignore_ascii_case(label))
        };
        let reused = [TODO, IN_PROGRESS, WAITING, FAILED].into_iter().any(has);
        if has(BLOCKED) && !reused && !has_newer_minion(minion_id).await? {
            github::mark_issue_done_via_cli(host, owner, name, issue_num).await?;
        }
    }
    save(minion_id, None).await
}

/// For a Minion with a refusal and no running monitor. Does what is missing of the
/// report while the refusal lasts, and removes `gru:blocked` once the checks pass or
/// the PR is merged. If they really failed, records that, so that the Lab wakes the
/// Minion. Returns whether the PR was closed without merging.
pub(crate) async fn settle_unmonitored(
    repo: (&str, &str, &str),
    pr_number: &str,
    issue_num: Option<u64>,
    minion_id: &str,
    refusal: &CiRefusal,
) -> Result<bool> {
    let pr_num = pr_number.parse().context("Bad PR number")?;
    let mut refusal = refusal.clone();
    let checks = ci::look_at_pr_checks(repo.0, repo.1, repo.2, pr_num).await?;
    refusal.failed = checks == PrChecks::Failed;
    match checks {
        PrChecks::Passed | PrChecks::Merged => {
            unblock(repo, pr_num, issue_num, minion_id).await?;
        }
        PrChecks::Refused(_) => {
            report(repo, pr_num, issue_num, minion_id, &mut refusal).await?;
        }
        PrChecks::Failed | PrChecks::Pending => save(minion_id, Some(&refusal)).await?,
        PrChecks::Closed => return Ok(true),
    }
    Ok(false)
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
        [ "$ci" = none ] && exit 0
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

        // Tries again if the comment can't be posted, also after a restart.
        std::fs::write(fx.home.join("offline"), "").unwrap();
        failed_checks(&fx, &mut state).await;
        assert_eq!(state.ci_refusal, load("M001").await);
        assert!(!state.ci_refusal.unwrap().commented);
        std::fs::remove_file(fx.home.join("offline")).unwrap();
        std::fs::remove_file(fx.home.join("gh.calls")).unwrap();
        let mut state = new_state();

        failed_checks(&fx, &mut state).await;
        failed_checks(&fx, &mut state).await;
        let info = fx.info().await;
        let refusal = info.ci_refusal.unwrap();
        assert!(refusal.commented && refusal.labelled);
        assert_eq!(info.attempt_count, 0, "the Lab may still wake the Minion");
        // Nor does a restarted monitor repeat it.
        let mut state = new_state();
        state.ci_refusal = load("M001").await;
        for ci in ["refused", "unreadable", "rerunning", "just_passed", "none"] {
            set_ci(&fx, ci);
            failed_checks(&fx, &mut state).await;
            clear_if_passed(&mut state, &fx.ctx()).await;
            assert!(state.ci_refusal.is_some(), "{ci}");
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
        assert!(state.ci_refusal.is_some() && fx.info().await.ci_refusal.is_some());
        std::fs::remove_file(fx.home.join("offline")).unwrap();
        clear_if_passed(&mut state, &fx.ctx()).await;
        assert!(state.ci_refusal.is_none() && fx.info().await.ci_refusal.is_none());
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
        assert!(state.ci_refusal.is_none() && fx.info().await.ci_refusal.is_none());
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
            assert!(state.ci_refusal.is_some());
            // Still that failure: it stays escalated and labelled.
            set_ci(&fx, "failed");
            failed_checks(&fx, &mut state).await;
            assert!(state.ci_refusal.is_none() && state.ci_escalated);
        }
        assert!(!fx.gh_calls().contains("--remove-label gru:blocked"));

        set_ci(&fx, "refused");
        failed_checks(&fx, &mut state).await;
        set_ci(&fx, "passed");
        clear_if_passed(&mut state, &fx.ctx()).await;
        assert!(state.ci_refusal.is_none() && !state.ci_escalated && !state.issue_was_blocked);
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
        let refusal = state.ci_refusal.unwrap();
        assert!(refusal.commented && !refusal.labelled);
        // Also by a restarted monitor.
        let mut state = new_state();
        state.ci_refusal = load("M001").await;
        std::fs::remove_file(fx.home.join("no_labels")).unwrap();
        for _ in 0..2 {
            failed_checks(&fx, &mut state).await;
            assert!(state.ci_refusal.as_ref().unwrap().labelled);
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
        assert!(state.ci_refusal.is_some() && !state.ci_escalated);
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
            with_registry(|reg| reg.update("M001", |info| info.attempt_count = 3))
                .await
                .unwrap();
            report_unmonitored(fx.ctx().issue_ctx, 9, "M001", &refusal, 1).await;
            assert_eq!(fx.info().await.attempt_count, 0);
        }
        assert_eq!(fx.info().await.ci_refusal.unwrap().fix_runs, 1);
        assert_eq!(comments(&fx), 1);
    }

    /// A new head without checks is reported as ready to merge.
    #[tokio::test]
    async fn test_ready_to_merge_waits_for_refused_checks() {
        if ran_in_child("test_ready_to_merge_waits_for_refused_checks") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        set_ci(&fx, "refused");
        failed_checks(&fx, &mut state).await;
        set_ci(&fx, "none");
        clear_if_passed(&mut state, &fx.ctx()).await;
        let action = handle_ready_to_merge(&mut state, &fx.ctx(), Some(false), false).await;
        assert!(matches!(action, LoopAction::Continue));
        assert!(state.ci_refusal.is_some() && fx.info().await.ci_refusal.is_some());
        assert!(!state.judge_label_ensured, "returned before the judge");
        assert!(!fx.gh_calls().contains("--remove-label"));
    }

    /// Fix runs before a refusal count, also in a restarted monitor.
    #[tokio::test]
    async fn test_fix_runs_before_refusal_count() {
        if ran_in_child("test_fix_runs_before_refusal_count") {
            return;
        }
        let fx = fixture().await;
        let mut state = new_state();
        state.ci_fix_runs = ci::MAX_CI_FIX_ATTEMPTS;
        set_ci(&fx, "refused");
        fix_ci(&mut state, &fx.ctx()).await;
        let refusal = load("M001").await.unwrap();
        assert_eq!(refusal.fix_runs, ci::MAX_CI_FIX_ATTEMPTS);

        let mut state = new_state();
        state.ci_fix_runs = refusal.fix_runs;
        state.ci_refusal = Some(refusal);
        set_ci(&fx, "failed");
        failed_checks(&fx, &mut state).await;
        assert!(state.ci_escalated);
        assert_eq!(fx.prompts(), "", "no attempts were left");
    }
}
