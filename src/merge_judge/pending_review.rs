//! Holding a PR while a review somebody requested is still on its way.
//!
//! GitHub's requested-reviewers list is authoritative for people and teams:
//! it drops an entry once they review or the request is removed. It is empty
//! while Copilot is reviewing, though, so Copilot's state comes from the PR
//! timeline: a request with no later Copilot review (or removal).

use super::*;
use crate::copilot_review::is_copilot_reviewer;

/// How long to wait for a requested Copilot review. Its reviews usually take
/// 10 to 15 minutes.
const COPILOT_REVIEW_WAIT_MINUTES: i64 = 30;

/// Opening of the "Copilot's review never arrived" comment. Shared with the
/// bookkeeping filter so the judge never sees it.
pub(super) const MISSED_REVIEW_MARKER: &str = "<!-- gru-copilot-review-missed requested=";

/// First words of the same comment.
const MISSED_REVIEW_OPENING: &str = "⌛ Copilot was asked to review this PR at";

const PENDING_REVIEWS_QUERY: &str =
    "query PrPendingReviews($owner: String!, $repo: String!, $number: Int!) { \
     repository(owner: $owner, name: $repo) { pullRequest(number: $number) { \
     reviewRequests(first: 100) { nodes { requestedReviewer { ... on Actor { login } } } } \
     timelineItems(last: 100, itemTypes: [REVIEW_REQUESTED_EVENT, \
     REVIEW_REQUEST_REMOVED_EVENT, PULL_REQUEST_REVIEW]) { pageInfo { hasPreviousPage } nodes { __typename \
     ... on ReviewRequestedEvent { createdAt requestedReviewer { ... on Actor { login } } } \
     ... on ReviewRequestRemovedEvent { requestedReviewer { ... on Actor { login } } } \
     ... on PullRequestReview { author { login } } } } } } }";

/// Reviews requested on a PR that haven't arrived.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct PendingReviews {
    /// People and teams still on the requested-reviewers list.
    people: Vec<String>,
    /// When Copilot was last asked, if it hasn't reviewed since.
    copilot_requested_at: Option<DateTime<Utc>>,
}

/// What the pending reviews mean for judging or merging the PR now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReviewHold {
    /// Wait for these reviewers.
    Waiting(Vec<String>),
    /// Go ahead, but Copilot never delivered the review requested at this time.
    CopilotMissed(DateTime<Utc>),
    /// Nothing is pending.
    Clear,
}

impl PendingReviews {
    pub(super) fn hold(&self, now: DateTime<Utc>) -> ReviewHold {
        let deadline = chrono::Duration::minutes(COPILOT_REVIEW_WAIT_MINUTES);
        let copilot_expired = self
            .copilot_requested_at
            .is_some_and(|at| now - at >= deadline);
        let mut waiting = self.people.clone();
        if self.copilot_requested_at.is_some() && !copilot_expired {
            waiting.push("Copilot".to_string());
        }
        match self.copilot_requested_at {
            _ if !waiting.is_empty() => ReviewHold::Waiting(waiting),
            Some(at) => ReviewHold::CopilotMissed(at),
            None => ReviewHold::Clear,
        }
    }
}

/// A review-related timeline entry about Copilot.
enum CopilotEvent {
    Requested(DateTime<Utc>),
    /// Copilot reviewed, or its request was removed.
    Settled,
}

/// When Copilot was last asked for a review it hasn't delivered. `events` are
/// in timeline order.
fn open_copilot_request(events: impl IntoIterator<Item = CopilotEvent>) -> Option<DateTime<Utc>> {
    events.into_iter().fold(None, |_, event| match event {
        CopilotEvent::Requested(at) => Some(at),
        CopilotEvent::Settled => None,
    })
}

#[derive(Deserialize)]
struct GqlActor {
    /// Missing for teams, whose names need an extra token scope.
    login: Option<String>,
}

impl GqlActor {
    fn is_copilot(actor: &Option<GqlActor>) -> bool {
        actor
            .as_ref()
            .and_then(|a| a.login.as_deref())
            .is_some_and(is_copilot_reviewer)
    }
}

