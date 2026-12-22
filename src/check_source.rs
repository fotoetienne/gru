//! Reduces a commit's check runs to the ones that still count.
//!
//! A commit can have several runs of the same check, for example when a
//! workflow's `concurrency` setting cancels a run and starts a newer one.
//! GitHub keeps listing the superseded run, so everything that judges check
//! runs has to drop it first, with [`latest`] or [`latest_rest`].

use crate::github;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const ACTIONS_APP_SLUG: &str = "github-actions";

/// Where a check run comes from: which check it belongs to, and how new it is.
///
/// Deserializes from a GraphQL `CheckRun` node that selects
/// [`check_source_fields!`] and `name`, and from a REST check run. REST
/// doesn't say which workflow a run belongs to; [`latest_rest`] adds that.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CheckSource {
    /// Grows with every run GitHub creates, so the highest is the newest.
    /// Timestamps don't work: a cancelled run can start after its successor.
    #[serde(alias = "databaseId")]
    id: Option<u64>,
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
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRun {
    event: String,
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
        "databaseId checkSuite { databaseId app { databaseId slug } \
         workflowRun { event workflow { databaseId } } }"
    };
}
pub(crate) use check_source_fields;

/// What makes two runs the same check, besides the name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Origin {
    /// The event counts too: a `push` run tests another tree than a
    /// `pull_request` run, so it can't stand in for it. (Two PRs with the
    /// same head but different bases aren't told apart.)
    Workflow { id: u64, event: String },
    /// An app other than GitHub Actions.
    App(u64),
    /// Unknown workflow or app. Only runs in the same suite are the same
    /// check, so nothing is dropped.
    Suite(Option<u64>),
}

type CheckKey = (Option<String>, Origin);

/// A run's priority, then its ID.
type Rank = (u8, Option<u64>);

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
}

/// What [`latest`] needs to know about a run's result.
pub(crate) trait CheckResult {
    /// The run completed without running anything.
    fn is_skipped(&self) -> bool;
    fn is_cancelled(&self) -> bool;
}

/// Drops check runs that a newer run of the same check superseded.
///
/// The newest run counts, unless it was skipped: then it says nothing about
/// the commit, and an event that skips the job, such as adding a label, must
/// not hide an earlier failure. In that case the newest run that was neither
/// skipped nor cancelled counts. If there is none, a cancelled run counts
/// before a skipped one, so "cancelled, then skipped" doesn't pass: the check
/// never ran to its end on this commit.
///
/// Runs in the same check suite as the one that counts are all kept: GitHub
/// already leaves out earlier attempts within a suite, so several runs with
/// one name there are different jobs (e.g. a matrix whose jobs share a name).
pub(crate) fn latest<T: CheckResult>(runs: Vec<(CheckSource, T)>) -> Vec<T> {
    let newest = best_suites(&runs, |_, _| 0);
    let counting = best_suites(&runs, |source, run| {
        if run.is_skipped() {
            0
        } else if newest[&source.key()] == source.suite_id() {
            3
        } else if run.is_cancelled() {
            1
        } else {
            2
        }
    });
    runs.into_iter()
        .filter(|(source, _)| counting[&source.key()] == source.suite_id())
        .map(|(_, run)| run)
        .collect()
}

/// The suite of each check's run with the highest priority, the newest one if
/// several have it.
fn best_suites<T>(
    runs: &[(CheckSource, T)],
    priority: impl Fn(&CheckSource, &T) -> u8,
) -> HashMap<CheckKey, Option<u64>> {
    let mut best: HashMap<CheckKey, (Rank, Option<u64>)> = HashMap::new();
    for (source, run) in runs {
        let rank = (priority(source, run), source.id);
        let entry = best
            .entry(source.key())
            .or_insert((rank, source.suite_id()));
        if rank > entry.0 {
            *entry = (rank, source.suite_id());
        }
    }
    best.into_iter().map(|(k, (_, suite))| (k, suite)).collect()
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
                ".workflow_runs[] | {check_suite_id, event, workflow: {id: .workflow_id}}",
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
        #[serde(flatten)]
        run: WorkflowRun,
    }
    let mut by_suite = HashMap::new();
    for line in ndjson.lines().filter(|l| !l.trim().is_empty()) {
        let line: Line =
            serde_json::from_str(line).context("Failed to parse workflow run JSON line")?;
        by_suite.insert(line.check_suite_id, line.run);
    }
    for (source, _) in runs {
        if let Some(suite) = source.check_suite.as_mut() {
            if let Some(run) = suite.id.and_then(|id| by_suite.get(&id)) {
                suite.workflow_run = Some(run.clone());
            }
        }
    }
    Ok(())
}

