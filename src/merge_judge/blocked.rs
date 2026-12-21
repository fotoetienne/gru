//! Merges GitHub refuses until something about the PR or repository changes:
//! auto-merge is turned off, or a branch requirement isn't met. Trying again
//! can't help, so Gru says why once and then only checks for a change.

use super::*;

/// Minutes between checks of whether a blocked merge can go ahead.
pub(super) const BLOCKED_RECHECK_MINUTES: i64 = 2;

/// Limit on reading what blocks a merge. API retries and rate-limit waits can
/// take much longer, and the Lab's sweep must get on to other PRs' merges.
const READ_CONDITIONS_TIMEOUT: Duration = Duration::from_secs(30);

/// Error of a merge that can't succeed until something changes.
#[derive(Debug)]
pub(crate) struct MergeBlocked {
    pub(super) reason: String,
}

impl std::fmt::Display for MergeBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "blocked until something changes: {}", self.reason)
    }
}

impl std::error::Error for MergeBlocked {}

/// What decides whether GitHub accepts a merge of the PR now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MergeConditions {
    /// `mergeStateStatus`.
    status: String,
    base: String,
    merge_queue: bool,
    /// `None` if GitHub didn't say.
    auto_merge_allowed: Option<bool>,
    unresolved_threads: usize,
    /// Whether the base branch requires threads to be resolved; `None` if its
    /// rules couldn't be read.
    threads_required: Option<bool>,
    review_decision: Option<String>,
}

/// `with_rules` adds the branch rules and merge queue, which older GitHub
/// Enterprise Server versions don't have.
fn conditions_query(with_rules: bool, after: &str) -> String {
    let rules = if with_rules {
        "mergeQueue { id } baseRef { branchProtectionRule { requiresConversationResolution } \
         refUpdateRule { requiresConversationResolution } \
         rules(first: 100) { nodes { parameters { \
         ... on PullRequestParameters { requiredReviewThreadResolution } } } } }"
    } else {
        ""
    };
    format!(
        "query PrMergeConditions($owner: String!, $repo: String!, $number: Int!) {{ \
         repository(owner: $owner, name: $repo) {{ pullRequest(number: $number) {{ \
         mergeStateStatus baseRefName reviewDecision repository {{ autoMergeAllowed }} \
         reviewThreads(first: 100{after}) {{ pageInfo {{ hasNextPage endCursor }} \
         nodes {{ isResolved }} }} {rules} }} }} }}"
    )
}

#[derive(Deserialize)]
struct GqlResolved {
    #[serde(rename = "isResolved")]
    is_resolved: bool,
}

#[derive(Deserialize)]
struct GqlConditions {
    #[serde(rename = "reviewThreads")]
    threads: GqlCursorPage<GqlResolved>,
    #[serde(flatten)]
    rest: serde_json::Value,
}

impl GqlConditions {
    /// Everything except the thread count, which can span pages.
    fn conditions(&self, with_rules: bool) -> Result<MergeConditions> {
        let pr = &self.rest;
        let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
        let base_ref = &pr["baseRef"];
        let threads_required = with_rules.then(|| {
            // `branchProtectionRule` is null without admin access;
            // `refUpdateRule` is what other tokens see of the same rule.
            base_ref["branchProtectionRule"]["requiresConversationResolution"] == true
                || base_ref["refUpdateRule"]["requiresConversationResolution"] == true
                || base_ref["rules"]["nodes"].as_array().is_some_and(|rules| {
                    rules
                        .iter()
                        .any(|r| r["parameters"]["requiredReviewThreadResolution"] == true)
                })
        });
        Ok(MergeConditions {
            status: text(&pr["mergeStateStatus"]).context("PR merge state status is missing")?,
            base: text(&pr["baseRefName"]).unwrap_or_default(),
            merge_queue: pr["mergeQueue"].is_object(),
            auto_merge_allowed: pr["repository"]["autoMergeAllowed"].as_bool(),
            unresolved_threads: 0,
            threads_required,
            review_decision: text(&pr["reviewDecision"]),
        })
    }

    fn unresolved(&self) -> usize {
        self.threads
            .nodes
            .iter()
            .flatten()
            .filter(|t| !t.is_resolved)
            .count()
    }
}