#[derive(Deserialize)]
struct GqlReviewRequest {
    #[serde(rename = "requestedReviewer")]
    reviewer: Option<GqlActor>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum GqlTimelineItem {
    ReviewRequestedEvent {
        #[serde(rename = "createdAt")]
        created_at: DateTime<Utc>,
        #[serde(rename = "requestedReviewer")]
        reviewer: Option<GqlActor>,
    },
    ReviewRequestRemovedEvent {
        #[serde(rename = "requestedReviewer")]
        reviewer: Option<GqlActor>,
    },
    PullRequestReview {
        author: Option<GqlActor>,
    },
}

#[derive(Deserialize)]
struct GqlNodes<T> {
    nodes: Vec<Option<T>>,
}

#[derive(Deserialize, Default)]
struct GqlBackwardPageInfo {
    #[serde(rename = "hasPreviousPage", default)]
    has_previous_page: bool,
}

#[derive(Deserialize)]
struct GqlTimeline {
    #[serde(rename = "pageInfo", default)]
    page_info: GqlBackwardPageInfo,
    nodes: Vec<Option<GqlTimelineItem>>,
}

#[derive(Deserialize)]
pub(super) struct GqlPendingReviews {
    #[serde(rename = "reviewRequests")]
    review_requests: GqlNodes<GqlReviewRequest>,
    #[serde(rename = "timelineItems")]
    timeline: GqlTimeline,
}

impl From<GqlPendingReviews> for PendingReviews {
    fn from(pr: GqlPendingReviews) -> Self {
        let people = pr
            .review_requests
            .nodes
            .into_iter()
            .flatten()
            .filter(|r| !GqlActor::is_copilot(&r.reviewer))
            .map(|r| {
                r.reviewer
                    .and_then(|a| a.login)
                    .unwrap_or_else(|| "a team".to_string())
            })
            .collect();
        let events = pr
            .timeline
            .nodes
            .into_iter()
            .flatten()
            .filter_map(|item| match item {
                GqlTimelineItem::ReviewRequestedEvent {
                    created_at,
                    reviewer,
                } if GqlActor::is_copilot(&reviewer) => Some(CopilotEvent::Requested(created_at)),
                GqlTimelineItem::ReviewRequestRemovedEvent { reviewer: actor }
                | GqlTimelineItem::PullRequestReview { author: actor }
                    if GqlActor::is_copilot(&actor) =>
                {
                    Some(CopilotEvent::Settled)
                }
                _ => None,
            });
        PendingReviews {
            people,
            copilot_requested_at: open_copilot_request(events),
        }
    }
}

/// Uncached pending reviews: one GraphQL call, with REST fallback when
/// GraphQL is unavailable or the timeline has more review events than one
/// page (other activity could push out an open Copilot request).
pub(super) async fn fetch_pending_reviews(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
) -> Result<PendingReviews> {
    let pr: Option<GqlPendingReviews> =
        run_pr_graphql(host, owner, repo, pr_number, PENDING_REVIEWS_QUERY, false)
            .await
            .with_context(|| format!("Failed to fetch pending reviews of PR #{pr_number}"))?;
    match pr {
        Some(pr) if !pr.timeline.page_info.has_previous_page => return Ok(pr.into()),
        Some(_) => {
            log::info!("PR #{pr_number} has more review events than one GraphQL page; using REST")
        }
        None => {}
    }
    let repo_full = github::repo_slug(owner, repo);
    let outputs = run_gh_parallel(
        host,
        vec![
            vec![
                "api".into(),
                format!("repos/{repo_full}/pulls/{pr_number}/requested_reviewers"),
                "--jq".into(),
                ".users[].login, (.teams[] | \"team \" + .slug)".into(),
            ],
            vec![
                "api".into(),
                format!("repos/{repo_full}/issues/{pr_number}/timeline?per_page=100"),
                "--paginate".into(),
                "--jq".into(),
                ".[] | select(.event == \"review_requested\" or .event == \
                 \"review_request_removed\" or .event == \"reviewed\") | \
                 [.event, (.requested_reviewer.login // .user.login), .created_at] | @json"
                    .into(),
            ],
        ],
    )
    .await
    .with_context(|| format!("Failed to fetch pending reviews of PR #{pr_number}"))?;
    parse_rest_pending_reviews(&outputs[0], &outputs[1])
}

/// Parse the REST fallback: one reviewer per line, and one
/// `[event, login, created_at]` JSON array per line.
pub(super) fn parse_rest_pending_reviews(
    reviewers: &str,
    timeline: &str,
) -> Result<PendingReviews> {
    let people = reviewers
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_copilot_reviewer(l))
        .map(str::to_string)
        .collect();
    let mut events = Vec::new();
    for line in timeline.lines().filter(|l| !l.trim().is_empty()) {
        let (event, login, created_at): (String, Option<String>, Option<DateTime<Utc>>) =
            serde_json::from_str(line)
                .with_context(|| format!("Unexpected PR timeline entry: {line:?}"))?;
        if !login.as_deref().is_some_and(is_copilot_reviewer) {
            continue;
        }
        events.push(if event == "review_requested" {
            CopilotEvent::Requested(created_at.context("Review request has no timestamp")?)
        } else {
            CopilotEvent::Settled
        });
    }
    Ok(PendingReviews {
        people,
        copilot_requested_at: open_copilot_request(events),
    })
}

