//! End-to-end tests of the async reconciliation paths: how the Minion
//! monitor and the Lab sweeper hand one PR's [`JudgeState`] back and forth
//! (approve, withdraw, retry cancel, escalate) without breaking the
//! merge-state invariants documented on `JudgeState`.

use super::*;

fn pending(head: &str) -> PendingMerge {
    PendingMerge {
        head_sha: head.to_string(),
        base_ref: "main".to_string(),
        direct: false,
    }
}

fn fp(head: &str, comments: usize) -> PrStateFingerprint {
    PrStateFingerprint {
        head_sha: head.to_string(),
        comment_count: comments,
        ci_label_hash: 0,
    }
}

fn verdict(action: JudgeAction) -> JudgeResponse {
    JudgeResponse {
        confidence: 9,
        action,
        reasoning: "r".to_string(),
        policy_rule: None,
        policy_applied: false,
    }
}

/// Unapproved cancel work is a kind of pending cancel, never a separate
/// flag: it cannot exist without a pending cancel, and every transition
/// lands in a valid kind.
#[test]
fn cancel_work_transitions_stay_valid() {
    let mut s = JudgeState::new();
    assert_eq!(s.cancel_work(), CancelWork::None);

    s.note_unapproved_cancel_failed();
    assert_eq!(s.cancel_work(), CancelWork::Unapproved);
    assert!(s.has_pending_cancel());

    // An unconditional failure upgrades it; a later unapproved failure
    // doesn't downgrade it back.
    s.note_cancel_result(false);
    assert_eq!(s.cancel_work(), CancelWork::Unconditional);
    s.note_unapproved_cancel_failed();
    assert_eq!(s.cancel_work(), CancelWork::Unconditional);

    s.note_cancel_result(true);
    assert_eq!(s.cancel_work(), CancelWork::None);
    assert!(!s.has_pending_cancel());
}

/// A newer approval retires older cancel work, and clearing the approval
/// drops its retry bookkeeping with it.
#[test]
fn newer_approval_retires_cancel_work_and_clear_drops_counters() {
    let mut s = JudgeState::new();
    s.note_cancel_result(false);
    s.set_pending_merge(pending("abc"));
    assert!(!s.has_pending_cancel());
    assert!(s.pending_merge_covers("abc", "main"));
    assert!(!s.pending_merge_covers("def", "main"));
    assert!(s.pending_merge_superseded_by("def", "main"));
    assert_eq!(s.pending_merge_counters_for_test(), (1, 1));

    s.clear_pending_merge();
    assert!(!s.has_pending_merge());
    assert_eq!(s.pending_merge_counters_for_test(), (0, 0));
    assert!(s.due_pending_merge().is_none());
}

/// A different approval restarts the retry counters; the same one grows them.
#[test]
fn pending_merge_counters_restart_for_a_different_approval() {
    let mut s = JudgeState::new();
    s.set_pending_merge(pending("abc"));
    s.set_pending_merge(pending("abc"));
    assert_eq!(s.pending_merge_counters_for_test(), (2, 2));
    s.set_pending_merge(pending("def"));
    assert_eq!(s.pending_merge_counters_for_test(), (1, 1));
}

/// Every new evaluation outcome drops work pinned to the previous one
/// (pending merge, observe retry, escalation retry).
#[test]
fn new_outcome_drops_work_pinned_to_the_old_evaluation() {
    let mut s = JudgeState::new();
    s.record_response(fp("abc", 1), &verdict(JudgeAction::Merge));
    s.set_pending_merge(pending("abc"));
    s.defer_observe("abc".into(), verdict(JudgeAction::Merge));
    s.set_pending_escalation(Some(PendingEscalation {
        head_sha: Some("abc".into()),
        base_ref: Some("main".into()),
        response: verdict(JudgeAction::Escalate),
        cancel_done: false,
        label_done: false,
        comment_done: false,
    }));

    s.record_failure(fp("def", 1));
    assert!(!s.has_pending_merge());
    assert!(!s.has_pending_observe());
    assert!(!s.has_pending_escalation());
    assert_eq!(s.consecutive_failures(), 1);

    // A response clears failure tracking entirely.
    s.record_response(fp("def", 1), &verdict(JudgeAction::Merge));
    assert_eq!(s.consecutive_failures(), 0);
    assert_eq!(s.retry_backoff_minutes(), 0);
    assert!(!s.should_escalate_on_failure());
}

/// Failure escalation fires once per fingerprint, then again after the PR
/// changes and fails anew.
#[test]
fn failure_escalation_is_once_per_state() {
    let mut s = JudgeState::new();
    for _ in 0..MAX_CONSECUTIVE_FAILURES {
        s.record_failure(fp("abc", 1));
    }
    assert!(s.should_escalate_on_failure());
    s.mark_failure_escalated();
    assert!(!s.should_escalate_on_failure());
    s.record_failure(fp("abc", 1));
    assert!(!s.should_escalate_on_failure());

    // New head: counters and the escalated flag start over.
    s.record_failure(fp("def", 1));
    assert_eq!(s.consecutive_failures(), 1);
    for _ in 1..MAX_CONSECUTIVE_FAILURES {
        s.record_failure(fp("def", 1));
    }
    assert!(s.should_escalate_on_failure());
}

