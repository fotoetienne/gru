use crate::agent::{AgentBackend, AgentEvent};
use crate::agent_runner;
use crate::check_source::{self, check_source_fields, CheckResult, CheckSource};
use crate::commands::fix::{format_changes, question};
use crate::github;
use crate::labels;
use crate::shutdown::ShutdownSignal;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::process::Command;
use tokio::time::{sleep, Duration};

/// Maximum number of agent runs to fix CI before escalating to human. Checking
/// CI again, or a follow-up run that finishes the work of a run that timed out,
/// doesn't count.
pub(crate) const MAX_CI_FIX_ATTEMPTS: u32 = 2;

/// Polling interval for checking CI status (30 seconds)
const CI_POLL_INTERVAL_SECS: u64 = 30;

/// Maximum time to wait for CI checks to appear (5 minutes)
const CI_WAIT_TIMEOUT_SECS: u64 = 300;

/// Maximum time to wait for CI checks to complete (30 minutes)
const CI_COMPLETION_TIMEOUT_SECS: u64 = 1800;

/// How often CI may time out before escalating to human. Counted anew after each
/// pushed fix, so MAX_CI_FIX_ATTEMPTS still bounds the loop.
const MAX_CI_TIMEOUTS: u32 = 2;

/// Delay after pushing before polling CI, to allow GitHub to register checks (60s)
const POST_PUSH_DELAY_SECS: u64 = 60;

/// Maximum time for a single agent CI fix invocation (20 minutes)
const CI_FIX_TIMEOUT_SECS: u64 = 1200;

/// Maximum time for the follow-up run that finishes or undoes what a timed-out
/// CI fix left behind (10 minutes)
const CI_FIX_FOLLOW_UP_TIMEOUT_SECS: u64 = 600;

/// How long to wait after an agent's exit for a Ctrl-C that ended it to be seen
const INTERRUPT_GRACE: Duration = Duration::from_millis(200);

/// Time limits of the CI fix loop, which tests shorten.
#[derive(Debug, Clone, Copy)]
struct CiFixLimits {
    fix: Duration,
    follow_up: Duration,
    post_push_delay: Duration,
}

const CI_FIX_LIMITS: CiFixLimits = CiFixLimits {
    fix: Duration::from_secs(CI_FIX_TIMEOUT_SECS),
    follow_up: Duration::from_secs(CI_FIX_FOLLOW_UP_TIMEOUT_SECS),
    post_push_delay: Duration::from_secs(POST_PUSH_DELAY_SECS),
};

/// The status of a CI check run
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckStatus {
    #[default]
    Queued,
    InProgress,
    Completed,
    /// Catch-all for unknown statuses (e.g., GitHub's "waiting" for environment approvals)
    #[serde(other)]
    Unknown,
}

impl fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckStatus::Queued => write!(f, "queued"),
            CheckStatus::InProgress => write!(f, "in_progress"),
            CheckStatus::Completed => write!(f, "completed"),
            CheckStatus::Unknown => write!(f, "unknown"),
        }
    }
}

/// The conclusion of a completed check run
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckConclusion {
    Success,
    Failure,
    Cancelled,
    TimedOut,
    ActionRequired,
    Neutral,
    Skipped,
    Stale,
    /// Catch-all for unknown or future conclusion values from the GitHub API.
    #[serde(other)]
    Unknown,
}

impl CheckConclusion {
    /// Returns true if this conclusion represents a CI failure.
    pub(crate) fn is_failed(&self) -> bool {
        matches!(
            self,
            CheckConclusion::Failure
                | CheckConclusion::Cancelled
                | CheckConclusion::TimedOut
                | CheckConclusion::ActionRequired
        )
    }
}

impl fmt::Display for CheckConclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckConclusion::Success => write!(f, "success"),
            CheckConclusion::Failure => write!(f, "failure"),
            CheckConclusion::Cancelled => write!(f, "cancelled"),
            CheckConclusion::TimedOut => write!(f, "timed_out"),
            CheckConclusion::ActionRequired => write!(f, "action_required"),
            CheckConclusion::Neutral => write!(f, "neutral"),
            CheckConclusion::Skipped => write!(f, "skipped"),
            CheckConclusion::Stale => write!(f, "stale"),
            CheckConclusion::Unknown => write!(f, "unknown"),
        }
    }
}

/// Represents a CI check run from GitHub.
///
/// This is the canonical CheckRun type used across the codebase.
/// Fields other than `conclusion` have defaults so the struct can be
/// deserialized from both the rich `--jq`-transformed output (ci.rs)
/// and the raw GitHub API response (pr_monitor.rs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CheckRun {
    /// GitHub's ID of the check run, which its annotations are read with.
    #[serde(default)]
    pub(crate) id: Option<u64>,
    #[serde(default)]
    pub(crate) completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) status: CheckStatus,
    pub(crate) conclusion: Option<CheckConclusion>,
    /// Duration string from GitHub (e.g., "2m 34s")
    pub(crate) duration: Option<String>,
    /// Failure output/logs if available.
    ///
    /// In the raw GitHub API response `output` is an object with fields like
    /// `title`, `summary`, `text`, and `annotations_count`. When this struct is
    /// constructed from the `--jq`-transformed path in `fetch_check_runs`, the
    /// field is set to a pre-built `String`. The custom deserializer accepts
    /// both forms: strings pass through unchanged, while objects have their
    /// `title`/`summary`/`text` fields extracted and concatenated into a single
    /// string (if any are present). Only `null` or other unsupported types
    /// become `None`.
    #[serde(default, deserialize_with = "deserialize_output_field")]
    pub(crate) output: Option<String>,
}

impl CheckResult for CheckRun {
    fn is_skipped(&self) -> bool {
        self.conclusion == Some(CheckConclusion::Skipped)
    }

    fn is_cancelled(&self) -> bool {
        self.conclusion == Some(CheckConclusion::Cancelled)
    }
}

/// Deserializes the `output` field accepting either a JSON string or an object
/// with `title`, `summary`, and `text` subfields (the raw GitHub API shape).
/// Strings pass through directly. Objects have their text fields extracted and
/// concatenated — matching what `fetch_check_runs` produces via its jq filter.
/// Null or other types become `None`.
fn deserialize_output_field<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde_json::Value;
    let v = Option::<Value>::deserialize(deserializer)?;
    match v {
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Object(map)) => {
            let parts: Vec<String> = ["title", "summary", "text"]
                .iter()
                .filter_map(|k| map.get(*k)?.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            Ok(if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            })
        }
        _ => Ok(None),
    }
}

/// The type of CI failure for classification
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum FailureType {
    TestFailure,
    BuildError,
    LintError,
    FormatError,
    Timeout,
    Other(String),
}

impl fmt::Display for FailureType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FailureType::TestFailure => write!(f, "test failure"),
            FailureType::BuildError => write!(f, "build error"),
            FailureType::LintError => write!(f, "lint error"),
            FailureType::FormatError => write!(f, "format error"),
            FailureType::Timeout => write!(f, "timeout"),
            FailureType::Other(s) => write!(f, "{}", s),
        }
    }
}

/// Overall result of waiting for CI checks
#[derive(Debug)]
pub(crate) enum CiResult {
    /// All checks passed
    AllPassed,
    /// Some checks failed
    Failed(Vec<CheckRun>),
    /// No checks found (might not have CI configured)
    NoChecks,
    /// Timed out waiting for checks
    Timeout,
}

/// Action to take after evaluating CI status in the fix loop.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CiFixAction {
    /// CI passed or no checks configured — done successfully.
    Done,
    /// CI failed and the agent has fix runs left — try to fix.
    AttemptFix,
    /// Check CI again (e.g., after a timeout or a fix run without commits).
    CheckAgain,
    /// Escalate to human — nothing left to try.
    Escalate(EscalationReason),
}

/// Reason for escalating a CI failure to a human.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EscalationReason {
    /// CI checks timed out too often.
    Timeout,
    /// CI checks failed and no fix runs are left.
    ChecksFailed,
    /// The final fix run produced no new commits.
    NoCommits,
    /// A fix was pushed but no CI checks appeared — CI may not have been triggered.
    NoChecksAfterPush,
}

/// Decides what action to take after observing a CI result.
///
/// `fix_runs` is how many fix runs the agent has had, out of `max_fix_runs`, and
/// `ci_timeouts` how often CI timed out, including this result.
///
/// `post_push` indicates this is after a fix commit was pushed. In that case,
/// `NoChecks` is treated as an escalation rather than success, because CI was
/// previously running (it failed) and the absence of new checks means the fix
/// commit may not have triggered CI at all.
///
/// Pure function — no I/O, no side effects.
pub(crate) fn decide_ci_action(
    ci_result: &CiResult,
    fix_runs: u32,
    max_fix_runs: u32,
    ci_timeouts: u32,
    post_push: bool,
) -> CiFixAction {
    match ci_result {
        CiResult::AllPassed => CiFixAction::Done,
        CiResult::NoChecks => {
            if post_push {
                CiFixAction::Escalate(EscalationReason::NoChecksAfterPush)
            } else {
                CiFixAction::Done
            }
        }
        CiResult::Timeout => {
            if ci_timeouts >= MAX_CI_TIMEOUTS {
                CiFixAction::Escalate(EscalationReason::Timeout)
            } else {
                CiFixAction::CheckAgain
            }
        }
        CiResult::Failed(_) => {
            if fix_runs >= max_fix_runs {
                CiFixAction::Escalate(EscalationReason::ChecksFailed)
            } else {
                CiFixAction::AttemptFix
            }
        }
    }
}

/// Decides what action to take when fix run number `fix_runs` produced no new commits.
///
/// Pure function — no I/O, no side effects.
pub(crate) fn decide_after_no_commits(fix_runs: u32, max_fix_runs: u32) -> CiFixAction {
    if fix_runs >= max_fix_runs {
        CiFixAction::Escalate(EscalationReason::NoCommits)
    } else {
        CiFixAction::CheckAgain
    }
}

/// Returns the first 8 characters of an ASCII hex SHA for display purposes.
///
/// Uses `str::get` so it never panics on unexpected non-ASCII input.
fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// Returns the last `max_bytes` of a string, aligned to a UTF-8 char boundary.
/// Safe for all UTF-8 content (won't panic on multi-byte characters).
fn safe_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let start = s.len() - max_bytes;
    // Advance to the next valid char boundary.
    // Include s.len() in the range so a boundary is always found (s.len() is
    // always a valid char boundary, making the None arm truly unreachable).
    match (start..=s.len()).find(|&i| s.is_char_boundary(i)) {
        Some(boundary) => &s[boundary..],
        None => "", // unreachable: s.len() is always a valid char boundary
    }
}

/// Returns the first `max_bytes` of a string, aligned to a UTF-8 char boundary.
fn safe_head(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // Retreat to the previous valid char boundary
    match (0..=max_bytes).rev().find(|&i| s.is_char_boundary(i)) {
        Some(boundary) => &s[..boundary],
        None => "", // unreachable for valid UTF-8 (boundary 0 always exists)
    }
}

/// Truncates long log output by keeping the head and tail, separated by a marker.
///
/// CI logs for test/build failures typically have the diagnostic output near the
/// top (panic message, assertion failure) and summary noise at the end. Keeping
/// both ends gives the agent the best chance of seeing the actual error.
fn smart_truncate(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let half = max_bytes / 2;
    let head = safe_head(s, half);
    let tail = safe_tail(s, half);
    let omitted = s.len() - head.len() - tail.len();
    format!(
        "{}\n\n... (truncated {} {}) ...\n\n{}",
        head,
        omitted,
        if omitted == 1 { "byte" } else { "bytes" },
        tail
    )
}

/// Classifies a CI failure based on the check name and output
pub(crate) fn classify_failure(check: &CheckRun) -> FailureType {
    let name_lower = check.name.to_lowercase();
    let output_lower = check.output.as_deref().unwrap_or("").to_lowercase();

    if check.conclusion == Some(CheckConclusion::TimedOut) {
        return FailureType::Timeout;
    }

    // Check output content first (more specific)
    if output_lower.contains("test")
        && (output_lower.contains("failed") || output_lower.contains("failure"))
    {
        return FailureType::TestFailure;
    }
    if output_lower.contains("error[e")
        || output_lower.contains("cannot find")
        || output_lower.contains("compilation")
    {
        return FailureType::BuildError;
    }
    if output_lower.contains("clippy")
        || (output_lower.contains("warning") && output_lower.contains("deny"))
    {
        return FailureType::LintError;
    }
    if output_lower.contains("rustfmt")
        || output_lower.contains("formatting")
        || output_lower.contains("fmt")
    {
        return FailureType::FormatError;
    }

    // Fall back to check name
    if name_lower.contains("test") {
        return FailureType::TestFailure;
    }
    if name_lower.contains("build") || name_lower.contains("compile") {
        return FailureType::BuildError;
    }
    if name_lower.contains("lint") || name_lower.contains("clippy") {
        return FailureType::LintError;
    }
    if name_lower.contains("fmt") || name_lower.contains("format") {
        return FailureType::FormatError;
    }

    FailureType::Other(name_lower)
}

/// Detects build/test/lint/format hints for the given worktree by inspecting
/// documentation files and package manifests present in the repository root.
///
/// Returns `None` when no recognized artifacts are found so callers can omit
/// the recipe block entirely rather than emitting gru-specific defaults.
fn detect_repo_build_hints(worktree_path: &Path) -> Option<String> {
    // CLAUDE.md / AGENTS.md take priority: the agent already has these in
    // context, so just tell it where to look rather than trying to parse them.
    if worktree_path.join("CLAUDE.md").exists() {
        return Some(
            "Check CLAUDE.md for the project's build, test, lint, and format commands.".to_string(),
        );
    }
    if worktree_path.join("AGENTS.md").exists() {
        return Some(
            "Check AGENTS.md for the project's build, test, lint, and format commands.".to_string(),
        );
    }

    // justfile is language-agnostic and takes precedence over per-ecosystem manifests.
    // Recipe names are not standardized, so tell the agent to list them rather than
    // guessing names like `just test` that may not exist in this repo.
    let has_justfile = worktree_path.join("justfile").exists()
        || worktree_path.join("Justfile").exists()
        || worktree_path.join("JUSTFILE").exists();
    if has_justfile {
        return Some(
            "Run `just --list` to see available recipes, then run the relevant ones (e.g. test, build, lint, fmt) before committing."
                .to_string(),
        );
    }

    // Rust
    if worktree_path.join("Cargo.toml").exists() {
        return Some(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `cargo test`\n\
             - For build errors: `cargo build`\n\
             - For lint errors: `cargo clippy`\n\
             - For format errors: `cargo fmt`"
                .to_string(),
        );
    }

    // Node.js / JavaScript / TypeScript — detect package manager from lockfile
    if worktree_path.join("package.json").exists() {
        let pm = if worktree_path.join("pnpm-lock.yaml").exists() {
            "pnpm"
        } else if worktree_path.join("yarn.lock").exists() {
            "yarn"
        } else {
            "npm"
        };
        return Some(format!(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `{pm} test`\n\
             - For build errors: `{pm} run build`\n\
             - For lint errors: `{pm} run lint`\n\
             - For format errors: `{pm} run format`"
        ));
    }

    // Python — point the agent at whichever config files are actually present
    let has_pyproject = worktree_path.join("pyproject.toml").exists();
    let has_setup_cfg = worktree_path.join("setup.cfg").exists();
    let has_setup_py = worktree_path.join("setup.py").exists();
    if has_pyproject || has_setup_cfg || has_setup_py {
        let config_hint = match (has_pyproject, has_setup_cfg, has_setup_py) {
            (true, true, _) => {
                "check pyproject.toml or setup.cfg for the configured lint and format commands"
            }
            (true, false, true) => {
                "check pyproject.toml or setup.py for the configured lint and format commands"
            }
            (true, false, false) => {
                "check pyproject.toml for the configured lint and format commands"
            }
            (false, true, true) => {
                "check setup.cfg or setup.py for the configured lint and format commands"
            }
            (false, true, false) => "check setup.cfg for the configured lint and format commands",
            _ => "check setup.py for the configured lint and format commands",
        };
        return Some(format!(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `pytest`\n\
             - For lint/format errors: {config_hint}"
        ));
    }

    // Gradle (JVM)
    if worktree_path.join("build.gradle").exists()
        || worktree_path.join("build.gradle.kts").exists()
    {
        return Some(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `./gradlew test`\n\
             - For build errors: `./gradlew build`\n\
             - For lint errors: `./gradlew lint`"
                .to_string(),
        );
    }

    // Maven (JVM)
    if worktree_path.join("pom.xml").exists() {
        return Some(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `./mvnw test` (or `mvn test`)\n\
             - For build errors: `./mvnw compile` (or `mvn compile`)"
                .to_string(),
        );
    }

    // Go
    if worktree_path.join("go.mod").exists() {
        return Some(
            "Run the relevant checks locally before committing:\n\
             - For test failures: `go test ./...`\n\
             - For build errors: `go build ./...`\n\
             - For lint errors: `go vet ./...`\n\
             - For format errors: `gofmt -l .`"
                .to_string(),
        );
    }

    None
}

/// Builds the CI failure prompt for the agent to fix the issue
pub(crate) fn build_ci_fix_prompt(
    failed_checks: &[CheckRun],
    attempt: u32,
    worktree_path: &Path,
) -> String {
    let mut prompt = format!(
        "Your PR's CI checks failed (attempt {}/{}). Please analyze the failure and fix it.\n\n",
        attempt, MAX_CI_FIX_ATTEMPTS
    );
    prompt.push_str(&failed_checks_sections(failed_checks));

    prompt.push_str("Please fix the failing checks.");
    if let Some(hints) = detect_repo_build_hints(worktree_path) {
        prompt.push(' ');
        prompt.push_str(&hints);
    }
    prompt.push_str("\n\nAfter fixing, commit the changes.\n");

    prompt
}

/// The failed checks and their (truncated) output, for a prompt.
fn failed_checks_sections(failed_checks: &[CheckRun]) -> String {
    let mut prompt = String::new();
    for check in failed_checks {
        let failure_type = classify_failure(check);
        let conclusion = check
            .conclusion
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let duration = check.duration.as_deref().unwrap_or("unknown");

        prompt.push_str(&format!(
            "## Failed Check\n\
             **Name:** {}\n\
             **Type:** {}\n\
             **Conclusion:** {}\n\
             **Duration:** {}\n\n",
            check.name, failure_type, conclusion, duration
        ));

        let output_text = check.output.as_deref().filter(|s| !s.trim().is_empty());
        match output_text {
            Some(output) => {
                let truncated = smart_truncate(output, 10_000);
                prompt.push_str(&format!("## Failure Output\n```\n{}\n```\n\n", truncated));
            }
            None => {
                prompt.push_str(
                    "## Failure Output\n\
                     _(Workflow logs could not be retrieved automatically.)_\n\
                     Run the following to view the failure:\n\
                     ```\n\
                     BRANCH=$(git branch --show-current)\n\
                     gh run list --branch \"$BRANCH\" --limit 5 --json databaseId,name,conclusion | cat\n\
                     gh run view <run-id> --log-failed\n\
                     ```\n\n",
                );
            }
        }
    }
    prompt
}

const CHECK_RUNS_GRAPHQL_QUERY: &str = concat!(
    r#"query($owner: String!, $repo: String!, $sha: String!) {
  repository(owner: $owner, name: $repo) {
    object(expression: $sha) {
      __typename
      ... on Commit {
        statusCheckRollup {
          contexts(first: 100) {
            pageInfo { hasNextPage }
            nodes {
              __typename
              ... on CheckRun {
                databaseId
                name
                status
                conclusion
                startedAt
                completedAt
                title
                summary
                text
                "#,
    check_source_fields!(),
    r#"
              }
            }
          }
        }
      }
    }
  }
}"#
);

/// Raw fields of a check run, in a shape shared by the GraphQL and REST paths.
struct RawCheckRun<'a> {
    id: Option<u64>,
    name: Option<&'a str>,
    status: &'a str,
    conclusion: Option<&'a str>,
    started_at: Option<&'a str>,
    completed_at: Option<&'a str>,
    title: Option<&'a str>,
    summary: Option<&'a str>,
    text: Option<&'a str>,
}