/// Whether the PR may be judged (or merged without a judge) now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewCheck {
    /// A requested review is pending: do nothing this round.
    Hold,
    /// Nothing to wait for.
    Proceed {
        /// Gru just commented that Copilot's review never arrived.
        commented: bool,
    },
}

/// Check for a pending requested review before judging, or before a merge
/// that needs no judge. Gives up on a Copilot review after
/// [`COPILOT_REVIEW_WAIT_MINUTES`] and says so on the PR, once per request.
pub(crate) async fn check_pending_reviews(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    minion_id: Option<&str>,
) -> Result<ReviewCheck> {
    let pending = fetch_pending_reviews(host, owner, repo, pr_number).await?;
    let commented = match pending.hold(Utc::now()) {
        ReviewHold::Waiting(who) => {
            println!(
                "⏳ PR #{pr_number} is waiting for a requested review from {}",
                who.join(", ")
            );
            return Ok(ReviewCheck::Hold);
        }
        ReviewHold::CopilotMissed(at) => {
            // The comment is informational: failing to post it must not keep
            // blocking a PR whose time limit has passed.
            post_missed_review_note(host, owner, repo, pr_number, at, minion_id)
                .await
                .unwrap_or_else(|e| {
                    log::warn!(
                        "Failed to note the missing Copilot review on PR #{pr_number}: {e:#}"
                    );
                    false
                })
        }
        ReviewHold::Clear => false,
    };
    Ok(ReviewCheck::Proceed { commented })
}

fn missed_review_marker(requested_at: DateTime<Utc>) -> String {
    format!("{MISSED_REVIEW_MARKER}{} -->", requested_at.timestamp())
}

pub(super) fn format_missed_review_note(
    requested_at: DateTime<Utc>,
    minion_id: Option<&str>,
) -> String {
    format!(
        "{MISSED_REVIEW_OPENING} {}, but no review arrived within \
         {COPILOT_REVIEW_WAIT_MINUTES} minutes. Gru is continuing without it.\n{}{}",
        requested_at.format("%Y-%m-%d %H:%M UTC"),
        missed_review_marker(requested_at),
        signature(minion_id),
    )
}

