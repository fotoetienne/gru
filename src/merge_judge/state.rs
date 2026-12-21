//! Per-PR judge state carried across poll iterations and Lab sweeps.
//!
//! `JudgeState` is a bundle of small typed sub-states instead of a flat list
//! of flags. Each sub-state makes the combinations that must never occur
//! unrepresentable: retry counters exist only while a merge is pending
//! (`MergeRetry`), an "unapproved" cancel exists only as a kind of pending
//! cancel (`CancelWork`), failure counters exist only after a failure
//! (`Failures`), and a wait deadline exists only with its wait count
//! (`Waits`).

use chrono::{DateTime, Utc};

use super::{
    JudgeAction, JudgeResponse, MergeBlocked, PrStateFingerprint, BLOCKED_RECHECK_MINUTES,
    MAX_CONSECUTIVE_FAILURES,
};

/// After this many failed attempts at an approved merge, log an error.
const PENDING_MERGE_ERROR_AFTER: u32 = 5;

/// Minutes to wait before retry `attempts` of a pending merge.
pub(super) fn pending_merge_backoff_minutes(attempts: u32) -> i64 {
    2i64.saturating_pow(attempts.saturating_sub(1)).min(15)
}

/// An escalation that is not fully applied yet.
#[derive(Debug, Clone)]
pub(crate) struct PendingEscalation {
    /// Head SHA the escalation was decided for. A retry is dropped once the
    /// PR moves past it, so a stale label can't block judging the new head.
    pub(super) head_sha: Option<String>,
    /// Base branch the escalation was decided for. Retargeting changes the
    /// diff without moving the head, so it invalidates the escalation too.
    pub(super) base_ref: Option<String>,
    pub(super) response: JudgeResponse,
    /// Any GitHub auto-merge request or merge-queue entry was cancelled.
    pub(super) cancel_done: bool,
    pub(super) label_done: bool,
    pub(super) comment_done: bool,
}

/// A judge-approved merge awaiting a successful merge call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingMerge {
    /// Head SHA the judge approved; the merge is pinned to it.
    pub(crate) head_sha: String,
    /// Base branch the approval was for. Retargeting changes the diff
    /// without changing the head, so the merge re-checks this too.
    pub(crate) base_ref: String,
    /// Merge immediately instead of enabling auto-merge. See [`super::merge_pr`].
    pub(crate) direct: bool,
}

/// Outstanding work to cancel a GitHub merge (auto-merge request or
/// merge-queue entry) whose cancel failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CancelWork {
    /// Nothing to retry.
    #[default]
    None,
    /// Cancel unconditionally (e.g. withdrawing Gru's own approval).
    Unconditional,
    /// A failed `cancel_unapproved_merge`: its retry re-runs that
    /// function's opt-in and policy checks instead of cancelling blindly.
    Unapproved,
}

/// A merge Gru approved and keeps retrying, with its backoff bookkeeping.
#[derive(Debug, Clone)]
struct MergeRetry {
    pending: PendingMerge,
    /// Attempts at this merge, for retry backoff.
    attempts: u32,
    /// Consecutive attempts GitHub refused (a merge waiting in the queue
    /// isn't a failure).
    failures: u32,
    /// Earliest time to retry.
    retry_after: DateTime<Utc>,
}

/// Consecutive "wait" verdicts on one PR state and when the current wait ends.
#[derive(Debug, Clone, Copy)]
struct Waits {
    count: u32,
    until: DateTime<Utc>,
}

/// Consecutive judge failures (parse or CLI errors) on one PR state.
#[derive(Debug, Clone, Copy, Default)]
struct Failures {
    count: u32,
    /// When the next retry is allowed (exponential backoff).
    retry_after: Option<DateTime<Utc>>,
    /// A failure-triggered escalation was already performed (prevents
    /// repeated label/comment spam).
    escalated: bool,
}

/// What the judge last evaluated.
#[derive(Debug, Default)]
struct Evaluated {
    fingerprint: Option<PrStateFingerprint>,
    /// Base branch of the PR state most recently evaluated.
    base_ref: Option<String>,
    /// Comments Gru itself posted on the PR since `fingerprint` was
    /// recorded (observe-mode verdicts, escalations). They raise the PR's
    /// comment count but are not a state change worth another judge run.
    own_comments: usize,
}