/// Builds a [`CheckRun`] from raw fields. `status`/`conclusion` are matched
/// case-insensitively so GraphQL's SCREAMING_SNAKE_CASE and REST's lowercase
/// values normalize identically. Returns `None` only for an empty status;
/// any other unrecognized status (`waiting`, `pending`, `requested`, ...) maps
/// to [`CheckStatus::Unknown`] so it is never silently dropped (which would let
/// `all_checks_completed` return `true` while a check is still pending).
fn build_check_run(raw: RawCheckRun<'_>) -> Option<CheckRun> {
    let status = match raw.status.to_ascii_lowercase().as_str() {
        "" => return None,
        "queued" => CheckStatus::Queued,
        "in_progress" => CheckStatus::InProgress,
        "completed" => CheckStatus::Completed,
        _ => CheckStatus::Unknown,
    };

    let conclusion = raw
        .conclusion
        .and_then(|c| match c.to_ascii_lowercase().as_str() {
            "success" => Some(CheckConclusion::Success),
            "failure" => Some(CheckConclusion::Failure),
            "cancelled" => Some(CheckConclusion::Cancelled),
            "timed_out" => Some(CheckConclusion::TimedOut),
            "action_required" => Some(CheckConclusion::ActionRequired),
            "neutral" => Some(CheckConclusion::Neutral),
            "skipped" => Some(CheckConclusion::Skipped),
            "stale" => Some(CheckConclusion::Stale),
            _ => None,
        });

    let output_parts: Vec<&str> = [raw.title, raw.summary, raw.text]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    let output = if output_parts.is_empty() {
        None
    } else {
        Some(output_parts.join("\n\n"))
    };

    Some(CheckRun {
        id: raw.id,
        completed_at: raw.completed_at.and_then(|t| t.parse().ok()),
        name: raw.name.unwrap_or("unknown").to_string(),
        status,
        conclusion,
        duration: compute_duration(raw.started_at, raw.completed_at),
        output,
    })
}

/// Result of interpreting a GraphQL check-runs response.
#[derive(Debug)]
enum GraphqlCheckRuns {
    /// Parsed check runs (possibly empty), without superseded ones.
    Runs(Vec<CheckRun>),
    /// Commit resolved but has no `statusCheckRollup` yet (checks not registered).
    NoRollup,
    /// Result is incomplete or unresolved; use paginated REST instead.
    NeedsRest,
}

fn parse_graphql_check_runs(stdout: &str) -> Result<GraphqlCheckRuns> {
    let json: serde_json::Value =
        serde_json::from_str(stdout).context("Failed to parse GraphQL check-runs response")?;

    if let Some(errors) = json["errors"].as_array().filter(|e| !e.is_empty()) {
        if json["data"]["repository"].is_null() {
            let msgs: Vec<&str> = errors
                .iter()
                .map(|e| e["message"].as_str().unwrap_or("unknown error"))
                .collect();
            anyhow::bail!(
                "GraphQL check-runs query returned errors: {}",
                msgs.join("; ")
            );
        }
        // Partial errors may have nulled the rollup; don't trust the data.
        return Ok(GraphqlCheckRuns::NeedsRest);
    }

    let object = &json["data"]["repository"]["object"];
    if object.is_null() || object["__typename"].as_str() != Some("Commit") {
        return Ok(GraphqlCheckRuns::NeedsRest);
    }
    let rollup = &object["statusCheckRollup"];
    if rollup.is_null() {
        return Ok(GraphqlCheckRuns::NoRollup);
    }
    let contexts = &rollup["contexts"];
    if contexts["pageInfo"]["hasNextPage"].as_bool() != Some(false) {
        return Ok(GraphqlCheckRuns::NeedsRest);
    }

    let mut checks = Vec::new();
    for node in contexts["nodes"].as_array().into_iter().flatten() {
        // Legacy commit `StatusContext` nodes are skipped on purpose: the REST
        // `check-runs` endpoint never returned them either.
        if node["__typename"].as_str() != Some("CheckRun") {
            continue;
        }
        if let Some(run) = build_check_run(RawCheckRun {
            id: node["databaseId"].as_u64(),
            name: node["name"].as_str(),
            status: node["status"].as_str().unwrap_or(""),
            conclusion: node["conclusion"].as_str(),
            started_at: node["startedAt"].as_str(),
            completed_at: node["completedAt"].as_str(),
            title: node["title"].as_str(),
            summary: node["summary"].as_str(),
            text: node["text"].as_str(),
        }) {
            let source =
                CheckSource::deserialize(node).context("Failed to parse GraphQL check run")?;
            checks.push((source, run));
        }
    }
    Ok(GraphqlCheckRuns::Runs(check_source::latest(checks)))
}

/// Interprets the raw result of the GraphQL call.
///
/// Rate-limit failures propagate (no REST fallback). An unavailable endpoint
/// (GHES) or a nonzero exit whose stdout carries a partial response falls back
/// to REST; other failures propagate.
fn interpret_graphql_output(success: bool, stdout: &str, stderr: &str) -> Result<GraphqlCheckRuns> {
    if success {
        return parse_graphql_check_runs(stdout);
    }
    if github::is_rate_limit_error(stderr) {
        anyhow::bail!("GraphQL check-runs query rate limited: {}", stderr.trim());
    }
    if crate::graphql::is_graphql_unavailable(stderr)
        || crate::graphql::is_workflow_run_unavailable(stderr)
    {
        return Ok(GraphqlCheckRuns::NeedsRest);
    }
    // Field errors: gh exits nonzero but stdout may hold a partial response.
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(stdout) {
        if !json["data"]["repository"].is_null() {
            return Ok(GraphqlCheckRuns::NeedsRest);
        }
    }
    anyhow::bail!("GraphQL check-runs query failed: {}", stderr.trim())
}

/// Fetches check runs for a commit, without superseded ones.
///
/// Uses a single GraphQL query (1 point) when available, falling back to
/// paginated REST on GHES without GraphQL, when the result has more than one
/// page, or when the ref doesn't resolve to a commit. Rate-limit and shutdown
/// errors propagate without a REST fallback.
pub(crate) async fn fetch_check_runs(
    host: &str,
    owner: &str,
    repo: &str,
    git_ref: &str,
) -> Result<Vec<CheckRun>> {
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let sha_arg = format!("sha={git_ref}");
    let query_arg = format!("query={CHECK_RUNS_GRAPHQL_QUERY}");
    // Use the raw output: `gh api graphql` exits nonzero on field errors even
    // when partial data is returned, and we need that stdout to decide on REST.
    // `gh --cache` also covers `/graphql` POSTs (cache key includes the body).
    let output = github::gh_api_with_retry(
        host,
        &[
            "api", "graphql", "--cache", "20s", "-f", &query_arg, "-f", &owner_arg, "-f",
            &repo_arg, "-f", &sha_arg,
        ],
        github::DEFAULT_MAX_RETRIES,
    )
    .await?;

    match interpret_graphql_output(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )? {
        GraphqlCheckRuns::Runs(runs) => return Ok(runs),
        GraphqlCheckRuns::NoRollup => return Ok(Vec::new()),
        GraphqlCheckRuns::NeedsRest => {
            log::info!(
                "GraphQL check-runs for {}/{}@{} unavailable, incomplete or unresolved; using REST",
                owner,
                repo,
                git_ref
            );
        }
    }

    fetch_check_runs_rest(host, owner, repo, git_ref).await
}

async fn fetch_check_runs_rest(
    host: &str,
    owner: &str,
    repo: &str,
    git_ref: &str,
) -> Result<Vec<CheckRun>> {
    let repo_full = github::repo_slug(owner, repo);

    let endpoint = format!(
        "repos/{}/commits/{}/check-runs?per_page=100",
        repo_full, git_ref
    );
    let jq_filter = ".check_runs[] | {id: .id, app: {id: .app.id, slug: .app.slug}, check_suite: {id: .check_suite.id}, name: .name, status: .status, conclusion: .conclusion, started_at: .started_at, completed_at: .completed_at, output_title: .output.title, output_summary: .output.summary, output_text: .output.text}";
    let stdout = github::run_gh_with_retry(
        host,
        &[
            "api",
            &endpoint,
            "--paginate",
            "--cache",
            "20s",
            "--jq",
            jq_filter,
        ],
    )
    .await?;
    check_source::latest_rest(host, &repo_full, git_ref, parse_rest_check_runs(&stdout)?).await
}

fn parse_rest_check_runs(stdout: &str) -> Result<Vec<(CheckSource, CheckRun)>> {
    let mut checks = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let json: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("Failed to parse check run JSON: {}", line))?;
        if let Some(run) = build_check_run(RawCheckRun {
            id: json["id"].as_u64(),
            name: json["name"].as_str(),
            status: json["status"].as_str().unwrap_or(""),
            conclusion: json["conclusion"].as_str(),
            started_at: json["started_at"].as_str(),
            completed_at: json["completed_at"].as_str(),
            title: json["output_title"].as_str(),
            summary: json["output_summary"].as_str(),
            text: json["output_text"].as_str(),
        }) {
            let source = CheckSource::deserialize(&json)
                .with_context(|| format!("Failed to parse check run JSON: {}", line))?;
            checks.push((source, run));
        }
    }
    Ok(checks)
}

/// Fetches failed workflow run logs for a branch.
///
/// Tries all recently-failed workflow runs on the branch and returns the first
/// non-empty `--log-failed` output. Name-based matching is intentionally omitted:
/// multi-job workflows produce check-run names like "CI / test" while the
/// workflow run itself is named "CI", so substring matching fails reliably.
async fn fetch_check_logs(
    host: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Result<Option<String>> {
    let repo_full = github::repo_slug(owner, repo);

    let output = github::gh_cli_command(host)
        .args([
            "run",
            "list",
            "--repo",
            &repo_full,
            "--branch",
            branch,
            "--json",
            "databaseId,conclusion",
            "--limit",
            "10",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("Failed to list workflow runs")?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let runs: Vec<serde_json::Value> = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("Failed to parse gh run list output: {}", e);
            return Ok(None);
        }
    };

    // gh run list returns runs in most-recent-first order; we return the first
    // non-empty log found, so the agent sees the most recent failure.
    for run in &runs {
        let conclusion = run["conclusion"].as_str().unwrap_or("");
        // Match what filter_failed_checks considers a failure (including stale).
        let is_failed = matches!(
            conclusion,
            "failure" | "cancelled" | "timed_out" | "action_required" | "stale"
        );
        if !is_failed {
            continue;
        }
        if let Some(run_id) = run["databaseId"].as_u64() {
            let log_output = github::gh_cli_command(host)
                .args([
                    "run",
                    "view",
                    &run_id.to_string(),
                    "--repo",
                    &repo_full,
                    "--log-failed",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await;

            if let Ok(log_result) = log_output {
                if log_result.status.success() {
                    let logs = String::from_utf8_lossy(&log_result.stdout).to_string();
                    if !logs.is_empty() {
                        return Ok(Some(logs));
                    }
                }
            }
        }
    }

    Ok(None)
}

/// Returns true if every check run has reached the `Completed` status.
fn all_checks_completed(checks: &[CheckRun]) -> bool {
    checks.iter().all(|c| c.status == CheckStatus::Completed)
}

/// Filters a list of completed check runs, returning only those that failed.
///
/// Treats `Success`, `Skipped`, and `Neutral` conclusions as passing.
/// All other conclusions (including `None`) are considered failures.
fn filter_failed_checks(checks: Vec<CheckRun>) -> Vec<CheckRun> {
    checks
        .into_iter()
        .filter(|c| {
            c.conclusion != Some(CheckConclusion::Success)
                && c.conclusion != Some(CheckConclusion::Skipped)
                && c.conclusion != Some(CheckConclusion::Neutral)
        })
        .collect()
}

/// The checks that have finished and failed, while others may still run.
fn completed_failures(mut checks: Vec<CheckRun>) -> Vec<CheckRun> {
    checks.retain(|c| c.status == CheckStatus::Completed);
    filter_failed_checks(checks)
}

/// GitHub refused to start a job because of the account's billing, so there is
/// nothing to fix in the code. Returned (as an error) by [`monitor_and_fix_ci`],
/// which leaves it to the caller to report it. Detect with [`ci_refused`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CiRefused {
    /// Name of a check that was refused; there may be more.
    pub(crate) check: String,
    /// GitHub's reason, as it says it.
    pub(crate) message: String,
}

impl fmt::Display for CiRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub didn't start `{}`: {}", self.check, self.message)
    }
}

impl std::error::Error for CiRefused {}

/// The refusal, if `err` (anywhere in its chain) is a [`CiRefused`].
pub(crate) fn ci_refused(err: &anyhow::Error) -> Option<&CiRefused> {
    err.chain().find_map(|e| e.downcast_ref())
}

/// Whether an annotation says that GitHub didn't start the job because of the
/// account's billing. Other reasons for not starting a job don't count.
fn is_billing_refusal(message: &str) -> bool {
    let message = message.trim_start().to_lowercase();
    message.starts_with("the job was not started because")
        && ["billing", "payment", "spending limit", "budget"]
            .iter()
            .any(|word| message.contains(word))
}

/// The first annotation in GitHub's response `json` that is a billing refusal.
fn parse_billing_refusal(json: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Annotation {
        message: Option<String>,
    }
    let annotations: Vec<Annotation> =
        serde_json::from_str(json).context("Failed to parse check run annotations")?;
    Ok(annotations
        .into_iter()
        .filter_map(|a| a.message)
        .find(|m| is_billing_refusal(m))
        .map(|m| m.trim().to_string()))
}

/// How long `gh` caches a check run's annotations. A failed run doesn't get new
/// ones, a rerun job has a new ID, and an escalated PR is looked at every 30 seconds.
const ANNOTATIONS_CACHE: &str = "10m";

/// How many checks' annotations may be unreadable before [`find_refusal`] gives up.
/// Each has had its retries, so GitHub is probably down.
const MAX_ANNOTATION_ERRORS: u32 = 2;

/// Looks in the annotations of `failed` checks for a job that GitHub refused to
/// start over billing, and stops at the first. An error means that none was found
/// but some annotations couldn't be read; after [`MAX_ANNOTATION_ERRORS`], the rest
/// isn't tried.
async fn find_refusal(
    host: &str,
    owner: &str,
    repo: &str,
    failed: &[CheckRun],
) -> Result<Option<CiRefused>> {
    let repo_full = github::repo_slug(owner, repo);
    let mut errors = 0;
    let mut error = None;
    for check in failed {
        let Some(id) = check.id else { continue };
        let endpoint = format!("repos/{repo_full}/check-runs/{id}/annotations?per_page=100");
        let found =
            github::run_gh_with_retry(host, &["api", &endpoint, "--cache", ANNOTATIONS_CACHE])
                .await
                .and_then(|json| parse_billing_refusal(&json));
        match found {
            Ok(Some(message)) => {
                return Ok(Some(CiRefused {
                    check: check.name.clone(),
                    message,
                }))
            }
            Ok(None) => {}
            Err(e) => {
                error = Some(e);
                errors += 1;
                if errors >= MAX_ANNOTATION_ERRORS {
                    break;
                }
            }
        }
    }
    error.map_or(Ok(None), Err)
}

/// How long ago the last check must have finished before a commit counts as passed.
/// Right after a push, only some checks may be registered.
/// The same goes for the PR's last change, which may have been a push.
const PASSED_AGE: chrono::Duration = chrono::Duration::seconds(60);

/// How long a PR without any checks must be unchanged before none are expected.
const NO_CHECKS_AGE: chrono::Duration = chrono::Duration::seconds(CI_WAIT_TIMEOUT_SECS as i64);

/// The state of the checks on a PR's head commit.
#[derive(Debug, PartialEq)]
pub(crate) enum PrChecks {
    /// Some haven't finished, there are none yet, or they passed so recently
    /// ([`PASSED_AGE`]) that more may follow.
    Pending,
    /// Also if there are none and none are expected any more ([`NO_CHECKS_AGE`]).
    Passed,
    Failed,
    /// At least one was refused over billing. Others may have failed, or may not
    /// have finished.
    Refused(CiRefused),
    /// The PR was merged, whatever the checks say.
    Merged,
    /// The PR was closed without merging.
    Closed,
}

/// Looks once at the checks on the head commit of a PR. An error if they, or the
/// annotations of failed ones, can't be read.
pub(crate) async fn look_at_pr_checks(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<PrChecks> {
    let pr = PrHead::fetch(host, owner, repo, pr_number).await?;
    match &*pr.state {
        "MERGED" => return Ok(PrChecks::Merged),
        "CLOSED" => return Ok(PrChecks::Closed),
        _ => {}
    }
    let quiet_for = pr.updated_at.map(|t| Utc::now() - t);
    let checks = fetch_check_runs(host, owner, repo, &pr.sha).await?;
    if checks.is_empty() {
        // Maybe none will come: the workflow is gone or skips this commit.
        let none_expected = quiet_for.is_some_and(|t| t >= NO_CHECKS_AGE);
        return Ok(if none_expected {
            PrChecks::Passed
        } else {
            PrChecks::Pending
        });
    }
    let all_completed = all_checks_completed(&checks);
    let last_completed = checks.iter().filter_map(|c| c.completed_at).max();
    let failed = completed_failures(checks);
    if !all_completed {
        // The others don't change that one was refused.
        return Ok(match find_refusal(host, owner, repo, &failed).await {
            Ok(Some(refusal)) => PrChecks::Refused(refusal),
            Ok(None) => PrChecks::Pending,
            Err(e) => {
                log::debug!("Failed to check why CI failed on PR #{pr_number}: {e:#}");
                PrChecks::Pending
            }
        });
    }
    if failed.is_empty() {
        let recent = last_completed.is_some_and(|t| Utc::now() - t < PASSED_AGE)
            || quiet_for.is_some_and(|t| t < PASSED_AGE);
        return Ok(if recent {
            PrChecks::Pending
        } else {
            PrChecks::Passed
        });
    }
    let refusal = find_refusal(host, owner, repo, &failed).await?;
    Ok(refusal.map_or(PrChecks::Failed, PrChecks::Refused))
}

/// What [`look_at_pr_checks`] needs to know about the PR itself.
struct PrHead {
    sha: String,
    /// As GitHub's GraphQL API names it; empty if unknown.
    state: String,
    /// The last push, comment, label change etc.
    updated_at: Option<DateTime<Utc>>,
}

impl PrHead {
    async fn fetch(host: &str, owner: &str, repo: &str, pr_number: u64) -> Result<Self> {
        let repo_full = github::repo_slug(owner, repo);
        let number = pr_number.to_string();
        let args = [
            "pr",
            "view",
            &number,
            "--repo",
            &repo_full,
            "--json",
            "headRefOid,state,updatedAt",
            "--jq",
            r#"[.headRefOid, .state, .updatedAt] | join(" ")"#,
        ];
        let stdout = github::run_gh(host, &args)
            .await
            .with_context(|| format!("Failed to read the head of PR #{pr_number}"))?;
        let mut fields = stdout.split_whitespace();
        Ok(Self {
            sha: fields
                .next()
                .with_context(|| format!("PR #{pr_number} has no head"))?
                .to_string(),
            state: fields.next().unwrap_or_default().to_string(),
            updated_at: fields.next().and_then(|t| t.parse().ok()),
        })
    }
}

/// Waits for CI checks to complete on a PR, polling at regular intervals.
/// Returns the overall CI result, or a [`CiRefused`] error as soon as a check turns
/// out to have been refused over billing, even if others haven't finished.
pub(crate) async fn wait_for_ci(
    host: &str,
    owner: &str,
    repo: &str,
    head_sha: &str,
) -> Result<CiResult> {
    let start = std::time::Instant::now();
    let wait_timeout = Duration::from_secs(CI_WAIT_TIMEOUT_SECS);
    let completion_timeout = Duration::from_secs(CI_COMPLETION_TIMEOUT_SECS);
    let poll_interval = Duration::from_secs(CI_POLL_INTERVAL_SECS);

    // Phase 1: Wait for checks to appear
    eprintln!("⏳ Waiting for CI checks to start...");
    let mut checks_found = false;
    // Failed checks that weren't refused, or where that couldn't be read. The caller
    // looks at the latter once more when all have finished.
    let mut looked_at = HashSet::new();

    loop {
        if start.elapsed() > wait_timeout && !checks_found {
            eprintln!(
                "⚠️  No CI checks found after {} seconds",
                CI_WAIT_TIMEOUT_SECS
            );
            return Ok(CiResult::NoChecks);
        }

        if start.elapsed() > completion_timeout {
            eprintln!(
                "⏱️  CI timeout after {} seconds",
                CI_COMPLETION_TIMEOUT_SECS
            );
            return Ok(CiResult::Timeout);
        }

        // The shared rate-limit gate can make the fetch sleep; bound it by the
        // time left in the current phase and let the deadline checks above
        // report NoChecks/Timeout on the next iteration.
        let deadline = if checks_found {
            completion_timeout
        } else {
            wait_timeout.min(completion_timeout)
        };
        let remaining = deadline
            .saturating_sub(start.elapsed())
            .max(Duration::from_millis(1));
        let checks =
            match tokio::time::timeout(remaining, fetch_check_runs(host, owner, repo, head_sha))
                .await
            {
                Ok(res) => res?,
                // Expired before observing CI: report a timeout, never NoChecks
                // (callers treat NoChecks as "nothing to wait for").
                Err(_) => {
                    eprintln!("⏱️  CI check fetch did not finish before the CI deadline");
                    return Ok(CiResult::Timeout);
                }
            };

        if checks.is_empty() {
            sleep(poll_interval).await;
            continue;
        }

        if !checks_found {
            checks_found = true;
            eprintln!("🔄 CI checks detected ({}), monitoring...", checks.len());
        }

        // Check if all runs are completed
        let all_completed = all_checks_completed(&checks);

        if all_completed {
            let failed = filter_failed_checks(checks);

            if failed.is_empty() {
                return Ok(CiResult::AllPassed);
            } else {
                return Ok(CiResult::Failed(failed));
            }
        }

        let mut new_failures = completed_failures(checks.clone());
        new_failures.retain(|c| c.id.is_some_and(|id| looked_at.insert(id)));
        let remaining = completion_timeout.saturating_sub(start.elapsed());
        match tokio::time::timeout(remaining, find_refusal(host, owner, repo, &new_failures)).await
        {
            Ok(Ok(Some(refusal))) => return Err(refusal.into()),
            Ok(Ok(None)) | Err(_) => {}
            Ok(Err(e)) => log::debug!("Failed to check why CI failed: {e:#}"),
        }

        // Show progress
        let completed = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Completed)
            .count();
        let total = checks.len();
        eprintln!("  ⏳ {}/{} checks completed...", completed, total);

        sleep(poll_interval).await;
    }
}