impl MergeConditions {
    /// Why GitHub reports this `mergeStateStatus`.
    fn status_reason(&self) -> String {
        if self.status != "BLOCKED" {
            return format!("GitHub reports mergeStateStatus {}", self.status);
        }
        let mut unmet = Vec::new();
        let threads = match self.unresolved_threads {
            1 => "1 unresolved review thread".to_string(),
            n => format!("{n} unresolved review threads"),
        };
        match self.threads_required {
            _ if self.unresolved_threads == 0 => {}
            Some(true) => unmet.push(format!(
                "{threads}, and `{}` requires every thread to be resolved",
                self.base
            )),
            Some(false) => {}
            None => unmet.push(format!(
                "{threads} (couldn't read whether `{}` requires them to be resolved)",
                self.base
            )),
        }
        match self.review_decision.as_deref() {
            Some("REVIEW_REQUIRED") => unmet.push("a required approval is missing".to_string()),
            Some("CHANGES_REQUESTED") => unmet.push("a reviewer requested changes".to_string()),
            _ => {}
        }
        if unmet.is_empty() {
            unmet.push("a branch protection or ruleset requirement is unmet".to_string());
        }
        format!("GitHub reports the PR as BLOCKED: {}", unmet.join("; "))
    }

    /// Why a merge can't succeed until something changes, if that is so. A
    /// merge that isn't `direct` can wait for requirements as an auto-merge,
    /// unless the repository has auto-merge turned off. A base branch with a
    /// merge queue is always `BLOCKED`, so that status proves nothing there.
    fn block_reason(&self, direct: bool) -> Option<String> {
        // `UNKNOWN`: GitHub is still computing it, so an ordinary retry will do.
        if self.merge_queue || self.status == "UNKNOWN" {
            return None;
        }
        if direct {
            return (self.status == "BLOCKED").then(|| self.status_reason());
        }
        // `gh pr merge --auto` merges right away in these states.
        let mergeable_now = matches!(self.status.as_str(), "CLEAN" | "HAS_HOOKS" | "UNSTABLE");
        (self.auto_merge_allowed == Some(false) && !mergeable_now).then(|| {
            format!(
                "auto-merge is turned off for this repository, so the PR can't wait for its \
                 requirements, and {}",
                self.status_reason()
            )
        })
    }
}

async fn read_conditions(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    with_rules: bool,
) -> Result<MergeConditions> {
    let mut after = String::new();
    let mut unresolved = 0;
    loop {
        let query = conditions_query(with_rules, &after);
        let page: GqlConditions = run_pr_graphql(host, owner, repo, pr_number, &query, false)
            .await?
            .context("GraphQL is unavailable")?;
        unresolved += page.unresolved();
        match page.threads.next()? {
            Some(next) => after = next,
            None => {
                return Ok(MergeConditions {
                    unresolved_threads: unresolved,
                    ..page.conditions(with_rules)?
                })
            }
        }
    }
}

/// Uncached merge conditions, read within [`READ_CONDITIONS_TIMEOUT`]. Leaves
/// out the branch rules when they can't be read (an old GitHub Enterprise
/// Server, or a token without access).
async fn fetch_merge_conditions(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
) -> Result<MergeConditions> {
    let read = async {
        let e = match read_conditions(host, owner, repo, pr_number, true).await {
            Ok(c) => return Ok(c),
            Err(e) => e,
        };
        log::debug!("Reading PR #{pr_number}'s branch rules failed: {e:#}");
        let conditions = read_conditions(host, owner, repo, pr_number, false).await?;
        // A queue makes `BLOCKED` normal, so it must not be taken as absent
        // just because the rules couldn't be read.
        let state = fetch_merge_state(host, owner, repo, pr_number, 1).await?;
        Ok(MergeConditions {
            merge_queue: state.merge_queue,
            ..conditions
        })
    };
    tokio::time::timeout(READ_CONDITIONS_TIMEOUT, read)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")))
        .with_context(|| format!("Failed to read what blocks PR #{pr_number}"))
}

/// The error for a merge of `pending` that GitHub refused with `failure`: a
/// [`MergeBlocked`] if only a change can fix it, else an ordinary error.
pub(super) async fn explain_merge_failure(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    failure: String,
) -> anyhow::Error {
    let conditions = match fetch_merge_conditions(host, owner, repo, pr_number).await {
        Ok(c) => c,
        Err(e) => {
            log::warn!("Could not find out why PR #{pr_number} can't merge: {e:#}");
            return anyhow::anyhow!(failure);
        }
    };
    match conditions.block_reason(pending.direct) {
        Some(reason) => MergeBlocked { reason }.into(),
        None if conditions.status == "BLOCKED" => {
            anyhow::anyhow!("{failure} ({})", conditions.status_reason())
        }
        None => anyhow::anyhow!(failure),
    }
}

