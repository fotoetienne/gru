use crate::agent_quota::QuotaTarget;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Converts a wall-clock time to an `Instant` (now, if already past).
///
/// `Instant` doesn't advance while the machine is suspended, so a deadline
/// converted this way runs late by however long the machine slept. Quota
/// waits, which last hours, therefore also keep the wall-clock time (see
/// `RetryEntry::reset_at` and `ResumeQuotaHold`).
pub fn instant_for(until: DateTime<Utc>) -> Instant {
    let wait = until
        .signed_duration_since(Utc::now())
        .to_std()
        .unwrap_or_default();
    Instant::now() + wait
}

/// Default base delay for failure retries (10 seconds).
const DEFAULT_BASE_DELAY_SECS: u64 = 10;

/// Fixed delay for continuation retries (1 second).
/// Used by `enqueue_continuation`, which is infrastructure for #618.
#[allow(dead_code)]
const CONTINUATION_DELAY: Duration = Duration::from_secs(1);

/// Distinguishes between the two retry paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    /// Agent finished normally but issue still needs work. Fast retry, reuse session.
    /// Infrastructure for #618 (multi-turn session reuse).
    #[allow(dead_code)]
    Continuation,
    /// Agent crashed, timed out, or stalled. Backoff retry, fresh session.
    Failure,
    /// Agent stopped on an exhausted usage quota. Due at the quota reset;
    /// doesn't count as a failure attempt.
    QuotaWait,
}

impl std::fmt::Display for RetryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RetryKind::Continuation => write!(f, "continuation"),
            RetryKind::Failure => write!(f, "failure"),
            RetryKind::QuotaWait => write!(f, "quota-wait"),
        }
    }
}

/// A single entry in the retry queue.
#[derive(Debug, Clone)]
pub struct RetryEntry {
    pub owner: String,
    pub repo: String,
    pub issue_number: u64,
    pub kind: RetryKind,
    /// Failure attempt counter (not incremented for continuation retries).
    pub attempt: u32,
    /// When this retry becomes eligible for dispatch.
    pub due_at: Instant,
    /// Human-readable reason for the retry.
    pub reason: String,
    /// For continuation retries: reuse the same session-id.
    /// Infrastructure for #618 (multi-turn session reuse).
    #[allow(dead_code)]
    pub session_id: Option<String>,
    /// Minion ID to resume (if reusing worktree).
    #[allow(dead_code)]
    pub minion_id: Option<String>,
    /// Path to the existing worktree checkout.
    #[allow(dead_code)]
    pub workspace_path: Option<PathBuf>,
    /// GitHub host for this issue.
    pub host: String,
    /// Ready label to restore when the retry spawn itself fails, and to remove
    /// when flagging `gru:blocked` after max retries. Propagated from
    /// `config.daemon.label` through the spawn path so retries preserve a
    /// customized pickup label instead of falling back to `gru:todo`.
    pub ready_label: String,
    /// For quota waits: the agent (`agent_quota`) whose pause must end
    /// before dispatch. Dispatch re-checks it and pushes `due_at` out if a
    /// peer extended the pause meanwhile.
    pub quota_agent: Option<QuotaTarget>,
    /// Consecutive quota waits for this issue, so Lab can stop requeueing
    /// an issue that keeps "hitting the quota" (e.g. a misdetected message).
    pub quota_waits: u32,
    /// For quota waits (and retries held for a quota): the wall-clock reset
    /// time. The entry is also due once
    /// this passes, so a machine that slept through the reset doesn't wait
    /// out the remaining `due_at` (which stops during sleep) as well.
    pub reset_at: Option<DateTime<Utc>>,
}

impl RetryEntry {
    /// Time until this entry is due: the earlier of `due_at` and, for quota
    /// waits, the wall-clock `reset_at` (which keeps counting while the
    /// machine sleeps). Zero once due.
    pub fn remaining(&self, now: Instant, wall_now: DateTime<Utc>) -> Duration {
        let monotonic = self.due_at.saturating_duration_since(now);
        match self.reset_at {
            Some(reset) => monotonic.min(
                reset
                    .signed_duration_since(wall_now)
                    .to_std()
                    .unwrap_or_default(),
            ),
            None => monotonic,
        }
    }
}