/// Repo merge-policy knowledge for this PR.
#[derive(Debug, Default)]
struct PolicyTracking {
    /// Whether a repo merge policy applies, as of the last check:
    /// `Some(true)` policy loaded or PR changes a policy file,
    /// `Some(false)` no policy, `None` unknown (not checked yet, or the
    /// lookup failed). Lets observe mode hold back on judge failures too.
    applies: Option<bool>,
    /// Head and base for which the sweeper already escalated a policy-file
    /// change without running the judge.
    protected_escalated: Option<(String, String)>,
    /// Head and base whose changed files were last checked for a
    /// policy-file change outside the judge.
    change_checked: Option<(String, String)>,
}

/// The `gru:needs-human-review` hold.
#[derive(Debug, Default)]
struct Hold {
    /// The escalation label was confirmed applied.
    label_applied: bool,
    /// Escalation whose label or comment failed to land; retried on later
    /// polls (an unchanged PR never re-runs the judge to escalate again).
    pending: Option<PendingEscalation>,
}

/// Observe-mode verdict comments.
#[derive(Debug, Default)]
struct Observed {
    /// Head SHA for which a verdict comment was posted (or found already
    /// present). Limits observe comments to one per head.
    head_sha: Option<String>,
    /// Verdict whose comment failed to post; retried on later polls even
    /// though the judge itself won't re-run.
    pending: Option<(String, JudgeResponse)>,
}

/// Tracks the judge's state across poll iterations.
///
/// # Merge-state invariants (policy repos, enforce mode)
///
/// - A GitHub auto-merge request or merge-queue entry may be active only if
///   a pending merge holds an approval for the PR's current head and base,
///   or a human requested it after the `gru:needs-human-review` hold was
///   last applied (see `parse_merge_cancellations`).
/// - Every path that skips judging (input failure, not ready, unknown
///   readiness, hold, head moved, startup) cancels any other GitHub merge.
///   A failed cancel is kept as [`CancelWork`] (or in the pending
///   escalation) and retried until it succeeds, even after the PR leaves
///   the sweep.
/// - A newer approval (`set_pending_merge`) or a successful reconcile
///   retires older cancel work.
/// - Gru never pushes commits that change a policy file while GitHub could
///   merge them (`guard_policy_push`).
#[derive(Debug, Default)]
pub(crate) struct JudgeState {
    evaluated: Evaluated,
    waits: Option<Waits>,
    failures: Option<Failures>,
    hold: Hold,
    policy: PolicyTracking,
    cancel: CancelWork,
    merge: Option<MergeRetry>,
    /// The merge GitHub last refused until something changes, and why. Kept
    /// apart from `merge` because the Lab also merges PRs no judge approved,
    /// and those must not look like an approval. It is about the head and
    /// base, not the verdict, so it outlives a withdrawn approval.
    blocked: Option<(PendingMerge, String)>,
    observed: Observed,
}