/// Remove missed-review notes written by `bot_login` from PR comments (one
/// JSON object per line). Gru may share its account with a human, so a
/// comment that merely quotes the note is kept.
pub(super) fn drop_missed_review_notes(comments: &str, bot_login: Option<&str>) -> String {
    let is_note = |line: &str| {
        let Ok(c) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        bot_login.is_some()
            && c["user"]["login"].as_str() == bot_login
            && c["body"].as_str().is_some_and(|b| {
                b.starts_with(MISSED_REVIEW_OPENING) && b.contains(MISSED_REVIEW_MARKER)
            })
    };
    comments
        .lines()
        .filter(|line| !is_note(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns whether a comment was posted (`false` if the PR already has it).
async fn post_missed_review_note(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    requested_at: DateTime<Utc>,
    minion_id: Option<&str>,
) -> Result<bool> {
    let marker = missed_review_marker(requested_at);
    if own_comment_exists(host, owner, repo, pr_number, &marker).await? {
        return Ok(false);
    }
    println!("⌛ Copilot's review of PR #{pr_number} never arrived; continuing without it");
    let body = format_missed_review_note(requested_at, minion_id);
    let repo_full = github::repo_slug(owner, repo);
    github::run_gh(
        host,
        &[
            "pr", "comment", pr_number, "--repo", &repo_full, "--body", &body,
        ],
    )
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COPILOT: &str = "copilot-pull-request-reviewer";

    fn minutes_ago(m: i64) -> DateTime<Utc> {
        Utc::now() - chrono::Duration::minutes(m)
    }

    fn requested(login: &str, minutes: i64) -> String {
        format!(
            r#"{{"__typename":"ReviewRequestedEvent","createdAt":"{}","requestedReviewer":{{"login":"{login}"}}}}"#,
            minutes_ago(minutes).to_rfc3339()
        )
    }

    fn removed(login: &str) -> String {
        format!(
            r#"{{"__typename":"ReviewRequestRemovedEvent","requestedReviewer":{{"login":"{login}"}}}}"#
        )
    }

    fn reviewed(login: &str) -> String {
        format!(r#"{{"__typename":"PullRequestReview","author":{{"login":"{login}"}}}}"#)
    }

    fn person(login: &str) -> String {
        format!(r#"{{"requestedReviewer":{{"login":"{login}"}}}}"#)
    }

    /// The hold for GraphQL `reviewRequests` and `timelineItems` nodes.
    fn hold(requests: &[String], timeline: &[String]) -> ReviewHold {
        let pr: GqlPendingReviews = serde_json::from_str(&format!(
            r#"{{"reviewRequests":{{"nodes":[{}]}},"timelineItems":{{"nodes":[{}]}}}}"#,
            requests.join(","),
            timeline.join(",")
        ))
        .unwrap();
        PendingReviews::from(pr).hold(Utc::now())
    }

    fn waiting(who: &[&str]) -> ReviewHold {
        ReviewHold::Waiting(who.iter().map(|w| w.to_string()).collect())
    }

    #[test]
    fn copilot_is_pending_with_an_empty_requested_reviewers_list() {
        assert_eq!(hold(&[], &[requested(COPILOT, 5)]), waiting(&["Copilot"]));
        // Someone else's review doesn't settle it.
        assert_eq!(
            hold(&[], &[requested(COPILOT, 5), reviewed("alice")]),
            waiting(&["Copilot"])
        );
    }

    #[test]
    fn copilot_review_or_removal_settles_the_request() {
        for settled in [reviewed(COPILOT), removed(COPILOT)] {
            assert_eq!(
                hold(&[], &[requested(COPILOT, 5), settled]),
                ReviewHold::Clear
            );
        }
        assert_eq!(hold(&[], &[]), ReviewHold::Clear);
    }

    #[test]
    fn copilot_rereview_after_an_earlier_review_is_pending() {
        let timeline = [
            requested(COPILOT, 300),
            reviewed(COPILOT),
            requested(COPILOT, 5),
        ];
        assert_eq!(hold(&[], &timeline), waiting(&["Copilot"]));
    }

    #[test]
    fn copilot_stops_blocking_after_the_time_limit() {
        let at = minutes_ago(0);
        let pending = PendingReviews {
            people: vec![],
            copilot_requested_at: Some(at),
        };
        let after = |m| at + chrono::Duration::minutes(m);
        assert_eq!(pending.hold(after(29)), waiting(&["Copilot"]));
        assert_eq!(pending.hold(after(30)), ReviewHold::CopilotMissed(at));
    }

    #[test]
    fn people_and_teams_block_without_a_time_limit() {
        let timeline = [requested("alice", 100_000)];
        assert_eq!(hold(&[person("alice")], &timeline), waiting(&["alice"]));
        // Once they review or the request is removed, GitHub drops the entry.
        assert_eq!(hold(&[], &timeline), ReviewHold::Clear);
        // Teams have no login; a reviewer the token can't see is null.
        for unnamed in [
            r#"{"requestedReviewer":{}}"#,
            r#"{"requestedReviewer":null}"#,
        ] {
            assert_eq!(hold(&[unnamed.to_string()], &[]), waiting(&["a team"]));
        }
        // An expired Copilot request doesn't release a person's.
        assert_eq!(
            hold(&[person("alice")], &[requested(COPILOT, 45)]),
            waiting(&["alice"])
        );
    }

    #[test]
    fn rest_fallback_matches_graphql() {
        let at = minutes_ago(5).to_rfc3339();
        let request = format!(r#"["review_requested","Copilot","{at}"]"#);
        let parse = |people: &str, timeline: &str| {
            parse_rest_pending_reviews(people, timeline)
                .unwrap()
                .hold(Utc::now())
        };
        assert_eq!(parse("", &request), waiting(&["Copilot"]));
        // REST review entries have no `created_at`.
        let settled = format!("{request}\n[\"reviewed\",\"Copilot\",null]\n");
        assert_eq!(parse("", &settled), ReviewHold::Clear);
        assert_eq!(
            parse("alice\nteam core\n", &settled),
            waiting(&["alice", "team core"])
        );
        // A team request has no login.
        let team = format!(r#"["review_requested",null,"{at}"]"#);
        assert_eq!(parse("", &team), ReviewHold::Clear);
        assert!(parse_rest_pending_reviews("", "oops").is_err());
    }

    #[test]
    fn missed_review_note_is_hidden_from_the_judge() {
        let note = format_missed_review_note(Utc::now(), Some("M001"));
        assert!(note.contains("no review arrived within 30 minutes"));
        assert!(is_bookkeeping_body(&note));
    }

    #[test]
    fn unsigned_missed_review_note_is_hidden_by_author() {
        let note = format_missed_review_note(Utc::now(), None);
        let line = |login: &str, body: &str| {
            serde_json::json!({"user": {"login": login}, "body": body}).to_string()
        };
        let ours = line("gru-bot", &note);
        let spoof = line("mallory", &note);
        let quote = line("gru-bot", &format!("> {note}\n\nPlease wait for it."));
        let all = [ours.as_str(), &spoof, &quote].join("\n");
        assert_eq!(
            drop_missed_review_notes(&all, Some("gru-bot")),
            [spoof.as_str(), &quote].join("\n")
        );
        assert_eq!(drop_missed_review_notes(&all, None), all);
    }

    #[cfg(unix)]
    mod end_to_end {
        use super::*;
        use crate::agent::test_support::ScriptBackend;
        use crate::github::fake_gh::{count, run_in_child};

        fn run(test: &str, env: &[(&str, &str)]) -> Option<Vec<String>> {
            let mut env = env.to_vec();
            env.push(("FAKE_PR", "9"));
            run_in_child(
                &format!("merge_judge::pending_review::tests::end_to_end::{test}"),
                &env,
            )
        }

        /// Run `evaluate` with a judge that always says merge, so `Some`
        /// means the judge was called.
        async fn judge(state: &mut JudgeState) -> Option<JudgeResponse> {
            // The child's PATH holds only the fake `gh`; add a shell for the judge.
            let dir = std::env::var("PATH").unwrap();
            let sh = std::path::Path::new(&dir).join("sh");
            if !sh.exists() {
                std::os::unix::fs::symlink("/bin/sh", &sh).unwrap();
            }
            let backend = ScriptBackend::new(
                r#"/bin/cat >/dev/null; echo '{"confidence":9,"action":"merge","reasoning":"ok"}'"#,
                false,
            );
            evaluate(
                &backend,
                "github.com",
                "o",
                "r",
                "9",
                std::path::Path::new(&dir),
                state,
                8,
                PolicyInputs::default(),
                Some("M001"),
            )
            .await
            .unwrap()
        }

        async fn merge(judged: Option<&JudgeState>) -> MergeOutcome {
            let pending = PendingMerge {
                head_sha: "abc".to_string(),
                base_ref: "main".to_string(),
                direct: true,
            };
            finish_merge("github.com", "o", "r", "9", &pending, judged, "abc", true)
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn judge_is_not_called_while_a_review_is_pending() {
            let test = "judge_is_not_called_while_a_review_is_pending";
            let copilot = requested(COPILOT, 5);
            if let Some(calls) = run(test, &[("FAKE_REVIEW_TIMELINE", copilot.as_str())]) {
                assert_eq!(count(&calls, "PrPendingReviews"), 2, "{calls:#?}");
                assert_eq!(count(&calls, "pr diff"), 0, "{calls:#?}");
                assert_eq!(count(&calls, "pr comment"), 0, "{calls:#?}");
                let alice = person("alice");
                run(test, &[("FAKE_REVIEW_REQUESTS", alice.as_str())]).unwrap();
                // Without GraphQL.
                let calls = run(
                    test,
                    &[("FAKE_GRAPHQL", "fail"), ("FAKE_REVIEW_REQUESTS", "alice")],
                )
                .unwrap();
                assert_eq!(count(&calls, "requested_reviewers"), 2, "{calls:#?}");
                // A full GraphQL timeline page may have pushed out an open
                // Copilot request: REST, which pages through it all, finds it.
                let rest = format!(
                    r#"["review_requested","Copilot","{}"]"#,
                    minutes_ago(5).to_rfc3339()
                );
                let calls = run(
                    test,
                    &[
                        ("FAKE_TIMELINE_MORE", "true"),
                        ("FAKE_REST_TIMELINE", rest.as_str()),
                    ],
                )
                .unwrap();
                assert_eq!(count(&calls, "issues/9/timeline"), 2, "{calls:#?}");
                return;
            }
            let mut state = JudgeState::new();
            for _ in 0..2 {
                assert!(judge(&mut state).await.is_none());
            }
            // Waiting used up no verdict, and the next poll checks again.
            assert_eq!(state.consecutive_waits(), 0);
            assert_eq!(state.consecutive_failures(), 0);
            assert!(state.last_fingerprint().is_none());
        }

        /// A Minion's open question holds the PR: it isn't judged, and an approved
        /// merge doesn't go ahead.
        #[tokio::test]
        async fn open_question_holds_judging_and_merging() {
            let test = "open_question_holds_judging_and_merging";
            let clean = ("FAKE_MERGE_STATE", "CLEAN");
            if let Some(calls) = run(test, &[clean, ("FAKE_LABEL", "gru:waiting")]) {
                assert_eq!(count(&calls, "pr diff"), 0, "{calls:#?}");
                assert_eq!(count(&calls, "pulls/9/merge"), 0, "{calls:#?}");
                let calls = run(test, &[clean, ("FAKE_LABEL", "other")]).unwrap();
                assert_eq!(count(&calls, "pulls/9/merge"), 1, "{calls:#?}");
                return;
            }
            let waiting = std::env::var("FAKE_LABEL").as_deref() == Ok("gru:waiting");
            let mut state = JudgeState::new();
            assert_eq!(judge(&mut state).await.is_none(), waiting);
            assert_eq!(state.last_fingerprint().is_none(), waiting);
            let pending = PendingMerge {
                head_sha: "abc".to_string(),
                base_ref: "main".to_string(),
                direct: true,
            };
            let merged =
                finish_merge("github.com", "o", "r", "9", &pending, None, "abc", true).await;
            assert_eq!(merged.is_err(), waiting, "{merged:?}");
        }

        /// A review that settles its request after the snapshot goes to the
        /// Minion first; a policy-file change escalates despite a pending one.
        #[tokio::test]
        async fn judge_skips_unseen_feedback_but_policy_change_escalates() {
            let test = "judge_skips_unseen_feedback_but_policy_change_escalates";
            if let Some(calls) = run(test, &[("FAKE_COMMENT_COUNT", "1")]) {
                assert_eq!(count(&calls, "pr diff"), 0, "{calls:#?}");
                let alice = person("alice");
                let env = [
                    ("FAKE_REVIEW_REQUESTS", alice.as_str()),
                    ("FAKE_FILES", r#"["MERGE_POLICY.md",null]"#),
                ];
                run(test, &env).unwrap();
                return;
            }
            let mut state = JudgeState::new();
            let action = judge(&mut state).await.map(|r| r.action);
            let expected = std::env::var("FAKE_FILES")
                .is_ok()
                .then_some(JudgeAction::Escalate);
            assert_eq!(action, expected);
        }

        #[tokio::test]
        async fn judge_runs_after_copilot_misses_the_limit_with_one_note() {
            let test = "judge_runs_after_copilot_misses_the_limit_with_one_note";
            let copilot = requested(COPILOT, 45);
            let env = ("FAKE_REVIEW_TIMELINE", copilot.as_str());
            if let Some(calls) = run(test, &[env, ("FAKE_EXPECT", "1")]) {
                assert_eq!(count(&calls, "pr comment 9"), 1, "{calls:#?}");
                // Already noted, e.g. before a restart.
                let v: serde_json::Value = serde_json::from_str(&copilot).unwrap();
                let at: DateTime<Utc> = v["createdAt"].as_str().unwrap().parse().unwrap();
                let noted =
                    serde_json::json!(["gru-bot", format_missed_review_note(at, None)]).to_string();
                let calls = run(
                    test,
                    &[env, ("FAKE_COMMENTS", &noted), ("FAKE_EXPECT", "0")],
                )
                .unwrap();
                assert_eq!(count(&calls, "pr comment 9"), 0, "{calls:#?}");
                return;
            }
            let mut state = JudgeState::new();
            let verdict = judge(&mut state).await.unwrap();
            assert_eq!(verdict.action, JudgeAction::Merge);
            // The new comment is part of the judged state, so it doesn't
            // trigger another run.
            let expected: usize = std::env::var("FAKE_EXPECT").unwrap().parse().unwrap();
            assert_eq!(state.last_fingerprint().unwrap().comment_count, expected);
        }

        #[tokio::test]
        async fn review_requested_after_the_verdict_holds_the_merge() {
            let test = "review_requested_after_the_verdict_holds_the_merge";
            let (copilot, alice) = (requested(COPILOT, 1), person("alice"));
            let clean = ("FAKE_MERGE_STATE", "CLEAN");
            if let Some(calls) = run(test, &[clean, ("FAKE_REVIEW_TIMELINE", &copilot)]) {
                assert_eq!(count(&calls, "pulls/9/merge"), 0, "{calls:#?}");
                let calls = run(test, &[clean, ("FAKE_REVIEW_REQUESTS", &alice)]).unwrap();
                assert_eq!(count(&calls, "pulls/9/merge"), 0, "{calls:#?}");
                return;
            }
            assert_eq!(merge(None).await, MergeOutcome::ApprovalOutdated);
        }

        /// A review that lands after the caller's own feedback check settles
        /// its request, but the judge never saw it.
        #[tokio::test]
        async fn feedback_after_the_verdict_holds_a_judged_merge() {
            let test = "feedback_after_the_verdict_holds_a_judged_merge";
            let clean = ("FAKE_MERGE_STATE", "CLEAN");
            if let Some(calls) = run(test, &[clean, ("FAKE_COMMENT_COUNT", "1")]) {
                assert_eq!(count(&calls, "pulls/9/merge"), 0, "{calls:#?}");
                let calls = run(test, &[clean]).unwrap();
                assert_eq!(count(&calls, "pulls/9/merge"), 1, "{calls:#?}");
                return;
            }
            let mut state = JudgeState::new();
            state.set_fingerprint_for_test(PrStateFingerprint {
                head_sha: "abc".to_string(),
                comment_count: 0,
                ci_label_hash: 0,
            });
            let expected = match std::env::var_os("FAKE_COMMENT_COUNT") {
                Some(_) => MergeOutcome::ApprovalOutdated,
                None => MergeOutcome::Merged,
            };
            assert_eq!(merge(Some(&state)).await, expected);
        }

        #[tokio::test]
        async fn expired_copilot_request_does_not_hold_the_merge() {
            let test = "expired_copilot_request_does_not_hold_the_merge";
            let copilot = requested(COPILOT, 45);
            let env = [
                ("FAKE_MERGE_STATE", "CLEAN"),
                ("FAKE_REVIEW_TIMELINE", copilot.as_str()),
            ];
            if let Some(calls) = run(test, &env) {
                assert_eq!(count(&calls, "pulls/9/merge"), 1, "{calls:#?}");
                return;
            }
            assert_eq!(merge(None).await, MergeOutcome::Merged);
        }

        /// A merge already queued on Gru's behalf is cancelled when a review
        /// is requested, and kept otherwise.
        #[tokio::test]
        async fn review_request_pulls_a_queued_merge() {
            let test = "review_request_pulls_a_queued_merge";
            let copilot = requested(COPILOT, 1);
            if let Some(calls) = run(test, &[("FAKE_READY", "yes"), ("FAKE_EXPECT", "kept")]) {
                assert_eq!(
                    count(&calls, "disablePullRequestAutoMerge"),
                    0,
                    "{calls:#?}"
                );
                let env = [
                    ("FAKE_READY", "yes"),
                    ("FAKE_REVIEW_TIMELINE", copilot.as_str()),
                    ("FAKE_EXPECT", "cancelled"),
                ];
                let calls = run(test, &env).unwrap();
                assert_eq!(
                    count(&calls, "disablePullRequestAutoMerge"),
                    1,
                    "{calls:#?}"
                );
                // Not direct: the auto-merge on GitHub is a maintainer's.
                let env = [env[0], env[1], env[2], ("FAKE_DIRECT", "no")];
                let calls = run(test, &env).unwrap();
                assert_eq!(count(&calls, "disablePullRequestAutoMerge"), 0);
                return;
            }
            let mut state = JudgeState::new();
            state.set_fingerprint_for_test(PrStateFingerprint {
                head_sha: "abc".to_string(),
                comment_count: 0,
                ci_label_hash: 0,
            });
            state.set_queued_merge(PendingMerge {
                head_sha: "abc".to_string(),
                base_ref: "main".to_string(),
                direct: std::env::var_os("FAKE_DIRECT").is_none(),
            });
            revoke_pending_merge_if_withdrawn("github.com", "o", "r", "9", &mut state).await;
            let kept = std::env::var("FAKE_EXPECT").as_deref() == Ok("kept");
            assert_eq!(state.has_pending_merge(), kept);
        }

        /// Withdrawing for a pending review takes a queued PR out of GitHub's
        /// queue, but leaves GitHub alone for a merge Gru hadn't made.
        #[tokio::test]
        async fn withdrawing_for_a_review_forgets_the_verdict() {
            let test = "withdrawing_for_a_review_forgets_the_verdict";
            if let Some(calls) = run(test, &[]) {
                assert_eq!(
                    count(&calls, "disablePullRequestAutoMerge"),
                    1,
                    "{calls:#?}"
                );
                return;
            }
            for direct in [true, false] {
                let pending = PendingMerge {
                    head_sha: "abc".to_string(),
                    base_ref: "main".to_string(),
                    direct,
                };
                let mut state = JudgeState::new();
                judge(&mut state).await.unwrap();
                state.set_queued_merge(pending.clone());
                withdraw_superseded_approval("github.com", "o", "r", "9", &pending, &mut state)
                    .await;
                assert!(!state.has_pending_merge());
                assert!(state.last_fingerprint().is_none());
            }
        }
    }
}