/// Longest time to leave a waiting Minion alone after failed reports.
const MAX_REPORT_HOLD_MINS: i64 = 30;

/// In-memory retry queue for the lab poll loop.
///
/// Tracks failed or incomplete Minion runs and schedules them for re-dispatch
/// with exponential backoff (failure) or fixed delay (continuation).
#[derive(Debug)]
pub struct RetryQueue {
    /// Keyed by `"{owner}/{repo}#{issue_number}"` for dedup.
    entries: HashMap<String, RetryEntry>,
    /// Maximum failure retry attempts (0 = no failure retries).
    max_attempts: u32,
    /// Maximum backoff delay in seconds.
    max_backoff_secs: u64,
    /// Quota waits for Minions Lab resumes directly (`gru resume`), which
    /// have no retry entry. Keyed by Minion ID.
    resume_quota_holds: HashMap<String, ResumeQuotaHold>,
    /// Waiting Minions Gru couldn't comment about, by ID: how often in a row,
    /// and when to deal with them again.
    report_holds: HashMap<String, (u32, DateTime<Utc>)>,
}

/// Quota bookkeeping for a directly resumed Minion: how many resumes in a row
/// stopped on quota, and when it may be resumed again.
///
/// `until` is wall-clock time: the hold lasts hours, and an `Instant` would
/// not advance while the machine sleeps.
#[derive(Debug, Clone, Copy)]
struct ResumeQuotaHold {
    waits: u32,
    until: DateTime<Utc>,
}

impl RetryQueue {
    /// Create a new retry queue with the given configuration.
    pub fn new(max_attempts: u32, max_backoff_secs: u64) -> Self {
        Self {
            entries: HashMap::new(),
            max_attempts,
            max_backoff_secs,
            resume_quota_holds: HashMap::new(),
            report_holds: HashMap::new(),
        }
    }

