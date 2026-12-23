use std::path::PathBuf;
use std::process::ExitStatus;
use uuid::Uuid;

/// Options for the `gru do` (fix) command.
pub struct FixOptions {
    pub timeout: Option<String>,
    pub review_timeout: Option<String>,
    pub monitor_timeout: Option<String>,
    pub quiet: bool,
    pub force_new: bool,
    /// Explicit `--agent` value. `None` means resolve from config for the
    /// target repo (`[repos."<spec>"] agent`, then `[github_hosts.<name>]
    /// agent`, then `[agent] default`) once the issue is identified; `handle_fix` then fills it in so the worker
    /// receives the resolved name.
    pub agent: Option<String>,
    pub no_watch: bool,
    pub auto_merge: bool,
    /// Detach immediately after spawning background worker (don't follow logs).
    pub detach: bool,
    /// Pause to review the assembled prompt before launching the agent.
    pub discuss: bool,
    /// Skip dependency checking entirely.
    pub ignore_deps: bool,
    /// Tell the Minion not to ask questions, and ignore any it asks. Also set
    /// by `handle_fix` when the config turns questions off for the repo.
    pub no_questions: bool,
    /// Internal: run as background worker for a previously-registered minion.
    /// Value is the minion ID to look up in the registry.
    pub worker: Option<String>,
}

/// Maximum number of agent re-invocation rounds per feedback type (reviews and issue comments).
/// Each feedback type tracks its own counter independently, so the effective cap per session
/// is `MAX_REVIEW_ROUNDS` rounds of formal reviews PLUS `MAX_REVIEW_ROUNDS` rounds of issue
/// comments. After the limit is reached for a type, additional feedback of that type requires
/// manual handling.
pub(crate) const MAX_REVIEW_ROUNDS: usize = 5;

/// Maximum number of auto-rebase attempts per monitoring session
/// After this limit, the minion escalates via PR comment
pub(crate) const MAX_REBASE_ATTEMPTS: usize = 2;

/// Result of resolving an issue argument into validated context.
///
/// `issue_num` is `Some(n)` when the minion is working on a GitHub issue (e.g., `gru do`),
/// and `None` for ad-hoc operations without a linked issue (e.g., `gru prompt --pr`, `gru review`).
/// GitHub API calls that require an issue number (label updates, comments) are skipped when `None`.
pub(crate) struct IssueContext {
    pub(crate) owner: String,
    pub(crate) repo: String,
    /// GitHub hostname (e.g., "github.com" or "ghe.example.com")
    pub(crate) host: String,
    /// GitHub issue number, or `None` for operations without a linked issue.
    pub(crate) issue_num: Option<u64>,
    /// Fetched issue details: (title, body, labels). None if fetch failed.
    pub(crate) details: Option<IssueDetails>,
}

/// Fetched issue metadata from GitHub.
pub(crate) struct IssueDetails {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

/// Result of setting up a worktree for a minion.
pub(crate) struct WorktreeContext {
    pub(crate) minion_id: String,
    pub(crate) branch_name: String,
    /// Top-level minion directory where metadata lives (events.jsonl, PR_DESCRIPTION.md, etc.)
    pub(crate) minion_dir: PathBuf,
    /// Git worktree checkout path (minion_dir/checkout for new layout, minion_dir for legacy)
    pub(crate) checkout_path: PathBuf,
    pub(crate) session_id: Uuid,
    /// Mirrors `MinionInfo::session_established` — see
    /// `minion_registry::is_session_established`.
    pub(crate) session_established: Option<bool>,
}

impl WorktreeContext {
    /// Adopts a backend-assigned session ID (already persisted to the
    /// registry by the stream runner) so later in-process agent calls, such
    /// as review responses during PR monitoring, use the real ID.
    pub(crate) fn adopt_captured_session_id(&mut self, session_id: &str) {
        match Uuid::parse_str(session_id) {
            Ok(id) => {
                self.session_id = id;
                self.session_established = Some(true);
            }
            Err(e) => log::warn!(
                "⚠️  Ignoring non-UUID backend session ID '{}' for {}: {}",
                session_id,
                self.minion_id,
                e
            ),
        }
    }
}

/// Result of running an agent session.
pub(crate) struct AgentResult {
    pub(crate) status: ExitStatus,
    /// Session ID the backend assigned during this run, if any.
    pub(crate) captured_session_id: Option<String>,
    /// Set when the run failed because the agent's usage quota is exhausted.
    pub(crate) quota: Option<crate::agent_quota::QuotaExhausted>,
    /// The question the agent ended a successful run with. In a result of
    /// `run_agent_phase` it means Gru posted the question and the Minion is
    /// waiting for an answer; questions Gru ignored are removed.
    pub(crate) question: Option<String>,
}

/// Result of checking for existing minions on an issue.
#[derive(Debug)]
pub(crate) enum ExistingMinionCheck {
    /// No existing minions found, proceed with new session.
    None,
    /// Found a stopped minion that can be resumed.
    Resumable(String, Box<crate::minion_registry::MinionInfo>),
    /// Found running minion(s), user shown options and should exit.
    AlreadyRunning,
}