/// Gets the HEAD SHA for a PR branch in a worktree
pub(crate) async fn get_head_sha(worktree_path: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(worktree_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("Failed to get HEAD SHA")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to get HEAD SHA: {}", stderr);
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Retrieves the current head SHA of a PR from the GitHub API.
///
/// Returns `None` if the PR cannot be found, the `gh` CLI call fails, or the
/// output is empty. Errors are logged as warnings before returning `None`.
/// Uses the same `GH_TIMEOUT_SECS` timeout / `kill_on_drop` behavior as the
/// rest of the codebase via `github::run_gh`.
pub(crate) async fn get_pr_head_sha_from_github(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Option<String> {
    let repo_full = github::repo_slug(owner, repo);
    let pr_num_str = pr_number.to_string();
    match github::run_gh(
        host,
        &[
            "pr",
            "view",
            &pr_num_str,
            "--repo",
            &repo_full,
            "--json",
            "headRefOid",
            "--jq",
            ".headRefOid",
        ],
    )
    .await
    {
        Ok(stdout) => {
            let sha = stdout.trim().to_string();
            if sha.is_empty() {
                None
            } else {
                Some(sha)
            }
        }
        Err(e) => {
            eprintln!(
                "⚠️  Could not retrieve PR #{} head SHA from GitHub ({}/{}): {}",
                pr_number, owner, repo, e
            );
            None
        }
    }
}

/// Gets the PR number associated with the current branch
/// Looks up a PR number for the given branch.
///
/// When `state` is `None`, only open PRs are returned (gh default).
/// Pass `Some("all")` to include open, closed, and merged PRs.
pub(crate) async fn get_pr_number(
    host: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    state: Option<&str>,
) -> Result<Option<u64>> {
    let repo_full = github::repo_slug(owner, repo);

    let mut args = vec![
        "pr", "list", "--repo", &repo_full, "--head", branch, "--json", "number", "--limit", "1",
    ];

    if let Some(s) = state {
        args.extend(["--state", s]);
    }

    let output = github::gh_cli_command(host)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("Failed to list PRs")?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let prs: Vec<serde_json::Value> = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("Failed to parse gh pr list output: {}", e);
            return Ok(None);
        }
    };

    Ok(prs.first().and_then(|pr| pr["number"].as_u64()))
}

/// What happens to a run's edits if the agent's quota ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnQuota {
    /// Discard them if the checkout was clean before: the fix starts over later.
    DiscardOwnEdits,
    /// Keep them: a follow-up run continues later from what is there.
    Keep,
}

/// Invokes the agent backend with `prompt` to fix CI failures in the given
/// worktree, or to finish an earlier fix. Returns the exit code from the agent
/// process. The run is stopped with a timeout error after `limit`.
///
/// Stream events (tool calls, text output) are captured to `events.jsonl`
/// inside `events_dir` so CI fix attempts are diagnosable after the fact.
/// On failure, the last few significant events are also printed to stderr
/// for immediate context without requiring the file to be opened.
///
/// If the agent may still ask questions and ends its turn with one, the error is
/// a [`CiQuestion`]. If Ctrl-C was pressed before the agent started, it isn't
/// started, and the error is [`CiInterrupted`].
#[allow(clippy::too_many_arguments)]
async fn invoke_ci_fix(
    backend: &dyn AgentBackend,
    worktree_path: &Path,
    events_dir: &Path,
    github_host: &str,
    branch: &str,
    mut prompt: String,
    limit: Duration,
    questions_left: u32,
    on_quota: OnQuota,
    interrupted: &ShutdownSignal,
) -> Result<i32> {
    prompt.push_str(&crate::pr_monitor::format_push_safety_note(branch));
    if questions_left > 0 {
        prompt.push_str(&question::pr_prompt_section(questions_left));
    }
    let events_start = question::events_end(events_dir).await;
    let cmd = backend.build_ci_fix_command(worktree_path, &prompt, github_host);
    let timeout_str = format!("{}s", limit.as_secs());
    // Only clean up after a quota stop if the edits left behind are the run's own.
    // A merge can be in progress without any changes, and a reset would drop it.
    let discard = on_quota == OnQuota::DiscardOwnEdits
        && is_checkout_clean(worktree_path).await
        && matches!(
            crate::git::operation_in_progress(worktree_path).await,
            Ok(None)
        );

    // Collect the last few significant events so we can print them on failure
    // without requiring the caller to open events.jsonl.
    let recent: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(6)));
    let recent_clone = recent.clone();
    let callback = move |event: &AgentEvent| {
        if let Some(summary) = summarize_ci_event(event) {
            let mut buf = recent_clone.lock().unwrap_or_else(|e| e.into_inner());
            if buf.len() >= 5 {
                buf.pop_front();
            }
            buf.push_back(summary);
        }
    };

    if interrupted.is_triggered() {
        return Err(CiInterrupted.into());
    }
    let result = agent_runner::run_agent_with_stream_monitoring(
        cmd,
        backend,
        events_dir,
        Some(&timeout_str),
        Some(callback),
        None,
        None,
    )
    .await;

    // Print recent events on any kind of failure for immediate triage.
    let print_recent = |prefix: &str| {
        let buf = recent.lock().unwrap_or_else(|e| e.into_inner());
        if !buf.is_empty() {
            eprintln!("{}Last events:", prefix);
            for s in buf.iter() {
                eprintln!("{}  {}", prefix, s);
            }
        }
    };

    match result {
        Ok(run_result) if run_result.quota.is_some() => {
            // The fix is retried from scratch after the reset, and that retry
            // syncs the branch first, which refuses a dirty checkout.
            if discard {
                if let Err(e) = discard_uncommitted_changes(worktree_path).await {
                    log::warn!(
                        "⚠️  Could not discard the interrupted CI fix's edits: {:#}",
                        e
                    );
                }
            }
            Err(CiQuotaPaused.into())
        }
        Ok(run_result) => {
            let code = exit_code(&run_result.status);
            if code != 0 {
                eprintln!(
                    "⚠️  CI fix agent exited with code {}. See {} for details.",
                    code,
                    events_dir.join("events.jsonl").display()
                );
                print_recent("    ");
            } else if questions_left > 0 {
                if let Some(text) = question::asked_since(events_dir, events_start).await {
                    return Err(CiQuestion(text).into());
                }
            }
            Ok(code)
        }
        Err(e) => {
            print_recent("    ");
            Err(e)
        }
    }
}

/// The exit code of `status`, or 128 plus the signal that ended the process, as
/// a shell reports it.
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(status) {
        return 128 + signal;
    }
    status
        .code()
        .unwrap_or(agent_runner::EXIT_CODE_SIGNAL_TERMINATED)
}

/// Work in the worktree that isn't on the PR.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct LeftoverWork {
    /// The git operation in progress ("merge", "rebase", ...).
    operation: Option<String>,
    /// Uncommitted changes to tracked files, as `git status --porcelain` lines.
    changes: Vec<String>,
    /// The state of each file with uncommitted changes, by path.
    files: BTreeMap<String, FileState>,
    /// Whether HEAD moved, i.e. there are new commits.
    commits: bool,
}

/// The staged and the working copy of a file, independent of HEAD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileState {
    /// Its index entries (mode, blob and stage; several if it has conflicts).
    staged: Vec<String>,
    /// Hash of the working copy; `None` if there is none.
    working: Option<u64>,
}

impl FileState {
    fn hash_working_copy(path: &Path) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let meta = std::fs::symlink_metadata(path).ok()?;
        let mut hasher = DefaultHasher::new();
        if meta.is_symlink() {
            std::fs::read_link(path).ok()?.hash(&mut hasher);
        } else if meta.is_file() {
            std::fs::read(path).ok()?.hash(&mut hasher);
            #[cfg(unix)]
            (std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0)
                .hash(&mut hasher);
        }
        Some(hasher.finish())
    }
}

impl LeftoverWork {
    /// Reads the state of `worktree`. Commits count if HEAD isn't `since`.
    async fn find(worktree: &Path, since: &str) -> Result<Self> {
        let mut files = BTreeMap::new();
        // Both, since a staged change can be undone in the working copy.
        for staged in [true, false] {
            let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
            args.extend(staged.then_some("--cached"));
            for path in split_nul(git_in(worktree, &args).await?) {
                let working = FileState::hash_working_copy(&worktree.join(&path));
                files.entry(path).or_insert(FileState {
                    staged: Vec::new(),
                    working,
                });
            }
        }
        if !files.is_empty() {
            for line in split_nul(git_in(worktree, &["ls-files", "--stage", "-z"]).await?) {
                if let Some((entry, path)) = line.split_once('\t') {
                    if let Some(file) = files.get_mut(path) {
                        file.staged.push(entry.to_string());
                    }
                }
            }
        }
        Ok(Self {
            operation: crate::git::operation_in_progress(worktree)
                .await?
                .map(str::to_string),
            changes: crate::git::uncommitted_tracked_changes(worktree).await?,
            files,
            commits: get_head_sha(worktree).await? != since,
        })
    }

    /// Whether something is half done: an operation in progress, or a file with
    /// uncommitted changes that aren't exactly those in `baseline`.
    fn is_unfinished(&self, baseline: &Self) -> bool {
        self.operation.is_some()
            || self
                .files
                .iter()
                .any(|(path, state)| baseline.files.get(path) != Some(state))
    }

    /// Whether there is any work that wasn't there at `baseline`.
    fn is_new(&self, baseline: &Self) -> bool {
        self.commits || self.is_unfinished(baseline)
    }

    /// The changes as a Markdown code block.
    fn changes_block(&self) -> String {
        format!(
            "```\n{}\n```",
            format_changes(&self.changes).replace("```", "'''")
        )
    }
}

/// Added to the prompt of a fix run that starts with uncommitted changes in the
/// worktree, such as those of an earlier fix run. Empty if there are none.
fn earlier_changes_note(before: &LeftoverWork) -> String {
    if before.changes.is_empty() {
        return String::new();
    }
    format!(
        "\n## Uncommitted changes\n\
         These changes to tracked files are already in the worktree, maybe from an earlier \
         attempt to fix CI:\n\n{}\n\n\
         Look at them first. Build on them if they belong to the fix, and leave them alone if \
         they don't.\n",
        before.changes_block()
    )
}

/// Prompt for the follow-up run after a CI fix timed out and left `left`
/// behind. `before` is what was in the worktree before the first fix run, and
/// `head_sha` the commit whose CI failed.
fn follow_up_prompt(
    left: &LeftoverWork,
    before: &LeftoverWork,
    failed_checks: &[CheckRun],
    head_sha: &str,
    worktree_path: &Path,
) -> String {
    let mut prompt = String::from(
        "An agent was fixing the failed CI checks of your PR and ran out of time before it was \
         done. These checks had failed:\n\n",
    );
    prompt.push_str(&failed_checks_sections(failed_checks));
    prompt.push_str("## Unfinished work\nThis is what that agent left in the worktree:\n\n");
    if let Some(op) = &left.operation {
        let hint = crate::git::abandoned_operation_hint(op);
        prompt.push_str(&format!("- A {op} is in progress{hint}.\n"));
    }
    if left.commits {
        prompt.push_str(&format!(
            "- There are new commits that haven't been pushed (`git log {head_sha}..HEAD`).\n"
        ));
    }
    if !left.changes.is_empty() {
        prompt.push_str(&format!(
            "- There are uncommitted changes to tracked files:\n\n{}\n",
            left.changes_block()
        ));
    }
    if !before.changes.is_empty() {
        prompt.push_str(&format!(
            "\nThese files already had uncommitted changes before any fix of these checks started. Don't \
             revert those changes, and commit them only if they belong to the fix:\n\n{}\n",
            before.changes_block()
        ));
    }
    prompt.push_str(
        "\nReview this work, including new untracked files. If it is right, finish it, check it, \
         and commit it. Finish a merge that is in progress, but abort a rebase: Gru can't push \
         rewritten commits. If you need changes from the base branch, merge it. If the work is wrong or \
         can't be finished soon, undo it: abort the operation in progress and revert that \
         agent's changes. You have less time than that agent had, so don't start anything new. \
         Don't end your turn with a merge or rebase in progress or with changes of the fix \
         uncommitted.",
    );
    if let Some(hints) = detect_repo_build_hints(worktree_path) {
        prompt.push(' ');
        prompt.push_str(&hints);
    }
    prompt.push('\n');
    prompt
}

/// Name of the file in the Minion directory that records a [`PendingFollowUp`].
pub(crate) const FOLLOW_UP_MARKER: &str = ".gru_ci_follow_up.json";

/// A follow-up run that hasn't ended yet. It is on disk while the run is going on
/// and stays there if the agent's quota or a restart ends it. Until the follow-up
/// has been run again, nothing is pushed or merged. Deleting the file dismisses it.
#[derive(Debug, Serialize, Deserialize)]
struct PendingFollowUp {
    /// The commit whose CI failed.
    head_sha: String,
    /// The worktree before the first fix run.
    baseline: LeftoverWork,
    failed_checks: Vec<CheckRun>,
    /// How many fix runs there were.
    fix_runs: u32,
    /// Why the last one stopped.
    timeout: String,
}

impl PendingFollowUp {
    fn save(&self, minion_dir: &Path) -> Result<()> {
        let path = minion_dir.join(FOLLOW_UP_MARKER);
        std::fs::write(&path, serde_json::to_vec(self)?)
            .with_context(|| format!("Failed to write {}", path.display()))
    }

    fn load(minion_dir: &Path) -> Result<Self> {
        let path = minion_dir.join(FOLLOW_UP_MARKER);
        let json =
            std::fs::read(&path).with_context(|| format!("Failed to read {}", path.display()))?;
        serde_json::from_slice(&json).with_context(|| format!("Failed to parse {}", path.display()))
    }

    fn clear(minion_dir: &Path) {
        let path = minion_dir.join(FOLLOW_UP_MARKER);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("⚠️  Could not remove {}: {e}", path.display());
            }
        }
    }
}

/// Whether a CI fix's follow-up run still has to be finished (see
/// [`PendingFollowUp`]). Counts as pending if that can't be checked.
pub(crate) fn is_follow_up_pending(minion_dir: &Path) -> bool {
    minion_dir
        .join(FOLLOW_UP_MARKER)
        .try_exists()
        .unwrap_or(true)
}

/// Commits in `worktree` that aren't on the PR branch, in words. `None` if there
/// are none. Off the branch, as during a rebase, HEAD says nothing about the
/// branch's commits, so there may be some.
async fn unpushed_commits(worktree: &Path, branch: &str) -> Option<&'static str> {
    let on_branch = git_in(worktree, &["symbolic-ref", "-q", "HEAD"])
        .await
        .is_ok_and(|head| head.trim() == format!("refs/heads/{branch}"));
    if !on_branch {
        return Some("possibly commits");
    }
    match crate::git::has_unpushed_commits(worktree, branch).await {
        Ok(false) => None,
        Ok(true) => Some("commits"),
        Err(e) => {
            log::warn!("⚠️  Could not check for unpushed commits: {e:#}");
            Some("possibly commits")
        }
    }
}

/// Section of an escalation comment about work left in `worktree`. Empty if
/// there is none.
async fn leftover_section(worktree: &Path, branch: &str) -> String {
    // The comment may be public, so leave out the user name in the home directory.
    let path = crate::display_utils::shorten_path_home(worktree);
    let mut work = Vec::new();
    let mut unchecked = "";
    let mut changes = String::new();
    match LeftoverWork::find(worktree, "").await {
        Ok(left) => {
            work.extend(
                left.operation
                    .as_ref()
                    .map(|op| format!("an unfinished {op}")),
            );
            if !left.files.is_empty() {
                work.push("uncommitted work".to_string());
                changes = format!("\n\n{}", left.changes_block());
            }
        }
        Err(e) => {
            log::warn!("⚠️  Could not check the worktree for unfinished work: {e:#}");
            unchecked = " Gru couldn't check it for uncommitted work.";
        }
    }
    if let Some(commits) = unpushed_commits(worktree, branch).await {
        work.push(format!("{commits} that haven't been pushed to `{branch}`"));
    }
    if work.is_empty() && unchecked.is_empty() {
        return String::new();
    }
    let has = if work.is_empty() {
        String::new()
    } else {
        format!(
            " It has {}, which Gru left as it is. Finish or discard that there.",
            work.join(" and ")
        )
    };
    format!(
        "\n### Work left in the worktree\n\n\
         The Minion's worktree is `{path}`.{has}{unchecked}{changes}\n"
    )
}

/// First line of an escalation comment. `fix_runs` is how many fix runs the
/// agent had.
fn escalation_intro(fix_runs: u32) -> String {
    if fix_runs == 0 {
        return "Gru couldn't get CI to pass. Human intervention required.".to_string();
    }
    format!(
        "Automated CI fix failed after **{fix_runs}/{MAX_CI_FIX_ATTEMPTS}** attempts. \
         Human intervention required."
    )
}

/// Whether `worktree` is a git checkout with nothing uncommitted (tracked
/// changes or untracked files, ignored files aside) and no rebase in
/// progress. `false` if git can't tell. Only then is everything
/// [`discard_uncommitted_changes`] would drop the work of the run that
/// followed: an untracked file that run staged would otherwise be deleted.
pub(crate) async fn is_checkout_clean(worktree: &Path) -> bool {
    if crate::commands::rebase::is_rebase_in_progress(worktree) {
        return false;
    }
    // `--untracked-files=all` overrides `status.showUntrackedFiles=no`: a
    // clean result here authorizes `git clean`, so untracked files must
    // always be listed.
    match git_in(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .await
    {
        Ok(out) => out.trim().is_empty(),
        Err(_) => false,
    }
}

/// Drops edits a run left uncommitted when its quota ran out: aborts any
/// rebase it started, resets tracked files to HEAD and removes untracked
/// files (ignored ones are kept). Commits it made are kept.
///
/// Only call this when [`is_checkout_clean`] held before the run, so every
/// untracked file is the run's own. Leaving them would make the retry's
/// clean-checkout check (branch sync, auto-rebase) refuse.
pub(crate) async fn discard_uncommitted_changes(worktree: &Path) -> Result<()> {
    if crate::commands::rebase::is_rebase_in_progress(worktree) {
        crate::commands::rebase::abort_rebase(worktree).await?;
    }
    git_in(worktree, &["reset", "--hard", "HEAD"]).await?;
    git_in(worktree, &["clean", "-fd"]).await?;
    Ok(())
}

/// What a [`checkpoint_tracked_changes`] call did: the paths it committed,
/// and the untracked files the run created that it left alone. A commit is
/// made only when there are tracked edits to keep; the caller records that
/// the response is unfinished separately.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub committed: Vec<String>,
    pub untracked: Vec<String>,
}

impl Checkpoint {
    /// Whether there was nothing to checkpoint or report.
    pub(crate) fn is_empty(&self) -> bool {
        self.committed.is_empty() && self.untracked.is_empty()
    }
}

/// The worktree before a run: tracked files clean, plus the untracked files
/// that already existed. Taken by [`pre_run_state`], so a checkpoint after a
/// quota interruption can tell the run's own changes from earlier ones.
#[derive(Debug, Default, Clone)]
pub(crate) struct PreRunState {
    untracked: std::collections::HashSet<String>,
}

/// Snapshot for [`checkpoint_tracked_changes`]. `None` if there's a rebase in
/// progress, uncommitted changes to tracked files, or git can't tell; a
/// checkpoint then isn't safe, since it would mix in earlier work.
pub(crate) async fn pre_run_state(worktree: &Path) -> Option<PreRunState> {
    if crate::commands::rebase::is_rebase_in_progress(worktree) {
        return None;
    }
    let tracked = git_in(worktree, &["status", "--porcelain", "--untracked-files=no"])
        .await
        .ok()?;
    if !tracked.trim().is_empty() {
        return None;
    }
    let untracked = untracked_files(worktree).await.ok()?;
    Some(PreRunState {
        untracked: untracked.into_iter().collect(),
    })
}