    /// Enqueue a failure retry with exponential backoff.
    ///
    /// Returns `false` if max attempts have been reached (caller should mark as failed).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_failure(
        &mut self,
        host: &str,
        owner: &str,
        repo: &str,
        issue_number: u64,
        current_attempt: u32,
        reason: &str,
        minion_id: Option<&str>,
        workspace_path: Option<PathBuf>,
        ready_label: &str,
    ) -> bool {
        let attempt = current_attempt + 1;
        if self.max_attempts == 0 || attempt > self.max_attempts {
            return false;
        }

        let delay = backoff_delay(attempt, self.max_backoff_secs);
        let key = entry_key(host, owner, repo, issue_number);

        log::info!(
            "🔄 Enqueuing failure retry #{} for {}/{}#{} (backoff {}s): {}",
            attempt,
            owner,
            repo,
            issue_number,
            delay.as_secs(),
            reason
        );

        self.entries.insert(
            key,
            RetryEntry {
                owner: owner.to_string(),
                repo: repo.to_string(),
                issue_number,
                kind: RetryKind::Failure,
                attempt,
                due_at: Instant::now() + delay,
                reason: reason.to_string(),
                session_id: None,
                minion_id: minion_id.map(String::from),
                workspace_path,
                host: host.to_string(),
                ready_label: ready_label.to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );

        true
    }

    /// Enqueue a retry for an issue whose agent stopped on an exhausted
    /// quota, due when the quota resets.
    ///
    /// Unlike [`RetryQueue::enqueue_failure`] this never refuses and keeps
    /// `current_attempt` unchanged: hitting a quota says nothing about
    /// whether the task can succeed, so it must not trip the circuit breaker.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_quota_wait(
        &mut self,
        host: &str,
        owner: &str,
        repo: &str,
        issue_number: u64,
        current_attempt: u32,
        previous_quota_waits: u32,
        until: DateTime<Utc>,
        quota_agent: &QuotaTarget,
        reason: &str,
        ready_label: &str,
    ) {
        let key = entry_key(host, owner, repo, issue_number);
        let due_at = instant_for(until);
        log::info!(
            "⏸️  Enqueuing quota wait for {}/{}#{} (due in {}s): {}",
            owner,
            repo,
            issue_number,
            due_at.saturating_duration_since(Instant::now()).as_secs(),
            reason
        );
        self.entries.insert(
            key,
            RetryEntry {
                owner: owner.to_string(),
                repo: repo.to_string(),
                issue_number,
                kind: RetryKind::QuotaWait,
                attempt: current_attempt,
                due_at,
                reason: reason.to_string(),
                session_id: None,
                minion_id: None,
                workspace_path: None,
                host: host.to_string(),
                ready_label: ready_label.to_string(),
                quota_agent: Some(quota_agent.clone()),
                quota_waits: previous_quota_waits.saturating_add(1),
                reset_at: Some(until),
            },
        );
    }

    /// Enqueue a continuation retry with fixed 1-second delay.
    ///
    /// Infrastructure for #618 (multi-turn session reuse). The trigger — detecting
    /// a clean exit where the issue is still open — will be wired up in that issue.
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_continuation(
        &mut self,
        host: &str,
        owner: &str,
        repo: &str,
        issue_number: u64,
        session_id: &str,
        minion_id: &str,
        workspace_path: PathBuf,
        reason: &str,
        ready_label: &str,
    ) {
        let key = entry_key(host, owner, repo, issue_number);

        log::info!(
            "🔄 Enqueuing continuation retry for {}/{}#{}: {}",
            owner,
            repo,
            issue_number,
            reason
        );

        self.entries.insert(
            key,
            RetryEntry {
                owner: owner.to_string(),
                repo: repo.to_string(),
                issue_number,
                kind: RetryKind::Continuation,
                attempt: 0, // continuation retries don't count as failure attempts
                due_at: Instant::now() + CONTINUATION_DELAY,
                reason: reason.to_string(),
                session_id: Some(session_id.to_string()),
                minion_id: Some(minion_id.to_string()),
                workspace_path: Some(workspace_path),
                host: host.to_string(),
                ready_label: ready_label.to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );
    }

    /// Remove and return all entries whose due_at has passed.
    ///
    /// Continuation retries are returned first (higher priority).
    pub fn take_due(&mut self) -> Vec<RetryEntry> {
        let now = Instant::now();
        let wall_now = Utc::now();
        let due_keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.remaining(now, wall_now).is_zero())
            .map(|(key, _)| key.clone())
            .collect();

        let mut due: Vec<RetryEntry> = due_keys
            .into_iter()
            .filter_map(|key| self.entries.remove(&key))
            .collect();

        // Continuation retries get priority
        due.sort_by_key(|e| match e.kind {
            RetryKind::Continuation => 0,
            RetryKind::Failure | RetryKind::QuotaWait => 1,
        });

        due
    }

    /// Re-insert an entry that was taken but couldn't be dispatched (e.g., no slots).
    ///
    /// Preserves the original `due_at` so the backoff timer isn't reset.
    pub fn reinsert(&mut self, entry: RetryEntry) {
        let key = entry_key(&entry.host, &entry.owner, &entry.repo, entry.issue_number);
        self.entries.insert(key, entry);
    }

    /// Cancel a retry for a specific issue (e.g., issue was closed or re-dispatched).
    pub fn cancel(&mut self, host: &str, owner: &str, repo: &str, issue_number: u64) {
        let key = entry_key(host, owner, repo, issue_number);
        if self.entries.remove(&key).is_some() {
            log::info!("🚫 Cancelled retry for {}/{}#{}", owner, repo, issue_number);
        }
    }

    /// Check if an issue has a pending retry.
    pub fn has_pending(&self, host: &str, owner: &str, repo: &str, issue_number: u64) -> bool {
        let key = entry_key(host, owner, repo, issue_number);
        self.entries.contains_key(&key)
    }

    /// Records that a directly resumed Minion stopped on quota and must not
    /// be resumed before `until`. An existing hold is never shortened, like
    /// the shared pause. Returns how many resumes in a row have now stopped
    /// on quota.
    pub fn record_resume_quota_wait(&mut self, minion_id: &str, until: DateTime<Utc>) -> u32 {
        let hold = self
            .resume_quota_holds
            .entry(minion_id.to_string())
            .or_insert(ResumeQuotaHold { waits: 0, until });
        hold.waits = hold.waits.saturating_add(1);
        hold.until = hold.until.max(until);
        hold.waits
    }

    /// Forgets a directly resumed Minion's quota waits (its last resume
    /// ended for some other reason).
    pub fn clear_resume_quota_waits(&mut self, minion_id: &str) {
        self.resume_quota_holds.remove(minion_id);
    }

    /// When a directly resumed Minion may be resumed again, if that's still
    /// in the future.
    pub fn resume_quota_hold(&self, minion_id: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.resume_quota_holds
            .get(minion_id)
            .map(|hold| hold.until)
            .filter(|until| *until > now)
    }

    /// Records that Gru couldn't say on the issue what is wrong with a waiting
    /// Minion. It is left alone for a minute, then twice as long each time, up
    /// to [`MAX_REPORT_HOLD_MINS`].
    pub fn record_report_failure(&mut self, minion_id: &str, now: DateTime<Utc>) {
        let (failures, until) = self
            .report_holds
            .entry(minion_id.to_string())
            .or_insert((0, now));
        let mins = 2i64.saturating_pow(*failures).min(MAX_REPORT_HOLD_MINS);
        *failures = failures.saturating_add(1);
        *until = now + chrono::Duration::minutes(mins);
    }

    /// Ends the hold and its backoff.
    pub fn clear_report_hold(&mut self, minion_id: &str) {
        self.report_holds.remove(minion_id);
    }

    /// Whether to leave a waiting Minion alone for now.
    pub fn is_report_held(&self, minion_id: &str, now: DateTime<Utc>) -> bool {
        self.report_holds
            .get(minion_id)
            .is_some_and(|(_, until)| *until > now)
    }

    /// Get all pending retry entries (for status display).
    pub fn pending_entries(&self) -> Vec<&RetryEntry> {
        let (now, wall_now) = (Instant::now(), Utc::now());
        let mut entries: Vec<&RetryEntry> = self.entries.values().collect();
        entries.sort_by_key(|e| e.remaining(now, wall_now));
        entries
    }

    /// Number of pending retries.
    #[allow(dead_code)] // Used in tests
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Compute the key for deduplication.
///
/// Includes `host` to avoid collisions when the same `owner/repo#issue`
/// exists on different GitHub hosts (e.g., github.com vs GHE).
fn entry_key(host: &str, owner: &str, repo: &str, issue_number: u64) -> String {
    format!("{}:{}/{}#{}", host, owner, repo, issue_number)
}