impl JudgeState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    // ---- escalation hold ----

    /// True if an escalation's label or comment is still to be applied.
    pub(crate) fn has_pending_escalation(&self) -> bool {
        self.hold.pending.is_some()
    }

    pub(super) fn take_pending_escalation(&mut self) -> Option<PendingEscalation> {
        self.hold.pending.take()
    }

    pub(super) fn set_pending_escalation(&mut self, pending: Option<PendingEscalation>) {
        self.hold.pending = pending;
    }

    /// Mark that the escalation label was successfully applied.
    pub(crate) fn mark_label_applied(&mut self) {
        self.hold.label_applied = true;
    }

    /// Returns true if the label was previously applied by the judge.
    pub(crate) fn label_was_applied(&self) -> bool {
        self.hold.label_applied
    }

    /// Note that `gru:needs-human-review` was cleared by a human.
    /// Only has effect if the label was previously applied.
    pub(crate) fn mark_escalation_cleared(&mut self) {
        if self.hold.label_applied {
            self.hold.label_applied = false;
            // Reset fingerprint and failure counter so the judge re-evaluates
            // on next check with a fresh retry budget.
            self.evaluated.fingerprint = None;
            self.failures = None;
            // A policy-file change must always carry the hold: forget that
            // it was escalated so the next check escalates it again, and
            // re-list its files even at the same head and base.
            self.policy.protected_escalated = None;
            self.policy.change_checked = None;
        }
    }

    // ---- policy tracking ----

    /// Record that a policy-file change on `head_sha` targeting `base_ref`
    /// was escalated.
    pub(crate) fn mark_protected_escalated(&mut self, head_sha: &str, base_ref: &str) {
        self.policy.protected_escalated = Some((head_sha.to_string(), base_ref.to_string()));
    }

    /// True if that exact head and base were already escalated. A retarget
    /// is a different diff and gets its own escalation.
    pub(crate) fn protected_escalated_for(&self, head_sha: &str, base_ref: &str) -> bool {
        self.policy
            .protected_escalated
            .as_ref()
            .is_some_and(|(head, base)| head == head_sha && base == base_ref)
    }

    /// True if the changed files of exactly this head and base were
    /// already checked for a policy-file change.
    pub(super) fn policy_change_checked_for(&self, head_sha: &str, base_ref: &str) -> bool {
        self.policy
            .change_checked
            .as_ref()
            .is_some_and(|(head, base)| head == head_sha && base == base_ref)
    }

    pub(super) fn mark_policy_change_checked(&mut self, head_sha: &str, base_ref: &str) {
        self.policy.change_checked = Some((head_sha.to_string(), base_ref.to_string()));
    }

    /// Whether a merge policy applies as of the last check (`None` = unknown).
    pub(crate) fn policy_applies(&self) -> Option<bool> {
        self.policy.applies
    }

    pub(super) fn set_policy_applies(&mut self, applies: Option<bool>) {
        self.policy.applies = applies;
    }

    /// True unless the last policy check found the repo has no policy.
    /// Unknown counts as "may apply" so observe mode errs toward not acting.
    pub(crate) fn policy_may_apply(&self) -> bool {
        self.policy.applies != Some(false)
    }

    // ---- cancel work ----

    /// The cancel of GitHub's merge still to retry, if any.
    pub(crate) fn cancel_work(&self) -> CancelWork {
        self.cancel
    }

    /// True if a failed cancel of GitHub's merge still needs retrying.
    pub(crate) fn has_pending_cancel(&self) -> bool {
        self.cancel != CancelWork::None
    }

    /// Record the outcome of a cancel of GitHub's merge: a failure stays
    /// pending until a later cancel succeeds.
    pub(crate) fn note_cancel_result(&mut self, ok: bool) {
        self.cancel = if ok {
            CancelWork::None
        } else {
            CancelWork::Unconditional
        };
    }

    /// Record a failed `cancel_unapproved_merge` (e.g. GitHub's merge
    /// state couldn't be read). Its retry runs the same checks, so it never
    /// cancels a maintainer's merge on a PR without `gru:auto-merge`, or a
    /// merge on a policy-free PR that doesn't change a policy file. An
    /// unconditional cancel already pending is kept.
    pub(crate) fn note_unapproved_cancel_failed(&mut self) {
        if self.cancel == CancelWork::None {
            self.cancel = CancelWork::Unapproved;
        }
    }

    // ---- pending merge ----

    /// True if an approved merge is pending for exactly this head and base.
    pub(crate) fn pending_merge_covers(&self, head_sha: &str, base_ref: &str) -> bool {
        self.merge
            .as_ref()
            .is_some_and(|m| m.pending.head_sha == head_sha && m.pending.base_ref == base_ref)
    }

    /// True if an approved merge is pending or the PR is in the merge queue
    /// on Gru's behalf.
    pub(crate) fn has_pending_merge(&self) -> bool {
        self.merge.is_some()
    }

    /// Remember an approved merge that GitHub (or the final gate) didn't
    /// accept yet, and back off before the next attempt: 1, 2, 4, 8, then
    /// 15 minutes. A blocked merge isn't retried on every 30s poll.
    pub(crate) fn set_pending_merge(&mut self, pending: PendingMerge) {
        self.record_pending_merge(pending, true);
    }

    /// Like [`Self::set_pending_merge`], for a merge GitHub accepted into
    /// its merge queue: rechecked with the same backoff (GitHub may drop
    /// it), but a slow queue isn't reported as a failing merge.
    pub(crate) fn set_queued_merge(&mut self, pending: PendingMerge) {
        self.record_pending_merge(pending, false);
    }

    fn record_pending_merge(&mut self, pending: PendingMerge, failed: bool) {
        // A newer approval supersedes earlier cancel work: evaluate already
        // reconciled GitHub's side before judging.
        self.note_cancel_result(true);
        let (attempts, prior_failures) = match &self.merge {
            Some(m) if m.pending == pending => (m.attempts.saturating_add(1), m.failures),
            _ => (1, 0),
        };
        let failures = if failed {
            prior_failures.saturating_add(1)
        } else {
            0
        };
        if failures == PENDING_MERGE_ERROR_AFTER {
            // E.g. the repo disallows squash merges: make it visible instead
            // of retrying quietly forever.
            log::error!(
                "❌ Approved merge of {} has failed {} times; still retrying every 15 minutes. \
                 Check the repo's allowed merge methods and branch protection.",
                pending.head_sha,
                failures
            );
        }
        let mins = pending_merge_backoff_minutes(attempts);
        self.merge = Some(MergeRetry {
            pending,
            attempts,
            failures,
            retry_after: Utc::now() + chrono::Duration::minutes(mins),
        });
    }

    /// The approved merge to retry, if any, ignoring backoff. Only valid
    /// while the PR state matches the evaluated one; new evaluations clear it.
    pub(crate) fn pending_merge(&self) -> Option<&PendingMerge> {
        self.merge.as_ref().map(|m| &m.pending)
    }

    /// True if a pending approval exists for a different head or base than
    /// `head_sha` / `base_ref`: a push or retarget supersedes it.
    pub(super) fn pending_merge_superseded_by(&self, head_sha: &str, base_ref: &str) -> bool {
        self.merge
            .as_ref()
            .is_some_and(|m| m.pending.head_sha != head_sha || m.pending.base_ref != base_ref)
    }

    /// The pending merge, if its backoff has expired.
    pub(crate) fn due_pending_merge(&self) -> Option<&PendingMerge> {
        self.merge
            .as_ref()
            .filter(|m| Utc::now() >= m.retry_after)
            .map(|m| &m.pending)
    }

    pub(crate) fn clear_pending_merge(&mut self) {
        self.merge = None;
    }

    // ---- blocked merge ----

    /// Record a failed merge. `approved` keeps it as an approved merge to
    /// retry. Returns whether it is blocked until something changes; such a
    /// merge isn't tried again until [`super::merge_still_blocked`] says so.
    pub(crate) fn note_merge_failure(
        &mut self,
        pending: PendingMerge,
        error: &anyhow::Error,
        approved: bool,
    ) -> bool {
        let Some(blocked) = error.downcast_ref::<MergeBlocked>() else {
            self.blocked = None;
            if approved {
                self.set_pending_merge(pending);
            }
            return false;
        };
        if approved {
            self.record_pending_merge(pending.clone(), false);
        }
        self.blocked = Some((pending, String::new()));
        self.recheck_blocked_merge(blocked.reason.clone());
        true
    }

    /// Why `pending` was blocked, if it was.
    pub(super) fn blocked_reason(&self, pending: &PendingMerge) -> Option<&str> {
        self.blocked
            .as_ref()
            .filter(|(p, _)| p == pending)
            .map(|(_, reason)| reason.as_str())
    }

    /// The merge is still blocked, because of `reason`: check again later.
    pub(super) fn recheck_blocked_merge(&mut self, reason: String) {
        if let Some(blocked) = &mut self.blocked {
            blocked.1 = reason;
        }
        if let Some(m) = &mut self.merge {
            m.retry_after = Utc::now() + chrono::Duration::minutes(BLOCKED_RECHECK_MINUTES);
        }
    }

    pub(super) fn clear_blocked_merge(&mut self) {
        self.blocked = None;
    }

    // ---- observe mode ----

    /// True if an observe-mode verdict comment already exists for `head_sha`.
    pub(super) fn observed_head_is(&self, head_sha: &str) -> bool {
        self.observed.head_sha.as_deref() == Some(head_sha)
    }

    /// Record that `head_sha`'s observe comment exists; drops any retry.
    pub(super) fn mark_observed(&mut self, head_sha: String) {
        self.observed.head_sha = Some(head_sha);
        self.observed.pending = None;
    }

    /// Keep a verdict whose observe comment failed to post for retry.
    pub(super) fn defer_observe(&mut self, head_sha: String, response: JudgeResponse) {
        self.observed.pending = Some((head_sha, response));
    }

    pub(super) fn take_pending_observe(&mut self) -> Option<(String, JudgeResponse)> {
        self.observed.pending.take()
    }

    #[cfg(test)]
    pub(super) fn has_pending_observe(&self) -> bool {
        self.observed.pending.is_some()
    }

    // ---- evaluation tracking ----

    /// Base branch of the most recently evaluated PR state, if any.
    pub(crate) fn last_base_ref(&self) -> Option<&str> {
        self.evaluated.base_ref.as_deref()
    }

    pub(super) fn set_last_base_ref(&mut self, base_ref: &str) {
        self.evaluated.base_ref = Some(base_ref.to_string());
    }

    /// The most recently evaluated PR state fingerprint, if any.
    pub(super) fn last_fingerprint(&self) -> Option<&PrStateFingerprint> {
        self.evaluated.fingerprint.as_ref()
    }

    /// Head SHA of the most recently evaluated PR state, if any.
    pub(crate) fn last_head_sha(&self) -> Option<&str> {
        self.evaluated
            .fingerprint
            .as_ref()
            .map(|f| f.head_sha.as_str())
    }

    /// Forget the last evaluated PR state so the next poll re-runs the judge.
    pub(crate) fn invalidate_verdict(&mut self) {
        self.evaluated.fingerprint = None;
        self.waits = None;
    }

    /// True if `fingerprint` describes the same PR state as the last one
    /// evaluated, ignoring comments Gru itself posted since then.
    pub(super) fn same_state(&self, fingerprint: &PrStateFingerprint) -> bool {
        let Some(last) = &self.evaluated.fingerprint else {
            return false;
        };
        last.head_sha == fingerprint.head_sha
            && last.ci_label_hash == fingerprint.ci_label_hash
            && fingerprint.comment_count >= last.comment_count
            && fingerprint.comment_count <= last.comment_count + self.evaluated.own_comments
    }

    /// Note that Gru posted a comment on the PR, so the next fingerprint's
    /// higher comment count doesn't trigger a re-evaluation by itself.
    pub(crate) fn note_own_comment(&mut self) {
        self.evaluated.own_comments += 1;
    }

    /// Returns true if the judge should be invoked for the given PR state.
    pub(crate) fn should_invoke(&self, fingerprint: &PrStateFingerprint) -> bool {
        // If PR state changed, always re-invoke.
        if !self.same_state(fingerprint) {
            return true;
        }

        if let Some(failures) = &self.failures {
            // If we've hit the failure cap, stop retrying until state changes.
            if failures.count >= MAX_CONSECUTIVE_FAILURES {
                return false;
            }
            // Below the cap, retry after backoff expires.
            return match failures.retry_after {
                Some(until) => Utc::now() >= until,
                None => true,
            };
        }

        // Same state — only invoke if a wait timer expired.
        if let Some(waits) = &self.waits {
            return Utc::now() >= waits.until;
        }

        // Same state, no wait timer — don't re-invoke.
        false
    }

    /// Start tracking a new evaluation outcome for `fingerprint`: clears
    /// work pinned to the previous evaluation.
    fn begin_outcome(&mut self, fingerprint: PrStateFingerprint) {
        self.evaluated.fingerprint = Some(fingerprint);
        self.evaluated.own_comments = 0;
        self.observed.pending = None;
        self.clear_pending_merge();
        self.hold.pending = None;
    }

    /// Record a failure (parse error, CLI error) for the given fingerprint.
    /// Updates the fingerprint and sets a backoff timer so `should_invoke`
    /// will allow retries up to `MAX_CONSECUTIVE_FAILURES`.
    pub(crate) fn record_failure(&mut self, fingerprint: PrStateFingerprint) {
        let mut failures = if self.same_state(&fingerprint) {
            self.failures.take().unwrap_or_default()
        } else {
            // Reset stale wait state from the previous fingerprint so it
            // doesn't leak into the new state.
            self.waits = None;
            Failures::default()
        };
        failures.count += 1;
        // Exponential backoff: 2min, 4min, 8min (capped at 10min).
        let backoff_mins = (2u64.saturating_pow(failures.count)).min(10);
        failures.retry_after = Some(Utc::now() + chrono::Duration::minutes(backoff_mins as i64));
        self.failures = Some(failures);
        self.begin_outcome(fingerprint);
    }

    /// Returns the number of consecutive failures on the current fingerprint.
    pub(crate) fn consecutive_failures(&self) -> u32 {
        self.failures.map_or(0, |f| f.count)
    }

    /// Returns the retry backoff remaining in minutes (rounded up), or 0
    /// if no backoff is active.
    pub(crate) fn retry_backoff_minutes(&self) -> i64 {
        match self.failures.and_then(|f| f.retry_after) {
            Some(until) => {
                let remaining = until - Utc::now();
                (remaining.num_seconds() + 59).max(0) / 60 // round up
            }
            None => 0,
        }
    }

    /// Returns true if the failure cap has been reached and escalation
    /// has not yet been performed for this fingerprint.
    pub(crate) fn should_escalate_on_failure(&self) -> bool {
        self.failures
            .is_some_and(|f| f.count >= MAX_CONSECUTIVE_FAILURES && !f.escalated)
    }

    /// Mark that a failure-triggered escalation has been performed,
    /// preventing repeated label/comment spam on subsequent poll cycles.
    pub(crate) fn mark_failure_escalated(&mut self) {
        debug_assert!(
            self.failures.is_some(),
            "mark_failure_escalated called with no recorded failure"
        );
        if let Some(f) = &mut self.failures {
            f.escalated = true;
        }
    }

    /// Record the judge's response and update internal state.
    pub(crate) fn record_response(
        &mut self,
        fingerprint: PrStateFingerprint,
        response: &JudgeResponse,
    ) {
        let prior_waits = if self.same_state(&fingerprint) {
            self.waits.map_or(0, |w| w.count)
        } else {
            0
        };
        self.failures = None;
        self.begin_outcome(fingerprint);

        self.waits = match &response.action {
            JudgeAction::Wait(duration) => {
                let chrono_duration = chrono::Duration::from_std(*duration).unwrap_or_else(|e| {
                    log::warn!("Wait duration out of range: {e}, using 15m default");
                    chrono::Duration::minutes(15)
                });
                Some(Waits {
                    count: prior_waits + 1,
                    until: Utc::now() + chrono_duration,
                })
            }
            // `label_applied` is set by the caller after the label is
            // actually applied, not here.
            JudgeAction::Escalate | JudgeAction::Merge => None,
        };
    }

    /// Returns the number of consecutive waits with no state change.
    pub(crate) fn consecutive_waits(&self) -> u32 {
        self.waits.map_or(0, |w| w.count)
    }
}

#[cfg(test)]
impl JudgeState {
    pub(super) fn set_fingerprint_for_test(&mut self, fingerprint: PrStateFingerprint) {
        self.evaluated.fingerprint = Some(fingerprint);
    }

    pub(super) fn clear_failure_backoff_for_test(&mut self) {
        if let Some(f) = &mut self.failures {
            f.retry_after = None;
        }
    }

    pub(super) fn expire_failure_backoff_for_test(&mut self) {
        if let Some(f) = &mut self.failures {
            f.retry_after = Some(Utc::now() - chrono::Duration::seconds(1));
        }
    }

    pub(super) fn has_wait_deadline_for_test(&self) -> bool {
        self.waits.is_some()
    }

    /// `(attempts, failures)` of the pending merge, `(0, 0)` if none.
    pub(super) fn pending_merge_counters_for_test(&self) -> (u32, u32) {
        self.merge
            .as_ref()
            .map_or((0, 0), |m| (m.attempts, m.failures))
    }

    pub(crate) fn expire_pending_merge_backoff_for_test(&mut self) {
        if let Some(m) = &mut self.merge {
            m.retry_after = Utc::now() - chrono::Duration::seconds(1);
        }
    }
}