/// Untracked, non-ignored files in `worktree`.
async fn untracked_files(worktree: &Path) -> Result<Vec<String>> {
    Ok(split_nul(
        git_in(
            worktree,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )
        .await?,
    ))
}

fn split_nul(out: String) -> Vec<String> {
    out.split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// Commits the uncommitted changes to tracked files in `worktree` with
/// `message`, after aborting any rebase in progress. Untracked files are
/// neither staged nor removed: there's no telling a new source file from a
/// scratch file, so they stay in the worktree for the agent (or a human) to
/// commit or delete. The ones the run created (not in `before`) are
/// returned so they can be reported; with no tracked edits, nothing is
/// committed.
///
/// For a quota-interrupted run, with `before` taken by [`pre_run_state`]
/// just before it, so every tracked change is the run's own. Skips commit
/// hooks: this checkpoints partial work so it isn't lost, and the repo's
/// hooks may well reject it; CI still checks the pushed commit.
pub(crate) async fn checkpoint_tracked_changes(
    worktree: &Path,
    message: &str,
    before: &PreRunState,
) -> Result<Checkpoint> {
    if crate::commands::rebase::is_rebase_in_progress(worktree) {
        crate::commands::rebase::abort_rebase(worktree).await?;
    }
    let untracked: Vec<String> = untracked_files(worktree)
        .await?
        .into_iter()
        .filter(|path| !before.untracked.contains(path))
        .collect();
    // Start from an empty index: a file that was untracked before the run
    // may have been staged by it, and must not ride along in the commit.
    // `add --update` then stages only changes to tracked files.
    git_in(worktree, &["reset", "-q"]).await?;
    git_in(worktree, &["add", "--update"]).await?;
    let committed = split_nul(git_in(worktree, &["diff", "--cached", "--name-only", "-z"]).await?);
    let checkpoint = Checkpoint {
        committed,
        untracked,
    };
    if !checkpoint.committed.is_empty() {
        git_in(worktree, &["commit", "--no-verify", "-q", "-m", message]).await?;
    }
    Ok(checkpoint)
}

/// Resets `worktree` to `rev` and removes untracked files (ignored ones are
/// kept). For cleanup after a quota-interrupted run that started from a
/// clean checkout.
pub(crate) async fn reset_hard_and_clean(worktree: &Path, rev: &str) -> Result<()> {
    git_in(worktree, &["reset", "--hard", rev]).await?;
    git_in(worktree, &["clean", "-fd"]).await?;
    Ok(())
}

/// Runs `git -C <worktree> <args>` and returns its stdout.
async fn git_in(worktree: &Path, args: &[&str]) -> Result<String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .with_context(|| format!("Failed to run git {}", args.join(" ")))?;
    anyhow::ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns a one-line summary of diagnostically useful CI fix events,
/// or `None` for events that don't add triage value (pings, text deltas, etc.).
fn summarize_ci_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::ToolUse {
            tool_name,
            input_summary,
            ..
        } => {
            let summary = input_summary.as_deref().unwrap_or(tool_name.as_str());
            Some(format!("tool: {}", summary))
        }
        AgentEvent::Error { message } => Some(format!("error: {}", message)),
        AgentEvent::MessageComplete {
            stop_reason: Some(reason),
            ..
        } => Some(format!("stop: {}", reason)),
        _ => None,
    }
}

/// Posts an escalation comment on the PR when CI fixes are exhausted
#[allow(clippy::too_many_arguments)]
async fn post_escalation_comment(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    failed_checks: &[CheckRun],
    fix_runs: u32,
    worktree: &Path,
    branch: &str,
    minion_id: &str,
) -> Result<()> {
    let mut detail = format!("{}\n\n### Failed Checks\n\n", escalation_intro(fix_runs));

    for check in failed_checks {
        let failure_type = classify_failure(check);
        let conclusion = check
            .conclusion
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        detail.push_str(&format!(
            "- **{}** — {} ({})\n",
            check.name, failure_type, conclusion
        ));

        if let Some(output) = &check.output {
            let truncated = smart_truncate(output, 2000);
            detail.push_str(&format!("```\n{}\n```\n", truncated));
        }
    }

    detail.push_str(&leftover_section(worktree, branch).await);
    detail.push_str(&format!("\n**Labels:** `{}`\n", labels::BLOCKED));

    let body = crate::progress_comments::format_escalation_comment(
        "CI Fix Escalation",
        &detail,
        minion_id,
    );
    post_escalation_comment_body(host, owner, repo, pr_number, &body).await
}

/// Post an escalation comment when CI exhaustion occurs due to timeout or no-commits.
#[allow(clippy::too_many_arguments)]
async fn post_exhaustion_escalation_comment(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    reason: &str,
    fix_runs: u32,
    worktree: &Path,
    branch: &str,
    minion_id: &str,
) -> Result<()> {
    let detail = format!(
        "{}\n\n\
         ### Reason\n\n\
         {}\n{}\n\
         **Labels:** `{}`\n",
        escalation_intro(fix_runs),
        reason,
        leftover_section(worktree, branch).await,
        labels::BLOCKED
    );

    let body = crate::progress_comments::format_escalation_comment(
        "CI Fix Escalation",
        &detail,
        minion_id,
    );
    post_escalation_comment_body(host, owner, repo, pr_number, &body).await
}

/// Posts an escalation comment body to a PR and adds the blocked label.
async fn post_escalation_comment_body(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
) -> Result<()> {
    post_pr_comment(host, owner, repo, pr_number, body).await?;
    // Best-effort
    if let Err(e) = add_blocked_label(host, owner, repo, pr_number).await {
        log::warn!("⚠️  Failed to label PR #{pr_number}: {e:#}");
    }
    Ok(())
}

pub(crate) async fn post_pr_comment(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
) -> Result<()> {
    let repo = github::repo_slug(owner, repo);
    let pr = pr_number.to_string();
    let args = ["pr", "comment", &pr, "--repo", &repo, "--body", body];
    github::run_gh(host, &args).await?;
    Ok(())
}

/// Adds `gru:blocked` to a PR. Does nothing if it has the label.
pub(crate) async fn add_blocked_label(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<()> {
    let repo = github::repo_slug(owner, repo);
    let pr = pr_number.to_string();
    let label = labels::BLOCKED;
    let args = ["pr", "edit", &pr, "--repo", &repo, "--add-label", label];
    github::run_gh(host, &args).await?;
    Ok(())
}

/// Main CI monitoring and fix loop.
///
/// After a PR is created/updated:
/// 1. Wait for CI checks to complete
/// 2. If checks fail, invoke the agent backend to fix
/// 3. Retry until the agent had MAX_CI_FIX_ATTEMPTS fix runs, checking CI after each
/// 4. Escalate if all attempts fail
///
/// Returns Ok(true) if CI passed (possibly after fixes), Ok(false) if escalated.
///
/// `events_dir` is the minion metadata directory where `events.jsonl` lives.
/// Stream events from CI fix attempts are appended there alongside the main session events.
///
/// `questions_left` is how many questions the agent may ask; if it asks one, the error is a
/// [`CiQuestion`] and its commits aren't pushed yet.
///
/// If GitHub refused to start jobs over billing, no agent is started for them and the
/// error is [`CiRefused`], even if other checks failed: a fix couldn't be checked.
///
/// `fix_runs` is how many fix runs the agent had before such a refusal; they count
/// toward the limit. It is updated as this goes on.
///
/// The caller triggers `interrupted` when Ctrl-C is pressed. From then on, no agent
/// is started. A run that is going on ends too: its finished work is pushed, and
/// unfinished work is escalated. Otherwise the error is [`CiInterrupted`].
///
/// A follow-up run that was cut off earlier ([`PendingFollowUp`]) comes first.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn monitor_and_fix_ci(
    backend: &dyn AgentBackend,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    branch: &str,
    worktree_path: &Path,
    events_dir: &Path,
    minion_id: &str,
    questions_left: u32,
    fix_runs: &mut u32,
    interrupted: &ShutdownSignal,
) -> Result<bool> {
    monitor_and_fix_ci_within(
        CI_FIX_LIMITS,
        backend,
        host,
        owner,
        repo,
        pr_number,
        branch,
        worktree_path,
        events_dir,
        minion_id,
        questions_left,
        fix_runs,
        interrupted,
    )
    .await
}

/// [`monitor_and_fix_ci`] with the given time limits.
#[allow(clippy::too_many_arguments)]
async fn monitor_and_fix_ci_within(
    limits: CiFixLimits,
    backend: &dyn AgentBackend,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    branch: &str,
    worktree_path: &Path,
    events_dir: &Path,
    minion_id: &str,
    questions_left: u32,
    fix_runs: &mut u32,
    interrupted: &ShutdownSignal,
) -> Result<bool> {
    // Tracks whether a fix commit has already been pushed. When true, a
    // subsequent NoChecks result means CI did not trigger after the push
    // (path filters, draft PR, skip-ci, etc.) rather than "no CI configured".
    let mut post_push = false;

    // Every pass checks CI. It then returns, starts a fix run, or counts a CI
    // timeout. Only a fix run resets that count, so the loop ends.
    let mut max_fix_runs = MAX_CI_FIX_ATTEMPTS;
    let mut ci_timeouts = 0;
    // Whether a signal ended the agent. It isn't started again then.
    let mut agent_stopped = false;
    // The worktree before the first fix run.
    let mut baseline = None;

    if is_follow_up_pending(events_dir) {
        let pending = match PendingFollowUp::load(events_dir) {
            Ok(pending) => pending,
            Err(e) => {
                log::warn!("⚠️  {e:#}");
                PendingFollowUp::clear(events_dir);
                return escalate_failed_run(
                    host,
                    owner,
                    repo,
                    pr_number,
                    branch,
                    "A CI fix was cut off before it was done, and Gru couldn't read its record \
                     of it."
                        .to_string(),
                    0,
                    worktree_path,
                    minion_id,
                )
                .await
                .into_result();
            }
        };
        let left = LeftoverWork::find(worktree_path, &pending.head_sha).await?;
        if left.is_unfinished(&pending.baseline) {
            eprintln!("🔄 Continuing the CI fix that was cut off");
            *fix_runs = pending.fix_runs.max(*fix_runs);
            if let Some(action) = run_follow_up(
                limits,
                backend,
                host,
                owner,
                repo,
                pr_number,
                branch,
                worktree_path,
                events_dir,
                minion_id,
                &left,
                &pending,
                interrupted,
                &mut agent_stopped,
            )
            .await?
            {
                return action.into_result();
            }
            baseline = Some(pending.baseline);
            if agent_stopped {
                max_fix_runs = *fix_runs;
            }
        } else {
            PendingFollowUp::clear(events_dir);
        }
    }

    loop {
        // Pick up commits others pushed to the PR branch (e.g. the author of
        // an adopted PR) before choosing which commit's CI to check. Without
        // this, a failing commit on the remote is missed while the local
        // checkout still sits on an older, passing one. If the sync fails,
        // stop here: fixing a stale checkout would be wasted work and its
        // push would be rejected anyway.
        //
        // A sync that fails now (dirty worktree, or the author's commits
        // conflict with an earlier unpushed fix) would fail again on every
        // poll, so escalate once instead of retrying silently.
        //
        // A fetch that keeps failing (network, GitHub outage) says nothing
        // about the branch: return the error so the monitor retries on a
        // later poll instead of escalating.
        //
        // `sync_and_push` also publishes commits left unpushed by an earlier
        // refused push. Otherwise CI would be awaited on a SHA GitHub has
        // never seen, find no checks, and report success while the fix
        // isn't on the PR.
        // Leftover commits that add a policy file mustn't reach a PR GitHub
        // would auto-merge. If that can't be ruled out, retry on a later poll.
        if !crate::merge_judge::guard_policy_push(
            host,
            owner,
            repo,
            &pr_number.to_string(),
            worktree_path,
            branch,
        )
        .await
        {
            // Stop like a refused push: monitoring on could let the judge
            // merge the remote PR while these commits stay local.
            let reason = format!(
                "Local commits on `{}` change a merge policy file, and GitHub's auto-merge \
                 or merge-queue entry for this PR couldn't be cancelled, so they weren't \
                 pushed (after {}/{} CI fix attempts). Check that GitHub is \
                 reachable (or disable auto-merge yourself), then run `gru resume {}`.",
                branch, *fix_runs, MAX_CI_FIX_ATTEMPTS, minion_id
            );
            post_exhaustion_escalation_comment(
                host,
                owner,
                repo,
                pr_number,
                &reason,
                *fix_runs,
                worktree_path,
                branch,
                minion_id,
            )
            .await
            .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
            return Err(CiPushRefused.into());
        }
        let synced = crate::git::sync_and_push(worktree_path, branch).await;
        if let Ok(crate::git::SyncedPush::Pushed) = synced {
            eprintln!("📤 Pushed local commits that weren't on the PR yet");
            post_push = true;
            let _ = interrupted.sleep(limits.post_push_delay).await;
        }
        if let Err(e) = synced {
            if crate::git::is_remote_fetch_error(&e) {
                return Err(e.context("Could not reach origin before CI check"));
            }
            let msg = format!("{:#}", e);
            eprintln!(
                "🚨 Could not sync with origin/{} before CI check: {}",
                branch, msg
            );
            let reason = format!(
                "Could not integrate the latest commits on `{}` (or push local ones) before \
                 checking CI (after {}/{} CI fix attempts).\n\n```\n{}\n```",
                branch,
                *fix_runs,
                MAX_CI_FIX_ATTEMPTS,
                sanitize_push_failure_stderr(&msg)
            );
            post_exhaustion_escalation_comment(
                host,
                owner,
                repo,
                pr_number,
                &reason,
                *fix_runs,
                worktree_path,
                branch,
                minion_id,
            )
            .await
            .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
            return Err(CiPushRefused.into());
        }

        // Get the current HEAD SHA
        let head_sha = get_head_sha(worktree_path).await?;

        eprintln!(
            "\n🔍 CI monitoring (after {}/{} fix attempts) for commit {}...",
            *fix_runs,
            MAX_CI_FIX_ATTEMPTS,
            short_sha(&head_sha)
        );

        // Wait for CI to complete
        let ci_result = tokio::select! {
            biased;
            () = interrupted.wait() => return Err(CiInterrupted.into()),
            result = wait_for_ci(host, owner, repo, &head_sha) => result?,
        };

        if matches!(ci_result, CiResult::Timeout) {
            ci_timeouts += 1;
        }
        if let CiResult::Failed(checks) = &ci_result {
            let refusal = tokio::select! {
                biased;
                () = interrupted.wait() => return Err(CiInterrupted.into()),
                refusal = find_refusal(host, owner, repo, checks) => refusal,
            };
            match refusal {
                Ok(Some(refusal)) => return Err(refusal.into()),
                Ok(None) => {}
                Err(e) => log::warn!("⚠️  Failed to check why CI failed: {e:#}"),
            }
        }

        match decide_ci_action(&ci_result, *fix_runs, max_fix_runs, ci_timeouts, post_push) {
            CiFixAction::Done => {
                match ci_result {
                    CiResult::AllPassed => eprintln!("✅ All CI checks passed!"),
                    CiResult::NoChecks => {
                        eprintln!("ℹ️  No CI checks configured, skipping CI monitoring")
                    }
                    _ => {}
                }
                return Ok(true);
            }
            CiFixAction::CheckAgain => {
                // Only reachable via CiResult::Timeout
                eprintln!("⏱️  CI checks timed out");
                continue;
            }
            CiFixAction::Escalate(EscalationReason::Timeout) => {
                return escalate_timeout(
                    host,
                    owner,
                    repo,
                    pr_number,
                    ci_timeouts,
                    *fix_runs,
                    worktree_path,
                    branch,
                    minion_id,
                )
                .await;
            }
            CiFixAction::Escalate(EscalationReason::ChecksFailed) => {
                let mut failed_checks = match ci_result {
                    CiResult::Failed(checks) => checks,
                    _ => unreachable!(),
                };
                enrich_check_logs(host, owner, repo, branch, &mut failed_checks).await;
                return escalate_checks_failed(
                    host,
                    owner,
                    repo,
                    pr_number,
                    &failed_checks,
                    *fix_runs,
                    worktree_path,
                    branch,
                    minion_id,
                )
                .await;
            }
            CiFixAction::Escalate(EscalationReason::NoChecksAfterPush) => {
                return escalate_no_checks_after_push(
                    host,
                    owner,
                    repo,
                    pr_number,
                    &head_sha,
                    *fix_runs,
                    worktree_path,
                    branch,
                    minion_id,
                )
                .await;
            }
            CiFixAction::AttemptFix => {
                let failed_checks = match ci_result {
                    CiResult::Failed(checks) => checks,
                    _ => unreachable!(),
                };
                // Without it, edits of someone else could pass for the agent's.
                let baseline = match &mut baseline {
                    Some(baseline) => baseline,
                    none => none.insert(
                        LeftoverWork::find(worktree_path, &head_sha)
                            .await
                            .context("Could not check the worktree before the CI fix")?,
                    ),
                };
                *fix_runs += 1;
                let fix_result = run_ci_fix_attempt(
                    limits,
                    backend,
                    host,
                    owner,
                    repo,
                    pr_number,
                    branch,
                    worktree_path,
                    events_dir,
                    minion_id,
                    &head_sha,
                    failed_checks,
                    *fix_runs,
                    questions_left,
                    baseline,
                    interrupted,
                    &mut agent_stopped,
                )
                .await?;
                if agent_stopped {
                    // Check CI once more, but don't start the agent again.
                    max_fix_runs = *fix_runs;
                }
                match fix_result {
                    // Push succeeded — next CI wait is post-push.
                    CiFixLoopAction::Continue => {
                        post_push = true;
                        ci_timeouts = 0;
                        continue;
                    }
                    // Retrying after an agent error or no-commits: nothing was
                    // pushed, so post_push stays unchanged.
                    CiFixLoopAction::ContinueNoPush => continue,
                    CiFixLoopAction::Return(val) => return Ok(val),
                    CiFixLoopAction::PushRefused => return Err(CiPushRefused.into()),
                }
            }
            // NoCommits escalation is only returned by decide_after_no_commits
            CiFixAction::Escalate(EscalationReason::NoCommits) => unreachable!(),
        }
    }
}

/// Internal signal from `run_ci_fix_attempt` back to the main loop.
enum CiFixLoopAction {
    /// Push succeeded: `continue` and set `post_push = true`.
    Continue,
    /// Retrying but nothing was pushed (agent error or no new commits).
    /// `continue` without setting `post_push`.
    ContinueNoPush,
    /// Escalated to human: return this value immediately.
    Return(bool),
    /// The fix couldn't be pushed (already escalated on the PR): stop with
    /// [`CiPushRefused`] so the monitor stops instead of carrying on.
    PushRefused,
}

impl CiFixLoopAction {
    /// The result of the loop for an action that ends it.
    fn into_result(self) -> Result<bool> {
        match self {
            Self::Return(passed) => Ok(passed),
            _ => Err(CiPushRefused.into()),
        }
    }
}

/// Ctrl-C was pressed, so CI isn't awaited or fixed any more.
#[derive(Debug)]
pub(crate) struct CiInterrupted;

impl fmt::Display for CiInterrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "interrupted while waiting for or fixing CI")
    }
}

impl std::error::Error for CiInterrupted {}

/// Whether `err` (anywhere in its chain) is a [`CiInterrupted`].
pub(crate) fn is_ci_interrupted(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<CiInterrupted>().is_some())
}

/// Returned (as an error) by [`monitor_and_fix_ci`] when local commits
/// couldn't be put on the PR: a refused CI-fix push, or a refused sync or
/// push of earlier commits before checking CI. The PR has an escalation
/// comment. Unlike CI exhaustion, monitoring must stop: remote checks may
/// later pass and merge readiness would then judge a PR missing the fix.
/// Detect with [`is_ci_push_refused`].
#[derive(Debug)]
pub(crate) struct CiPushRefused;

impl fmt::Display for CiPushRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "local commits could not be pushed to the PR")
    }
}

impl std::error::Error for CiPushRefused {}

/// The CI fix agent stopped because its usage quota is exhausted. Not a
/// failed fix attempt: the monitor retries on a later cycle instead of
/// escalating.
#[derive(Debug)]
pub(crate) struct CiQuotaPaused;

impl fmt::Display for CiQuotaPaused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CI fix agent's usage quota is exhausted")
    }
}

impl std::error::Error for CiQuotaPaused {}

/// Whether `err` (anywhere in its chain) is a [`CiQuotaPaused`].
pub(crate) fn is_ci_quota_paused(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<CiQuotaPaused>().is_some())
}

/// The CI fix agent ended its turn with this question instead of a fix.
#[derive(Debug)]
pub(crate) struct CiQuestion(String);

impl fmt::Display for CiQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CI fix agent asked a question")
    }
}

impl std::error::Error for CiQuestion {}