/// A completed `pull_request` run of the job "test" as a GraphQL rollup node,
/// in a check suite of its own.
#[cfg(test)]
pub(crate) fn test_node(id: u64, workflow: u64, conclusion: &str) -> serde_json::Value {
    serde_json::json!({
        "__typename": "CheckRun", "databaseId": id, "name": "test",
        "status": "COMPLETED", "conclusion": conclusion,
        "checkSuite": {
            "databaseId": 1000 + id,
            "app": {"databaseId": 15368, "slug": ACTIONS_APP_SLUG},
            "workflowRun": {"event": "pull_request", "workflow": {"databaseId": workflow}}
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

    fn actions(id: u64, name: &str, suite: u64, workflow: u64, event: &str) -> CheckSource {
        let mut node = test_node(id, workflow, "SUCCESS");
        node["name"] = name.into();
        node["checkSuite"]["databaseId"] = suite.into();
        node["checkSuite"]["workflowRun"]["event"] = event.into();
        serde_json::from_value(node).unwrap()
    }

    fn rest(id: u64, name: &str, suite: u64, app: (u64, &str)) -> CheckSource {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name,
            "app": {"id": app.0, "slug": app.1},
            "check_suite": {"id": suite}
        }))
        .unwrap()
    }

    const ACTIONS: (u64, &str) = (15368, "github-actions");

    #[test]
    fn newest_run_wins_in_any_order() {
        let old = (actions(1, "t", 10, 7, "pull_request"), "old");
        let new = (actions(2, "t", 11, 7, "pull_request"), "new");
        assert_eq!(latest(vec![old.clone(), new.clone()]), ["new"]);
        assert_eq!(latest(vec![new, old]), ["new"]);
    }

    #[test]
    fn a_partly_skipped_newest_suite_counts() {
        let runs = vec![
            (actions(1, "t", 10, 7, "push"), "passed"),
            (actions(2, "t", 11, 7, "push"), "cancelled"),
            (actions(3, "t", 11, 7, "push"), "skipped"),
        ];
        assert_eq!(latest(runs), ["cancelled", "skipped"]);
    }

    #[test]
    fn a_skipped_run_does_not_hide_one_that_ran() {
        let run = |id, result| (actions(id, "t", 10 + id, 7, "pull_request"), result);
        let runs = vec![run(1, "old"), run(2, "failed"), run(3, "skipped")];
        assert_eq!(latest(runs), ["failed"]);
        let runs = vec![run(1, "running"), run(2, "cancelled"), run(3, "skipped")];
        assert_eq!(latest(runs), ["running"]);
        assert_eq!(
            latest(vec![run(1, "skipped"), run(2, "skipped")]),
            ["skipped"]
        );
    }

    #[test]
    fn workflows_events_and_names_are_separate_checks() {
        let runs = vec![
            (actions(1, "t", 10, 7, "pull_request"), 1),
            (actions(2, "t", 11, 8, "pull_request"), 2),
            (actions(3, "t", 12, 7, "push"), 3),
            (actions(4, "u", 13, 7, "pull_request"), 4),
        ];
        assert_eq!(latest(runs), [1, 2, 3, 4]);
    }

    #[test]
    fn same_named_jobs_of_the_newest_suite_are_all_kept() {
        let runs = vec![
            (actions(1, "t", 10, 7, "push"), 1),
            (actions(2, "t", 11, 7, "push"), 2),
            (actions(3, "t", 11, 7, "push"), 3),
        ];
        assert_eq!(latest(runs), [2, 3]);
    }

    #[test]
    fn other_apps_are_told_apart_by_app() {
        let runs = vec![
            (rest(1, "t", 10, (5, "x")), 1),
            (rest(2, "t", 11, (5, "x")), 2),
            (rest(3, "t", 12, (6, "y")), 3),
        ];
        assert!(!needs_workflows(&runs));
        assert_eq!(latest(runs), [2, 3]);
    }

    #[test]
    fn nothing_is_dropped_when_the_origin_is_unknown() {
        let unknown = CheckSource::default();
        assert_eq!(latest(vec![(unknown.clone(), 1), (unknown, 2)]), [1, 2]);
        let runs = vec![
            (rest(1, "t", 10, ACTIONS), 1),
            (rest(2, "t", 11, ACTIONS), 2),
        ];
        assert_eq!(latest(runs), [1, 2]);
    }

    #[test]
    fn rest_runs_get_their_workflow() {
        let mut runs = vec![
            (rest(1, "t", 10, ACTIONS), 1),
            (rest(2, "t", 11, ACTIONS), 2),
            (rest(3, "t", 12, ACTIONS), 3),
        ];
        assert!(needs_workflows(&runs));
        assert!(!needs_workflows(&runs[..1]));
        add_workflows(
            &mut runs,
            r#"{"check_suite_id":10,"event":"push","workflow":{"id":7}}
{"check_suite_id":11,"event":"push","workflow":{"id":7}}
{"check_suite_id":12,"event":"push","workflow":{"id":8}}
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
            (rest(1, "t", 10, ACTIONS), 1),
            (rest(2, "t", 11, ACTIONS), 2),
        ];
        Some(latest_rest("github.com", "o/r", "abc", runs).await.unwrap())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn latest_rest_looks_up_workflows() {
        let workflow_runs = r#"{"check_suite_id":10,"event":"push","workflow":{"id":7}}
{"check_suite_id":11,"event":"push","workflow":{"id":7}}"#;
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