/// Wait count grows on the same state and resets when the PR changes.
#[test]
fn waits_count_resets_on_state_change() {
    let mut s = JudgeState::new();
    let wait = verdict(JudgeAction::Wait(Duration::from_secs(60)));
    s.record_response(fp("abc", 1), &wait);
    s.record_response(fp("abc", 1), &wait);
    assert_eq!(s.consecutive_waits(), 2);
    s.record_response(fp("def", 1), &wait);
    assert_eq!(s.consecutive_waits(), 1);
    s.record_response(fp("def", 1), &verdict(JudgeAction::Merge));
    assert_eq!(s.consecutive_waits(), 0);
    s.record_response(fp("def", 1), &wait);
    s.invalidate_verdict();
    assert_eq!(s.consecutive_waits(), 0);
    assert!(s.should_invoke(&fp("def", 1)));
}

/// Monitor withdraws an approval while GitHub refuses the cancel: the
/// cancel stays pending (surviving the PR leaving the sweep) and each
/// sweeper retry keeps it pending until GitHub accepts.
#[cfg(unix)]
#[tokio::test]
async fn withdrawn_approval_with_failing_cancel_stays_pending_across_sweeps() {
    if let Some(calls) = crate::github::fake_gh::run_in_child(
        "merge_judge::reconcile_tests::withdrawn_approval_with_failing_cancel_stays_pending_across_sweeps",
        &[("FAKE_PR", "9"), ("FAKE_CANCEL", "fail")],
    ) {
        // Withdraw + two sweeper retries all attempted (and failed) a cancel.
        assert!(
            crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge") >= 3,
            "{calls:#?}"
        );
        return;
    }
    let mut s = JudgeState::new();
    s.record_response(fp("abc", 1), &verdict(JudgeAction::Merge));
    s.set_pending_merge(pending("abc"));

    assert!(!withdraw_approval("github.com", "o", "r", "9", &mut s).await);
    assert!(!s.has_pending_merge());
    assert_eq!(s.cancel_work(), CancelWork::Unconditional);
    // Withdrawing forces a re-judge of the PR.
    assert!(s.should_invoke(&fp("abc", 1)));

    for _ in 0..2 {
        retry_pending_cancel("github.com", "o", "r", "9", &mut s).await;
        assert_eq!(s.cancel_work(), CancelWork::Unconditional);
    }
}

/// Sweeper retry succeeds once GitHub accepts the cancel.
#[cfg(unix)]
#[tokio::test]
async fn sweeper_retry_settles_a_failed_cancel() {
    if let Some(calls) = crate::github::fake_gh::run_in_child(
        "merge_judge::reconcile_tests::sweeper_retry_settles_a_failed_cancel",
        &[("FAKE_PR", "9")],
    ) {
        assert_eq!(
            crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge"),
            1,
            "{calls:#?}"
        );
        return;
    }
    let mut s = JudgeState::new();
    s.note_cancel_result(false);
    retry_pending_cancel("github.com", "o", "r", "9", &mut s).await;
    assert!(!s.has_pending_cancel());
    // Settled: a second sweep makes no further calls.
    retry_pending_cancel("github.com", "o", "r", "9", &mut s).await;
}

/// A newer approval made after a failed cancel is current: the sweeper
/// must not cancel the merge that approval queued.
#[cfg(unix)]
#[tokio::test]
async fn sweeper_retry_never_cancels_a_newer_approval() {
    if let Some(calls) = crate::github::fake_gh::run_in_child(
        "merge_judge::reconcile_tests::sweeper_retry_never_cancels_a_newer_approval",
        &[("FAKE_PR", "9")],
    ) {
        assert_eq!(
            crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge"),
            0,
            "{calls:#?}"
        );
        return;
    }
    let mut s = JudgeState::new();
    s.note_cancel_result(false);
    s.set_pending_merge(pending("abc"));
    retry_pending_cancel("github.com", "o", "r", "9", &mut s).await;
    assert!(s.has_pending_merge());
    assert!(!s.has_pending_cancel());
}

/// An escalation whose cancel fails once is retried until it completes,
/// and the label and comment that already landed are not repeated.
#[cfg(unix)]
#[tokio::test]
async fn escalation_recovers_without_repeating_completed_steps() {
    if let Some(calls) = crate::github::fake_gh::run_in_child(
        "merge_judge::reconcile_tests::escalation_recovers_without_repeating_completed_steps",
        &[("FAKE_PR", "9"), ("FAKE_CANCEL", "fail_once")],
    ) {
        let count = |n| crate::github::fake_gh::count(&calls, n);
        // Cancel: failed once, then succeeded.
        assert_eq!(count("disablePullRequestAutoMerge"), 2, "{calls:#?}");
        // Label and comment landed on the first attempt only.
        assert_eq!(count("--add-label"), 1, "{calls:#?}");
        assert_eq!(count("pr comment 9"), 1, "{calls:#?}");
        return;
    }
    let mut s = JudgeState::new();
    s.set_pending_escalation(Some(PendingEscalation {
        head_sha: Some("abc".into()),
        base_ref: Some("main".into()),
        response: verdict(JudgeAction::Escalate),
        cancel_done: false,
        label_done: false,
        comment_done: false,
    }));
    retry_pending_escalation("github.com", "o", "r", "9", None, &mut s).await;
    // Cancel failed, so the escalation stays pending; the label is recorded.
    assert!(s.has_pending_escalation());
    assert!(s.label_was_applied());

    retry_pending_escalation("github.com", "o", "r", "9", None, &mut s).await;
    assert!(!s.has_pending_escalation());

    // Nothing pending: a further retry is a no-op.
    retry_pending_escalation("github.com", "o", "r", "9", None, &mut s).await;

    // A human clearing the label makes the judge re-run on the same head.
    s.mark_escalation_cleared();
    assert!(!s.label_was_applied());
}