/// The question, if `err` (anywhere in its chain) is a [`CiQuestion`].
pub(crate) fn ci_question(err: &anyhow::Error) -> Option<&str> {
    err.chain()
        .find_map(|e| e.downcast_ref::<CiQuestion>())
        .map(|q| q.0.as_str())
}

/// Whether `err` (anywhere in its chain) is a [`CiPushRefused`].
pub(crate) fn is_ci_push_refused(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<CiPushRefused>().is_some())
}

/// Enrich failed checks with detailed logs when output is missing.
///
/// Fetches `--log-failed` output once and applies it to all checks that have
/// no output. A single fetch is sufficient because all failing jobs in a given
/// workflow run appear in the same `gh run view --log-failed` output.
async fn enrich_check_logs(
    host: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    failed_checks: &mut [CheckRun],
) {
    let needs_enrichment = failed_checks.iter().any(|c| {
        c.output
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    });
    if !needs_enrichment {
        return;
    }

    // TODO: checks from different workflow runs (e.g., "CI / test" and "Deploy / lint")
    // will each receive the same log blob from the first failed run. This can produce
    // misleading output when failures span multiple workflows. A proper fix would map
    // each check to its originating workflow run ID, but that requires restoring some
    // form of check-to-run mapping — the exact problem this approach was designed to avoid.
    if let Ok(Some(logs)) = fetch_check_logs(host, owner, repo, branch).await {
        for check in failed_checks.iter_mut() {
            if check
                .output
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
            {
                check.output = Some(logs.clone());
            }
        }
    }
}

/// Escalate when CI checks timed out too often.
#[allow(clippy::too_many_arguments)]
async fn escalate_timeout(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    ci_timeouts: u32,
    fix_runs: u32,
    worktree_path: &Path,
    branch: &str,
    minion_id: &str,
) -> Result<bool> {
    eprintln!("🚨 CI timed out {ci_timeouts} times, escalating to human");
    post_exhaustion_escalation_comment(
        host,
        owner,
        repo,
        pr_number,
        &format!("CI checks timed out {ci_timeouts} times."),
        fix_runs,
        worktree_path,
        branch,
        minion_id,
    )
    .await
    .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
    Ok(false)
}

/// Escalate when CI checks failed and the agent may not try again.
#[allow(clippy::too_many_arguments)]
async fn escalate_checks_failed(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    failed_checks: &[CheckRun],
    fix_runs: u32,
    worktree_path: &Path,
    branch: &str,
    minion_id: &str,
) -> Result<bool> {
    eprintln!(
        "🚨 CI still fails after {}/{} fix attempts, escalating to human",
        fix_runs, MAX_CI_FIX_ATTEMPTS
    );
    post_escalation_comment(
        host,
        owner,
        repo,
        pr_number,
        failed_checks,
        fix_runs,
        worktree_path,
        branch,
        minion_id,
    )
    .await
    .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
    Ok(false)
}

/// Escalate when a fix was pushed but no CI checks appeared afterward.
///
/// Queries the PR's current head SHA from GitHub to provide diagnostic
/// information: if it differs from the local SHA the push may not have
/// registered, which is a separate bug to investigate.
#[allow(clippy::too_many_arguments)]
async fn escalate_no_checks_after_push(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    local_sha: &str,
    fix_runs: u32,
    worktree_path: &Path,
    branch: &str,
    minion_id: &str,
) -> Result<bool> {
    eprintln!(
        "🚨 CI did not trigger after fix push (attempt {}/{}), escalating to human",
        fix_runs, MAX_CI_FIX_ATTEMPTS
    );

    let pr_sha = get_pr_head_sha_from_github(host, owner, repo, pr_number).await;

    let sha_note = match pr_sha.as_deref() {
        Some(s) if s == local_sha => format!(
            "GitHub PR head SHA matches the local commit (`{}`), so the push registered — \
             but no CI checks appeared. Possible causes: workflow path filters excluded the \
             touched files, the PR is in draft state, the commit message contains `[skip ci]`, \
             or the required workflow was disabled.",
            short_sha(local_sha)
        ),
        Some(s) => format!(
            "GitHub PR head SHA (`{}`) does not match the local commit (`{}`). \
             The push may not have registered on GitHub.",
            short_sha(s),
            short_sha(local_sha)
        ),
        None => format!(
            "Could not retrieve the PR head SHA from GitHub to compare with the \
             local commit (`{}`).",
            short_sha(local_sha)
        ),
    };

    let reason = format!(
        "A fix commit was pushed but no CI checks appeared within the \
         {CI_WAIT_TIMEOUT_SECS}-second window.\n\n{sha_note}"
    );

    post_exhaustion_escalation_comment(
        host,
        owner,
        repo,
        pr_number,
        &reason,
        fix_runs,
        worktree_path,
        branch,
        minion_id,
    )
    .await
    .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
    Ok(false)
}

/// Escalate with a reason string (timeout, fix error, or no commits).
#[allow(clippy::too_many_arguments)]
async fn escalate_exhaustion(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    reason: &str,
    fix_runs: u32,
    worktree_path: &Path,
    branch: &str,
    minion_id: &str,
) -> CiFixLoopAction {
    post_exhaustion_escalation_comment(
        host,
        owner,
        repo,
        pr_number,
        reason,
        fix_runs,
        worktree_path,
        branch,
        minion_id,
    )
    .await
    .unwrap_or_else(|e| eprintln!("⚠️  Failed to post escalation: {}", e));
    CiFixLoopAction::Return(false)
}

/// Escalate after a run that failed and may have left commits unpushed. If it
/// did, monitoring must stop, as with a refused push: the PR lacks these commits.
#[allow(clippy::too_many_arguments)]
async fn escalate_failed_run(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    branch: &str,
    mut reason: String,
    fix_runs: u32,
    worktree_path: &Path,
    minion_id: &str,
) -> CiFixLoopAction {
    let unpushed = unpushed_commits(worktree_path, branch).await.is_some();
    if unpushed {
        reason.push_str(&format!(
            "\n\nThe PR may lack commits from the worktree, so monitoring stopped. Once the work \
             there is finished or discarded, run `gru resume {minion_id}` to push them."
        ));
    }
    let escalated = escalate_exhaustion(
        host,
        owner,
        repo,
        pr_number,
        &reason,
        fix_runs,
        worktree_path,
        branch,
        minion_id,
    )
    .await;
    if unpushed {
        CiFixLoopAction::PushRefused
    } else {
        escalated
    }
}

/// Redacts sensitive content from `git push` stderr before posting to a PR.
///
/// Strips credential config values, redacts URL userinfo (user:pass@host),
/// escapes backtick fences so they can't break the markdown code block, and
/// truncates to a safe length.
fn sanitize_push_failure_stderr(stderr: &str) -> String {
    const MAX_CHARS: usize = 4000;

    let sensitive_keys = [
        "credential.helper",
        "credential.username",
        "credential.password",
        "http.extraheader",
        "core.askpass",
        "git_askpass",
    ];

    let lines: Vec<String> = stderr
        .lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if sensitive_keys.iter().any(|k| lower.contains(k)) {
                "[REDACTED SENSITIVE GIT/AUTH CONFIG]".to_string()
            } else {
                // Redact userinfo in URLs (user[:pass]@host) and escape code fences
                redact_url_userinfo(line).replace("```", "'''")
            }
        })
        .collect();

    let mut out = lines.join("\n");
    if out.chars().count() > MAX_CHARS {
        out = out.chars().take(MAX_CHARS).collect();
        out.push_str("\n… [truncated]");
    }
    out
}

/// Redacts `user[:pass]@` userinfo from any URLs in `line`.
fn redact_url_userinfo(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let mut remaining = line;
    loop {
        let Some(scheme_idx) = remaining.find("://") else {
            result.push_str(remaining);
            break;
        };
        let scheme_end = scheme_idx + 3;
        result.push_str(&remaining[..scheme_end]);
        let after_scheme = &remaining[scheme_end..];
        let authority_end = after_scheme
            .find(&['/', '?', '#'][..])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_idx) = authority.find('@') {
            result.push_str("[REDACTED]@");
            result.push_str(&authority[at_idx + 1..]);
        } else {
            result.push_str(authority);
        }
        remaining = &after_scheme[authority_end..];
    }
    result
}

/// Builds the escalation reason string for a push failure.
/// Extracted as a pure function so it can be unit-tested independently.
fn format_push_failure_reason(attempt: u32, max_attempts: u32, stderr: &str) -> String {
    let sanitized = sanitize_push_failure_stderr(stderr);
    format!(
        "git push failed after CI fix (attempt {}/{}). \
         Push failures are not retried to avoid repeated conflicting pushes.\n\n\
         Push error:\n\n```\n{}\n```",
        attempt, max_attempts, sanitized
    )
}

/// Run a single CI fix attempt: enrich logs, invoke the agent (and once more if
/// it times out and leaves unfinished work), check for new commits, and push.
/// Returns a loop-control signal for the caller.
#[allow(clippy::too_many_arguments)]
async fn run_ci_fix_attempt(
    limits: CiFixLimits,
    backend: &dyn AgentBackend,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    branch: &str,
    worktree_path: &Path,
    events_dir: &Path,
    minion_id: &str,
    head_sha: &str,
    mut failed_checks: Vec<CheckRun>,
    attempt: u32,
    questions_left: u32,
    baseline: &LeftoverWork,
    interrupted: &ShutdownSignal,
    agent_stopped: &mut bool,
) -> Result<CiFixLoopAction> {
    let check_names: Vec<&str> = failed_checks.iter().map(|c| c.name.as_str()).collect();
    eprintln!("❌ CI checks failed: {}", check_names.join(", "));

    enrich_check_logs(host, owner, repo, branch, &mut failed_checks).await;

    let before = LeftoverWork::find(worktree_path, head_sha)
        .await
        .context("Could not check the worktree before the CI fix")?;

    // Invoke agent to fix
    eprintln!(
        "🔧 Invoking {} to fix CI failures (attempt {}/{})...",
        backend.name(),
        attempt,
        MAX_CI_FIX_ATTEMPTS
    );
    let mut prompt = build_ci_fix_prompt(&failed_checks, attempt, worktree_path);
    prompt.push_str(&earlier_changes_note(&before));
    let mut fix_result = invoke_ci_fix(
        backend,
        worktree_path,
        events_dir,
        host,
        branch,
        prompt,
        limits.fix,
        questions_left,
        OnQuota::DiscardOwnEdits,
        interrupted,
    )
    .await;
    if let Err(e) = &fix_result {
        if is_ci_quota_paused(e) || ci_question(e).is_some() || is_ci_interrupted(e) {
            return fix_result.map(|_| CiFixLoopAction::ContinueNoPush);
        }
    }
    let stopped = was_agent_stopped(&fix_result, interrupted).await;
    *agent_stopped |= stopped;

    // A run that hit its limit may have been almost done. Its work isn't pushed
    // unchecked, so let the agent finish or undo it. After Ctrl-C nobody will, and
    // the commits must not be pushed without the rest.
    let timeout = fix_result
        .as_ref()
        .err()
        .filter(|e| agent_runner::is_stuck_or_timeout_error(e))
        .map(|e| e.to_string());
    if stopped || timeout.is_some() {
        let stop_reason = match &timeout {
            Some(timeout) if !stopped => timeout.as_str(),
            _ => "it was interrupted",
        };
        let failure = match LeftoverWork::find(worktree_path, head_sha).await {
            Err(e) => Some(format!("Gru couldn't check what it left behind: {e:#}")),
            Ok(left) if stopped => left
                .is_unfinished(baseline)
                .then(|| "Its work isn't finished".to_string()),
            Ok(left) if left.is_new(baseline) => {
                eprintln!(
                    "⏱️  The CI fix stopped with unfinished work ({stop_reason}); asking {} to finish it...",
                    backend.name()
                );
                let pending = PendingFollowUp {
                    head_sha: head_sha.to_string(),
                    baseline: baseline.clone(),
                    failed_checks,
                    fix_runs: attempt,
                    timeout: stop_reason.to_string(),
                };
                match pending.save(events_dir) {
                    Err(e) => Some(format!("Gru couldn't prepare a follow-up run: {e:#}")),
                    Ok(()) => {
                        let ended = run_follow_up(
                            limits,
                            backend,
                            host,
                            owner,
                            repo,
                            pr_number,
                            branch,
                            worktree_path,
                            events_dir,
                            minion_id,
                            &left,
                            &pending,
                            interrupted,
                            agent_stopped,
                        )
                        .await?;
                        if let Some(action) = ended {
                            return Ok(action);
                        }
                        fix_result = Ok(0);
                        None
                    }
                }
            }
            Ok(_) => None,
        };
        if let Some(failure) = failure {
            eprintln!("🚨 The CI fix stopped ({stop_reason}). {failure}; escalating to human");
            return Ok(escalate_failed_run(
                host,
                owner,
                repo,
                pr_number,
                branch,
                format!(
                    "The CI fix stopped before it was done: {stop_reason}. {}.",
                    sanitize_push_failure_stderr(&failure)
                ),
                attempt,
                worktree_path,
                minion_id,
            )
            .await);
        }
    }

    match fix_result {
        Ok(exit_code) => {
            if exit_code != 0 {
                eprintln!(
                    "⚠️  Agent fix attempt returned non-zero exit code: {}",
                    exit_code
                );
            }
        }
        Err(e) => {
            eprintln!("⚠️  Agent CI fix failed: {}", e);
            match decide_after_no_commits(attempt, MAX_CI_FIX_ATTEMPTS) {
                CiFixAction::CheckAgain => return Ok(CiFixLoopAction::ContinueNoPush),
                CiFixAction::Escalate(_) => {
                    eprintln!(
                        "🚨 Max fix attempts ({}) reached with CI fix error, escalating to human",
                        MAX_CI_FIX_ATTEMPTS
                    );
                    return Ok(escalate_failed_run(
                        host,
                        owner,
                        repo,
                        pr_number,
                        branch,
                        format!("CI fix process failed: {}", e),
                        attempt,
                        worktree_path,
                        minion_id,
                    )
                    .await);
                }
                _ => unreachable!(),
            }
        }
    }

    // Check if the agent actually made new commits
    let new_sha = get_head_sha(worktree_path).await?;
    if new_sha == head_sha {
        eprintln!("⚠️  Agent made no new commits");
        match decide_after_no_commits(attempt, MAX_CI_FIX_ATTEMPTS) {
            CiFixAction::CheckAgain => return Ok(CiFixLoopAction::ContinueNoPush),
            CiFixAction::Escalate(_) => {
                eprintln!(
                    "🚨 Max fix attempts ({}) reached with no commits, escalating to human",
                    MAX_CI_FIX_ATTEMPTS
                );
                return Ok(escalate_exhaustion(
                    host,
                    owner,
                    repo,
                    pr_number,
                    "The last CI fix attempt produced no new commits.",
                    attempt,
                    worktree_path,
                    branch,
                    minion_id,
                )
                .await);
            }
            _ => unreachable!(),
        }
    }

    // Push through Gru: integrate commits others pushed meanwhile (e.g. the
    // author of an adopted PR), then push with a lease on what was
    // integrated. If that fails (conflict, or the author rewound the branch
    // under our fix) nothing is pushed and the attempt escalates.
    eprintln!("📤 Pushing CI fix...");
    // A fix that touches a policy file mustn't reach a PR GitHub would
    // auto-merge: cancel that first, or don't push (the attempt escalates).
    let guarded = crate::merge_judge::guard_policy_push(
        host,
        owner,
        repo,
        &pr_number.to_string(),
        worktree_path,
        branch,
    )
    .await;
    let pushed = if !guarded {
        Err(anyhow::anyhow!(
            "the fix changes a merge policy file and GitHub's merge couldn't be cancelled"
        ))
    } else {
        Ok(())
    };
    let pushed = match pushed {
        Err(e) => Err(e),
        Ok(()) => match crate::git::sync_and_push(worktree_path, branch).await {
            Ok(crate::git::SyncedPush::RemoteBranchMissing) => Err(anyhow::anyhow!(
                "origin/{} no longer exists (deleted, e.g. after merge); not recreating it",
                branch
            )),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        },
    };
    if let Err(e) = pushed {
        let msg = format!("{:#}", e);
        eprintln!("⚠️  Push failed: {}", sanitize_push_failure_stderr(&msg));
        eprintln!("🚨 Escalating to human due to push failure");
        let reason = format_push_failure_reason(attempt, MAX_CI_FIX_ATTEMPTS, &msg);
        escalate_exhaustion(
            host,
            owner,
            repo,
            pr_number,
            &reason,
            attempt,
            worktree_path,
            branch,
            minion_id,
        )
        .await;
        return Ok(CiFixLoopAction::PushRefused);
    }

    // Wait for GitHub to register checks for the new commit
    eprintln!(
        "⏳ Waiting {}s for CI to register new checks...",
        limits.post_push_delay.as_secs()
    );
    let _ = interrupted.sleep(limits.post_push_delay).await;

    // Loop continues to check CI again
    Ok(CiFixLoopAction::Continue)
}

/// Runs the agent to finish or undo `left`, what a timed-out CI fix left in the
/// worktree. `pending` must be saved already. It stays if the agent's quota or
/// Ctrl-C (before the start) keeps the run from ending, which is an error.
///
/// Returns `None` if nothing is left half done, and the action that ends the loop
/// (after escalating) otherwise.
#[allow(clippy::too_many_arguments)]
async fn run_follow_up(
    limits: CiFixLimits,
    backend: &dyn AgentBackend,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    branch: &str,
    worktree_path: &Path,
    events_dir: &Path,
    minion_id: &str,
    left: &LeftoverWork,
    pending: &PendingFollowUp,
    interrupted: &ShutdownSignal,
    agent_stopped: &mut bool,
) -> Result<Option<CiFixLoopAction>> {
    let result = invoke_ci_fix(
        backend,
        worktree_path,
        events_dir,
        host,
        branch,
        follow_up_prompt(
            left,
            &pending.baseline,
            &pending.failed_checks,
            &pending.head_sha,
            worktree_path,
        ),
        limits.follow_up,
        // It may not ask: a question would leave the work unfinished again.
        0,
        OnQuota::Keep,
        interrupted,
    )
    .await;
    if let Err(e) = &result {
        if is_ci_quota_paused(e) || is_ci_interrupted(e) {
            return result.map(|_| None);
        }
    }
    *agent_stopped |= was_agent_stopped(&result, interrupted).await;
    let failure = match result {
        Ok(0) => None,
        Ok(code) => Some(format!("the agent exited with code {code}")),
        Err(e) => Some(format!("{e:#}")),
    };
    let unfinished = match LeftoverWork::find(worktree_path, &pending.head_sha).await {
        Ok(left) if left.is_unfinished(&pending.baseline) => {
            Some(failure.unwrap_or_else(|| "it didn't finish the work".to_string()))
        }
        // Nothing is left half done. If there are commits, CI can check them.
        Ok(_) => {
            if let Some(failure) = failure {
                eprintln!("⚠️  The follow-up run failed: {failure}");
            }
            None
        }
        Err(e) => Some(format!("the worktree can't be checked: {e:#}")),
    };
    PendingFollowUp::clear(events_dir);
    let Some(failure) = unfinished else {
        return Ok(None);
    };
    eprintln!("🚨 The follow-up run left unfinished work ({failure}), escalating to human");
    let reason = format!(
        "The CI fix stopped before it was done: {}. A follow-up run to finish its work failed \
         too: {}.",
        pending.timeout,
        sanitize_push_failure_stderr(&failure)
    );
    Ok(Some(
        escalate_failed_run(
            host,
            owner,
            repo,
            pr_number,
            branch,
            reason,
            pending.fix_runs,
            worktree_path,
            minion_id,
        )
        .await,
    ))
}

/// Whether a signal ended the agent: its exit code says so, or Ctrl-C was pressed.
/// The agent gets Ctrl-C too, and may handle it and exit with any code, so this
/// gives the caller's listener a moment to notice.
async fn was_agent_stopped(run: &Result<i32>, interrupted: &ShutdownSignal) -> bool {
    matches!(run, Ok(130 | 143))
        || interrupted.sleep(INTERRUPT_GRACE).await == crate::shutdown::SleepOutcome::Cancelled
}