/// Compute exponential backoff delay: `min(10s × 2^(attempt-1), max_backoff)`.
///
/// Uses integer arithmetic to avoid floating-point precision artifacts.
fn backoff_delay(attempt: u32, max_backoff_secs: u64) -> Duration {
    let exponent = attempt.saturating_sub(1);
    // checked_shl returns None on overflow (exponent >= 64), which we cap to max_backoff
    let delay_secs = 1u64
        .checked_shl(exponent)
        .and_then(|multiplier| DEFAULT_BASE_DELAY_SECS.checked_mul(multiplier))
        .unwrap_or(max_backoff_secs);
    Duration::from_secs(delay_secs.min(max_backoff_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> QuotaTarget {
        crate::agent_registry::quota_target(name, None)
    }

    #[test]
    fn test_backoff_delay() {
        // attempt 1: 10s * 2^0 = 10s
        assert_eq!(backoff_delay(1, 300), Duration::from_secs(10));
        // attempt 2: 10s * 2^1 = 20s
        assert_eq!(backoff_delay(2, 300), Duration::from_secs(20));
        // attempt 3: 10s * 2^2 = 40s
        assert_eq!(backoff_delay(3, 300), Duration::from_secs(40));
        // attempt 4: 10s * 2^3 = 80s
        assert_eq!(backoff_delay(4, 300), Duration::from_secs(80));
        // attempt 5: 10s * 2^4 = 160s
        assert_eq!(backoff_delay(5, 300), Duration::from_secs(160));
        // attempt 6: 10s * 2^5 = 320s → capped at 300s
        assert_eq!(backoff_delay(6, 300), Duration::from_secs(300));
    }

    #[test]
    fn test_enqueue_quota_wait_keeps_attempt_and_due_time() {
        let mut queue = RetryQueue::new(1, 300);
        let reset = Utc::now() + chrono::Duration::hours(4);
        queue.enqueue_quota_wait(
            "github.com",
            "owner",
            "repo",
            42,
            1,
            0,
            reset,
            &agent("antigravity"),
            "quota",
            "gru:todo",
        );
        assert!(queue.has_pending("github.com", "owner", "repo", 42));
        let entry = queue.pending_entries()[0].clone();
        assert_eq!(entry.kind, RetryKind::QuotaWait);
        assert_eq!(entry.attempt, 1, "quota waits don't count as attempts");
        assert_eq!(entry.reset_at, Some(reset));
        let due_in = entry.due_at.saturating_duration_since(Instant::now());
        assert!(due_in > Duration::from_secs(4 * 3600 - 60));
        assert_eq!(entry.quota_agent, Some(agent("antigravity")));
        assert_eq!(entry.quota_waits, 1);
        assert!(queue.take_due().is_empty(), "not due before the reset");

        // The attempt budget is untouched: one real failure is still allowed
        // from attempt 0 even though a quota wait happened at attempt 1.
        assert!(queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            7,
            0,
            "boom",
            None,
            None,
            "gru:todo"
        ));
    }

    #[test]
    fn test_quota_wait_entry_is_due_after_reset() {
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_quota_wait(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            0,
            Utc::now(),
            &agent("claude"),
            "quota",
            "gru:todo",
        );
        let due = queue.take_due();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].kind, RetryKind::QuotaWait);
    }

    #[test]
    fn test_remaining_uses_earlier_of_monotonic_and_wall_clock() {
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_quota_wait(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            0,
            Utc::now() + chrono::Duration::hours(4),
            &agent("claude"),
            "quota",
            "gru:todo",
        );
        let mut entry = queue.pending_entries()[0].clone();
        let (now, wall_now) = (Instant::now(), Utc::now());
        assert!(entry.remaining(now, wall_now) > Duration::from_secs(3 * 3600));
        // After a suspend, the wall clock has moved on but `due_at` hasn't.
        entry.reset_at = Some(wall_now + chrono::Duration::minutes(10));
        let left = entry.remaining(now, wall_now);
        assert!(left <= Duration::from_secs(600) && left > Duration::from_secs(590));
        entry.reset_at = Some(wall_now - chrono::Duration::minutes(1));
        assert!(entry.remaining(now, wall_now).is_zero());
    }

    #[test]
    fn test_quota_wait_is_due_at_wall_clock_reset_after_sleep() {
        // After a suspend, `due_at` (monotonic) is still in the future but
        // the wall-clock reset has passed: the entry is due.
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_quota_wait(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            0,
            Utc::now() + chrono::Duration::hours(4),
            &agent("claude"),
            "quota",
            "gru:todo",
        );
        let mut entry = queue.take_due().pop().map_or_else(
            || queue.pending_entries()[0].clone(),
            |e| panic!("due too early: {e:?}"),
        );
        entry.reset_at = Some(Utc::now() - chrono::Duration::minutes(1));
        queue.reinsert(entry);
        assert_eq!(queue.take_due().len(), 1);
    }

    #[test]
    fn test_backoff_capped() {
        // With low cap, all attempts are capped
        assert_eq!(backoff_delay(1, 5), Duration::from_secs(5));
        assert_eq!(backoff_delay(3, 5), Duration::from_secs(5));
    }

    #[test]
    fn test_enqueue_failure_respects_max_attempts() {
        let mut queue = RetryQueue::new(2, 300);

        // Attempt 1 (from 0): should succeed
        assert!(queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            "timeout",
            None,
            None,
            "gru:todo"
        ));
        assert_eq!(queue.len(), 1);

        // Attempt 2 (from 1): should succeed
        queue.entries.clear();
        assert!(queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            1,
            "timeout",
            None,
            None,
            "gru:todo"
        ));

        // Attempt 3 (from 2): exceeds max_attempts=2, should fail
        queue.entries.clear();
        assert!(!queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            2,
            "timeout",
            None,
            None,
            "gru:todo",
        ));
    }

    #[test]
    fn test_enqueue_failure_disabled() {
        let mut queue = RetryQueue::new(0, 300);
        assert!(!queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            "timeout",
            None,
            None,
            "gru:todo",
        ));
    }

    #[test]
    fn test_enqueue_continuation() {
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_continuation(
            "github.com",
            "owner",
            "repo",
            42,
            "session-123",
            "M001",
            PathBuf::from("/tmp/worktree"),
            "issue still open",
            "gru:todo",
        );
        assert_eq!(queue.len(), 1);

        let entries = queue.pending_entries();
        assert_eq!(entries[0].kind, RetryKind::Continuation);
        assert_eq!(entries[0].session_id.as_deref(), Some("session-123"));
        assert_eq!(entries[0].attempt, 0);
    }

    #[test]
    fn test_take_due_returns_due_entries() {
        let mut queue = RetryQueue::new(3, 300);

        // Insert an entry that's already due
        let key = entry_key("github.com", "owner", "repo", 42);
        queue.entries.insert(
            key,
            RetryEntry {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                issue_number: 42,
                kind: RetryKind::Failure,
                attempt: 1,
                due_at: Instant::now() - Duration::from_secs(1), // already past
                reason: "test".to_string(),
                session_id: None,
                minion_id: None,
                workspace_path: None,
                host: "github.com".to_string(),
                ready_label: "gru:todo".to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );

        let due = queue.take_due();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].issue_number, 42);
        assert!(queue.is_empty());
    }

    #[test]
    fn test_take_due_skips_future_entries() {
        let mut queue = RetryQueue::new(3, 300);

        let key = entry_key("github.com", "owner", "repo", 42);
        queue.entries.insert(
            key,
            RetryEntry {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                issue_number: 42,
                kind: RetryKind::Failure,
                attempt: 1,
                due_at: Instant::now() + Duration::from_secs(3600), // far future
                reason: "test".to_string(),
                session_id: None,
                minion_id: None,
                workspace_path: None,
                host: "github.com".to_string(),
                ready_label: "gru:todo".to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );

        let due = queue.take_due();
        assert!(due.is_empty());
        assert_eq!(queue.len(), 1); // still in queue
    }

    #[test]
    fn test_take_due_prioritizes_continuation() {
        let mut queue = RetryQueue::new(3, 300);
        let now = Instant::now() - Duration::from_secs(1);

        // Insert failure first
        queue.entries.insert(
            entry_key("github.com", "owner", "repo", 1),
            RetryEntry {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                issue_number: 1,
                kind: RetryKind::Failure,
                attempt: 1,
                due_at: now,
                reason: "crash".to_string(),
                session_id: None,
                minion_id: None,
                workspace_path: None,
                host: "github.com".to_string(),
                ready_label: "gru:todo".to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );

        // Then continuation
        queue.entries.insert(
            entry_key("github.com", "owner", "repo", 2),
            RetryEntry {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                issue_number: 2,
                kind: RetryKind::Continuation,
                attempt: 0,
                due_at: now,
                reason: "still open".to_string(),
                session_id: Some("sess".to_string()),
                minion_id: Some("M001".to_string()),
                workspace_path: Some(PathBuf::from("/tmp")),
                host: "github.com".to_string(),
                ready_label: "gru:todo".to_string(),
                quota_agent: None,
                quota_waits: 0,
                reset_at: None,
            },
        );

        let due = queue.take_due();
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].kind, RetryKind::Continuation); // continuation first
        assert_eq!(due[1].kind, RetryKind::Failure);
    }

    #[test]
    fn test_cancel() {
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            "timeout",
            None,
            None,
            "gru:todo",
        );
        assert_eq!(queue.len(), 1);

        queue.cancel("github.com", "owner", "repo", 42);
        assert!(queue.is_empty());
    }

    #[test]
    fn test_has_pending() {
        let mut queue = RetryQueue::new(3, 300);
        assert!(!queue.has_pending("github.com", "owner", "repo", 42));

        queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            "timeout",
            None,
            None,
            "gru:todo",
        );
        assert!(queue.has_pending("github.com", "owner", "repo", 42));
    }

    #[test]
    fn test_dedup_overwrites_existing() {
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            0,
            "first",
            None,
            None,
            "gru:todo",
        );
        queue.enqueue_failure(
            "github.com",
            "owner",
            "repo",
            42,
            1,
            "second",
            None,
            None,
            "gru:todo",
        );

        assert_eq!(queue.len(), 1); // same key, overwritten
        let entries = queue.pending_entries();
        assert_eq!(entries[0].reason, "second");
        assert_eq!(entries[0].attempt, 2);
    }

    #[test]
    fn test_retry_kind_display() {
        assert_eq!(format!("{}", RetryKind::Continuation), "continuation");
        assert_eq!(format!("{}", RetryKind::Failure), "failure");
    }

    #[test]
    fn test_reinsert_preserves_due_at() {
        let mut queue = RetryQueue::new(3, 300);
        let original_due = Instant::now() - Duration::from_secs(5);

        let entry = RetryEntry {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            issue_number: 42,
            kind: RetryKind::Failure,
            attempt: 2,
            due_at: original_due,
            reason: "crash".to_string(),
            session_id: None,
            minion_id: None,
            workspace_path: None,
            host: "github.com".to_string(),
            ready_label: "gru:todo".to_string(),
            quota_agent: None,
            quota_waits: 0,
            reset_at: None,
        };

        queue.reinsert(entry);
        assert_eq!(queue.len(), 1);

        let entries = queue.pending_entries();
        assert_eq!(entries[0].due_at, original_due);
        assert_eq!(entries[0].attempt, 2);
    }

    #[test]
    fn report_holds_back_off_up_to_a_limit() {
        let mut queue = RetryQueue::new(3, 300);
        let now = Utc::now();
        assert!(!queue.is_report_held("M1", now));
        for mins in [1, 2, 4, 8, 16, 30, 30] {
            queue.record_report_failure("M1", now);
            let end = now + chrono::Duration::minutes(mins);
            assert!(queue.is_report_held("M1", end - chrono::Duration::seconds(1)));
            assert!(!queue.is_report_held("M1", end));
        }
        assert!(!queue.is_report_held("M2", now));
        queue.clear_report_hold("M1");
        assert!(!queue.is_report_held("M1", now));
    }

    #[test]
    fn resume_quota_waits_count_and_hold() {
        let mut queue = RetryQueue::new(3, 300);
        let now = Utc::now();
        let later = now + chrono::Duration::minutes(10);
        assert_eq!(queue.resume_quota_hold("M1", now), None);
        assert_eq!(queue.record_resume_quota_wait("M1", later), 1);
        assert_eq!(queue.record_resume_quota_wait("M1", later), 2);
        // An earlier deadline doesn't shorten the hold.
        assert_eq!(queue.record_resume_quota_wait("M1", now), 3);
        assert_eq!(queue.resume_quota_hold("M1", now), Some(later));
        assert_eq!(queue.resume_quota_hold("M1", now), Some(later));
        assert_eq!(queue.resume_quota_hold("M1", later), None);
        assert_eq!(queue.resume_quota_hold("M2", now), None);
        queue.clear_resume_quota_waits("M1");
        assert_eq!(queue.resume_quota_hold("M1", now), None);
        assert_eq!(queue.record_resume_quota_wait("M1", later), 1);
    }
}