/// Say what an auto-merge that was just enabled is waiting for, if GitHub
/// reports the PR as `BLOCKED`. Best effort.
pub(super) async fn report_held_auto_merge(host: &str, owner: &str, repo: &str, pr_number: &str) {
    match fetch_merge_conditions(host, owner, repo, pr_number).await {
        Ok(c) if c.status == "BLOCKED" => println!(
            "⏳ GitHub is holding the auto-merge of PR #{pr_number}. {}",
            c.status_reason()
        ),
        Ok(_) => {}
        Err(e) => log::debug!("Could not check PR #{pr_number}'s auto-merge: {e:#}"),
    }
}

/// Whether an earlier attempt at `pending` was blocked and still would be. If
/// so, callers don't try the merge, and an `approved` one is kept pending.
/// Reports the reason only when it changed or the approval is new.
pub(crate) async fn merge_still_blocked(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    approved: bool,
    state: &mut JudgeState,
) -> bool {
    let Some(known) = state.blocked_reason(pending).map(str::to_string) else {
        return false;
    };
    let reason = match fetch_merge_conditions(host, owner, repo, pr_number).await {
        // GitHub is still working out the state; nothing to go on yet.
        Ok(c) if c.status == "UNKNOWN" => known.clone(),
        Ok(c) => match c.block_reason(pending.direct) {
            Some(reason) => reason,
            None => {
                println!("🔓 PR #{pr_number} is no longer blocked; trying the merge again");
                state.clear_blocked_merge();
                return false;
            }
        },
        Err(e) => {
            log::warn!("Could not check whether PR #{pr_number} is still blocked: {e:#}");
            known.clone()
        }
    };
    let newly_approved = approved && !state.has_pending_merge();
    if reason != known || newly_approved {
        println!("⛔ PR #{pr_number} still can't merge: {reason}");
    }
    if newly_approved {
        state.set_queued_merge(pending.clone());
    }
    state.recheck_blocked_merge(reason);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: serde_json::Value, with_rules: bool) -> MergeConditions {
        let page: GqlConditions = serde_json::from_value(json).unwrap();
        MergeConditions {
            unresolved_threads: page.unresolved(),
            ..page.conditions(with_rules).unwrap()
        }
    }

    fn response(status: &str, auto_merge: bool, base_ref: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "mergeStateStatus": status, "baseRefName": "main", "reviewDecision": null,
            "repository": {"autoMergeAllowed": auto_merge}, "mergeQueue": null, "baseRef": base_ref,
            "reviewThreads": {"pageInfo": {"hasNextPage": false},
                "nodes": [{"isResolved": false}, {"isResolved": true}, {"isResolved": false}]}
        })
    }

    fn ruleset() -> serde_json::Value {
        serde_json::json!({"branchProtectionRule": null, "rules": {"nodes": [
            {"parameters": null}, {"parameters": {}},
            {"parameters": {"requiredReviewThreadResolution": true}}]}})
    }

    #[test]
    fn required_threads_are_reported_with_the_count() {
        let protection =
            serde_json::json!({"branchProtectionRule": {"requiresConversationResolution": true}});
        // Without admin access.
        let update_rule = serde_json::json!({"branchProtectionRule": null,
            "refUpdateRule": {"requiresConversationResolution": true}});
        for base_ref in [ruleset(), protection, update_rule] {
            let reason = parse(response("BLOCKED", true, base_ref), true)
                .block_reason(true)
                .unwrap();
            assert!(
                reason.contains("2 unresolved review threads, and `main` requires"),
                "{reason}"
            );
        }
    }

    #[test]
    fn threads_are_not_blamed_when_not_required() {
        let c = parse(response("BLOCKED", true, serde_json::Value::Null), true);
        let reason = c.block_reason(true).unwrap();
        assert!(!reason.contains("thread"), "{reason}");
        assert!(reason.contains("requirement is unmet"), "{reason}");
        // Rules unreadable: say so rather than guess.
        let c = parse(response("BLOCKED", true, serde_json::Value::Null), false);
        assert!(c.block_reason(true).unwrap().contains("couldn't read"));
    }

    #[test]
    fn missing_approval_is_reported() {
        let mut json = response("BLOCKED", true, serde_json::Value::Null);
        json["reviewDecision"] = "REVIEW_REQUIRED".into();
        let reason = parse(json, true).block_reason(true).unwrap();
        assert!(reason.contains("required approval is missing"), "{reason}");
    }

    #[test]
    fn auto_merge_blocks_only_when_turned_off() {
        let c = parse(response("BLOCKED", false, ruleset()), true);
        let reason = c.block_reason(false).unwrap();
        assert!(reason.contains("auto-merge is turned off"), "{reason}");
        assert!(reason.contains("2 unresolved review threads"), "{reason}");
        // GitHub can hold the merge itself.
        assert_eq!(
            parse(response("BLOCKED", true, ruleset()), true).block_reason(false),
            None
        );
        // No waiting needed.
        for direct in [true, false] {
            let c = parse(response("CLEAN", false, ruleset()), true);
            assert_eq!(c.block_reason(direct), None);
        }
        // A merge queue accepts a BLOCKED PR.
        let mut json = response("BLOCKED", true, ruleset());
        json["mergeQueue"] = serde_json::json!({"id": "MQ_1"});
        let c = parse(json, true);
        assert_eq!(c.block_reason(true), None);
        // Auto-merge off doesn't rule out the queue either.
        let c = MergeConditions {
            auto_merge_allowed: Some(false),
            ..c
        };
        assert_eq!(c.block_reason(false), None);
        let c = parse(response("UNKNOWN", false, ruleset()), true);
        assert_eq!(c.block_reason(false), None);
    }

    #[cfg(unix)]
    mod end_to_end {
        use super::*;
        use crate::github::fake_gh::{count, run_in_child};

        fn run(test: &str, env: &[(&str, &str)]) -> Option<Vec<String>> {
            let mut env = env.to_vec();
            env.push(("FAKE_PR", "9"));
            run_in_child(
                &format!("merge_judge::blocked::tests::end_to_end::{test}"),
                &env,
            )
        }

        fn pending() -> PendingMerge {
            PendingMerge {
                head_sha: "abc".to_string(),
                base_ref: "main".to_string(),
                direct: std::env::var_os("FAKE_DIRECT").is_some(),
            }
        }

        async fn merge(pending: &PendingMerge) -> Result<MergeOutcome> {
            finish_merge("github.com", "o", "r", "9", pending, None, "abc", true).await
        }

        async fn still_blocked(p: &PendingMerge, approved: bool, state: &mut JudgeState) -> bool {
            merge_still_blocked("github.com", "o", "r", "9", p, approved, state).await
        }

        const OPEN: &str = r#"{"isResolved":false},{"isResolved":true},{"isResolved":false}"#;

        /// Auto-merge off, or a direct merge on a `BLOCKED` PR: one attempt,
        /// a reason with the thread count, then no more attempts.
        #[tokio::test]
        async fn blocked_merge_is_explained_and_not_retried() {
            let test = "blocked_merge_is_explained_and_not_retried";
            let threads = ("FAKE_THREADS", OPEN);
            let blocked = ("FAKE_MERGE_STATE", "BLOCKED");
            if let Some(calls) = run(test, &[threads, blocked, ("FAKE_AUTO_MERGE", "off")]) {
                assert_eq!(count(&calls, "pr merge 9"), 1, "{calls:#?}");
                let calls = run(test, &[threads, blocked, ("FAKE_DIRECT", "yes")]).unwrap();
                assert_eq!(count(&calls, "pulls/9/merge"), 0, "{calls:#?}");
                return;
            }
            let pending = pending();
            let err = merge(&pending).await.unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("2 unresolved review threads"), "{text}");
            assert_eq!(
                text.contains("auto-merge is turned off"),
                !pending.direct,
                "{text}"
            );

            // Both for a judged PR and for the Lab's sweep of an unjudged one.
            for judged in [true, false] {
                let mut state = JudgeState::new();
                assert!(state.note_merge_failure(pending.clone(), &err, judged));
                assert_eq!(state.has_pending_merge(), judged);
                assert!(state.due_pending_merge().is_none());
                for _ in 0..3 {
                    assert!(still_blocked(&pending, judged, &mut state).await);
                }
                // Never counted as failing attempts.
                assert_eq!(state.pending_merge_counters_for_test().1, 0);
                // Another head or base isn't covered by the block.
                let other = PendingMerge {
                    head_sha: "def".to_string(),
                    ..pending.clone()
                };
                assert!(!still_blocked(&other, judged, &mut state).await);
            }
        }

        #[tokio::test]
        async fn merge_is_retried_once_unblocked() {
            let test = "merge_is_retried_once_unblocked";
            let off = ("FAKE_AUTO_MERGE", "off");
            if run(test, &[off, ("FAKE_MERGE_STATE", "CLEAN")]).is_some() {
                // Auto-merge turned on while the PR is still blocked.
                run(test, &[("FAKE_MERGE_STATE", "BLOCKED")]).unwrap();
                run(
                    test,
                    &[
                        off,
                        ("FAKE_MERGE_STATE", "UNKNOWN"),
                        ("FAKE_EXPECT", "held"),
                    ],
                )
                .unwrap();
                return;
            }
            let pending = pending();
            let mut state = JudgeState::new();
            let err = MergeBlocked {
                reason: "r".to_string(),
            };
            assert!(state.note_merge_failure(pending.clone(), &err.into(), true));
            let held = still_blocked(&pending, true, &mut state).await;
            assert_eq!(held, std::env::var_os("FAKE_EXPECT").is_some());
            assert!(state.has_pending_merge());
        }

        /// GitHub accepts the auto-merge but holds it.
        #[tokio::test]
        async fn accepted_auto_merge_still_succeeds_when_blocked() {
            let test = "accepted_auto_merge_still_succeeds_when_blocked";
            let env = [("FAKE_THREADS", OPEN), ("FAKE_MERGE_STATE", "BLOCKED")];
            if let Some(calls) = run(test, &env) {
                assert_eq!(count(&calls, "PrMergeConditions"), 1, "{calls:#?}");
                return;
            }
            assert_eq!(
                merge(&pending()).await.unwrap(),
                MergeOutcome::AutoMergeQueued
            );
        }

        /// A check that hangs ends in time and leaves the merge blocked. Time
        /// is paused, so the limit passes at once.
        #[tokio::test(start_paused = true)]
        async fn hanging_check_keeps_the_merge_blocked() {
            let test = "hanging_check_keeps_the_merge_blocked";
            let env = [("FAKE_RULES", "hang"), ("FAKE_MERGE_STATE", "CLEAN")];
            if run(test, &env).is_some() {
                return;
            }
            let pending = pending();
            let mut state = JudgeState::new();
            let err = MergeBlocked {
                reason: "r".to_string(),
            };
            state.note_merge_failure(pending.clone(), &err.into(), true);
            let started = tokio::time::Instant::now();
            assert!(still_blocked(&pending, true, &mut state).await);
            assert_eq!(
                started.elapsed().as_secs(),
                READ_CONDITIONS_TIMEOUT.as_secs()
            );
        }

        /// A merge queue is seen even when the branch rules can't be read.
        #[tokio::test]
        async fn unreadable_rules_do_not_hide_a_merge_queue() {
            let test = "unreadable_rules_do_not_hide_a_merge_queue";
            let env = [
                ("FAKE_RULES", "fail"),
                ("FAKE_MERGE_STATE", "BLOCKED"),
                ("FAKE_MERGE_QUEUE", "yes"),
            ];
            if run(test, &env).is_some() {
                return;
            }
            let c = fetch_merge_conditions("github.com", "o", "r", "9")
                .await
                .unwrap();
            assert!(c.merge_queue);
            assert_eq!(c.block_reason(true), None);
        }

        #[tokio::test]
        async fn counts_threads_on_every_page() {
            let test = "counts_threads_on_every_page";
            let env = [
                ("FAKE_THREADS", OPEN),
                ("FAKE_THREADS_2", r#"{"isResolved":false}"#),
                ("FAKE_MERGE_STATE", "BLOCKED"),
            ];
            if let Some(calls) = run(test, &env) {
                assert_eq!(count(&calls, r#"after: "CURSOR""#), 1, "{calls:#?}");
                return;
            }
            let c = fetch_merge_conditions("github.com", "o", "r", "9")
                .await
                .unwrap();
            assert_eq!(c.unresolved_threads, 3);
        }

        /// Without the branch rules, the reason still has the count.
        #[tokio::test]
        async fn unreadable_rules_fall_back() {
            let test = "unreadable_rules_fall_back";
            let env = [
                ("FAKE_THREADS", OPEN),
                ("FAKE_MERGE_STATE", "BLOCKED"),
                ("FAKE_RULES", "fail"),
            ];
            if let Some(calls) = run(test, &env) {
                assert_eq!(count(&calls, "PrMergeConditions"), 2, "{calls:#?}");
                return;
            }
            let c = fetch_merge_conditions("github.com", "o", "r", "9")
                .await
                .unwrap();
            let reason = c.block_reason(true).unwrap();
            assert!(reason.contains("2 unresolved"), "{reason}");
            assert!(reason.contains("couldn't read"), "{reason}");
        }
    }
}