/// Computes a human-readable duration string from start/end timestamps
fn compute_duration(started_at: Option<&str>, completed_at: Option<&str>) -> Option<String> {
    let start = started_at?;
    let end = completed_at?;

    let start_dt = chrono::DateTime::parse_from_rfc3339(start).ok()?;
    let end_dt = chrono::DateTime::parse_from_rfc3339(end).ok()?;

    let duration = end_dt.signed_duration_since(start_dt);
    let total_secs = duration.num_seconds();

    if total_secs < 0 {
        return None;
    }

    let minutes = total_secs / 60;
    let seconds = total_secs % 60;

    if minutes > 0 {
        Some(format!("{}m {}s", minutes, seconds))
    } else {
        Some(format!("{}s", seconds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gql(nodes: &str, has_next: bool) -> String {
        format!(
            r#"{{"data":{{"repository":{{"object":{{"__typename":"Commit","statusCheckRollup":{{"contexts":{{"pageInfo":{{"hasNextPage":{has_next}}},"nodes":[{nodes}]}}}}}}}}}}}}"#
        )
    }

    #[test]
    fn test_graphql_parses_check_runs_and_skips_status_contexts() {
        let nodes = r#"{"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"TIMED_OUT","startedAt":"2024-01-01T00:00:00Z","completedAt":"2024-01-01T00:02:34Z","title":"T","summary":"","text":"body"},
            {"__typename":"StatusContext","context":"legacy"}"#;
        match parse_graphql_check_runs(&gql(nodes, false)).unwrap() {
            GraphqlCheckRuns::Runs(runs) => {
                assert_eq!(runs.len(), 1);
                assert_eq!(runs[0].name, "build");
                assert_eq!(runs[0].status, CheckStatus::Completed);
                assert_eq!(runs[0].conclusion, Some(CheckConclusion::TimedOut));
                assert_eq!(runs[0].duration.as_deref(), Some("2m 34s"));
                assert_eq!(runs[0].output.as_deref(), Some("T\n\nbody"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn test_only_the_newest_run_of_a_check_counts() {
        for (case, nodes, passed) in check_source::test_cases() {
            let nodes: Vec<String> = nodes.iter().map(|n| n.to_string()).collect();
            let GraphqlCheckRuns::Runs(runs) =
                parse_graphql_check_runs(&gql(&nodes.join(","), false)).unwrap()
            else {
                panic!("expected runs");
            };
            assert_eq!(filter_failed_checks(runs).is_empty(), passed, "{case}");
        }
    }

    #[test]
    fn test_newer_run_in_progress_replaces_a_cancelled_one() {
        let mut newer = check_source::test_node(2, 7, "");
        newer["status"] = "IN_PROGRESS".into();
        newer["conclusion"] = serde_json::Value::Null;
        let nodes = format!("{},{newer}", check_source::test_node(1, 7, "CANCELLED"));
        let GraphqlCheckRuns::Runs(runs) = parse_graphql_check_runs(&gql(&nodes, false)).unwrap()
        else {
            panic!("expected runs");
        };
        assert_eq!(runs.len(), 1);
        assert!(!all_checks_completed(&runs));
    }

    #[test]
    fn test_graphql_null_rollup() {
        let json = r#"{"data":{"repository":{"object":{"__typename":"Commit","statusCheckRollup":null}}}}"#;
        assert!(matches!(
            parse_graphql_check_runs(json).unwrap(),
            GraphqlCheckRuns::NoRollup
        ));
    }

    #[test]
    fn test_graphql_has_next_page_needs_rest() {
        assert!(matches!(
            parse_graphql_check_runs(&gql("", true)).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
    }

    #[test]
    fn test_graphql_unresolved_object_needs_rest() {
        let null_obj = r#"{"data":{"repository":{"object":null}}}"#;
        assert!(matches!(
            parse_graphql_check_runs(null_obj).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
        let tag = r#"{"data":{"repository":{"object":{"__typename":"Tag"}}}}"#;
        assert!(matches!(
            parse_graphql_check_runs(tag).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
    }

    #[test]
    fn test_non_completed_statuses_map_to_unknown_on_both_paths() {
        for s in ["WAITING", "PENDING", "REQUESTED"] {
            let node = format!(r#"{{"__typename":"CheckRun","name":"c","status":"{s}"}}"#);
            let GraphqlCheckRuns::Runs(runs) =
                parse_graphql_check_runs(&gql(&node, false)).unwrap()
            else {
                panic!("expected runs");
            };
            assert_eq!(runs[0].status, CheckStatus::Unknown, "{s}");
            assert!(!all_checks_completed(&runs));

            let line = format!(r#"{{"name":"c","status":"{}"}}"#, s.to_lowercase());
            let runs = check_source::latest(parse_rest_check_runs(&line).unwrap());
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].status, CheckStatus::Unknown, "{s}");
            assert!(!all_checks_completed(&runs));
        }
    }

    #[test]
    fn test_graphql_errors_in_body() {
        let fatal = r#"{"data":{"repository":null},"errors":[{"message":"boom"}]}"#;
        assert!(parse_graphql_check_runs(fatal).is_err());
        let partial = r#"{"data":{"repository":{"object":{"__typename":"Commit","statusCheckRollup":null}}},"errors":[{"message":"partial"}]}"#;
        assert!(matches!(
            parse_graphql_check_runs(partial).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
    }

    #[test]
    fn test_graphql_missing_page_info_needs_rest() {
        let json = r#"{"data":{"repository":{"object":{"__typename":"Commit","statusCheckRollup":{"contexts":{"nodes":[]}}}}}}"#;
        assert!(matches!(
            parse_graphql_check_runs(json).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
    }

    #[test]
    fn test_interpret_graphql_output_ignores_args_lookalikes() {
        // Only stderr is classified; repo/SHA values that look like rate-limit
        // markers must not matter for an ordinary 404.
        let stderr = "gh: Not Found (HTTP 404)";
        assert!(matches!(
            interpret_graphql_output(false, "", stderr).unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
        let err = interpret_graphql_output(false, "", "boom").unwrap_err();
        assert!(!format!("{err:#}").contains("rate-limiter"));
    }

    #[test]
    fn test_interpret_graphql_output_failure_paths() {
        let partial = r#"{"data":{"repository":{"object":null}},"errors":[{"message":"x"}]}"#;
        assert!(matches!(
            interpret_graphql_output(false, partial, "gh: field error").unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
        assert!(matches!(
            interpret_graphql_output(false, "", "HTTP 404 Not Found").unwrap(),
            GraphqlCheckRuns::NeedsRest
        ));
        assert!(interpret_graphql_output(
            false,
            partial,
            "HTTP 403 Forbidden: API rate limit exceeded"
        )
        .is_err());
        assert!(interpret_graphql_output(false, "", "boom").is_err());
        assert!(
            interpret_graphql_output(false, r#"{"data":{"repository":null}}"#, "boom").is_err()
        );
    }

    #[test]
    fn test_is_ci_push_refused_survives_context() {
        let err: anyhow::Error = CiPushRefused.into();
        assert!(is_ci_push_refused(&err.context("while monitoring")));
        assert!(!is_ci_push_refused(&anyhow::anyhow!("other failure")));
    }

    #[test]
    fn test_classify_test_failure_by_output() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: Some("2m 34s".to_string()),
            output: Some("FAILED tests/test_auth.rs - test failed".to_string()),
        };
        assert_eq!(classify_failure(&check), FailureType::TestFailure);
    }

    #[test]
    fn test_classify_test_failure_by_name() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "Test Suite".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        };
        assert_eq!(classify_failure(&check), FailureType::TestFailure);
    }

    #[test]
    fn test_classify_build_error_by_output() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some("error[E0433]: failed to resolve: could not find `foo`".to_string()),
        };
        assert_eq!(classify_failure(&check), FailureType::BuildError);
    }

    #[test]
    fn test_classify_build_error_by_name() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "Build".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        };
        assert_eq!(classify_failure(&check), FailureType::BuildError);
    }

    #[test]
    fn test_classify_lint_error_by_output() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some("clippy::needless_return".to_string()),
        };
        assert_eq!(classify_failure(&check), FailureType::LintError);
    }

    #[test]
    fn test_classify_lint_error_by_name() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "Clippy Lint".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        };
        assert_eq!(classify_failure(&check), FailureType::LintError);
    }

    #[test]
    fn test_classify_format_error_by_output() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some("rustfmt check failed".to_string()),
        };
        assert_eq!(classify_failure(&check), FailureType::FormatError);
    }

    #[test]
    fn test_classify_timeout() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::TimedOut),
            duration: None,
            output: None,
        };
        assert_eq!(classify_failure(&check), FailureType::Timeout);
    }

    #[test]
    fn test_classify_unknown() {
        let check = CheckRun {
            id: None,
            completed_at: None,
            name: "Custom Check".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        };
        assert_eq!(
            classify_failure(&check),
            FailureType::Other("custom check".to_string())
        );
    }

    #[test]
    fn test_build_ci_fix_prompt_single_failure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Justfile"), "").unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "Test Suite".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: Some("2m 34s".to_string()),
            output: Some("FAILED tests/test_auth.rs - test_invalid_token\n\nAssertionError: Expected None, got Some(Token { ... })".to_string()),
        }];

        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(prompt.contains("attempt 1/2"));
        assert!(prompt.contains("Test Suite"));
        assert!(prompt.contains("test failure"));
        assert!(prompt.contains("FAILED tests/test_auth.rs"));
        assert!(prompt.contains("just --list"));
    }

    #[test]
    fn test_build_ci_fix_prompt_multiple_failures() {
        let dir = tempfile::tempdir().unwrap();
        let checks = vec![
            CheckRun {
                id: None,
                completed_at: None,
                name: "Build".to_string(),
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Failure),
                duration: Some("1m 10s".to_string()),
                output: Some("error[E0433]: failed to resolve".to_string()),
            },
            CheckRun {
                id: None,
                completed_at: None,
                name: "Lint".to_string(),
                status: CheckStatus::Completed,
                conclusion: Some(CheckConclusion::Failure),
                duration: Some("30s".to_string()),
                output: None,
            },
        ];

        let prompt = build_ci_fix_prompt(&checks, 2, dir.path());
        assert!(prompt.contains("attempt 2/2"));
        assert!(prompt.contains("Build"));
        assert!(prompt.contains("Lint"));
    }

    #[test]
    fn test_build_ci_fix_prompt_truncates_long_output() {
        let dir = tempfile::tempdir().unwrap();
        let long_output = "x".repeat(20_000);
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some(long_output),
        }];

        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(prompt.contains("truncated"));
        // The prompt should be significantly shorter than 20000 chars of output
        assert!(prompt.len() < 15_000);
    }

    #[test]
    fn test_build_ci_fix_prompt_no_just_for_non_rust_repo() {
        // A repo with only package.json should not get `just` commands
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "Test".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        }];

        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(
            !prompt.contains("just"),
            "prompt should not mention `just` for a Node.js repo"
        );
        assert!(prompt.contains("npm test"));
    }

    #[test]
    fn test_build_ci_fix_prompt_omits_recipes_when_no_manifest() {
        // A repo with no recognized artifacts should omit the recipe block entirely
        let dir = tempfile::tempdir().unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "CI".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        }];

        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(!prompt.contains("just"));
        assert!(!prompt.contains("cargo"));
        assert!(!prompt.contains("npm"));
        assert!(prompt.contains("Please fix the failing checks."));
        assert!(prompt.contains("After fixing, commit the changes"));
    }

    #[test]
    fn test_detect_repo_build_hints_claude_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "# Build\n`cargo test`").unwrap();
        // Also put a Cargo.toml to ensure CLAUDE.md wins
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("CLAUDE.md"));
        assert!(!hints.contains("cargo test"));
    }

    #[test]
    fn test_detect_repo_build_hints_rust_no_justfile() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("cargo test"));
        assert!(!hints.contains("just"));
    }

    #[test]
    fn test_detect_repo_build_hints_justfile_beats_cargo() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Justfile"), "").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("just --list"));
        assert!(!hints.contains("cargo test"));
    }

    #[test]
    fn test_detect_repo_build_hints_none_for_unknown_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_repo_build_hints(dir.path()).is_none());
    }

    #[test]
    fn test_detect_repo_build_hints_claude_md_beats_agents_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("CLAUDE.md"));
        assert!(!hints.contains("AGENTS.md"));
    }

    #[test]
    fn test_detect_repo_build_hints_node_pnpm() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        std::fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("`pnpm test`"));
        assert!(!hints.contains("`npm test`"));
    }

    #[test]
    fn test_detect_repo_build_hints_node_yarn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        std::fs::write(dir.path().join("yarn.lock"), "").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("`yarn test`"));
        assert!(!hints.contains("`npm test`"));
    }

    #[test]
    fn test_detect_repo_build_hints_go() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("go.mod"),
            "module example.com/foo\n\ngo 1.22",
        )
        .unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("go test ./..."));
        assert!(!hints.contains("just"));
    }

    #[test]
    fn test_detect_repo_build_hints_maven() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pom.xml"), "<project/>").unwrap();
        let hints = detect_repo_build_hints(dir.path()).unwrap();
        assert!(hints.contains("mvnw") || hints.contains("mvn"));
        assert!(!hints.contains("just"));
    }

    #[test]
    fn test_build_ci_fix_prompt_no_output_includes_fallback_instructions() {
        // Regression: checks with empty output.* must still give the agent
        // something actionable rather than a silent, empty failure block.
        let dir = tempfile::tempdir().unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "CI / test".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: Some("1m 30s".to_string()),
            output: None,
        }];

        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(
            prompt.contains("gh run view"),
            "prompt must mention gh run view"
        );
        assert!(
            prompt.contains("log-failed"),
            "prompt must mention --log-failed"
        );
    }

    #[test]
    fn test_build_ci_fix_prompt_empty_string_output_shows_fallback() {
        // Some("") is treated the same as None — no empty fenced block.
        let dir = tempfile::tempdir().unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "CI / test".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some("".to_string()),
        }];
        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(
            prompt.contains("gh run view"),
            "empty-string output must trigger fallback instructions"
        );
        assert!(
            !prompt.contains("```\n\n```"),
            "must not render an empty fenced block"
        );
    }

    #[test]
    fn test_build_ci_fix_prompt_whitespace_output_shows_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let checks = vec![CheckRun {
            id: None,
            completed_at: None,
            name: "CI / test".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: Some("   \n  ".to_string()),
        }];
        let prompt = build_ci_fix_prompt(&checks, 1, dir.path());
        assert!(
            prompt.contains("gh run view"),
            "whitespace-only output must trigger fallback instructions"
        );
    }

    #[test]
    fn test_smart_truncate_short_string() {
        let s = "short";
        assert_eq!(smart_truncate(s, 100), "short");
    }

    #[test]
    fn test_smart_truncate_exact_length() {
        let s = "hello";
        assert_eq!(smart_truncate(s, 5), "hello");
    }

    #[test]
    fn test_smart_truncate_keeps_head_and_tail() {
        // 20 'a's + 20 'b's = 40 chars; truncate to 20 keeps head(10) + tail(10)
        let s = format!("{}{}", "a".repeat(20), "b".repeat(20));
        let result = smart_truncate(&s, 20);
        assert!(result.contains("aaa"), "should preserve head");
        assert!(result.contains("bbb"), "should preserve tail");
        assert!(
            result.contains("truncated"),
            "should include truncation marker"
        );
        // The full 40-char input must not appear verbatim in the result
        assert!(!result.contains(&s), "full input must not appear verbatim");
    }

    #[test]
    fn test_smart_truncate_diagnostic_at_top_preserved() {
        // Simulates a panic message at the top followed by verbose noise below.
        let head = "thread 'main' panicked at 'assertion failed', src/lib.rs:42\n";
        let noise = "very noisy post-failure output\n".repeat(500);
        let s = format!("{}{}", head, noise);
        let result = smart_truncate(&s, 2_000);
        assert!(
            result.contains("panicked"),
            "panic message from head must be preserved"
        );
    }

    #[test]
    fn test_safe_head_short_string() {
        assert_eq!(safe_head("hello", 10), "hello");
    }

    #[test]
    fn test_safe_head_truncates() {
        assert_eq!(safe_head("hello world", 5), "hello");
    }

    #[test]
    fn test_safe_head_multibyte_utf8() {
        let s = "héllo";
        // Should not panic even if max_bytes lands mid-char
        let result = safe_head(s, 2);
        assert!(s.starts_with(result));
        assert!(result.len() <= 2);
    }

    #[test]
    fn test_safe_head_zero_budget() {
        assert_eq!(safe_head("hello", 0), "");
    }

    #[test]
    fn test_smart_truncate_zero_budget() {
        // Exercises the half=0 path; must not panic.
        let result = smart_truncate("hello world", 0);
        assert!(result.contains("truncated"));
    }

    #[test]
    fn test_smart_truncate_odd_max_bytes() {
        // Odd max_bytes: half = max_bytes / 2 (rounds down).
        // The omitted count is derived from actual slice lengths, so the marker
        // is always accurate regardless of rounding.
        let s = "abcdefghij"; // 10 bytes
        let result = smart_truncate(s, 7); // half = 3; head="abc", tail="hij"
        assert!(result.contains('a'), "head must be preserved");
        assert!(result.contains('j'), "tail must be preserved");
        assert!(
            result.contains("truncated"),
            "must include truncation marker"
        );
    }

    #[test]
    fn test_compute_duration() {
        assert_eq!(
            compute_duration(Some("2024-01-01T00:00:00Z"), Some("2024-01-01T00:02:34Z")),
            Some("2m 34s".to_string())
        );

        assert_eq!(
            compute_duration(Some("2024-01-01T00:00:00Z"), Some("2024-01-01T00:00:45Z")),
            Some("45s".to_string())
        );

        assert_eq!(compute_duration(None, Some("2024-01-01T00:00:00Z")), None);
        assert_eq!(compute_duration(Some("2024-01-01T00:00:00Z"), None), None);
        assert_eq!(compute_duration(None, None), None);
    }

    #[test]
    fn test_compute_duration_invalid_timestamps() {
        assert_eq!(compute_duration(Some("not-a-date"), Some("also-not")), None);
    }

    #[test]
    fn test_check_conclusion_display() {
        assert_eq!(CheckConclusion::Success.to_string(), "success");
        assert_eq!(CheckConclusion::Failure.to_string(), "failure");
        assert_eq!(CheckConclusion::TimedOut.to_string(), "timed_out");
    }

    #[test]
    fn test_failure_type_display() {
        assert_eq!(FailureType::TestFailure.to_string(), "test failure");
        assert_eq!(FailureType::BuildError.to_string(), "build error");
        assert_eq!(
            FailureType::Other("custom".to_string()).to_string(),
            "custom"
        );
    }

    #[test]
    fn test_safe_tail_short_string() {
        assert_eq!(safe_tail("hello", 10), "hello");
    }

    #[test]
    fn test_safe_tail_exact_length() {
        assert_eq!(safe_tail("hello", 5), "hello");
    }

    #[test]
    fn test_safe_tail_truncates() {
        assert_eq!(safe_tail("hello world", 5), "world");
    }

    #[test]
    fn test_safe_tail_multibyte_utf8() {
        // "héllo" where 'é' is 2 bytes (0xC3 0xA9)
        let s = "héllo";
        // Should not panic even if max_bytes lands in the middle of 'é'
        let result = safe_tail(s, 4);
        assert!(result.len() <= 4 || result.starts_with('é') || result.starts_with('l'));
        // The important thing is it doesn't panic
    }

    #[test]
    fn test_safe_tail_emoji() {
        // Each emoji is 4 bytes
        let s = "🔥🔧🚀";
        let result = safe_tail(s, 5);
        // Should give us at least one complete emoji without panicking
        assert!(!result.is_empty());
    }

    #[test]
    fn test_safe_tail_empty_string() {
        assert_eq!(safe_tail("", 10), "");
    }

    #[test]
    fn test_safe_tail_zero_budget() {
        // max_bytes=0: start==s.len(), range is start..=s.len() = [s.len()],
        // which finds boundary s.len() and returns &s[s.len()..] = "".
        assert_eq!(safe_tail("hello", 0), "");
    }

    // --- decide_ci_action tests ---

    #[test]
    fn test_decide_ci_action_all_passed() {
        let result = CiResult::AllPassed;
        assert_eq!(decide_ci_action(&result, 1, 2, 0, false), CiFixAction::Done);
    }

    #[test]
    fn test_decide_ci_action_no_checks_not_post_push() {
        // NoChecks before any fix push → treat as "no CI configured", done.
        let result = CiResult::NoChecks;
        assert_eq!(decide_ci_action(&result, 1, 2, 0, false), CiFixAction::Done);
    }

    #[test]
    fn test_decide_ci_action_no_checks_post_push() {
        // NoChecks after a fix was pushed → CI did not trigger, escalate.
        let result = CiResult::NoChecks;
        assert_eq!(
            decide_ci_action(&result, 2, 2, 0, true),
            CiFixAction::Escalate(EscalationReason::NoChecksAfterPush)
        );
    }

    #[test]
    fn test_decide_ci_action_no_checks_post_push_non_final_attempt() {
        // Even on a non-final attempt, NoChecks-after-push should escalate
        // (retrying won't help if CI is not configured to trigger).
        let result = CiResult::NoChecks;
        assert_eq!(
            decide_ci_action(&result, 1, 2, 0, true),
            CiFixAction::Escalate(EscalationReason::NoChecksAfterPush)
        );
    }

    /// CI timeouts have a limit of their own: they don't use up fix runs, and
    /// CI is still awaited after the last one.
    #[test]
    fn test_decide_ci_action_timeouts_are_counted_apart_from_fix_runs() {
        let result = CiResult::Timeout;
        for fix_runs in [0, 2] {
            assert_eq!(
                decide_ci_action(&result, fix_runs, 2, 1, false),
                CiFixAction::CheckAgain
            );
            assert_eq!(
                decide_ci_action(&result, fix_runs, 2, MAX_CI_TIMEOUTS, false),
                CiFixAction::Escalate(EscalationReason::Timeout)
            );
        }
    }

    #[test]
    fn test_decide_ci_action_failed_not_last_attempt() {
        let result = CiResult::Failed(vec![CheckRun {
            id: None,
            completed_at: None,
            name: "test".to_string(),
            status: CheckStatus::Completed,
            conclusion: Some(CheckConclusion::Failure),
            duration: None,
            output: None,
        }]);
        assert_eq!(
            decide_ci_action(&result, 1, 2, 0, false),
            CiFixAction::AttemptFix
        );
    }

    #[test]
    fn test_decide_ci_action_failed_last_attempt() {
        let result = CiResult::Failed(vec![]);
        assert_eq!(
            decide_ci_action(&result, 2, 2, 0, false),
            CiFixAction::Escalate(EscalationReason::ChecksFailed)
        );
    }

    #[test]
    fn test_decide_ci_action_passed_on_last_attempt() {
        // CI can pass on any attempt
        let result = CiResult::AllPassed;
        assert_eq!(decide_ci_action(&result, 2, 2, 0, false), CiFixAction::Done);
    }

    // --- decide_after_no_commits tests ---

    #[test]
    fn test_decide_after_no_commits_not_last_attempt() {
        assert_eq!(decide_after_no_commits(1, 2), CiFixAction::CheckAgain);
    }

    #[test]
    fn test_decide_after_no_commits_last_attempt() {
        assert_eq!(
            decide_after_no_commits(2, 2),
            CiFixAction::Escalate(EscalationReason::NoCommits)
        );
    }

    #[test]
    fn test_decide_after_no_commits_beyond_max() {
        // attempt > max should still escalate
        assert_eq!(
            decide_after_no_commits(3, 2),
            CiFixAction::Escalate(EscalationReason::NoCommits)
        );
    }

    #[test]
    fn test_decide_after_no_commits_single_attempt() {
        assert_eq!(
            decide_after_no_commits(1, 1),
            CiFixAction::Escalate(EscalationReason::NoCommits)
        );
    }

    // --- T5: CI completion/failure filtering tests ---

    fn make_check(
        name: &str,
        status: CheckStatus,
        conclusion: Option<CheckConclusion>,
    ) -> CheckRun {
        CheckRun {
            id: None,
            completed_at: None,
            name: name.to_string(),
            status,
            conclusion,
            duration: None,
            output: None,
        }
    }

    #[test]
    fn test_all_checks_completed_when_all_completed() {
        let checks = vec![
            make_check(
                "build",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
            make_check(
                "lint",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
        ];
        assert!(all_checks_completed(&checks));
    }

    #[test]
    fn test_all_checks_completed_with_in_progress() {
        let checks = vec![
            make_check(
                "build",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
            make_check("lint", CheckStatus::InProgress, None),
        ];
        assert!(!all_checks_completed(&checks));
    }

    #[test]
    fn test_all_checks_completed_with_queued() {
        let checks = vec![make_check("build", CheckStatus::Queued, None)];
        assert!(!all_checks_completed(&checks));
    }

    #[test]
    fn test_all_checks_completed_empty() {
        // Documents vacuous-truth behavior of Iterator::all on empty input.
        // In practice, wait_for_ci guards against empty checks before calling
        // all_checks_completed, so this path is not reachable in production.
        let checks: Vec<CheckRun> = vec![];
        assert!(all_checks_completed(&checks));
    }

    #[test]
    fn test_filter_failed_checks_all_passing() {
        let checks = vec![
            make_check(
                "build",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
            make_check(
                "lint",
                CheckStatus::Completed,
                Some(CheckConclusion::Skipped),
            ),
            make_check(
                "optional",
                CheckStatus::Completed,
                Some(CheckConclusion::Neutral),
            ),
        ];
        let failed = filter_failed_checks(checks);
        assert!(failed.is_empty());
    }

    #[test]
    fn test_filter_failed_checks_with_failure() {
        let checks = vec![
            make_check(
                "build",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
            make_check(
                "test",
                CheckStatus::Completed,
                Some(CheckConclusion::Failure),
            ),
        ];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "test");
    }

    #[test]
    fn test_filter_failed_checks_cancelled_is_failure() {
        let checks = vec![make_check(
            "deploy",
            CheckStatus::Completed,
            Some(CheckConclusion::Cancelled),
        )];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn test_filter_failed_checks_timed_out_is_failure() {
        let checks = vec![make_check(
            "slow-test",
            CheckStatus::Completed,
            Some(CheckConclusion::TimedOut),
        )];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn test_filter_failed_checks_action_required_is_failure() {
        let checks = vec![make_check(
            "review",
            CheckStatus::Completed,
            Some(CheckConclusion::ActionRequired),
        )];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn test_filter_failed_checks_stale_is_failure() {
        let checks = vec![make_check(
            "old",
            CheckStatus::Completed,
            Some(CheckConclusion::Stale),
        )];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn test_filter_failed_checks_none_conclusion_is_failure() {
        let checks = vec![make_check("mystery", CheckStatus::Completed, None)];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn test_filter_failed_checks_mixed() {
        let checks = vec![
            make_check(
                "build",
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
            ),
            make_check(
                "test",
                CheckStatus::Completed,
                Some(CheckConclusion::Failure),
            ),
            make_check(
                "lint",
                CheckStatus::Completed,
                Some(CheckConclusion::Neutral),
            ),
            make_check(
                "deploy",
                CheckStatus::Completed,
                Some(CheckConclusion::Cancelled),
            ),
            make_check(
                "optional",
                CheckStatus::Completed,
                Some(CheckConclusion::Skipped),
            ),
        ];
        let failed = filter_failed_checks(checks);
        assert_eq!(failed.len(), 2);
        let names: Vec<&str> = failed.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"test"));
        assert!(names.contains(&"deploy"));
    }

    #[test]
    fn test_format_push_failure_reason_includes_error_and_attempt() {
        let stderr = "error: failed to push some refs to 'origin'\nhint: Updates were rejected";
        let reason = format_push_failure_reason(1, 2, stderr);
        assert!(reason.contains("git push failed"));
        assert!(reason.contains("failed to push some refs"));
        assert!(reason.contains("Updates were rejected"));
        assert!(reason.contains("attempt 1/2"));
        assert!(reason.contains("not retried"));
    }

    #[test]
    fn test_format_push_failure_reason_trims_not_applied_by_helper() {
        // The helper does not trim; callers are responsible for trimming stderr
        let reason = format_push_failure_reason(2, 2, "error: rejected  ");
        assert!(reason.contains("rejected  "));
    }

    #[test]
    fn test_sanitize_push_failure_stderr_redacts_credential_helper() {
        let input = "error: push failed\ncredential.helper=!secret\nfatal: authentication failed";
        let out = sanitize_push_failure_stderr(input);
        assert!(!out.contains("secret"));
        assert!(out.contains("[REDACTED SENSITIVE GIT/AUTH CONFIG]"));
        assert!(out.contains("push failed"));
        assert!(out.contains("authentication failed"));
    }

    #[test]
    fn test_sanitize_push_failure_stderr_redacts_http_extraheader() {
        let input = "http.extraheader=Authorization: Bearer ghp_token123";
        let out = sanitize_push_failure_stderr(input);
        assert!(!out.contains("ghp_token123"));
        assert!(out.contains("[REDACTED SENSITIVE GIT/AUTH CONFIG]"));
    }

    #[test]
    fn test_sanitize_push_failure_stderr_escapes_code_fence() {
        let input = "hint: ``` some output ```";
        let out = sanitize_push_failure_stderr(input);
        assert!(!out.contains("```"));
        assert!(out.contains("'''"));
    }

    #[test]
    fn test_sanitize_push_failure_stderr_truncates_long_input() {
        let long = "x".repeat(5000);
        let out = sanitize_push_failure_stderr(&long);
        assert!(out.chars().count() <= 4020); // 4000 + "[truncated]" overhead
        assert!(out.contains("[truncated]"));
    }

    #[test]
    fn test_redact_url_userinfo_removes_credentials() {
        let line = "remote: https://user:password@github.com/owner/repo.git";
        let out = redact_url_userinfo(line);
        assert!(!out.contains("user:password"));
        assert!(out.contains("[REDACTED]@github.com"));
    }

    #[test]
    fn test_redact_url_userinfo_leaves_plain_url_intact() {
        let line = "remote: https://github.com/owner/repo.git";
        let out = redact_url_userinfo(line);
        assert_eq!(out, line);
    }

    #[test]
    fn test_redact_url_userinfo_no_url() {
        let line = "error: failed to push some refs";
        let out = redact_url_userinfo(line);
        assert_eq!(out, line);
    }

    #[tokio::test]
    async fn test_invoke_ci_fix_reports_quota_as_ci_quota_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let backend = crate::agent::test_support::ScriptBackend::new(
            "echo 'You have hit your usage limit. Try again in 3 hours.' >&2; exit 1",
            false,
        );
        let events = tempfile::tempdir().unwrap();
        let err = invoke_ci_fix(
            &backend,
            events.path(),
            events.path(),
            "github.com",
            "minion/issue-1-M001",
            String::new(),
            CI_FIX_LIMITS.fix,
            0,
            OnQuota::DiscardOwnEdits,
            &ShutdownSignal::new(),
        )
        .await
        .unwrap_err();
        assert!(is_ci_quota_paused(&err), "{err:#}");
        assert!(crate::agent_quota::backend_paused_until(&backend).is_some());
    }

    /// A question the agent may ask ends the fix; one it may not ask is ignored.
    #[tokio::test]
    async fn test_ci_fix_question_is_reported() {
        let backend = crate::agent::test_support::ScriptBackend::new(
            r"printf '%s\n' 'say:Hm.\n<gru-question>\nA or B?\n</gru-question>'",
            false,
        );
        let events = tempfile::tempdir().unwrap();
        let interrupted = ShutdownSignal::new();
        let run = |left| {
            invoke_ci_fix(
                &backend,
                events.path(),
                events.path(),
                "github.com",
                "minion/issue-1-M001",
                String::new(),
                CI_FIX_LIMITS.fix,
                left,
                OnQuota::DiscardOwnEdits,
                &interrupted,
            )
        };
        let err = run(1).await.unwrap_err().context("CI fix");
        assert_eq!(ci_question(&err), Some("A or B?"));
        assert!(!is_ci_quota_paused(&err));
        assert_eq!(run(0).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_quota_interrupted_ci_fix_leaves_clean_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().join("gru")).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("f"), "base\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "base"]);

        // The agent edits a tracked file and creates an untracked one, then
        // runs out of quota. Both are dropped so the retry's sync can run.
        let script = format!(
            "echo edit >> '{}'; echo new > '{}'; echo 'usage limit reached' >&2; exit 1",
            repo.join("f").display(),
            repo.join("scratch.rs").display()
        );
        let backend = crate::agent::test_support::ScriptBackend::new(&script, false);
        let err = invoke_ci_fix(
            &backend,
            &repo,
            &tmp.path().join("events"),
            "github.com",
            "minion/issue-1-M001",
            String::new(),
            CI_FIX_LIMITS.fix,
            0,
            OnQuota::DiscardOwnEdits,
            &ShutdownSignal::new(),
        )
        .await
        .unwrap_err();
        assert!(is_ci_quota_paused(&err), "{err:#}");
        assert_eq!(std::fs::read_to_string(repo.join("f")).unwrap(), "base\n");
        assert!(!repo.join("scratch.rs").exists());

        // An untracked file from before the run makes the checkout not
        // clean: if the run stages it and stops, nothing is reset.
        std::fs::write(repo.join("draft.rs"), "keep me\n").unwrap();
        let script = format!(
            // Unset hook env (pre-commit sets GIT_INDEX_FILE) so `-C` picks the test repo.
            "unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE; git -C '{}' add draft.rs; \
             echo edit >> '{}'; echo 'usage limit reached' >&2; exit 1",
            repo.display(),
            repo.join("f").display()
        );
        let backend = crate::agent::test_support::ScriptBackend::new(&script, false);
        let err = invoke_ci_fix(
            &backend,
            &repo,
            &tmp.path().join("events"),
            "github.com",
            "minion/issue-1-M001",
            String::new(),
            CI_FIX_LIMITS.fix,
            0,
            OnQuota::DiscardOwnEdits,
            &ShutdownSignal::new(),
        )
        .await
        .unwrap_err();
        assert!(is_ci_quota_paused(&err), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(repo.join("draft.rs")).unwrap(),
            "keep me\n"
        );
    }

    #[tokio::test]
    async fn test_clean_checks_see_untracked_files_despite_config() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("f"), "base\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "base"]);
        git(&["config", "status.showUntrackedFiles", "no"]);
        assert!(is_checkout_clean(repo).await);
        assert!(crate::commands::rebase::check_clean_worktree(repo)
            .await
            .is_ok());

        // Hidden from a plain `git status` by the config, but not from the
        // checks that authorize `git clean`.
        std::fs::create_dir(repo.join("notes")).unwrap();
        std::fs::write(repo.join("notes/draft.md"), "keep\n").unwrap();
        assert!(!is_checkout_clean(repo).await);
        assert!(crate::commands::rebase::check_clean_worktree(repo)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_checkpoint_tracked_changes_commits_edits_and_keeps_new_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("f"), "base\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(repo.join("old.txt"), "existed before the run\n").unwrap();

        // Nothing to commit: a file from before the run doesn't count.
        let before = pre_run_state(repo).await.expect("tracked files clean");
        assert_eq!(
            checkpoint_tracked_changes(repo, "wip", &before)
                .await
                .unwrap(),
            Checkpoint::default()
        );
        assert_eq!(git(&["log", "-1", "--format=%s"]), "base");

        // A failing pre-commit hook doesn't block the checkpoint.
        let hook = repo.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        // Only new untracked files: reported, but nothing to commit.
        std::fs::write(repo.join("new.rs"), "added\n").unwrap();
        assert_eq!(
            checkpoint_tracked_changes(repo, "wip: new files only", &before)
                .await
                .unwrap(),
            Checkpoint {
                committed: vec![],
                untracked: vec!["new.rs".to_string()],
            }
        );
        assert_eq!(git(&["log", "-1", "--format=%s"]), "base");

        // Tracked edits are committed; untracked files stay out, even a
        // pre-existing one the run staged.
        std::fs::write(repo.join("f"), "fixed\n").unwrap();
        git(&["add", "old.txt"]);
        assert!(pre_run_state(repo).await.is_none(), "tracked edit pending");
        assert_eq!(
            checkpoint_tracked_changes(repo, "wip: interrupted", &before)
                .await
                .unwrap(),
            Checkpoint {
                committed: vec!["f".to_string()],
                untracked: vec!["new.rs".to_string()],
            }
        );
        assert_eq!(
            git(&["status", "--porcelain", "--untracked-files=all"]),
            "?? new.rs\n?? old.txt"
        );
        assert_eq!(git(&["log", "-1", "--format=%s"]), "wip: interrupted");
        assert_eq!(git(&["show", "--name-only", "--format=", "HEAD"]), "f");
        assert_eq!(git(&["show", "HEAD:f"]), "fixed");
    }

    /// Runs the CI fix loop in a [`fake_gh`](crate::github::fake_gh) child, on a
    /// clone of a local origin with the PR branch `b` checked out.
    #[cfg(unix)]
    struct FixLoop {
        tmp: tempfile::TempDir,
        repo: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl FixLoop {
        /// Re-runs `test` in a child where CI behaves as `ci` says (see `FAKE_CI`
        /// in the fake). `Err` has the `gh` calls the child made.
        fn start(test: &str, ci: &str) -> std::result::Result<Self, Vec<String>> {
            Self::start_with(test, ci, "")
        }

        /// [`start`](Self::start) with a value for `FAKE_ANNOTATIONS`.
        fn start_with(
            test: &str,
            ci: &str,
            annotations: &str,
        ) -> std::result::Result<Self, Vec<String>> {
            let path = std::env::var("PATH").unwrap();
            let env = [
                ("FAKE_PR", "7"),
                ("FAKE_CI", ci),
                ("FAKE_ANNOTATIONS", annotations),
                ("REAL_PATH", &path),
            ];
            let test = format!("ci::tests::{test}");
            if let Some(calls) = crate::github::fake_gh::run_in_child(&test, &env) {
                return Err(calls);
            }
            // The child runs only this test. The fake `gh` comes first.
            let real = std::env::var("REAL_PATH").unwrap();
            std::env::set_var("PATH", format!("{path}:{real}"));

            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            let fix_loop = Self { tmp, repo };
            std::fs::create_dir(&fix_loop.repo).unwrap();
            std::fs::create_dir(fix_loop.tmp.path().join("events")).unwrap();
            fix_loop.git(&["init", "-q", "--bare", "../origin.git"]);
            fix_loop.git(&["init", "-q", "-b", "main"]);
            for (key, value) in [
                ("user.name", "t"),
                ("user.email", "t@t"),
                ("commit.gpgsign", "false"),
            ] {
                fix_loop.git(&["config", key, value]);
            }
            fix_loop.git(&["remote", "add", "origin", "../origin.git"]);
            fix_loop.commit("f", "base");
            fix_loop.git(&["checkout", "-q", "-b", "b"]);
            fix_loop.commit("f", "pr");
            fix_loop.git(&["push", "-q", "origin", "b"]);
            // `main` changes the same line, so merging it conflicts.
            fix_loop.git(&["checkout", "-q", "main"]);
            fix_loop.commit("f", "main");
            fix_loop.git(&["checkout", "-q", "b"]);
            Ok(fix_loop)
        }

        fn git(&self, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn commit(&self, file: &str, content: &str) {
            std::fs::write(self.repo.join(file), format!("{content}\n")).unwrap();
            self.git(&["add", file]);
            self.git(&["commit", "-qm", content]);
        }

        /// Runs the loop. The agent's n-th run executes `runs[n - 1]` in the
        /// checkout, where `hang` keeps it going until its time is up.
        async fn run(&self, runs: &[&str]) -> Result<bool> {
            self.run_until(runs, &ShutdownSignal::new()).await
        }

        /// [`run`](Self::run) with the signal that Ctrl-C triggers.
        async fn run_until(&self, runs: &[&str], interrupted: &ShutdownSignal) -> Result<bool> {
            self.run_from(&mut 0, runs, interrupted).await
        }

        /// [`run_until`](Self::run_until) after `fix_runs` earlier fix runs.
        async fn run_from(
            &self,
            fix_runs: &mut u32,
            runs: &[&str],
            interrupted: &ShutdownSignal,
        ) -> Result<bool> {
            let cases: String = runs
                .iter()
                .enumerate()
                .map(|(i, run)| format!("{}) {run} ;;\n", i + 1))
                .collect();
            let script = format!(
                "cd '{}' || exit 9\n\
                 hang() {{ while :; do echo busy; sleep 0.1; done; }}\n\
                 n=1; while [ -e ../prompt.$n ]; do n=$((n + 1)); done\n\
                 printf '%s' \"$PROMPT\" > ../prompt.$n\n\
                 case $n in\n{cases}esac",
                self.repo.display()
            );
            let backend = crate::agent::test_support::ScriptBackend::new(&script, false);
            // Only runs that hang have to hit their limit: the fix, and also the
            // follow-up if two of them hang. The others, and what a run does before
            // it hangs, need time to finish on a busy machine.
            let hanging = runs.iter().filter(|run| run.contains("hang")).count();
            let limits = CiFixLimits {
                fix: Duration::from_secs(if hanging > 0 { 5 } else { 120 }),
                follow_up: Duration::from_secs(if hanging > 1 { 1 } else { 120 }),
                post_push_delay: Duration::ZERO,
            };
            monitor_and_fix_ci_within(
                limits,
                &backend,
                "github.com",
                "o",
                "r",
                7,
                "b",
                &self.repo,
                &self.tmp.path().join("events"),
                "M001",
                0,
                fix_runs,
                interrupted,
            )
            .await
        }

        /// The prompt of the agent's `n`-th run, if there was one.
        fn prompt(&self, n: usize) -> Option<String> {
            std::fs::read_to_string(self.tmp.path().join(format!("prompt.{n}"))).ok()
        }

        /// `format` of the commit at the tip of the PR branch on origin.
        fn pushed(&self, format: &str) -> String {
            self.git(&["fetch", "-q", "origin", "b"]);
            self.git(&["log", "-1", &format!("--format={format}"), "FETCH_HEAD"])
        }
    }

    /// The escalation comment in `calls`; there must be exactly one.
    #[cfg(unix)]
    fn escalation(calls: &[String]) -> &str {
        let comments: Vec<_> = calls.iter().filter(|c| c.contains("pr comment")).collect();
        assert_eq!(comments.len(), 1, "{calls:#?}");
        comments[0]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timed_out_fix_with_uncommitted_changes_is_finished_and_pushed() {
        let test = "test_timed_out_fix_with_uncommitted_changes_is_finished_and_pushed";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        let passed = l.run(&["echo fixed > f; hang", "git commit -qam finished"]);
        assert!(passed.await.unwrap());
        assert_eq!(l.pushed("%s"), "finished");
        assert_eq!(l.git(&["show", "FETCH_HEAD:f"]), "fixed");
        let prompt = l.prompt(2).unwrap();
        assert!(prompt.contains(" M f"), "{prompt}");
        // The check's output: this agent doesn't know what the first one saw.
        assert!(prompt.contains("tests ran"), "{prompt}");
        assert!(prompt.contains("do not push"), "{prompt}");
        assert!(l.prompt(3).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timed_out_fix_with_merge_in_progress_is_finished_and_pushed() {
        let test = "test_timed_out_fix_with_merge_in_progress_is_finished_and_pushed";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        let passed = l.run(&[
            "echo x > g; git add g; git commit -qm fix; git merge main; echo both > f; git add f; hang",
            "git commit -qm merged",
        ]);
        assert!(passed.await.unwrap());
        assert_eq!(l.pushed("%s"), "merged");
        assert_eq!(l.pushed("%P").split(' ').count(), 2);
        let prompt = l.prompt(2).unwrap();
        assert!(prompt.contains("A merge is in progress"), "{prompt}");
        assert!(prompt.contains("new commits"), "{prompt}");
    }

    /// Both fix runs happen, and CI is checked after the last push.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_agent_gets_two_fix_runs_before_escalation() {
        let l = match FixLoop::start("test_agent_gets_two_fix_runs_before_escalation", "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("**2/2** attempts"), "{comment}");
                assert!(comment.contains("### Failed Checks"), "{comment}");
                assert!(!comment.contains("Work left"), "{comment}");
                assert_eq!(calls.iter().filter(|c| c.contains(" sha=")).count(), 3);
                return;
            }
        };
        let run = "echo $n > g; git add g; git commit -qm fix$n";
        assert!(!l.run(&[run, run, run]).await.unwrap());
        assert_eq!(l.pushed("%s"), "fix2");
        assert!(l.prompt(3).is_none());
    }

    #[test]
    fn test_parse_billing_refusal() {
        let parse = |message: &str| {
            let json = serde_json::json!([
                {"message": null},
                {"message": "Process completed with exit code 1."},
                {"message": message},
            ]);
            parse_billing_refusal(&json.to_string()).unwrap()
        };
        for refusal in [
            "The job was not started because recent account payments have failed or your spending \
             limit needs to be increased.",
            "The job was not started because your account is locked due to a billing issue.",
            "The job was not started because an Actions budget is preventing further use.",
        ] {
            assert_eq!(parse(refusal).as_deref(), Some(refusal));
        }
        for other in [
            "The job was not started because no runner took it.",
            "test failed: expected 'The job was not started because of billing'",
        ] {
            assert_eq!(parse(other), None);
        }
        assert_eq!(parse_billing_refusal("[]").unwrap(), None);
        assert!(parse_billing_refusal("").is_err());
    }

    /// Each has its own retries, so an outage would hold up the fix for long.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_unreadable_annotations_are_not_all_tried() {
        use crate::github::fake_gh::{count, run_in_child};
        let test = "ci::tests::test_unreadable_annotations_are_not_all_tried";
        if let Some(calls) = run_in_child(test, &[("FAKE_ANNOTATIONS", "fail")]) {
            assert_eq!(count(&calls, "/annotations"), 2, "{calls:#?}");
            return;
        }
        let checks: Vec<_> = (1..=5)
            .map(|id| CheckRun {
                id: Some(id),
                ..make_check("test", CheckStatus::Completed, None)
            })
            .collect();
        let found = find_refusal("github.com", "o", "r", &checks).await;
        assert!(found.is_err());
    }

    /// Even with another check that really failed, which comes first here.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_refused_job_starts_no_agent() {
        let l = match FixLoop::start("test_refused_job_starts_no_agent", "refused") {
            Ok(l) => l,
            Err(calls) => {
                let changes = calls.iter().any(|c| {
                    c.contains("pr comment")
                        || c.contains("rerun")
                        || c.contains("rerequest")
                        || c.contains("-label")
                });
                assert!(!changes, "{calls:#?}");
                return;
            }
        };
        let err = l.run(&["exit 0"]).await.unwrap_err();
        let refusal = ci_refused(&err).unwrap();
        assert_eq!(refusal.check, "test");
        assert!(refusal.message.contains("recent account payments"));
        assert!(l.prompt(1).is_none());
    }

    /// The other check stays pending, so waiting for it would end in a timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_refusal_is_noticed_while_other_checks_run() {
        let test = "test_refusal_is_noticed_while_other_checks_run";
        let Ok(l) = FixLoop::start(test, "refused_early") else {
            return;
        };
        let started = std::time::Instant::now();
        let err = l.run(&["exit 0"]).await.unwrap_err();
        assert!(ci_refused(&err).is_some(), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(CI_COMPLETION_TIMEOUT_SECS));
        assert!(l.prompt(1).is_none());
        let looked = look_at_pr_checks("github.com", "o", "r", 7).await.unwrap();
        assert!(matches!(looked, PrChecks::Refused(_)), "{looked:?}");
    }

    /// A refusal after the first fix was pushed leaves one more run.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_fix_runs_are_counted_across_refusals() {
        let l = match FixLoop::start("test_fix_runs_are_counted_across_refusals", "fail") {
            Ok(l) => l,
            Err(calls) => {
                assert!(escalation(&calls).contains("**2/2** attempts"));
                return;
            }
        };
        let mut fix_runs = 1;
        let runs = ["exit 0", "exit 0"];
        let signal = ShutdownSignal::new();
        let fixed = l.run_from(&mut fix_runs, &runs, &signal).await;
        assert!(!fixed.unwrap());
        assert_eq!(fix_runs, 2);
        assert!(l.prompt(1).is_some() && l.prompt(2).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unreadable_annotations_mean_an_ordinary_failure() {
        let test = "test_unreadable_annotations_mean_an_ordinary_failure";
        let l = match FixLoop::start_with(test, "refused", "fail") {
            Ok(l) => l,
            Err(calls) => {
                assert!(escalation(&calls).contains("**2/2** attempts"));
                return;
            }
        };
        assert!(!l.run(&["exit 0", "exit 0"]).await.unwrap());
        assert!(l.prompt(2).is_some());
    }

    /// A run without commits counts, and the next one hears about its changes.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_fix_runs_without_commits_count() {
        let l = match FixLoop::start("test_fix_runs_without_commits_count", "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("**2/2** attempts"), "{comment}");
                assert!(comment.contains("It has uncommitted work"), "{comment}");
                return;
            }
        };
        assert!(!l.run(&["echo x > f; exit 1", "exit 0"]).await.unwrap());
        assert!(!l.prompt(1).unwrap().contains("## Uncommitted changes"));
        assert!(l.prompt(2).unwrap().contains("## Uncommitted changes"));
        assert!(l.prompt(3).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_failed_follow_up_reports_uncommitted_work_and_keeps_it() {
        let test = "test_failed_follow_up_reports_uncommitted_work_and_keeps_it";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("**1/2** attempts"), "{comment}");
                assert!(comment.contains("exited with code 1"), "{comment}");
                assert!(comment.contains("It has uncommitted work"), "{comment}");
                assert!(comment.contains("/repo`"), "{comment}");
                assert!(!comment.contains("been pushed"), "{comment}");
                return;
            }
        };
        assert!(!l.run(&["echo half > f; hang", "exit 1"]).await.unwrap());
        assert_eq!(l.git(&["diff", "--name-only"]), "f");
        assert_eq!(l.pushed("%s"), "pr");
        assert!(l.prompt(3).is_none());
    }

    /// With commits that aren't on the PR, monitoring has to stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_failed_follow_up_reports_unfinished_merge_and_keeps_it() {
        let test = "test_failed_follow_up_reports_unfinished_merge_and_keeps_it";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("an unfinished merge"), "{comment}");
                assert!(comment.contains("haven't been pushed"), "{comment}");
                assert!(!comment.contains("not syncing"), "{comment}");
                return;
            }
        };
        let first = "echo x > g; git add g; git commit -qm fix; git merge main; hang";
        let err = l.run(&[first, "hang"]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert!(l.repo.join(".git/MERGE_HEAD").exists());
        assert_eq!(l.pushed("%s"), "pr");
    }

    /// A quota stop keeps the work of the follow-up and of the fix before it, and
    /// the next call finishes both before it pushes anything.
    #[cfg(unix)]
    async fn check_quota_stop_of_follow_up(l: &FixLoop, runs: &[&str]) {
        let marker = l.tmp.path().join("events");
        let err = l.run(runs).await.unwrap_err();
        assert!(is_ci_quota_paused(&err), "{err:#}");
        assert_eq!(l.pushed("%s"), "pr");
        assert!(is_follow_up_pending(&marker));

        assert!(l.run(runs).await.unwrap());
        assert!(!is_follow_up_pending(&marker));
        assert!(l.prompt(3).unwrap().contains("## Unfinished work"));
        assert!(l.prompt(4).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_quota_stop_of_follow_up_keeps_its_edits() {
        let test = "test_quota_stop_of_follow_up_keeps_its_edits";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        // The follow-up starts with a clean checkout: there is only a commit.
        let first = "echo x > g; git add g; git commit -qm part; hang";
        let second = "echo half > f; echo 'usage limit reached' >&2; exit 1";
        check_quota_stop_of_follow_up(&l, &[first, second, "git commit -qam rest"]).await;
        assert_eq!(l.pushed("%s"), "rest");
        assert_eq!(l.git(&["show", "FETCH_HEAD:f"]), "half");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_quota_stop_of_follow_up_keeps_a_merge() {
        let test = "test_quota_stop_of_follow_up_keeps_a_merge";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        let quota = "echo 'usage limit reached' >&2; exit 1";
        let last = "echo both > f; git add f; git commit -qm merged";
        check_quota_stop_of_follow_up(&l, &["git merge main; hang", quota, last]).await;
        assert_eq!(l.pushed("%s"), "merged");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unreadable_follow_up_record_escalates() {
        let test = "test_unreadable_follow_up_record_escalates";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                assert!(escalation(&calls).contains("couldn't read its record"));
                return;
            }
        };
        let minion_dir = l.tmp.path().join("events");
        std::fs::write(minion_dir.join(FOLLOW_UP_MARKER), "{").unwrap();
        l.commit("g", "unchecked");
        let err = l.run(&[]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert_eq!(l.pushed("%s"), "pr");
        assert!(!is_follow_up_pending(&minion_dir));
    }

    /// Edits of the first fix run stay the agent's own in the second one.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_follow_up_must_finish_edits_of_an_earlier_fix_run() {
        let test = "test_follow_up_must_finish_edits_of_an_earlier_fix_run";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("**2/2** attempts"), "{comment}");
                assert!(comment.contains("didn't finish the work"), "{comment}");
                return;
            }
        };
        let second = "echo x > g; git add g; git commit -qm part; hang";
        let runs = ["echo half > f; exit 1", second, "exit 0"];
        let err = l.run(&runs).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert_eq!(l.pushed("%s"), "pr");
    }

    /// During a rebase, HEAD can be on a pushed commit while the branch isn't.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_unfinished_rebase_counts_as_unpushed_commits() {
        let test = "test_unfinished_rebase_counts_as_unpushed_commits";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("an unfinished rebase"), "{comment}");
                assert!(comment.contains("possibly commits"), "{comment}");
                return;
            }
        };
        let pushed = l.git(&["rev-parse", "HEAD"]);
        let first = "echo x > g; git add g; git commit -qm fix; git rebase -x false HEAD~2; hang";
        let err = l.run(&[first, "exit 1"]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert_eq!(l.git(&["rev-parse", "HEAD"]), pushed);
        assert_eq!(l.git(&["log", "-1", "--format=%s", "b"]), "fix");
    }

    /// Without knowing what was there before, the agent isn't started.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_fix_run_if_the_worktree_cannot_be_checked() {
        let test = "test_no_fix_run_if_the_worktree_cannot_be_checked";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        // `git diff` fails with this, but `git fetch` doesn't.
        l.git(&["config", "diff.algorithm", "broken"]);
        let err = l.run(&["exit 0"]).await.unwrap_err();
        assert!(format!("{err:#}").contains("before the CI fix"), "{err:#}");
        assert!(l.prompt(1).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_failed_check_after_a_timeout_escalates() {
        let test = "test_failed_check_after_a_timeout_escalates";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("couldn't check what it left"), "{comment}");
                assert!(comment.contains("/repo`"), "{comment}");
                return;
            }
        };
        let run =
            "echo x > g; git add g; git commit -qm part; git config diff.algorithm broken; hang";
        let err = l.run(&[run]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert!(l.prompt(2).is_none());
        l.git(&["config", "--unset", "diff.algorithm"]);
        assert_eq!(l.pushed("%s"), "pr");
    }

    /// The comment about a refused push says where the commits are.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_refused_push_reports_the_commits_left() {
        use std::os::unix::fs::PermissionsExt;
        let test = "test_refused_push_reports_the_commits_left";
        let l = match FixLoop::start(test, "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(
                    comment.contains("It has commits that haven't been pushed to `b`"),
                    "{comment}"
                );
                assert!(comment.contains("/repo`"), "{comment}");
                return;
            }
        };
        let hooks = l.tmp.path().join("origin.git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-receive");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = "echo x > g; git add g; git commit -qm fix";
        let err = l.run(&[run]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
    }

    /// Ctrl-C while CI is running ends the wait, and no agent is started.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_interrupt_while_waiting_for_ci() {
        let l = match FixLoop::start("test_interrupt_while_waiting_for_ci", "pending") {
            Ok(l) => l,
            Err(calls) => {
                assert!(calls.iter().any(|c| c.contains(" sha=")), "{calls:#?}");
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        let interrupted = ShutdownSignal::new();
        let press_ctrl_c = async {
            // Once Gru has asked about CI, however long that takes.
            let log = std::env::var("GRU_FAKE_GH_LOG").unwrap();
            while !std::fs::read_to_string(&log).is_ok_and(|calls| calls.contains(" sha=")) {
                sleep(Duration::from_millis(50)).await;
            }
            interrupted.trigger();
        };
        let (result, ()) = tokio::join!(l.run_until(&["exit 0"], &interrupted), press_ctrl_c);
        let err = result.unwrap_err();
        assert!(is_ci_interrupted(&err), "{err:#}");
        assert!(l.prompt(1).is_none());
    }

    #[tokio::test]
    async fn test_no_agent_is_started_after_an_interrupt() {
        let backend = crate::agent::test_support::ScriptBackend::new("exit 0", false);
        let dir = tempfile::tempdir().unwrap();
        let interrupted = ShutdownSignal::new();
        interrupted.trigger();
        let err = invoke_ci_fix(
            &backend,
            dir.path(),
            dir.path(),
            "github.com",
            "b",
            String::new(),
            CI_FIX_LIMITS.fix,
            0,
            OnQuota::Keep,
            &interrupted,
        )
        .await
        .unwrap_err();
        assert!(is_ci_interrupted(&err), "{err:#}");
    }

    #[tokio::test]
    async fn test_leftover_work_compares_each_file_with_its_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        let write = |file: &str, text: &str| std::fs::write(repo.join(file), text).unwrap();
        git(&["init", "-q"]);
        write("a", "base\n");
        write("b", "base\n");
        git(&["add", "a", "b"]);
        git(&["commit", "-qm", "base"]);

        // Committing one of two earlier edits leaves the other as it was.
        write("a", "edit\n");
        write("b", "edit\n");
        let baseline = LeftoverWork::find(repo, "").await.unwrap();
        git(&["commit", "-qm", "a", "a"]);
        let left = LeftoverWork::find(repo, "").await.unwrap();
        assert_eq!(left.files.len(), 1);
        assert!(!left.is_unfinished(&baseline));
        write("b", "another edit\n");
        let left = LeftoverWork::find(repo, "").await.unwrap();
        assert!(left.is_unfinished(&baseline));
        git(&["checkout", "-q", "b"]);

        // A staged change counts even if the working copy equals HEAD.
        let stage = |text: &str| {
            write("a", text);
            git(&["add", "a"]);
            write("a", "edit\n");
        };
        stage("staged\n");
        let baseline = LeftoverWork::find(repo, "").await.unwrap();
        assert!(!baseline.is_unfinished(&baseline));
        stage("restaged\n");
        let left = LeftoverWork::find(repo, "").await.unwrap();
        assert_eq!(left.changes, baseline.changes);
        assert!(left.is_unfinished(&baseline));
    }

    /// Ctrl-C ends the agent; the loop must not start it again.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_interrupted_fix_run_is_the_last() {
        let l = match FixLoop::start("test_interrupted_fix_run_is_the_last", "fail") {
            Ok(l) => l,
            Err(calls) => {
                assert!(escalation(&calls).contains("**1/2** attempts"));
                return;
            }
        };
        assert!(!l.run(&["kill -INT $$; sleep 5"]).await.unwrap());
        assert!(l.prompt(2).is_none());
    }

    /// Ctrl-C during a run that then times out: no follow-up either.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_follow_up_after_interrupt() {
        let l = match FixLoop::start("test_no_follow_up_after_interrupt", "fail") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("**1/2** attempts"), "{comment}");
                assert!(comment.contains("It has uncommitted work"), "{comment}");
                return;
            }
        };
        let interrupted = ShutdownSignal::new();
        let press_ctrl_c = async {
            while l.prompt(1).is_none() {
                sleep(Duration::from_millis(20)).await;
            }
            interrupted.trigger();
        };
        let runs = ["echo half > f; hang"];
        let (passed, ()) = tokio::join!(l.run_until(&runs, &interrupted), press_ctrl_c);
        assert!(!passed.unwrap());
        assert!(l.prompt(2).is_none());
    }

    /// A follow-up that ends normally but leaves changes didn't finish the work,
    /// so its commits aren't pushed without them.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_follow_up_that_leaves_changes_escalates() {
        let test = "test_follow_up_that_leaves_changes_escalates";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("didn't finish the work"), "{comment}");
                assert!(comment.contains("haven't been pushed"), "{comment}");
                return;
            }
        };
        let first = "echo half > f; echo x > g; git add g; hang";
        let err = l.run(&[first, "git commit -qm part"]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert_eq!(l.git(&["diff", "--name-only"]), "f");
        assert_eq!(l.pushed("%s"), "pr");
    }

    /// Someone else's edits from before the fix aren't work it left behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_earlier_changes_do_not_count_as_leftover_work() {
        let test = "test_earlier_changes_do_not_count_as_leftover_work";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                assert!(
                    !calls.iter().any(|c| c.contains("pr comment")),
                    "{calls:#?}"
                );
                return;
            }
        };
        std::fs::write(l.repo.join("f"), "someone's edit\n").unwrap();
        // The first run leaves nothing new, so the second one is a full fix run.
        let second = "echo x > g; git add g; git commit -qm fix";
        assert!(l.run(&["hang", second]).await.unwrap());
        assert!(l.prompt(2).unwrap().contains("(attempt 2/2)"));
        assert_eq!(l.pushed("%s"), "fix");
        assert_eq!(l.git(&["diff", "--name-only"]), "f");
    }

    #[test]
    fn test_follow_up_prompt_aborts_a_rebase() {
        let left = LeftoverWork {
            operation: Some("rebase".to_string()),
            ..Default::default()
        };
        let before = LeftoverWork::default();
        let prompt = follow_up_prompt(&left, &before, &[], "abc", Path::new("/nonexistent"));
        assert!(prompt.contains("A rebase is in progress"), "{prompt}");
        assert!(prompt.contains("abort a rebase"), "{prompt}");
    }

    /// Commits of an interrupted run aren't pushed without its uncommitted changes.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_interrupted_fix_run_does_not_push_part_of_its_work() {
        let test = "test_interrupted_fix_run_does_not_push_part_of_its_work";
        let l = match FixLoop::start(test, "fail_first") {
            Ok(l) => l,
            Err(calls) => {
                let comment = escalation(&calls);
                assert!(comment.contains("it was interrupted"), "{comment}");
                assert!(comment.contains("haven't been pushed"), "{comment}");
                assert!(comment.contains("It has uncommitted work"), "{comment}");
                return;
            }
        };
        let run = "echo x > g; git add g; git commit -qm part; echo half > f; exit 130";
        let err = l.run(&[run]).await.unwrap_err();
        assert!(is_ci_push_refused(&err), "{err:#}");
        assert_eq!(l.pushed("%s"), "pr");
        assert_eq!(l.git(&["diff", "--name-only"]), "f");
        assert!(l.prompt(2).is_none());
    }
}
