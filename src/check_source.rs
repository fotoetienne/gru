//! Reduces a commit's check runs to the ones that still count.
//!
//! A commit can have several runs of the same check, for example when a
//! workflow's `concurrency` setting cancels a run and starts a newer one.
//! GitHub keeps listing the superseded run, so everything that judges check
//! runs has to drop it first, with [`latest`] or [`latest_rest`].

use crate::github;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};

const ACTIONS_APP_SLUG: &str = "github-actions";

/// Where a check run comes from: which check it belongs to, and how new it is.
///
/// Deserializes from a GraphQL `CheckRun` node that selects
/// [`check_source_fields!`] and `name`, and from a REST check run. REST
/// doesn't say which workflow a run belongs to; [`latest_rest`] adds that.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CheckSource {
    name: Option<String>,
    app: Option<App>,
    #[serde(alias = "checkSuite")]
    check_suite: Option<CheckSuite>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct App {
    #[serde(alias = "databaseId")]
    id: Option<u64>,
    slug: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct CheckSuite {
    #[serde(alias = "databaseId")]
    id: Option<u64>,
    app: Option<App>,
    #[serde(alias = "workflowRun")]
    workflow_run: Option<WorkflowRun>,
    /// The open PRs with this head. GitHub reports none for some suites.
    #[serde(alias = "matchingPullRequests")]
    matching_pull_requests: Option<Count>,
}

#[derive(Debug, Clone, Deserialize)]
struct Count {
    #[serde(alias = "totalCount")]
    total_count: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRun {
    event: String,
    /// Counts up with every run of the workflow. A re-run keeps its number.
    #[serde(alias = "runNumber")]
    run_number: u64,
    workflow: Workflow,
}

#[derive(Debug, Clone, Deserialize)]
struct Workflow {
    #[serde(alias = "databaseId")]
    id: u64,
}

/// The GraphQL selection on `CheckRun` that [`CheckSource`] needs besides `name`.
macro_rules! check_source_fields {
    () => {
        "checkSuite { databaseId app { databaseId slug } \
         matchingPullRequests(first: 1) { totalCount } \
         workflowRun { event runNumber workflow { databaseId } } }"
    };
}
pub(crate) use check_source_fields;

/// What makes two runs the same check, besides the name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Origin {
    /// The event counts too: a `push` run tests another tree than a
    /// `pull_request` run, so it can't stand in for it.
    Workflow { id: u64, event: String },
    /// An app other than GitHub Actions.
    App(u64),
    /// Unknown workflow or app. Only runs in the same suite are the same
    /// check, so nothing is dropped.
    Suite(Option<u64>),
}

type CheckKey = (Option<String>, Origin);

impl CheckSource {
    fn suite_id(&self) -> Option<u64> {
        self.check_suite.as_ref().and_then(|s| s.id)
    }

    fn app(&self) -> Option<&App> {
        self.app
            .as_ref()
            .or_else(|| self.check_suite.as_ref()?.app.as_ref())
    }

    fn is_actions(&self) -> bool {
        self.app()
            .is_some_and(|a| a.slug.as_deref() == Some(ACTIONS_APP_SLUG))
    }

    fn workflow_run(&self) -> Option<&WorkflowRun> {
        self.check_suite.as_ref()?.workflow_run.as_ref()
    }

    fn key(&self) -> CheckKey {
        let origin = if let Some(run) = self.workflow_run() {
            Origin::Workflow {
                id: run.workflow.id,
                event: run.event.clone(),
            }
        } else {
            match self.app().and_then(|a| a.id) {
                Some(id) if !self.is_actions() => Origin::App(id),
                _ => Origin::Suite(self.suite_id()),
            }
        };
        (self.name.clone(), origin)
    }

    /// Orders the times a check was started: the higher, the newer. `None` if
    /// GitHub didn't say.
    ///
    /// Job IDs and timestamps don't work. An older workflow run can create a
    /// job that waits for others after a newer run created the same job.
    fn invocation(&self) -> Option<u64> {
        self.workflow_run()
            .map(|r| r.run_number)
            .or_else(|| self.suite_id())
    }

    /// Several open PRs have this head. Their `pull_request` runs test
    /// different merges, but don't say which one.
    fn is_shared_by_prs(&self) -> bool {
        self.workflow_run()
            .is_some_and(|r| r.event.starts_with("pull_request"))
            && self
                .check_suite
                .as_ref()
                .and_then(|s| s.matching_pull_requests.as_ref())
                .is_some_and(|prs| prs.total_count > 1)
    }
}

/// What [`latest`] needs to know about a run's result.
pub(crate) trait CheckResult {
    /// The run completed without running anything.
    fn is_skipped(&self) -> bool;
    fn is_cancelled(&self) -> bool;
}

/// The results that one invocation of a check has.
#[derive(Default)]
struct Results {
    /// Neither skipped nor cancelled, maybe still in progress.
    ran: bool,
    skipped: bool,
    cancelled: bool,
}

/// All runs of a check on the commit.
#[derive(Default)]
struct Check {
    invocations: BTreeMap<u64, Results>,
    /// It isn't known which runs are superseded, so all of them count.
    keep_all: bool,
}

impl Check {
    /// The invocations that count; see [`latest`].
    fn counting(&self) -> HashSet<u64> {
        let mut counting = HashSet::new();
        for (i, (&invocation, results)) in self.invocations.iter().rev().enumerate() {
            if i == 0 || results.ran {
                counting.insert(invocation);
                if !results.skipped {
                    return counting;
                }
            }
        }
        // Every run that counts so far may be a skipped one.
        let only_skipped = |r: &Results| !r.ran && !r.cancelled;
        if counting.iter().all(|i| only_skipped(&self.invocations[i])) {
            let cancelled = self.invocations.iter().rev().find(|(_, r)| r.cancelled);
            counting.extend(cancelled.map(|(&i, _)| i));
        }
        counting
    }
}

/// Drops check runs that a newer run of the same check superseded.
///
/// The newest run counts. If it was skipped, it says nothing about the commit,
/// and an event that skips the job, such as adding a label, must not hide an
/// earlier failure. So the newest run that was neither skipped nor cancelled
/// counts too. If there is none, a cancelled one does, so "cancelled, then
/// skipped" doesn't pass: the check never ran to its end on this commit.
///
/// A workflow run can have several runs with one name. GitHub already leaves
/// out earlier attempts, so they are different jobs (e.g. a matrix whose jobs
/// share a name), and they count or are dropped together. If only some were
/// skipped, it isn't known which older jobs those match, so older runs count
/// as if all had been skipped.
///
/// Nothing is dropped when GitHub doesn't say which run is newer, or when
/// several open PRs share the commit, whose runs can't be told apart.
pub(crate) fn latest<T: CheckResult>(runs: Vec<(CheckSource, T)>) -> Vec<T> {
    let mut checks: HashMap<CheckKey, Check> = HashMap::new();
    for (source, run) in &runs {
        let check = checks.entry(source.key()).or_default();
        check.keep_all |= source.is_shared_by_prs();
        let Some(invocation) = source.invocation() else {
            check.keep_all = true;
            continue;
        };
        let results = check.invocations.entry(invocation).or_default();
        results.skipped |= run.is_skipped();
        results.cancelled |= run.is_cancelled();
        results.ran |= !run.is_skipped() && !run.is_cancelled();
    }
    let counting: HashMap<CheckKey, HashSet<u64>> = checks
        .into_iter()
        .filter(|(_, check)| !check.keep_all)
        .map(|(key, check)| (key, check.counting()))
        .collect();
    runs.into_iter()
        .filter(|(source, _)| match counting.get(&source.key()) {
            Some(counting) => source.invocation().is_some_and(|i| counting.contains(&i)),
            None => true,
        })
        .map(|(_, run)| run)
        .collect()
}

/// [`latest`] for check runs from the REST API.
///
/// Looks up which workflows the check suites belong to, but only when that
/// matters: when GitHub Actions ran checks with the same name in several
/// suites. Without access to that endpoint, all runs are kept.
pub(crate) async fn latest_rest<T: CheckResult>(
    host: &str,
    repo_full: &str,
    head_sha: &str,
    mut runs: Vec<(CheckSource, T)>,
) -> Result<Vec<T>> {
    if needs_workflows(&runs) {
        let endpoint = format!("repos/{repo_full}/actions/runs?head_sha={head_sha}&per_page=100");
        // Uncached: a stale answer could miss the newest suite.
        let output = github::gh_api_with_retry(
            host,
            &[
                "api",
                &endpoint,
                "--paginate",
                "--jq",
                ".workflow_runs[] | {check_suite_id, event, run_number, workflow: {id: .workflow_id}, matching_pull_requests: {total_count: (.pull_requests | length)}}",
            ],
            github::DEFAULT_MAX_RETRIES,
        )
        .await?;
        if output.status.success() {
            add_workflows(&mut runs, &String::from_utf8_lossy(&output.stdout))?;
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !is_inaccessible(&stderr) {
                anyhow::bail!("Failed to list workflow runs: {}", stderr.trim());
            }
            log::warn!(
                "Can't tell the workflows of {repo_full}@{head_sha} apart, so superseded check \
                 runs still count: {}",
                stderr.trim()
            );
        }
    }
    Ok(latest(runs))
}

/// The token may not read workflow runs, or the server doesn't have them.
fn is_inaccessible(stderr: &str) -> bool {
    !github::is_rate_limit_error(stderr)
        && (stderr.contains("HTTP 403") || stderr.contains("HTTP 404"))
}

fn needs_workflows<T>(runs: &[(CheckSource, T)]) -> bool {
    let mut suites: HashMap<Option<&str>, HashSet<Option<u64>>> = HashMap::new();
    runs.iter()
        .filter(|(s, _)| s.is_actions() && s.workflow_run().is_none())
        .any(|(s, _)| {
            let ids = suites.entry(s.name.as_deref()).or_default();
            ids.insert(s.suite_id());
            ids.len() > 1
        })
}

fn add_workflows<T>(runs: &mut [(CheckSource, T)], ndjson: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Line {
        check_suite_id: u64,
        matching_pull_requests: Count,
        #[serde(flatten)]
        run: WorkflowRun,
    }
    let mut by_suite = HashMap::new();
    for line in ndjson.lines().filter(|l| !l.trim().is_empty()) {
        let line: Line =
            serde_json::from_str(line).context("Failed to parse workflow run JSON line")?;
        by_suite.insert(line.check_suite_id, line);
    }
    for (source, _) in runs {
        if let Some(suite) = source.check_suite.as_mut() {
            if let Some(line) = suite.id.and_then(|id| by_suite.get(&id)) {
                suite.workflow_run = Some(line.run.clone());
                suite.matching_pull_requests = Some(line.matching_pull_requests.clone());
            }
        }
    }
    Ok(())
}

/// The job "test" of a workflow's `pull_request` run with the given number, as
/// a GraphQL rollup node.
#[cfg(test)]
pub(crate) fn test_node(run_number: u64, workflow: u64, conclusion: &str) -> serde_json::Value {
    serde_json::json!({
        "__typename": "CheckRun", "name": "test",
        "status": "COMPLETED", "conclusion": conclusion,
        "checkSuite": {
            "databaseId": 1000 + run_number,
            "app": {"databaseId": 15368, "slug": ACTIONS_APP_SLUG},
            "matchingPullRequests": {"totalCount": 1},
            "workflowRun": {
                "event": "pull_request", "runNumber": run_number,
                "workflow": {"databaseId": workflow}
            }
        }
    })
}

/// Rollup nodes and whether they count as passed, for every place that judges
/// check runs.
#[cfg(test)]
pub(crate) fn test_cases() -> Vec<(&'static str, Vec<serde_json::Value>, bool)> {
    let n = test_node;
    vec![
        (
            "cancelled, then passed",
            vec![n(1, 7, "CANCELLED"), n(2, 7, "SUCCESS")],
            true,
        ),
        (
            "cancelled, then passed, listed newest first",
            vec![n(2, 7, "SUCCESS"), n(1, 7, "CANCELLED")],
            true,
        ),
        (
            "passed, then failed",
            vec![n(1, 7, "SUCCESS"), n(2, 7, "FAILURE")],
            false,
        ),
        (
            "failed in one workflow, then passed in another",
            vec![n(1, 7, "FAILURE"), n(2, 8, "SUCCESS")],
            false,
        ),
        (
            "failed, then skipped",
            vec![n(1, 7, "FAILURE"), n(2, 7, "SKIPPED")],
            false,
        ),
        (
            "passed, then skipped",
            vec![n(1, 7, "SUCCESS"), n(2, 7, "SKIPPED")],
            true,
        ),
        (
            "passed, then cancelled, then skipped",
            vec![n(1, 7, "SUCCESS"), n(2, 7, "CANCELLED"), n(3, 7, "SKIPPED")],
            true,
        ),
        (
            "failed, then cancelled, then skipped",
            vec![n(1, 7, "FAILURE"), n(2, 7, "CANCELLED"), n(3, 7, "SKIPPED")],
            false,
        ),
        (
            "cancelled, then skipped",
            vec![n(1, 7, "CANCELLED"), n(2, 7, "SKIPPED")],
            false,
        ),
        (
            "same-named jobs: failed and passed, then skipped and passed",
            vec![
                n(1, 7, "FAILURE"),
                n(1, 7, "SUCCESS"),
                n(2, 7, "SKIPPED"),
                n(2, 7, "SUCCESS"),
            ],
            false,
        ),
        (
            "same-named jobs: cancelled, then skipped and passed",
            vec![
                n(1, 7, "CANCELLED"),
                n(1, 7, "CANCELLED"),
                n(2, 7, "SKIPPED"),
                n(2, 7, "SUCCESS"),
            ],
            true,
        ),
        ("only cancelled", vec![n(1, 7, "CANCELLED")], false),
        (
            "passed, then cancelled",
            vec![n(1, 7, "SUCCESS"), n(2, 7, "CANCELLED")],
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    impl CheckResult for i32 {
        fn is_skipped(&self) -> bool {
            false
        }
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    impl CheckResult for &str {
        fn is_skipped(&self) -> bool {
            *self == "skipped"
        }
        fn is_cancelled(&self) -> bool {
            *self == "cancelled"
        }
    }

    fn actions(run_number: u64, name: &str, workflow: u64, event: &str) -> CheckSource {
        let mut node = test_node(run_number, workflow, "SUCCESS");
        node["name"] = name.into();
        node["checkSuite"]["workflowRun"]["event"] = event.into();
        serde_json::from_value(node).unwrap()
    }

    fn rest(name: &str, suite: Option<u64>, app: (u64, &str)) -> CheckSource {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "app": {"id": app.0, "slug": app.1},
            "check_suite": {"id": suite}
        }))
        .unwrap()
    }

    const ACTIONS: (u64, &str) = (15368, "github-actions");

    #[test]
    fn newest_run_wins_in_any_order() {
        let old = (actions(1, "t", 7, "pull_request"), "old");
        let new = (actions(2, "t", 7, "pull_request"), "new");
        assert_eq!(latest(vec![old.clone(), new.clone()]), ["new"]);
        assert_eq!(latest(vec![new, old]), ["new"]);
    }

    #[test]
    fn a_job_created_late_by_an_older_run_does_not_win() {
        let node = |run_number, job_id: u64| {
            let mut node = test_node(run_number, 7, "SUCCESS");
            node["databaseId"] = job_id.into();
            serde_json::from_value::<CheckSource>(node).unwrap()
        };
        let runs = vec![(node(2, 50), "new"), (node(1, 60), "old")];
        assert_eq!(latest(runs), ["new"]);
    }

    #[test]
    fn a_partly_skipped_newest_run_does_not_hide_older_results() {
        let run = |number, result| (actions(number, "t", 7, "push"), result);
        let runs = vec![
            run(1, "old"),
            run(2, "failed"),
            run(3, "passed"),
            run(3, "skipped"),
        ];
        assert_eq!(latest(runs), ["failed", "passed", "skipped"]);
        let runs = vec![run(1, "passed"), run(2, "cancelled"), run(2, "skipped")];
        assert_eq!(latest(runs), ["passed", "cancelled", "skipped"]);
    }

    #[test]
    fn a_skipped_run_does_not_hide_one_that_ran() {
        let run = |number, result| (actions(number, "t", 7, "pull_request"), result);
        let runs = vec![run(1, "old"), run(2, "failed"), run(3, "skipped")];
        assert_eq!(latest(runs), ["failed", "skipped"]);
        let runs = vec![run(1, "running"), run(2, "cancelled"), run(3, "skipped")];
        assert_eq!(latest(runs), ["running", "skipped"]);
        let runs = vec![run(1, "skipped"), run(2, "skipped")];
        assert_eq!(latest(runs), ["skipped"]);
    }

    #[test]
    fn workflows_events_and_names_are_separate_checks() {
        let runs = vec![
            (actions(1, "t", 7, "pull_request"), 1),
            (actions(2, "t", 8, "pull_request"), 2),
            (actions(3, "t", 7, "push"), 3),
            (actions(4, "u", 7, "pull_request"), 4),
        ];
        assert_eq!(latest(runs), [1, 2, 3, 4]);
    }

    #[test]
    fn same_named_jobs_of_the_newest_run_are_all_kept() {
        let runs = vec![
            (actions(1, "t", 7, "push"), 1),
            (actions(2, "t", 7, "push"), 2),
            (actions(2, "t", 7, "push"), 3),
        ];
        assert_eq!(latest(runs), [2, 3]);
    }

    #[test]
    fn pull_request_runs_all_count_if_several_prs_share_the_commit() {
        let shared = |run_number, event| {
            let mut node = test_node(run_number, 7, "SUCCESS");
            node["checkSuite"]["matchingPullRequests"]["totalCount"] = 2.into();
            node["checkSuite"]["workflowRun"]["event"] = event;
            serde_json::from_value::<CheckSource>(node).unwrap()
        };
        let runs = |event: &str| vec![(shared(1, event.into()), 1), (shared(2, event.into()), 2)];
        assert_eq!(latest(runs("pull_request")), [1, 2]);
        assert_eq!(latest(runs("push")), [2]);
    }

    #[test]
    fn other_apps_are_told_apart_by_app() {
        let runs = vec![
            (rest("t", Some(10), (5, "x")), 1),
            (rest("t", Some(11), (5, "x")), 2),
            (rest("t", Some(12), (6, "y")), 3),
        ];
        assert!(!needs_workflows(&runs));
        assert_eq!(latest(runs), [2, 3]);
    }

    #[test]
    fn nothing_is_dropped_when_the_order_is_unknown() {
        for suites in [[None, Some(11)], [Some(10), None], [None, None]] {
            let runs = vec![
                (rest("t", suites[0], (5, "x")), 1),
                (rest("t", suites[1], (5, "x")), 2),
            ];
            assert_eq!(latest(runs), [1, 2], "{suites:?}");
        }
    }

    #[test]
    fn nothing_is_dropped_when_the_origin_is_unknown() {
        let unknown = CheckSource::default();
        assert_eq!(latest(vec![(unknown.clone(), 1), (unknown, 2)]), [1, 2]);
        let runs = vec![
            (rest("t", Some(10), ACTIONS), 1),
            (rest("t", Some(11), ACTIONS), 2),
        ];
        assert_eq!(latest(runs), [1, 2]);
    }

    #[test]
    fn rest_runs_get_their_workflow() {
        let mut runs = vec![
            (rest("t", Some(10), ACTIONS), 1),
            (rest("t", Some(11), ACTIONS), 2),
            (rest("t", Some(12), ACTIONS), 3),
        ];
        assert!(needs_workflows(&runs));
        assert!(!needs_workflows(&runs[..1]));
        add_workflows(
            &mut runs,
            r#"{"check_suite_id":10,"event":"push","run_number":10,"workflow":{"id":7},"matching_pull_requests":{"total_count":1}}
{"check_suite_id":11,"event":"push","run_number":11,"workflow":{"id":7},"matching_pull_requests":{"total_count":1}}
{"check_suite_id":12,"event":"push","run_number":12,"workflow":{"id":8},"matching_pull_requests":{"total_count":1}}
"#,
        )
        .unwrap();
        assert_eq!(latest(runs), [2, 3]);
    }

    /// Returns what [`latest_rest`] keeps of two runs of "t" in different
    /// suites, given the output of listing workflow runs.
    #[cfg(unix)]
    async fn latest_rest_with(test: &str, workflow_runs: &str) -> Option<Vec<i32>> {
        let calls = github::fake_gh::run_in_child(
            &format!("check_source::tests::{test}"),
            &[("FAKE_WORKFLOW_RUNS", workflow_runs)],
        );
        if let Some(calls) = calls {
            assert_eq!(calls.len(), 1, "{calls:#?}");
            assert!(calls[0].contains("repos/o/r/actions/runs?head_sha=abc"));
            return None;
        }
        let runs = vec![
            (rest("t", Some(10), ACTIONS), 1),
            (rest("t", Some(11), ACTIONS), 2),
        ];
        Some(latest_rest("github.com", "o/r", "abc", runs).await.unwrap())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn latest_rest_looks_up_workflows() {
        let workflow_runs = r#"{"check_suite_id":10,"event":"push","run_number":10,"workflow":{"id":7},"matching_pull_requests":{"total_count":1}}
{"check_suite_id":11,"event":"push","run_number":11,"workflow":{"id":7},"matching_pull_requests":{"total_count":1}}"#;
        if let Some(kept) = latest_rest_with("latest_rest_looks_up_workflows", workflow_runs).await
        {
            assert_eq!(kept, [2]);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn latest_rest_keeps_all_without_access_to_workflows() {
        let test = "latest_rest_keeps_all_without_access_to_workflows";
        if let Some(kept) = latest_rest_with(test, "fail").await {
            assert_eq!(kept, [1, 2]);
        }
    }

    #[test]
    fn only_lasting_errors_count_as_inaccessible() {
        assert!(is_inaccessible(
            "gh: Resource not accessible by integration (HTTP 403)"
        ));
        assert!(is_inaccessible("gh: Not Found (HTTP 404)"));
        assert!(!is_inaccessible("gh: API rate limit exceeded (HTTP 403)"));
        assert!(!is_inaccessible("gh: Bad Gateway (HTTP 502)"));
    }
}
