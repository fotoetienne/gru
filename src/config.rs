use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Configuration for a GitHub host (`[github_hosts.<name>]`): how to reach it,
/// and optional agent settings for every repo on it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct GhHostConfig {
    /// Hostname for GH_HOST, gh --hostname, and git remote matching
    pub(crate) host: String,
    /// Web UI URL (defaults to https://{host}). Only needed when the web UI
    /// is on a different domain than the git/API host.
    pub(crate) web_url: Option<String>,

    /// Agent for repos on this host. Overrides `[agent] default`; a repo's
    /// `[repos."<spec>"] agent` overrides this.
    pub(crate) agent: Option<String>,

    /// Like [`RepoConfig::review_agent`], for every repo on this host.
    pub(crate) review_agent: Option<String>,

    /// Like [`RepoConfig::questions`], for every repo on this host.
    pub(crate) questions: Option<bool>,
}

impl GhHostConfig {
    /// Keys of the agent settings, which host lookups ignore.
    const AGENT_KEYS: [&'static str; 3] = ["agent", "review_agent", "questions"];

    /// The other keys.
    const HOST_KEYS: [&'static str; 2] = ["host", "web_url"];

    fn agent_overrides(&self) -> AgentOverrides<'_> {
        AgentOverrides {
            agent: self.agent.as_deref(),
            review_agent: self.review_agent.as_deref(),
            questions: self.questions,
        }
    }
}

/// The agent settings that both `[repos."<spec>"]` and `[github_hosts.<name>]`
/// accept.
struct AgentOverrides<'a> {
    agent: Option<&'a str>,
    review_agent: Option<&'a str>,
    questions: Option<bool>,
}

/// Configuration for Gru Lab daemon mode
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct LabConfig {
    #[serde(default)]
    pub(crate) github_hosts: HashMap<String, GhHostConfig>,

    #[serde(default)]
    pub(crate) daemon: DaemonConfig,

    #[serde(default)]
    pub(crate) agent: AgentConfig,

    #[serde(default)]
    pub(crate) merge: MergeConfig,

    /// Per-repository settings (`[repos."<spec>"]` in TOML). Keys use the same
    /// formats as `daemon.repos`. An entry here never enrolls a repo into
    /// `gru lab` polling; it only overrides settings for that repo.
    #[serde(default)]
    pub(crate) repos: HashMap<String, RepoConfig>,

    /// Paths of the keys in the file that Gru doesn't know and ignored. Set by
    /// [`Self::load`] only.
    #[serde(skip)]
    pub(crate) unknown_keys: Vec<String>,
}

/// Deserializes a config and lists the full paths of the keys Gru doesn't know,
/// such as `daemon.max_slotz`. They aren't an error, because older versions
/// ignored them too, except in tables with `deny_unknown_fields`
/// (`[repos.*]` and `[agent.profiles.*]`), where deserializing fails.
pub(crate) fn deserialize_with_unknown_keys<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(LabConfig, Vec<String>), D::Error> {
    let mut unknown = Vec::new();
    let config = serde_ignored::deserialize(deserializer, |path| {
        let mut keys = Vec::new();
        collect_keys(&path, &mut keys);
        unknown.push(format_key_path(&keys));
    })?;
    Ok((config, unknown))
}

fn collect_keys(path: &serde_ignored::Path, keys: &mut Vec<String>) {
    use serde_ignored::Path;
    match path {
        Path::Root => {}
        Path::Seq { parent, index } => {
            collect_keys(parent, keys);
            keys.push(index.to_string());
        }
        Path::Map { parent, key } => {
            collect_keys(parent, keys);
            keys.push(key.clone());
        }
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => collect_keys(parent, keys),
    }
}

/// Joins keys as in TOML, quoting those that need it:
/// `repos."owner/repo".agent`. Credentials in a key are hidden (see [`redact`]).
pub(crate) fn format_key_path<S: AsRef<str>>(keys: &[S]) -> String {
    let keys: Vec<String> = keys
        .iter()
        .map(|key| {
            toml_edit::Key::new(key.as_ref())
                .display_repr()
                .into_owned()
        })
        .collect();
    redact(&keys.join("."))
}

/// Hides credentials in URLs and hostnames (`https://user:token@host`).
pub(crate) fn redact(text: &str) -> String {
    // After `://`, everything up to the `@` is a credential. Without a scheme,
    // the text may start with a quote that isn't part of it, but an apostrophe
    // further on is.
    static USER_INFO: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r#"(://)[^\s/]+@|[^\s/'"`]+(?:'+[^\s/'"`]+)*@"#).unwrap()
    });
    USER_INFO
        .replace_all(text, |found: &regex::Captures| match &found[0] {
            kept @ ("git@" | "://git@") => kept.to_string(),
            _ => format!("{}***@", found.get(1).map_or("", |m| m.as_str())),
        })
        .into_owned()
}

/// Per-repository overrides (`[repos."<spec>"]`).
///
/// Every field is optional and an empty table is valid on purpose: the key
/// alone still registers the repo's host (an exact-repo host hint) and takes
/// part in duplicate-key checks, and more per-repo fields can be added later
/// without a schema change.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepoConfig {
    /// Agent (built-in backend or `[agent.profiles.<name>]` profile) used for
    /// this repo when `--agent` isn't passed. Overrides the host's `agent` and
    /// `[agent] default`.
    pub(crate) agent: Option<String>,

    /// Agent used for this repo's automated self-reviews and merge-readiness
    /// judge. Overrides the host's and `[agent] review_agent`.
    #[serde(default)]
    pub(crate) review_agent: Option<String>,

    /// Whether Minions in this repo may ask questions on their issue or PR.
    /// Overrides the host's and `[agent] questions`.
    #[serde(default)]
    pub(crate) questions: Option<bool>,
}

impl RepoConfig {
    fn agent_overrides(&self) -> AgentOverrides<'_> {
        AgentOverrides {
            agent: self.agent.as_deref(),
            review_agent: self.review_agent.as_deref(),
            questions: self.questions,
        }
    }
}

/// Merge judge configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MergeConfig {
    /// Confidence threshold (1-10) for the merge-readiness judge.
    /// Only merge when the judge's confidence >= this value.
    #[serde(default = "default_confidence_threshold")]
    pub(crate) confidence_threshold: u8,

    /// How the judge acts on a repo's `MERGE_POLICY.md`. `enforce` (default)
    /// merges or escalates per the verdict; `observe` posts the hypothetical
    /// verdict once per head SHA and takes no merge or label action.
    #[serde(default)]
    pub(crate) policy_mode: PolicyMode,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            confidence_threshold: default_confidence_threshold(),
            policy_mode: PolicyMode::default(),
        }
    }
}

/// Merge policy mode (`[merge] policy_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PolicyMode {
    /// Act on the judge's verdict (merge or escalate).
    #[default]
    Enforce,
    /// Report the verdict the judge would have reached without acting on it.
    Observe,
}

fn default_confidence_threshold() -> u8 {
    8
}

fn default_questions() -> bool {
    true
}

/// Agent backend configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AgentConfig {
    /// Which agent backend to use by default (e.g., "claude")
    #[serde(default = "default_agent_name")]
    pub(crate) default: String,

    /// Claude-specific configuration ([agent.claude] in TOML)
    #[serde(default)]
    pub(crate) claude: ClaudeAgentConfig,

    /// Pi-specific configuration ([agent.pi] in TOML)
    #[serde(default)]
    pub(crate) pi: PiAgentConfig,

    /// Codex-specific configuration ([agent.codex] in TOML)
    #[serde(default)]
    pub(crate) codex: CodexAgentConfig,

    /// Antigravity-specific configuration ([agent.antigravity] in TOML)
    #[serde(default)]
    pub(crate) antigravity: AntigravityAgentConfig,

    /// Barehand-specific configuration ([agent.barehand] in TOML)
    #[serde(default)]
    pub(crate) barehand: BarehandAgentConfig,

    /// Named agent profiles (`[agent.profiles.<name>]` in TOML).
    ///
    /// Each profile selects a built-in `backend` and overrides a subset of
    /// that backend's `[agent.<backend>]` fields. Profile names can be used
    /// anywhere a built-in agent name is accepted (`[agent] default`,
    /// `--agent`). A `BTreeMap` keeps iteration (and therefore error
    /// messages and `gru stop` patterns) deterministic.
    #[serde(default)]
    pub(crate) profiles: BTreeMap<String, AgentProfileConfig>,

    /// Agent (built-in backend or profile) to use while another agent's
    /// usage quota is exhausted. `gru lab` claims new issues with it, and
    /// auxiliary runs for paused Minions (auto-rebase conflict resolution,
    /// CI fixes) use it. When unset, Lab waits for the quota to reset and
    /// auxiliary runs fall back to `claude`.
    #[serde(default)]
    pub(crate) quota_fallback: Option<String>,

    /// How long to pause an agent whose quota message gives no reset time.
    #[serde(default = "default_quota_pause_mins")]
    pub(crate) quota_default_pause_mins: u64,

    /// Whether Minions may pause their issue or PR to ask a question
    /// (`gru:waiting`). `gru do --no-questions` turns it off for one Minion.
    #[serde(default = "default_questions")]
    pub(crate) questions: bool,

    /// How long to wait for an answer to a question, on the issue or the PR,
    /// before the Minion goes ahead with its default.
    #[serde(default)]
    pub(crate) question_timeout: QuestionTimeout,

    /// Bots whose PR feedback is passed on to agents, besides Copilot's
    /// reviewer (see `feedback_trust.rs`), by account name.
    #[serde(default)]
    pub(crate) trusted_bots: Vec<String>,

    /// Agent (built-in backend or profile) for automated self-reviews and the
    /// merge-readiness judge. Unset means they use the usual agent resolution.
    #[serde(default)]
    pub(crate) review_agent: Option<String>,
}

/// `[agent] question_timeout`: a duration like `"30m"`, or `None` to wait
/// indefinitely (`0` or `"none"` in TOML).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawQuestionTimeout", into = "RawQuestionTimeout")]
pub(crate) struct QuestionTimeout(pub(crate) Option<Duration>);

impl Default for QuestionTimeout {
    fn default() -> Self {
        Self(Some(Duration::from_secs(30 * 60)))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "invalid question_timeout: use a duration like \"30m\", or 0 or \"none\""
)]
enum RawQuestionTimeout {
    Number(i64),
    Text(String),
}

impl TryFrom<RawQuestionTimeout> for QuestionTimeout {
    type Error = String;

    fn try_from(raw: RawQuestionTimeout) -> Result<Self, String> {
        let text = match raw {
            RawQuestionTimeout::Number(n) => n.to_string(),
            RawQuestionTimeout::Text(text) => text.trim().to_string(),
        };
        if text == "0" || text.eq_ignore_ascii_case("none") {
            return Ok(Self(None));
        }
        // A number without a unit could be meant as minutes or seconds.
        let has_unit = text.ends_with(['s', 'm', 'h']);
        let timeout = has_unit
            .then(|| crate::agent_runner::parse_timeout(&text).ok())
            .flatten()
            .ok_or_else(|| {
                format!(
                    "invalid question_timeout '{text}': use a duration like \"30m\" or \"2h\", \
                     or 0 or \"none\" to wait indefinitely"
                )
            })?;
        Ok(Self((!timeout.is_zero()).then_some(timeout)))
    }
}

impl From<QuestionTimeout> for RawQuestionTimeout {
    fn from(timeout: QuestionTimeout) -> Self {
        Self::Text(match timeout.0 {
            Some(timeout) => format!("{}s", timeout.as_secs()),
            None => "none".to_string(),
        })
    }
}

fn default_quota_pause_mins() -> u64 {
    crate::agent_quota::DEFAULT_QUOTA_PAUSE_MINS
}

impl AgentConfig {
    /// Every name accepted by `--agent` / `[agent] default`: the built-in
    /// backends followed by configured profile names (sorted).
    pub(crate) fn available_agent_names(&self) -> Vec<String> {
        crate::agent_registry::AVAILABLE_AGENTS
            .iter()
            .map(|s| s.to_string())
            .chain(self.profiles.keys().cloned())
            .collect()
    }
}

/// A named agent preset (`[agent.profiles.<name>]`).
///
/// Unset fields inherit from the base `[agent.<backend>]` table via
/// `profile.field.or(base.field)`, so a profile can override a base field
/// but cannot unset one. Backend-specific fields (`effort`, `thinking`,
/// `ci_fix_max_turns`, and the Barehand-only ones) are rejected on profiles whose `backend` doesn't use
/// them — see [`LabConfig::validate_agent`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentProfileConfig {
    /// Built-in backend this profile runs on (one of `AVAILABLE_AGENTS`).
    pub(crate) backend: String,

    /// Override the backend's CLI binary path.
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// Model to pass to the backend CLI.
    #[serde(default)]
    pub(crate) model: Option<String>,

    /// Reasoning effort (`antigravity`: one of `ANTIGRAVITY_EFFORT_LEVELS`;
    /// `barehand`: one of `BAREHAND_EFFORT_LEVELS`).
    #[serde(default)]
    pub(crate) effort: Option<String>,

    /// Thinking level (`pi` only; one of `PI_THINKING_LEVELS`).
    #[serde(default)]
    pub(crate) thinking: Option<String>,

    /// Maximum agent turns for CI fix invocations (`claude` only; `>= 1`).
    #[serde(default)]
    pub(crate) ci_fix_max_turns: Option<u32>,

    /// API provider (`barehand` only; one of `BAREHAND_PROVIDERS`).
    #[serde(default)]
    pub(crate) provider: Option<String>,

    /// Provider base URL (`barehand` only).
    #[serde(default)]
    pub(crate) api_base: Option<String>,

    /// Environment variable holding the API key (`barehand` only).
    #[serde(default)]
    pub(crate) api_key_env: Option<String>,

    /// Turn limit per run (`barehand` only; `>= 1`).
    #[serde(default)]
    pub(crate) max_turns: Option<u32>,

    /// Session cost limit in USD (`barehand` only; `> 0`).
    #[serde(default)]
    pub(crate) max_cost: Option<f64>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            default: default_agent_name(),
            claude: ClaudeAgentConfig::default(),
            pi: PiAgentConfig::default(),
            codex: CodexAgentConfig::default(),
            antigravity: AntigravityAgentConfig::default(),
            barehand: BarehandAgentConfig::default(),
            profiles: BTreeMap::new(),
            quota_fallback: None,
            quota_default_pause_mins: default_quota_pause_mins(),
            review_agent: None,
            questions: true,
            question_timeout: QuestionTimeout::default(),
            trusted_bots: Vec::new(),
        }
    }
}

/// Claude-specific agent configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct ClaudeAgentConfig {
    /// Override the binary path for Claude Code CLI
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// Maximum agent turns for CI fix invocations.
    /// `None` (the default) means no limit — the 20-minute wall-clock cap
    /// (`CI_FIX_TIMEOUT_SECS`) is the primary bound. Set to a positive value
    /// to impose an explicit turn limit (e.g., 50).
    #[serde(default)]
    pub(crate) ci_fix_max_turns: Option<u32>,

    /// Model to pass via `--model` (e.g. `"claude-opus-5-5"` or `"sonnet"`).
    /// `None` (the default) lets the Claude Code CLI pick its own default.
    #[serde(default)]
    pub(crate) model: Option<String>,
}

fn default_agent_name() -> String {
    "claude".to_string()
}

/// Thinking effort levels accepted by Pi's `--thinking` flag.
pub(crate) const PI_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Pi-specific agent configuration.
///
/// A `binary` override matters more for Pi than for Claude, since some
/// environments distribute Pi through a launcher at a non-standard path
/// rather than a plain `pi` on `$PATH`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct PiAgentConfig {
    /// Override the binary path for the Pi CLI.
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// Model to pass via `--model`. Supports Pi's `provider/id` format and
    /// the `:<thinking>` suffix (e.g. `anthropic/claude-sonnet-5:high`).
    #[serde(default)]
    pub(crate) model: Option<String>,

    /// Thinking effort to pass via `--thinking`. One of `PI_THINKING_LEVELS`.
    #[serde(default)]
    pub(crate) thinking: Option<String>,
}

/// Returns the `:<thinking>` suffix of a Pi model string when it names one of
/// `PI_THINKING_LEVELS` (e.g. `"anthropic/claude-sonnet-5:high"` → `"high"`).
fn pi_model_thinking_suffix(model: &str) -> Option<&str> {
    model
        .rsplit_once(':')
        .map(|(_, suffix)| suffix)
        .filter(|suffix| PI_THINKING_LEVELS.contains(suffix))
}

/// Codex-specific agent configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct CodexAgentConfig {
    /// Override the binary path for the Codex CLI.
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// Model to pass via `-m` (e.g. `"gpt-6-sol"`). `None` (the default)
    /// lets Codex use the default from its own `~/.codex/config.toml`.
    #[serde(default)]
    pub(crate) model: Option<String>,
}

/// Effort levels accepted by the Antigravity CLI's `--effort` flag.
pub(crate) const ANTIGRAVITY_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Antigravity-specific agent configuration (`agy` CLI).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct AntigravityAgentConfig {
    /// Override the binary path for the Antigravity CLI. `None` (the
    /// default) resolves `agy` via `$PATH`.
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// Model slug to pass via `--model` (see `agy models`, e.g.
    /// `"gemini-4-neon-high"`). `None` (the default) lets `agy` use its own
    /// default from `~/.gemini/antigravity-cli/settings.json`.
    #[serde(default)]
    pub(crate) model: Option<String>,

    /// Reasoning effort to pass via `--effort`. One of
    /// `ANTIGRAVITY_EFFORT_LEVELS`. `None` (the default) lets `agy` use its
    /// own default.
    #[serde(default)]
    pub(crate) effort: Option<String>,
}

/// Providers accepted by Barehand's `--provider` flag.
pub(crate) const BAREHAND_PROVIDERS: &[&str] = &["anthropic", "openai-chat", "openai-responses"];

/// Effort levels accepted by Barehand's `--effort` flag.
pub(crate) const BAREHAND_EFFORT_LEVELS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Barehand-specific agent configuration. Every field left at `None` uses the
/// value from Barehand's own `~/.barehand/config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct BarehandAgentConfig {
    /// Override the binary path for the Barehand CLI. `None` (the default)
    /// resolves `barehand` via `$PATH`.
    #[serde(default)]
    pub(crate) binary: Option<String>,

    /// API provider to pass via `--provider`. One of `BAREHAND_PROVIDERS`.
    #[serde(default)]
    pub(crate) provider: Option<String>,

    /// Model to pass via `--model` (e.g. `"claude-opus-5-5"`).
    #[serde(default)]
    pub(crate) model: Option<String>,

    /// Reasoning effort to pass via `--effort`. One of
    /// `BAREHAND_EFFORT_LEVELS`.
    #[serde(default)]
    pub(crate) effort: Option<String>,

    /// Provider base URL to pass via `--api-base`.
    #[serde(default)]
    pub(crate) api_base: Option<String>,

    /// Name of the environment variable holding the API key, passed via
    /// `--api-key-env`.
    #[serde(default)]
    pub(crate) api_key_env: Option<String>,

    /// Turn limit per run, passed via `--max-turns`. Not applied to fresh
    /// interactive sessions; saved in the session, so `gru attach` keeps it.
    #[serde(default)]
    pub(crate) max_turns: Option<u32>,

    /// Session cost limit in USD, passed via `--max-cost` like `max_turns`.
    /// Barehand counts the whole session, including runs before a resume.
    #[serde(default)]
    pub(crate) max_cost: Option<f64>,
}

impl BarehandAgentConfig {
    /// Checks every set field. `section` is the TOML table named in errors.
    fn validate(&self, section: &str) -> Result<()> {
        for (field, value) in [
            ("binary", &self.binary),
            ("model", &self.model),
            ("api_base", &self.api_base),
            ("api_key_env", &self.api_key_env),
        ] {
            if value.as_ref().is_some_and(|v| v.trim().is_empty()) {
                anyhow::bail!(
                    "{section}.{field} must not be empty. Remove the field to use \
                     the default."
                );
            }
        }
        for (field, value, allowed) in [
            ("provider", &self.provider, BAREHAND_PROVIDERS),
            ("effort", &self.effort, BAREHAND_EFFORT_LEVELS),
        ] {
            if let Some(value) = value {
                if !allowed.contains(&value.as_str()) {
                    anyhow::bail!(
                        "{section}.{field} must be one of: {}. Got '{value}'.",
                        allowed.join(", ")
                    );
                }
            }
        }
        if self.max_turns == Some(0) {
            anyhow::bail!("{section}.max_turns must be a positive integer (got 0).");
        }
        if let Some(cost) = self.max_cost {
            if !cost.is_finite() || cost <= 0.0 {
                anyhow::bail!("{section}.max_cost must be a positive number (got {cost}).");
            }
        }
        Ok(())
    }
}

/// Daemon configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DaemonConfig {
    /// Repositories to monitor for gru:todo issues
    #[serde(default)]
    pub(crate) repos: Vec<String>,

    /// Polling interval in seconds (default: 30s)
    #[serde(default = "default_poll_interval")]
    pub(crate) poll_interval_secs: u64,

    /// Maximum concurrent Minion slots (default: 2)
    #[serde(default = "default_max_slots")]
    pub(crate) max_slots: usize,

    /// Label to watch for issues (default: "gru:todo")
    #[serde(default = "default_label")]
    pub(crate) label: String,

    /// Maximum resume attempts before marking a Minion as failed (default: 3)
    #[serde(default = "default_max_resume_attempts")]
    pub(crate) max_resume_attempts: u32,

    /// Maximum failure retry attempts before giving up (default: 3, 0 = no failure retries).
    /// Continuation retries are always enabled regardless of this setting.
    #[serde(default = "default_max_retry_attempts")]
    pub(crate) max_retry_attempts: u32,

    /// Maximum backoff delay in seconds for failure retries (default: 300 = 5 minutes).
    #[serde(default = "default_max_retry_backoff_secs")]
    pub(crate) max_retry_backoff_secs: u64,

    /// Maximum poll interval in seconds for adaptive backoff (default: 300 = 5 minutes)
    #[serde(default = "default_poll_interval_max")]
    pub(crate) poll_interval_max_secs: u64,

    /// Hours before a stopped Minion with no archivable signal is auto-archived (default: 24).
    /// Applies to stopped Minions that have no PR and whose issue is still open (or has no issue).
    /// Set to 0 to disable TTL-based archiving.
    #[serde(default = "default_archive_ttl_hours")]
    pub(crate) archive_ttl_hours: u64,

    /// Whether the Lab deletes build output (ignored directories with a
    /// `CACHEDIR.TAG`, such as Cargo's `target/`) from a Minion's worktree once
    /// its PR has merged (default: true).
    #[serde(default = "default_clean_build_output")]
    pub(crate) clean_build_output: bool,

    /// Whether the Lab removes a Minion's worktree, local branch and registry
    /// entry once its PR has merged (default: true).
    #[serde(default = "default_clean_worktrees")]
    pub(crate) clean_worktrees: bool,

    /// Minutes after the merge before that happens (default: 60). Not waited for
    /// while the disk has less free space than `min_free_disk_gb`.
    #[serde(default = "default_clean_worktrees_grace_mins")]
    pub(crate) clean_worktrees_grace_mins: u64,

    /// The Lab starts and resumes no Minions while the disk that holds `~/.gru`
    /// has less free space than this, in GB (default: 10, 0 = no minimum).
    #[serde(default = "default_min_free_disk_gb")]
    pub(crate) min_free_disk_gb: u64,

    /// Compile jobs that the builds of all Minions on this machine share (default:
    /// number of CPU cores, 0 = no limits). Each test run gets half as many
    /// threads. See `build_jobs.rs`.
    #[serde(default = "default_build_jobs")]
    pub(crate) build_jobs: usize,

    /// Minutes an issue can be gru:in-progress without a live Minion before
    /// auto-recovery resets it to the configured daemon pickup label (`daemon.label`).
    /// Set to 0 to disable (recommended for multi-lab deployments where another
    /// machine may hold the issue). Default: 30 minutes.
    ///
    /// Note: the recovery scan runs every 5 minutes, so values smaller than 5
    /// are accepted but offer no finer detection granularity.
    ///
    /// Note: `updatedAt` is used as a proxy for when the issue was claimed.
    /// Any activity on the issue (including manual comments) will reset this
    /// clock and delay auto-recovery by the threshold duration.
    #[serde(default = "default_recovery_threshold_mins")]
    pub(crate) recovery_threshold_mins: u64,

    /// Auto-recovery escalation settings — tracks repeated resets and escalates
    /// to gru:blocked when an issue loops too many times.
    #[serde(default)]
    pub(crate) auto_recovery: AutoRecoveryConfig,

    /// Lab log file rotation and worker log retention.
    #[serde(default)]
    pub(crate) logs: LabLogsConfig,
}

/// Configuration for `~/.gru/state/logs/` (issue #986).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LabLogsConfig {
    /// Rotate `lab.log` when it reaches this size in megabytes. Default: 10.
    #[serde(default = "default_lab_log_max_size_mb")]
    pub(crate) lab_log_max_size_mb: u64,

    /// Number of lab log files to keep, counting `lab.log` itself
    /// (`lab.log`, `lab.log.1`, ...). Default: 5.
    #[serde(default = "default_lab_log_max_files")]
    pub(crate) lab_log_max_files: usize,

    /// On lab startup, delete per-Minion worker logs not modified in this many
    /// days. Logs of running Minions are never deleted. 0 disables pruning.
    /// Default: 30.
    #[serde(default = "default_minion_log_retention_days")]
    pub(crate) minion_log_retention_days: u64,

    /// Delete the event log of a Minion whose worktree the Lab removed this many
    /// days after it was moved to `~/.gru/archive/`. 0 keeps them. Default: 30.
    #[serde(default = "default_archived_log_retention_days")]
    pub(crate) archived_log_retention_days: u64,
}

impl Default for LabLogsConfig {
    fn default() -> Self {
        Self {
            lab_log_max_size_mb: default_lab_log_max_size_mb(),
            lab_log_max_files: default_lab_log_max_files(),
            minion_log_retention_days: default_minion_log_retention_days(),
            archived_log_retention_days: default_archived_log_retention_days(),
        }
    }
}

fn default_lab_log_max_size_mb() -> u64 {
    10
}

fn default_lab_log_max_files() -> usize {
    5
}

fn default_minion_log_retention_days() -> u64 {
    30
}

fn default_archived_log_retention_days() -> u64 {
    30
}

/// Configuration for auto-recovery escalation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AutoRecoveryConfig {
    /// Maximum number of times an issue can be auto-recovered within the tracking
    /// window. Once this many resets have already occurred, the next stuck
    /// detection is escalated to `gru:blocked` instead of performing another reset.
    /// Set to 0 to disable escalation (issues reset indefinitely). Default: 2
    /// (two resets are logged as "reset #1 of 2" and "reset #2 of 2"; the third
    /// stuck detection triggers escalation).
    #[serde(default = "default_auto_recovery_max_resets")]
    pub(crate) max_resets: u32,

    /// Sliding window in hours within which repeated resets are counted. Resets
    /// older than this window are forgotten. Default: 2 hours.
    #[serde(default = "default_auto_recovery_window_hours")]
    pub(crate) window_hours: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            poll_interval_secs: default_poll_interval(),
            max_slots: default_max_slots(),
            label: default_label(),
            max_resume_attempts: default_max_resume_attempts(),
            max_retry_attempts: default_max_retry_attempts(),
            max_retry_backoff_secs: default_max_retry_backoff_secs(),
            poll_interval_max_secs: default_poll_interval_max(),
            archive_ttl_hours: default_archive_ttl_hours(),
            clean_build_output: default_clean_build_output(),
            clean_worktrees: default_clean_worktrees(),
            clean_worktrees_grace_mins: default_clean_worktrees_grace_mins(),
            min_free_disk_gb: DEFAULT_MIN_FREE_DISK_GB,
            build_jobs: default_build_jobs(),
            recovery_threshold_mins: default_recovery_threshold_mins(),
            auto_recovery: AutoRecoveryConfig::default(),
            logs: LabLogsConfig::default(),
        }
    }
}

impl Default for AutoRecoveryConfig {
    fn default() -> Self {
        Self {
            max_resets: default_auto_recovery_max_resets(),
            window_hours: default_auto_recovery_window_hours(),
        }
    }
}

// Thread-local override for the config path in tests.
// When set, `try_load_config()` loads from this path instead of `~/.gru/config.toml`.
#[cfg(test)]
thread_local! {
    static TEST_CONFIG_PATH_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Sets a thread-local config path override for the current test.
///
/// While the returned guard is alive, `try_load_config()` on this thread
/// will load from the provided path instead of `~/.gru/config.toml`.
/// The override is automatically cleared when the guard is dropped.
#[cfg(test)]
pub(crate) fn set_test_config_path(path: PathBuf) -> TestConfigGuard {
    TEST_CONFIG_PATH_OVERRIDE.with(|cell| {
        *cell.borrow_mut() = Some(path);
    });
    TestConfigGuard { _private: () }
}

/// RAII guard that clears the thread-local config path override on drop.
#[cfg(test)]
pub(crate) struct TestConfigGuard {
    _private: (),
}

#[cfg(test)]
impl Drop for TestConfigGuard {
    fn drop(&mut self) {
        TEST_CONFIG_PATH_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

/// Try to load the config file, returning `None` when no config is usable.
///
/// Distinguishes two cases:
/// - The config file doesn't exist — returns `None` silently (normal for
///   users who never ran `gru init`).
/// - The config file exists but fails to parse or validate — logs a
///   `warn!` with the error and returns `None`. Callers fall back to
///   defaults rather than exiting, but the user sees why their configured
///   `[agent.*]` settings were ignored.
///
/// Host lookups go through [`load_host_registry`] / [`try_load_host_config`]
/// instead, which skip `[agent.*]` validation so a bad agent profile can't
/// silently drop `[github_hosts.*]` entries.
///
/// In test builds, checks for a thread-local path override set via
/// [`set_test_config_path`] before falling back to the default path.
///
/// Also honors the `GRU_CONFIG_PATH` env var (see
/// [`crate::labels::GRU_CONFIG_PATH_ENV`]) so that a `gru do`/`gru resume`
/// process spawned by `gru lab --config <path>` resolves agent settings
/// from the same config file lab used, instead of `~/.gru/config.toml`.
pub(crate) fn try_load_config() -> Option<LabConfig> {
    let path = current_config_path()?;
    load_or_warn(&path)
}

/// `daemon.build_jobs` from the current config file, read independently of
/// everything else, so a mistake elsewhere can't turn a disabled limit back on.
pub(crate) fn build_jobs() -> usize {
    let config = current_config_path().filter(|path| path.exists());
    let jobs = config.map(|path| LabConfig::load_build_jobs(&path));
    jobs.transpose()
        .unwrap_or_else(|e| {
            log::warn!("⚠️  {e:#}; using the default build_jobs");
            None
        })
        .flatten()
        .unwrap_or_else(default_build_jobs)
}

/// `[merge]` settings from the current config file, read independently of
/// every other section (see [`LabConfig::load_merge_config`]), so a mistake
/// elsewhere (e.g. an `[agent] default` naming a deleted profile) can't
/// discard a configured `policy_mode`. `Ok(None)` means no config file.
pub(crate) fn try_load_merge_config() -> Result<Option<MergeConfig>> {
    let Some(path) = current_config_path() else {
        return Ok(None);
    };
    // try_exists, not exists: a file whose metadata can't be read (e.g. a
    // parent directory without search permission) is an error, not "no
    // config", so the caller's observe fallback applies.
    if !path
        .try_exists()
        .with_context(|| format!("Failed to check config file {}", path.display()))?
    {
        return Ok(None);
    }
    LabConfig::load_merge_config(&path).map(Some)
}

/// Raw `[agent] default` from the current config file, read without
/// validation (see [`LabConfig::raw_agent_default`]).
pub(crate) fn try_raw_agent_default() -> Option<String> {
    LabConfig::raw_agent_default(&current_config_path()?)
}

/// Like [`try_load_config`], but returns the load error instead of logging
/// it.
///
/// `Ok(None)` means no config file exists. Used to read `[agent] default`;
/// resolving a specific agent name uses [`try_load_agent_config`].
pub(crate) fn try_load_config_strict() -> Result<Option<LabConfig>> {
    let Some(path) = current_config_path() else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    LabConfig::load_partial(&path).map(Some)
}

/// Whether new Minions in `(host, owner, repo)` may ask questions on their
/// issue. If the config can't be loaded they may not: the user may have turned
/// questions off, and a Minion that doesn't ask behaves as before.
pub(crate) fn questions_enabled((host, owner, repo): (&str, &str, &str)) -> bool {
    match try_load_config_strict() {
        Ok(Some(config)) => config.questions_for_repo(host, owner, repo),
        Ok(None) => true,
        Err(e) => {
            log::warn!("⚠️  Failed to load config.toml ({e:#}); Minions won't ask questions.");
            false
        }
    }
}

/// How long to wait for an answer to a question, for the PR monitor and for
/// telling people so. For questions on issues, `gru lab` uses the config it
/// started with. `None` to wait indefinitely, or if the config can't be loaded.
pub(crate) fn question_timeout() -> Option<Duration> {
    question_timeout_in(current_config_path())
}

/// What [`question_timeout`] is in a process that `gru lab` starts.
/// `lab_config`: the Lab's `--config`, if given.
pub(crate) fn question_timeout_in_worker(lab_config: Option<&Path>) -> Option<Duration> {
    question_timeout_in(resolve_config_path(lab_config.map(Into::into)))
}

fn question_timeout_in(path: Option<PathBuf>) -> Option<Duration> {
    let config = path
        .filter(|path| path.exists())
        .map(|path| LabConfig::load_partial(&path));
    match config.transpose() {
        Ok(Some(config)) => config.agent.question_timeout.0,
        Ok(None) => QuestionTimeout::default().0,
        Err(e) => {
            log::warn!("⚠️  Failed to load config.toml: {e:#}");
            None
        }
    }
}

/// The config file with `[agent] trusted_bots`: in a Lab (`lab_config` is set) the
/// one that it and the processes it starts use, else the current one.
fn trusted_bots_path(lab_config: Option<Option<&Path>>) -> Option<PathBuf> {
    match lab_config {
        Some(path) => resolve_config_path(path.map(Into::into)),
        None => current_config_path(),
    }
}

/// `[agent] trusted_bots` from [`trusted_bots_path`]. Read independently of every other setting, so that a mistake
/// elsewhere doesn't drop a bot's feedback. If the list itself can't be read or
/// the file is gone, for example because it is being edited, the last list that
/// could be read is used: feedback skipped in the meantime wouldn't be looked at
/// again.
pub(crate) fn trusted_bots() -> Vec<String> {
    let lab_config = crate::commands::lab::running_lab_config();
    let Some(path) = trusted_bots_path(lab_config.map(|path| path.map(PathBuf::as_path))) else {
        return Vec::new();
    };
    /// The last list read, and whether reading it has failed since.
    static LAST: std::sync::Mutex<(Vec<String>, bool)> = std::sync::Mutex::new((Vec::new(), false));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let loaded = if path.exists() {
        LabConfig::load_trusted_bots(&path)
    } else if last.0.is_empty() {
        // Most likely there is no config file at all.
        return Vec::new();
    } else {
        Err(anyhow::anyhow!("{} is gone", path.display()))
    };
    match loaded {
        Ok(bots) => *last = (bots, false),
        Err(e) => {
            if !std::mem::replace(&mut last.1, true) {
                log::warn!(
                    "⚠️  Failed to load [agent] trusted_bots, using the last known list ({}): {e:#}",
                    if last.0.is_empty() { "empty".to_string() } else { last.0.join(", ") }
                );
            }
        }
    }
    last.0.clone()
}

/// Loads config for resolving a specific agent name (explicit `--agent` or a
/// Minion's recorded agent), returning load errors like
/// [`try_load_config_strict`].
///
/// Unlike the strict loader, an `[agent] default` that names an unknown
/// agent (e.g. a deleted profile) is not an error here: it doesn't affect
/// resolving some other name, so it must not block resuming or attaching to
/// existing Minions. Every other `[agent.*]` rule is still enforced.
pub(crate) fn try_load_agent_config() -> Result<Option<LabConfig>> {
    let Some(path) = current_config_path() else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    LabConfig::load_for_agent_resolution(&path).map(Some)
}

/// Returns `true` if a config-load warning was already logged by this
/// process, marking it shown otherwise.
///
/// One flag is shared by every lenient loader: a single command runs many
/// config lookups, and one broken file should produce one warning, not one
/// per loader.
fn config_warning_already_shown() -> bool {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// Warnings about keys in `[github_hosts.<name>]` that Gru doesn't know, for
/// example a misspelled `agent`, without which the host's repos would silently
/// use `[agent] default`. Not an error, because older versions ignored them.
fn unknown_host_key_warnings(contents: &str) -> Vec<String> {
    let Ok(table) = toml::from_str::<toml::Table>(contents) else {
        return Vec::new();
    };
    let Some(hosts) = table.get("github_hosts").and_then(|h| h.as_table()) else {
        return Vec::new();
    };
    let known = [&GhHostConfig::HOST_KEYS[..], &GhHostConfig::AGENT_KEYS].concat();
    let mut warnings = Vec::new();
    for (name, host) in hosts {
        for key in host.as_table().into_iter().flat_map(|host| host.keys()) {
            if !known.contains(&key.as_str()) {
                warnings.push(format!(
                    "[github_hosts.{name}]: ignoring unknown key '{key}'. Known keys: {}",
                    known.join(", ")
                ));
            }
        }
    }
    warnings
}

/// Used up once the unknown host keys were logged, or are reported by the Lab
/// along with all others.
static UNKNOWN_HOST_KEYS: std::sync::Once = std::sync::Once::new();

/// Logs [`unknown_host_key_warnings`], once per process: a command loads the
/// config many times.
fn warn_unknown_host_keys(contents: &str) {
    UNKNOWN_HOST_KEYS.call_once(|| {
        for warning in unknown_host_key_warnings(contents) {
            log::warn!("⚠️  {warning}");
        }
    });
}

/// Lenient form of [`try_load_agent_config`]: logs a load error (once per
/// process) and returns `None`.
///
/// Used by helpers that read per-backend settings directly (configured
/// binaries for `gru stop` / `gru init`, the legacy `gru attach` fallback) so
/// a stale `[agent] default` doesn't make them ignore `[agent.<backend>]`
/// and profile binaries.
pub(crate) fn try_load_agent_config_lenient() -> Option<LabConfig> {
    match try_load_agent_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            if !config_warning_already_shown() {
                log::warn!(
                    "Failed to load config file: {:#}. Falling back to default \
                     [agent.*] settings until this is fixed.",
                    err
                );
            }
            None
        }
    }
}

/// Loads config for host/repo lookups, validating only `[github_hosts.*]`.
///
/// Skips `[agent.*]` validation so an invalid agent profile never causes
/// GHES users' `[github_hosts.*]` entries (or `daemon.repos` host hints) to
/// be dropped. Returns `None` (with a `warn!`) when the file is missing,
/// unparseable, or has invalid host entries.
pub(crate) fn try_load_host_config() -> Option<LabConfig> {
    let path = current_config_path()?;
    if !path.exists() {
        return None;
    }
    match LabConfig::load_hosts_only(&path) {
        Ok(cfg) => Some(cfg),
        Err(err) => {
            if config_warning_already_shown() {
                return None;
            }
            log::warn!(
                "Failed to load config file {}: {:#}. Falling back to defaults; \
                 configured [github_hosts.*] entries will be ignored until this is fixed.",
                path.display(),
                err
            );
            None
        }
    }
}

/// The config path every loader should read: the test override (test
/// builds only), then `GRU_CONFIG_PATH`, then `~/.gru/config.toml`.
pub(crate) fn current_config_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        let override_path = TEST_CONFIG_PATH_OVERRIDE.with(|cell| cell.borrow().clone());
        if override_path.is_some() {
            return override_path;
        }
    }
    let env_override = std::env::var_os(crate::labels::GRU_CONFIG_PATH_ENV);
    resolve_config_path(env_override)
}

/// Picks the config path `try_load_config` should read: `env_override` (the
/// `GRU_CONFIG_PATH` env var) when present, else the default `~/.gru/config.toml`.
///
/// Pulled out as a pure function, parameterized on the env var's value rather
/// than reading `std::env::var_os` itself, so the `GRU_CONFIG_PATH` handoff is
/// unit-testable without mutating the real process environment — env vars are
/// process-global, and mutating them in a test would race under a threaded
/// (non-nextest) test runner against any other test calling `try_load_config()`.
fn resolve_config_path(env_override: Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(path) = env_override {
        return Some(PathBuf::from(path));
    }
    LabConfig::default_path().ok()
}

/// Loads config from `path` if it exists, logging any parse/validation error.
///
/// Returns `None` both when the file is absent and when loading fails —
/// the caller can't distinguish the two, which matches the silent-fallback
/// contract — but failures are surfaced via the log rather than swallowed.
fn load_or_warn(path: &Path) -> Option<LabConfig> {
    if !path.exists() {
        return None;
    }
    match LabConfig::load_partial(path) {
        Ok(cfg) => Some(cfg),
        Err(err) => {
            if config_warning_already_shown() {
                return None;
            }
            log::warn!(
                "Failed to load config file {}: {:#}. Falling back to defaults; \
                 configured [agent.*], [github_hosts.*] and [repos.*] settings may be \
                 ignored until this is fixed.",
                path.display(),
                err
            );
            None
        }
    }
}

/// Load a `HostRegistry` from the default config file.
///
/// Returns a registry with just `github.com` if the config can't be loaded.
/// This is a convenience for callers that need host info but don't require
/// full daemon config validation. Uses [`try_load_host_config`], so an
/// invalid `[agent.*]` section doesn't drop `[github_hosts.*]` entries.
///
/// Respects the test config path override set via [`set_test_config_path`].
pub(crate) fn load_host_registry() -> HostRegistry {
    match try_load_host_config() {
        Some(cfg) => HostRegistry::from_config(&cfg),
        None => HostRegistry::from_config(&LabConfig::default()),
    }
}

fn default_poll_interval() -> u64 {
    30
}

fn default_max_slots() -> usize {
    2
}

fn default_label() -> String {
    crate::labels::TODO.to_string()
}

/// Default maximum resume attempts (exposed for use in resume.rs when no config is available)
pub(crate) const DEFAULT_MAX_RESUME_ATTEMPTS: u32 = 3;

fn default_max_resume_attempts() -> u32 {
    DEFAULT_MAX_RESUME_ATTEMPTS
}

fn default_max_retry_attempts() -> u32 {
    3
}

fn default_max_retry_backoff_secs() -> u64 {
    300
}

fn default_poll_interval_max() -> u64 {
    300
}

/// Default TTL (in hours) before a stopped Minion with no signal is auto-archived.
pub(crate) const DEFAULT_ARCHIVE_TTL_HOURS: u64 = 24;

fn default_clean_build_output() -> bool {
    true
}

fn default_clean_worktrees() -> bool {
    true
}

fn default_clean_worktrees_grace_mins() -> u64 {
    60
}

/// Default free disk space, in GB, below which the Lab starts no Minions.
pub(crate) const DEFAULT_MIN_FREE_DISK_GB: u64 = 10;

fn default_min_free_disk_gb() -> u64 {
    DEFAULT_MIN_FREE_DISK_GB
}

fn default_build_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn default_archive_ttl_hours() -> u64 {
    DEFAULT_ARCHIVE_TTL_HOURS
}

/// Default recovery threshold in minutes before a stuck gru:in-progress issue is reset.
pub(crate) const DEFAULT_RECOVERY_THRESHOLD_MINS: u64 = 30;

fn default_recovery_threshold_mins() -> u64 {
    DEFAULT_RECOVERY_THRESHOLD_MINS
}

/// Default maximum times an issue can be auto-recovered before escalation.
pub(crate) const DEFAULT_AUTO_RECOVERY_MAX_RESETS: u32 = 2;

fn default_auto_recovery_max_resets() -> u32 {
    DEFAULT_AUTO_RECOVERY_MAX_RESETS
}

/// Default sliding window in hours for tracking auto-recovery resets.
pub(crate) const DEFAULT_AUTO_RECOVERY_WINDOW_HOURS: u64 = 2;

fn default_auto_recovery_window_hours() -> u64 {
    DEFAULT_AUTO_RECOVERY_WINDOW_HOURS
}

/// Strips a trailing `:<port>` from a hostname.
///
/// A port belongs to a URL, never to a host's identity: config lookups,
/// `HostRegistry` membership and remote matching all compare portless hosts.
/// Returns `host` unchanged when the suffix after `:` isn't all digits, so an
/// IPv6-ish or otherwise unexpected value is left alone rather than truncated.
pub(crate) fn strip_host_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Parse a repo entry from the config into `(host, owner, repo)`.
///
/// Accepts three formats:
/// - `"owner/repo"` → `("github.com", "owner", "repo")`
/// - `"host/owner/repo"` → `("host", "owner", "repo")` (legacy, host must contain `.`)
/// - `"name:owner/repo"` → resolves name via `github_hosts` map (e.g., `"netflix:corp/service"`)
///
/// Pass `&HashMap::new()` for `github_hosts` if named references aren't needed.
pub(crate) fn parse_repo_entry_with_hosts(
    spec: &str,
    github_hosts: &HashMap<String, GhHostConfig>,
) -> Option<(String, String, String)> {
    // Check for "name:owner/repo" format.
    // Only treat as named reference if name looks like an identifier (no dots/slashes),
    // to avoid matching SSH URLs like "git@github.com:owner/repo".
    if let Some((name, rest)) = spec.split_once(':') {
        if name.is_empty() {
            // Reject empty prefix like ":owner/repo"
            return None;
        }
        if !name.contains('.') && !name.contains('/') {
            // Looks like a named host reference (identifier, no dots/slashes)
            let host_config = github_hosts.get(name)?;
            let parts: Vec<&str> = rest.splitn(3, '/').collect();
            if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
                return None;
            }
            return Some((
                host_config.host.clone(),
                parts[0].to_string(),
                parts[1].to_string(),
            ));
        }
        // Contains dots/slashes (e.g., SSH URL "git@host:owner/repo") — fall through
    }

    let parts: Vec<&str> = spec.splitn(4, '/').collect();
    match parts.len() {
        2 => {
            let (owner, repo) = (parts[0], parts[1]);
            if owner.is_empty() || repo.is_empty() {
                return None;
            }
            Some((
                "github.com".to_string(),
                owner.to_string(),
                repo.to_string(),
            ))
        }
        3 => {
            let (host, owner, repo) = (parts[0], parts[1], parts[2]);
            if host.is_empty() || owner.is_empty() || repo.is_empty() {
                return None;
            }
            // Tolerate a stray `:port` written by an older Gru: the port is not
            // part of a host's identity, and an entry like
            // `ghe.example.com:8443/owner/repo` would otherwise never match the
            // remote it was derived from. See `strip_host_port`.
            let host = strip_host_port(host);
            if host.is_empty() {
                return None;
            }
            // Require the first segment to look like a hostname (contains a dot)
            if !host.contains('.') {
                return None;
            }
            Some((host.to_string(), owner.to_string(), repo.to_string()))
        }
        _ => None,
    }
}

/// How specifically a `daemon.repos` entry matched the repo being resolved.
///
/// The distinction matters to callers weighing config against other evidence:
/// an entry naming the exact repo is the user stating this repo's host, while
/// an owner-only match is an inference from a *sibling* repo that may well live
/// somewhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostMatch {
    /// A `daemon.repos` entry naming this exact `owner/repo`.
    Exact,
    /// A `[repos."<spec>"]` key naming this exact `owner/repo`. Weaker than
    /// [`HostMatch::Exact`]: those tables exist to pick an agent, so a
    /// mis-keyed one (`"acme/svc"` instead of `"corp:acme/svc"`) must not
    /// override the host of the checkout's own remote.
    ExactRepoOverride,
    /// An entry naming this owner, but a different (or unspecified) repo.
    OwnerOnly,
}

/// Looks up the host configured for `owner` (optionally narrowed to `repo`)
/// in `daemon.repos` and `[repos.*]` keys, along with how specifically the
/// entry matched. `daemon.repos` entries are checked first, so on a tie they
/// win. `[repos.*]` keys only count on an exact `owner/repo` match, reported
/// as [`HostMatch::ExactRepoOverride`]; they never produce
/// [`HostMatch::OwnerOnly`].
///
/// An exact `owner/repo` match wins over an owner-only match, so a config that
/// lists both `acme/widgets` (github.com) and `ghe.example.com/acme/tools`
/// resolves each repo to its own host. Owner and repo are compared
/// case-insensitively, matching GitHub's own handling.
///
/// A `daemon.repos` entry is an explicit statement by the user, including when
/// it resolves to `github.com`. Callers treat a [`HostMatch::Exact`] result as
/// outranking any host guessed from a checkout's remotes or inherited from the
/// environment; a [`HostMatch::OwnerOnly`] result is weaker evidence than the
/// repo's own remote.
pub(crate) fn configured_host_for_repo(
    config: &LabConfig,
    owner: &str,
    repo: Option<&str>,
) -> Option<(String, HostMatch)> {
    let registry = HostRegistry::from_config(config);
    let parse = |entry: &String| {
        let (host, entry_owner, entry_repo) =
            parse_repo_entry_with_hosts(entry, &config.github_hosts)?;
        if !entry_owner.eq_ignore_ascii_case(owner) {
            return None;
        }
        // Report the API host even when a spec used a `web_url` hostname —
        // including one a legacy `daemon.repos` entry registered as a host of
        // its own — since the result becomes `GH_HOST`.
        let host = registry
            .api_host_for_web_alias(&host)
            .or_else(|| registry.canonical_host(&host))
            .unwrap_or(host);
        let exact = repo.is_some_and(|r| entry_repo.eq_ignore_ascii_case(r));
        Some((host.to_ascii_lowercase(), exact))
    };

    let mut owner_match: Option<String> = None;
    for (host, exact) in config.daemon.repos.iter().filter_map(parse) {
        if exact {
            return Some((host, HostMatch::Exact));
        }
        owner_match.get_or_insert(host);
    }

    // `[repos.*]` keys only give exact-repo host hints (they exist to pick an
    // agent, not to describe where an owner's other repos live), and only
    // when they agree: two keys naming the same owner/repo on different hosts
    // (e.g. github.com and a GHES instance) can't say which one is meant
    // here, so leave it to the remote.
    let mut exact_hosts: Vec<String> = Vec::new();
    for (host, exact) in sorted_repo_keys(config).filter_map(parse) {
        if exact && !exact_hosts.contains(&host) {
            exact_hosts.push(host);
        }
    }
    if let [host] = exact_hosts.as_slice() {
        return Some((host.clone(), HostMatch::ExactRepoOverride));
    }
    owner_match.map(|host| (host, HostMatch::OwnerOnly))
}

/// Why a parsed `[repos.*]` key can't name a real GitHub repository, if it
/// can't: owners allow letters, digits, `-` and `_` (Enterprise Managed
/// User logins); repos allow letters, digits,
/// `-`, `_` and `.` (but not `.`/`..` or a `.git` suffix); hosts allow
/// letters, digits, `-` and `.`.
fn repo_key_problem(host: &str, owner: &str, repo: &str) -> Option<String> {
    let host_ok = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !host_ok {
        return Some(format!("host '{host}' is not a valid hostname"));
    }
    // `_` appears in Enterprise Managed User logins (e.g. `alice_acme`).
    if !owner
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Some(format!(
            "owner '{owner}' may only contain letters, digits, '-' and '_'"
        ));
    }
    if !repo
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || repo == "."
        || repo == ".."
    {
        return Some(format!(
            "repo '{repo}' may only contain letters, digits, '-', '_' and '.'"
        ));
    }
    if repo.to_ascii_lowercase().ends_with(".git") {
        return Some(format!(
            "repo '{repo}' ends in '.git'; use the repository name without it"
        ));
    }
    None
}

/// `[repos.*]` keys in sorted order, so lookups that scan them are
/// deterministic regardless of `HashMap` iteration order.
fn sorted_repo_keys(config: &LabConfig) -> impl Iterator<Item = &String> {
    let mut keys: Vec<&String> = config.repos.keys().collect();
    keys.sort();
    keys.into_iter()
}

/// Canonical `(host, owner, repo)` identity for repo matching: the host has
/// any `:port` stripped, a configured `web_url` hostname is mapped to its API
/// host, and other hosts go through [`HostRegistry::canonical_host`], falling
/// back to the lowercased host when unknown; owner and
/// repo are lowercased (GitHub treats them case-insensitively).
fn canonical_repo_key(
    registry: &HostRegistry,
    host: &str,
    owner: &str,
    repo: &str,
) -> (String, String, String) {
    let host = strip_host_port(host.trim());
    // Resolve `web_url` aliases first: a legacy `daemon.repos` entry like
    // `github.corp.com/org/svc` registers the web hostname as a host of its
    // own, so `canonical_host` alone would leave it unmapped.
    let host = registry
        .api_host_for_web_alias(host)
        .or_else(|| registry.canonical_host(host))
        .unwrap_or_else(|| host.to_ascii_lowercase());
    (host, owner.to_ascii_lowercase(), repo.to_ascii_lowercase())
}

/// Registry of known GitHub hosts, built from config.
///
/// Always includes an implicit `github.com` entry. Additional hosts come from
/// `[github_hosts.*]` config sections and legacy `host/owner/repo` entries in `daemon.repos`.
#[derive(Debug, Clone)]
pub(crate) struct HostRegistry {
    /// Map from hostname to optional web_url override
    hosts: HashMap<String, Option<String>>,
}

impl HostRegistry {
    /// Build a `HostRegistry` from a `LabConfig`.
    ///
    /// Includes hosts from `[github_hosts.*]` sections and legacy
    /// `host/owner/repo` entries in `daemon.repos` and `[repos.*]` keys.
    pub(crate) fn from_config(config: &LabConfig) -> Self {
        let mut hosts: HashMap<String, Option<String>> = HashMap::new();

        // Hostnames are stored lowercased so lookups can be case-insensitive
        // (DNS is); `canonical_host` lowercases its input to match.
        //
        // Configured entries go in first so that one naming github.com — in
        // any casing — keeps its `web_url` instead of losing it to the
        // built-in default below. Seeding github.com first would silently
        // discard it, which is exactly the kind of quiet loss the
        // case-insensitive keys are meant to prevent.
        for gh_host in config.github_hosts.values() {
            hosts
                .entry(gh_host.host.to_ascii_lowercase())
                .or_insert_with(|| gh_host.web_url.clone());
        }

        // github.com is always recognized, configured or not.
        hosts.entry("github.com".to_string()).or_insert(None);

        // Add hosts from legacy daemon.repos entries (host/owner/repo format)
        // and from `[repos.*]` keys, so a GHES repo configured only for agent
        // selection still resolves its host on `gru do` / `gru review`.
        // A `[repos.*]` key written with a configured `web_url` hostname names
        // that entry's API host, so it isn't registered as a host of its own
        // (which would make `canonical_host` return it unchanged).
        // Only `[repos.*]` keys get this treatment; `daemon.repos` entries
        // keep their long-standing behavior of registering as-is.
        let mut registry = Self { hosts };
        for repo in &config.daemon.repos {
            if let Some((host, _, _)) = parse_repo_entry_with_hosts(repo, &config.github_hosts) {
                registry
                    .hosts
                    .entry(host.to_ascii_lowercase())
                    .or_insert(None);
            }
        }
        for repo in config.repos.keys() {
            if let Some((host, _, _)) = parse_repo_entry_with_hosts(repo, &config.github_hosts) {
                if registry.canonical_host(&host).is_none() {
                    registry.hosts.insert(host.to_ascii_lowercase(), None);
                }
            }
        }

        registry
    }

    /// All hostnames recognized when matching a GitHub URL: every API host plus
    /// every configured `web_url` host.
    ///
    /// Web UI and API hosts may differ (e.g. Netflix has the API at
    /// `git.netflix.net` and the web UI at `github.netflix.net`). A URL using
    /// either form is a legitimate reference to the same repository, so URL
    /// parsers match against this broader list. After a match, resolve the
    /// matched host back to the API host via [`HostRegistry::canonical_host`].
    pub(crate) fn all_url_hosts(&self) -> Vec<String> {
        let mut result: Vec<String> = self.hosts.keys().cloned().collect();
        for web_url in self.hosts.values().flatten() {
            if let Some(host) = web_url_to_host(web_url) {
                let host = host.to_ascii_lowercase();
                if !result.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
                    result.push(host);
                }
            }
        }
        result
    }

    /// Every configured `web_url` value, verbatim.
    pub(crate) fn web_urls(&self) -> impl Iterator<Item = &str> {
        self.hosts.values().flatten().map(String::as_str)
    }

    /// The API host whose configured `web_url` uses `host` as its hostname,
    /// when that differs from `host` itself. Unlike [`Self::canonical_host`],
    /// this applies even when `host` is also registered as a host of its own.
    pub(crate) fn api_host_for_web_alias(&self, host: &str) -> Option<String> {
        self.hosts.iter().find_map(|(api_host, web_url)| {
            let web_host = web_url_to_host(web_url.as_deref()?)?;
            (web_host.eq_ignore_ascii_case(host) && !api_host.eq_ignore_ascii_case(host))
                .then(|| api_host.clone())
        })
    }

    /// Maps any recognized hostname back to its canonical API host.
    ///
    /// If `host` is already a known API host, returns it. If it matches a
    /// configured `web_url` hostname, returns the associated API host. Returns
    /// `None` when `host` is unknown.
    pub(crate) fn canonical_host(&self, host: &str) -> Option<String> {
        let needle = host.to_ascii_lowercase();
        if let Some((known, _)) = self.hosts.get_key_value(&needle) {
            return Some(known.clone());
        }
        for (api_host, web_url_opt) in &self.hosts {
            if let Some(web_url) = web_url_opt {
                if let Some(web_host) = web_url_to_host(web_url) {
                    if web_host.eq_ignore_ascii_case(&needle) {
                        return Some(api_host.clone());
                    }
                }
            }
        }
        None
    }
}

/// Extracts the hostname from a configured `web_url` value.
///
/// Accepts values like `"https://github.netflix.net"`,
/// `"https://github.netflix.net/"`, or `"https://github.netflix.net:8080"`,
/// returning `"github.netflix.net"`. Returns `None` when the value is missing
/// an `http(s)://` prefix or the hostname is empty.
fn web_url_to_host(web_url: &str) -> Option<String> {
    let s = web_url.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))?;
    let end = rest.find(['/', ':']).unwrap_or(rest.len());
    let host = &rest[..end];
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Validates a `[github_hosts.<name>].web_url` value, failing fast on shapes
/// that `web_url_to_host` would silently discard (missing scheme, empty
/// hostname, no dot). Runs at config-load time so misconfigurations surface
/// immediately instead of causing URL parsing to quietly ignore the entry.
fn validate_web_url(host_name: &str, web_url: &str) -> Result<()> {
    let trimmed = web_url.trim();
    if trimmed.is_empty() {
        anyhow::bail!("[github_hosts.{}]: 'web_url' must not be empty", host_name);
    }
    let host = web_url_to_host(trimmed).ok_or_else(|| {
        anyhow::anyhow!(
            "[github_hosts.{}]: 'web_url' value '{}' is not a valid URL \
             (expected 'https://<hostname>' or 'http://<hostname>')",
            host_name,
            web_url
        )
    })?;
    if !host.contains('.') {
        anyhow::bail!(
            "[github_hosts.{}]: 'web_url' hostname '{}' does not look like a hostname (no dot)",
            host_name,
            host
        );
    }
    Ok(())
}

impl LabConfig {
    /// Generate default config file content with commented-out options.
    ///
    /// Comment convention:
    /// - `# [section]` — single `#` for TOML section headers
    /// - `# # description` / `# key = value` — double `#` for descriptions,
    ///   single `#` + space for option lines (so uncommenting removes one `#` layer)
    pub(crate) fn default_config_toml() -> &'static str {
        r#"# Gru configuration file
# Uncomment and modify options as needed.

# # GitHub Enterprise host definitions.
# # Define named hosts, then reference them in daemon.repos as "name:owner/repo".
# [github_hosts.myhost]
# host = "ghe.example.com"
# # web_url = "https://ghe.example.com"  # Optional: only if web UI is on a different domain
# # Optional agent settings for every repo on this host. [repos."<spec>"]
# # overrides them, and they override [agent]. Also works with host = "github.com".
# # agent = "codex"
# # review_agent = "claude"
# # questions = false

# [daemon]
# # Repositories to monitor (required for `gru lab`).
# # Formats: "owner/repo" (github.com), "name:owner/repo" (uses github_hosts), "host/owner/repo" (legacy)
# repos = ["owner/repo", "myhost:org/repo"]
#
# # Polling interval in seconds (default: 30)
# poll_interval_secs = 30
#
# # Maximum concurrent Minion slots (default: 2)
# max_slots = 2
#
# # Label to watch for issues (default: "gru:todo")
# label = "gru:todo"
#
# # Maximum resume attempts before marking a Minion as failed (default: 3)
# max_resume_attempts = 3
#
# # Hours before a stopped Minion with no signal is auto-archived (default: 24)
# archive_ttl_hours = 24
#
# # Delete build output such as Cargo's target/ from a Minion's worktree once
# # its PR has merged (default: true)
# clean_build_output = true
#
# # Remove a Minion's worktree, local branch and registry entry once its PR has
# # merged (default: true), this many minutes after the merge (default: 60)
# clean_worktrees = true
# clean_worktrees_grace_mins = 60
#
# # Start no Minions while the disk has less free space than this, in GB
# # (default: 10, 0 = no minimum)
# min_free_disk_gb = 10
#
# # Compile jobs that all Minions together run at the same time
# # (default: number of CPU cores, 0 = no limits on builds and tests)
# build_jobs = 8

# [daemon.auto_recovery]
# # Maximum resets within the window before escalating to gru:blocked (0 = disabled).
# # After max_resets resets, the next stuck detection escalates instead of resetting.
# max_resets = 2
#
# # Sliding window in hours within which resets are counted (default: 2).
# window_hours = 2

# [daemon.logs]
# # Rotate ~/.gru/state/logs/lab.log at this size in MB (default: 10)
# lab_log_max_size_mb = 10
#
# # Lab log files to keep, counting lab.log itself (default: 5)
# lab_log_max_files = 5
#
# # Delete Minion worker logs older than this many days on lab startup;
# # running Minions' logs are kept. 0 = never delete (default: 30)
# minion_log_retention_days = 30
#
# # Delete the archived logs of removed worktrees after this many days.
# # 0 = never delete (default: 30)
# archived_log_retention_days = 30

# [agent]
# # Which agent backend or profile to use (default: "claude")
# default = "claude"
#
# # Agent to switch to while another agent's usage quota is exhausted: Lab
# # claims new issues with it, and auto-rebase / CI-fix runs for paused
# # Minions use it. Unset: Lab waits for the reset, those runs use "claude".
# quota_fallback = "claude"
#
# # Pause length when a quota message gives no reset time (default: 60)
# quota_default_pause_mins = 60
#
# # Let Minions pause an issue (gru:waiting) to ask a question (default: true)
# questions = true
#
# # How long to wait for an answer before the Minion goes ahead with
# # its default; 0 or "none" waits indefinitely (default: "30m")
# question_timeout = "30m"
#
# # Bots whose PR feedback Minions act on, besides Copilot's reviewer
# trusted_bots = ["coderabbitai"]

# [agent.claude]
# # Override the Claude Code CLI binary path
# binary = "/usr/local/bin/claude"
#
# # Model to pass via --model (e.g. "claude-opus-5-5" or "sonnet")
# model = "claude-opus-5-5"

# [agent.pi]
# # Override the Pi CLI binary path (matters more for Pi than Claude, since
# # some environments distribute it through a launcher at a non-standard path)
# binary = "/usr/local/bin/pi"
#
# # Model to pass via --model ("provider/id", optionally with a ":<thinking>" suffix)
# model = "anthropic/claude-sonnet-5"
#
# # Thinking effort to pass via --thinking: off, minimal, low, medium, high, xhigh, max
# thinking = "high"

# [agent.codex]
# # Override the Codex CLI binary path
# binary = "/usr/local/bin/codex"
#
# # Model to pass via -m (defaults to Codex's own ~/.codex/config.toml setting)
# model = "gpt-6-sol"

# [agent.antigravity]
# # Override the Antigravity CLI binary path (defaults to "agy" on $PATH)
# binary = "/usr/local/bin/agy"
#
# # Model slug to pass via --model (see `agy models`; defaults to agy's own setting)
# model = "gemini-4-neon-high"
#
# # Reasoning effort to pass via --effort: low, medium, high, xhigh, max
# effort = "high"

# [agent.barehand]
# # Override the Barehand CLI binary path (defaults to "barehand" on $PATH)
# binary = "/usr/local/bin/barehand"
#
# # Unset fields use Barehand's own ~/.barehand/config.json
# provider = "anthropic"
# model = "claude-opus-5-5"
# effort = "high"

# # Named agent profiles: pick a `backend` and override some of its
# # [agent.<backend>] fields; unset fields inherit. Use the profile name in
# # [agent] default or `--agent`. effort is for antigravity and barehand,
# # thinking is pi-only, ci_fix_max_turns is claude-only.
# [agent.profiles.agy-high]
# backend = "antigravity"
# model = "gemini-4-neon-high"
# effort = "high"

# # Per-repository agent. Keys use the daemon.repos formats; listing a repo
# # here doesn't add it to `gru lab` polling.
# # Precedence: --agent > [repos."<spec>"] agent > [github_hosts.<name>] agent
# # > [agent] default.
# [repos."owner/repo"]
# agent = "agy-high"
# questions = false

# [merge]
# # Confidence threshold (1-10) for the merge-readiness judge (default: 8)
# confidence_threshold = 8
#
# # How to apply a repo's MERGE_POLICY.md: "enforce" (default) or "observe"
# # (post the would-be verdict once per head SHA, never merge or label).
# # Observe mode turns off Gru's auto-merge in repos with a policy: merge
# # those PRs by hand.
# policy_mode = "enforce"
"#
    }

    /// Write the default config file to the given path if it doesn't exist.
    /// Returns Ok(true) if the file was created, Ok(false) if it already existed.
    /// Uses create_new to atomically check existence and create in one operation.
    pub(crate) fn write_default_config(path: &Path) -> Result<bool> {
        use std::io::Write;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
        }

        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                file.write_all(Self::default_config_toml().as_bytes())
                    .with_context(|| format!("Failed to write config file: {}", path.display()))?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => {
                Err(e).with_context(|| format!("Failed to create config file: {}", path.display()))
            }
        }
    }

    /// Add a repository entry to `daemon.repos` in an existing config file,
    /// preserving comments, formatting, and all other settings.
    ///
    /// Uses `toml_edit` for read-modify-write to keep user-edited config intact.
    /// Returns `Ok(true)` if the entry was added, `Ok(false)` if already present.
    pub fn add_repo_to_config(config_path: &Path, repo_entry: &str) -> Result<bool> {
        use std::io::Write;
        let contents = fs::read_to_string(config_path)
            .with_context(|| format!("Failed to read config: {}", config_path.display()))?;

        let mut doc = contents
            .parse::<toml_edit::DocumentMut>()
            .with_context(|| format!("Failed to parse config: {}", config_path.display()))?;

        if !doc.contains_key("daemon") {
            // When the document is all-comments (e.g., default template), toml_edit
            // would insert the new table before the comments. Instead, we append the
            // section as raw TOML at the end of the file after building it.
            let repo_value = toml_edit::value(repo_entry);
            let output = format!(
                "{}\n[daemon]\nrepos = [{}]\n",
                contents.trim_end(),
                repo_value
            );
            let mut file = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(config_path)
                .with_context(|| {
                    format!(
                        "Failed to open config for writing: {}",
                        config_path.display()
                    )
                })?;
            file.write_all(output.as_bytes())
                .with_context(|| format!("Failed to write config: {}", config_path.display()))?;
            return Ok(true);
        }

        let daemon = doc["daemon"]
            .as_table_mut()
            .context("'daemon' is not a table")?;

        // Ensure repos array exists
        if !daemon.contains_key("repos") {
            daemon["repos"] = toml_edit::value(toml_edit::Array::new());
        }

        let repos = daemon["repos"]
            .as_array_mut()
            .context("'daemon.repos' is not an array")?;

        // Check if already present
        for item in repos.iter() {
            if item.as_str() == Some(repo_entry) {
                return Ok(false);
            }
        }

        repos.push(repo_entry);

        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(config_path)
            .with_context(|| {
                format!(
                    "Failed to open config for writing: {}",
                    config_path.display()
                )
            })?;
        file.write_all(doc.to_string().as_bytes())
            .with_context(|| format!("Failed to write config: {}", config_path.display()))?;

        Ok(true)
    }

    /// Load configuration from file (validates daemon config — use for `gru lab`).
    /// The caller reports [`Self::unknown_keys`].
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let (mut config, unknown_keys) = toml::Deserializer::parse(&contents)
            .and_then(deserialize_with_unknown_keys)
            .map_err(|mut e| {
                e.set_input(Some(&contents));
                e
            })
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
        config.unknown_keys = unknown_keys;

        // A misspelled key may be the reason, and the caller can't report the
        // unknown keys of a config it doesn't get.
        config.validate().map_err(|e| {
            if config.unknown_keys.is_empty() {
                return e;
            }
            anyhow::anyhow!(
                "{e:#} (the config file has keys Gru doesn't know, maybe misspelled: {})",
                config.unknown_keys.join(", ")
            )
        })?;
        UNKNOWN_HOST_KEYS.call_once(|| {});

        Ok(config)
    }

    /// Load configuration without daemon validation.
    ///
    /// Use this for non-daemon commands (e.g., `gru do`) that only need
    /// agent/merge config but may not have `[daemon].repos` configured.
    /// Still validates `[github_hosts.*]` since those entries drive URL
    /// parsing used by every command.
    pub(crate) fn load_partial(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let config: LabConfig = toml::from_str(&contents)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        config.validate_github_hosts()?;
        config.validate_agent()?;
        config.validate_host_agents()?;
        config.validate_repo_overrides()?;
        warn_unknown_host_keys(&contents);

        Ok(config)
    }

    /// Like [`Self::load_partial`], but doesn't require `[agent] default` to
    /// name a known agent.
    ///
    /// Only the `[agent]` table is deserialized and validated; every other
    /// section is left at its default. A mistake in `[daemon]`, `[merge]`, or
    /// `[github_hosts.*]` doesn't change agent settings, so it must not block
    /// `gru do --agent claude` and friends (the file must still be valid TOML).
    pub(crate) fn load_for_agent_resolution(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let mut table: toml::Table = toml::from_str(&contents)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
        let mut agent_only = toml::Table::new();
        if let Some(agent) = table.remove("agent") {
            agent_only.insert("agent".to_string(), agent);
        }
        let config: LabConfig = toml::Value::Table(agent_only)
            .try_into()
            .with_context(|| format!("Failed to parse [agent] in {}", path.display()))?;

        config.validate_agent_settings()?;

        Ok(config)
    }

    /// Parse only the `[merge]` table (defaults when it's absent). Errors if
    /// the file isn't valid TOML or `[merge]` itself is invalid.
    pub(crate) fn load_merge_config(path: &Path) -> Result<MergeConfig> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        Self::parse_merge_config(&contents)
            .with_context(|| format!("Failed to read [merge] in {}", path.display()))
    }

    fn parse_merge_config(contents: &str) -> Result<MergeConfig> {
        let mut table: toml::Table = toml::from_str(contents).context("Invalid TOML")?;
        match table.remove("merge") {
            None => Ok(MergeConfig::default()),
            Some(merge) => merge.try_into().context("Invalid [merge] settings"),
        }
    }

    fn load_build_jobs(path: &Path) -> Result<Option<usize>> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        let table: toml::Table = toml::from_str(&contents)
            .with_context(|| format!("Invalid TOML in {}", path.display()))?;
        let jobs = table.get("daemon").and_then(|d| d.get("build_jobs"));
        jobs.map(|jobs| jobs.clone().try_into())
            .transpose()
            .with_context(|| format!("Invalid daemon.build_jobs in {}", path.display()))
    }

    fn load_trusted_bots(path: &Path) -> Result<Vec<String>> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        let table: toml::Table = toml::from_str(&contents).context("Invalid TOML")?;
        match table
            .get("agent")
            .and_then(|agent| agent.get("trusted_bots"))
        {
            None => Ok(Vec::new()),
            Some(bots) => bots.clone().try_into().context("Expected a list of names"),
        }
    }

    /// Parse config for host/repo lookups, ignoring the `[agent]` table and
    /// the agent settings of hosts and repos.
    ///
    /// They are dropped before typed deserialization, so any
    /// agent mistake — a semantic one (`backend = "nope"`) or a parse-level
    /// one (missing `backend`, unknown profile field, wrong value type) —
    /// can't drop GHES `[github_hosts.*]` entries. The returned config
    /// therefore always has default agent settings; use [`Self::load_partial`]
    /// when agent settings matter.
    pub(crate) fn load_hosts_only(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let mut table: toml::Table = toml::from_str(&contents)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
        table.remove("agent");
        // Keep `[repos.*]` keys (they register hosts) but drop their values:
        // an agent typo there must not drop `[github_hosts.*]` entries either.
        if let Some(toml::Value::Table(repos)) = table.get_mut("repos") {
            for (_, value) in repos.iter_mut() {
                *value = toml::Value::Table(toml::Table::new());
            }
        }
        if let Some(toml::Value::Table(hosts)) = table.get_mut("github_hosts") {
            for host in hosts.iter_mut().filter_map(|(_, v)| v.as_table_mut()) {
                for key in GhHostConfig::AGENT_KEYS {
                    host.remove(key);
                }
            }
        }
        let config: LabConfig = toml::Value::Table(table)
            .try_into()
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        config.validate_github_hosts()?;

        Ok(config)
    }

    /// Reads the raw `[agent] default` string from `path` without typed
    /// deserialization or validation. Lets callers recover the user's
    /// intended default agent when the rest of the config is invalid.
    pub(crate) fn raw_agent_default(path: &Path) -> Option<String> {
        let contents = fs::read_to_string(path).ok()?;
        let table: toml::Table = toml::from_str(&contents).ok()?;
        table
            .get("agent")?
            .get("default")?
            .as_str()
            .map(str::to_string)
    }

    /// Get default config file path (~/.gru/config.toml)
    pub(crate) fn default_path() -> Result<PathBuf> {
        let home = dirs::home_dir().context("Failed to determine home directory")?;
        Ok(home.join(".gru").join("config.toml"))
    }

    /// Validate configuration
    pub(crate) fn validate(&self) -> Result<()> {
        if self.daemon.repos.is_empty() {
            anyhow::bail!(
                "No repositories configured. Add repos to config.toml or use --repos flag"
            );
        }
        self.validate_settings()
    }

    /// Everything [`Self::validate`] checks, except that `daemon.repos` isn't
    /// empty: only `gru lab` needs that.
    pub(crate) fn validate_settings(&self) -> Result<()> {
        if self.daemon.max_slots == 0 {
            anyhow::bail!("max_slots must be at least 1");
        }

        if self.daemon.logs.lab_log_max_size_mb == 0 {
            anyhow::bail!("daemon.logs.lab_log_max_size_mb must be at least 1");
        }

        if self.daemon.logs.lab_log_max_files == 0 {
            anyhow::bail!("daemon.logs.lab_log_max_files must be at least 1");
        }

        if self.daemon.poll_interval_secs == 0 {
            anyhow::bail!("poll_interval_secs must be at least 1");
        }

        if self.daemon.poll_interval_max_secs < self.daemon.poll_interval_secs {
            anyhow::bail!(
                "poll_interval_max_secs ({}) must be >= poll_interval_secs ({})",
                self.daemon.poll_interval_max_secs,
                self.daemon.poll_interval_secs,
            );
        }

        if self.daemon.max_resume_attempts == 0 {
            anyhow::bail!("max_resume_attempts must be at least 1");
        }

        if self.daemon.auto_recovery.max_resets > 0 && self.daemon.auto_recovery.window_hours == 0 {
            anyhow::bail!(
                "daemon.auto_recovery.window_hours must be at least 1 when \
                 daemon.auto_recovery.max_resets > 0 (a zero-duration window \
                 disables effective reset tracking)"
            );
        }

        self.validate_github_hosts()?;
        self.validate_agent()?;
        self.validate_host_agents()?;
        self.validate_repo_overrides()?;

        // Validate repo format and host name references
        for repo in &self.daemon.repos {
            // Check for "name:owner/repo" format — validate that the name exists in github_hosts.
            // Only treat as a named reference if the prefix looks like an identifier (no dots/slashes),
            // matching the logic in parse_repo_entry_with_hosts() to avoid rejecting SSH-style URLs.
            if let Some((name, _)) = repo.split_once(':') {
                if name.is_empty() {
                    anyhow::bail!(
                        "Invalid repo format: '{}'. Empty host name prefix before ':'",
                        repo
                    );
                }
                if !name.contains('.')
                    && !name.contains('/')
                    && !self.github_hosts.contains_key(name)
                {
                    anyhow::bail!(
                        "Unknown host name '{}' in repo '{}'. Add a [github_hosts.{}] section to config.toml",
                        name,
                        repo,
                        name
                    );
                }
            }
            if parse_repo_entry_with_hosts(repo, &self.github_hosts).is_none() {
                anyhow::bail!(
                    "Invalid repo format: '{}'. Expected 'owner/repo', 'host/owner/repo', or 'name:owner/repo'",
                    repo
                );
            }
        }

        Ok(())
    }

    /// Validate agent configuration.
    ///
    /// Runs in both `load()` and `load_partial()` because agent settings are
    /// used by all commands, not just the daemon.
    fn validate_agent(&self) -> Result<()> {
        // Validate profiles first so `default` naming a broken profile reports
        // the profile's own error rather than a generic "unknown" message.
        self.validate_agent_settings()?;

        if !crate::agent_registry::AVAILABLE_AGENTS.contains(&self.agent.default.as_str())
            && !self.agent.profiles.contains_key(&self.agent.default)
        {
            anyhow::bail!(
                "Unknown agent.default '{}'. Available: {}",
                self.agent.default,
                self.agent.available_agent_names().join(", ")
            );
        }
        Ok(())
    }

    /// `[agent] review_agent` must name a built-in backend or a profile.
    fn validate_review_agent(&self) -> Result<()> {
        if let Some(name) = &self.agent.review_agent {
            if !crate::agent_registry::AVAILABLE_AGENTS.contains(&name.as_str())
                && !self.agent.profiles.contains_key(name)
            {
                anyhow::bail!(
                    "Unknown agent.review_agent '{}'. Available: {}",
                    name,
                    self.agent.available_agent_names().join(", ")
                );
            }
        }
        Ok(())
    }

    /// Validate every `[agent.*]` setting except `[agent] default`.
    ///
    /// Split out so agent resolution for an explicit or recorded name (see
    /// [`try_load_agent_config`]) still works when the only problem is a
    /// default that names a since-deleted profile.
    fn validate_agent_settings(&self) -> Result<()> {
        self.validate_agent_profiles()?;
        self.validate_review_agent()?;

        for bot in &self.agent.trusted_bots {
            if !crate::feedback_trust::is_valid_bot_name(bot) {
                anyhow::bail!(
                    "agent.trusted_bots: '{bot}' isn't an account name. Use the bot's login, \
                     such as \"coderabbitai\" or \"coderabbitai[bot]\"."
                );
            }
        }

        if let Some(fallback) = &self.agent.quota_fallback {
            if !crate::agent_registry::AVAILABLE_AGENTS.contains(&fallback.as_str())
                && !self.agent.profiles.contains_key(fallback)
            {
                anyhow::bail!(
                    "Unknown agent.quota_fallback '{}'. Available: {}",
                    fallback,
                    self.agent.available_agent_names().join(", ")
                );
            }
        }
        let pause = self.agent.quota_default_pause_mins;
        if pause == 0 || pause > crate::agent_quota::MAX_QUOTA_PAUSE_MINS {
            anyhow::bail!(
                "agent.quota_default_pause_mins must be between 1 and {} (got {}). \
                 Remove the field to use the default ({} minutes).",
                crate::agent_quota::MAX_QUOTA_PAUSE_MINS,
                pause,
                crate::agent_quota::DEFAULT_QUOTA_PAUSE_MINS
            );
        }

        if self.agent.claude.ci_fix_max_turns == Some(0) {
            anyhow::bail!(
                "agent.claude.ci_fix_max_turns must be a positive integer (got 0). \
                 Remove the field to use no limit, or set it to a positive value."
            );
        }

        if let Some(binary) = &self.agent.claude.binary {
            if binary.trim().is_empty() {
                anyhow::bail!(
                    "agent.claude.binary must not be empty. Remove the field to use \
                     \"claude\" (resolved via $PATH), or set it to a valid binary path."
                );
            }
        }

        if let Some(model) = &self.agent.claude.model {
            if model.trim().is_empty() {
                anyhow::bail!(
                    "agent.claude.model must not be empty. Remove the field to let \
                     the Claude Code CLI use its own default, or set it to a valid \
                     model name."
                );
            }
        }

        if let Some(binary) = &self.agent.pi.binary {
            if binary.trim().is_empty() {
                anyhow::bail!(
                    "agent.pi.binary must not be empty. Remove the field to use \
                     \"pi\" (resolved via $PATH), or set it to a valid binary path."
                );
            }
        }

        if let Some(binary) = &self.agent.codex.binary {
            if binary.trim().is_empty() {
                anyhow::bail!(
                    "agent.codex.binary must not be empty. Remove the field to use \
                     \"codex\" (resolved via $PATH), or set it to a valid binary path."
                );
            }
        }

        if let Some(model) = &self.agent.codex.model {
            if model.trim().is_empty() {
                anyhow::bail!(
                    "agent.codex.model must not be empty. Remove the field to let \
                     Codex use the default from its own config, or set it to a valid \
                     model name."
                );
            }
        }

        if let Some(model) = &self.agent.pi.model {
            if model.trim().is_empty() {
                anyhow::bail!(
                    "agent.pi.model must not be empty. Remove the field to let Pi \
                     use its own configured default, or set it to a valid \
                     \"provider/id\" (optionally with a \":<thinking>\" suffix)."
                );
            }
        }

        if let Some(thinking) = &self.agent.pi.thinking {
            if !PI_THINKING_LEVELS.contains(&thinking.as_str()) {
                anyhow::bail!(
                    "agent.pi.thinking must be one of: {}. Got '{}'.",
                    PI_THINKING_LEVELS.join(", "),
                    thinking
                );
            }
        }

        // `model` may carry its own ":<thinking>" suffix (e.g.
        // "anthropic/claude-sonnet-5:high"). If `thinking` is also set and
        // disagrees, Gru would pass both `--model provider/id:X` and
        // `--thinking Y` to Pi with no defined precedence between them —
        // reject the ambiguity instead of leaving it to Pi to guess.
        if let (Some(model), Some(thinking)) = (&self.agent.pi.model, &self.agent.pi.thinking) {
            if let Some(model_suffix) = pi_model_thinking_suffix(model) {
                if model_suffix != thinking {
                    anyhow::bail!(
                        "agent.pi.model's \":<thinking>\" suffix ('{}') conflicts with \
                         agent.pi.thinking ('{}'). Set only one, or make them match.",
                        model_suffix,
                        thinking
                    );
                }
            }
        }

        if let Some(binary) = &self.agent.antigravity.binary {
            if binary.trim().is_empty() {
                anyhow::bail!(
                    "agent.antigravity.binary must not be empty. Remove the field to use \
                     \"agy\" (resolved via $PATH), or set it to a valid binary path."
                );
            }
        }

        if let Some(model) = &self.agent.antigravity.model {
            if model.trim().is_empty() {
                anyhow::bail!(
                    "agent.antigravity.model must not be empty. Remove the field to let \
                     agy use its own configured default, or set it to a valid model \
                     slug (see `agy models`)."
                );
            }
        }

        if let Some(effort) = &self.agent.antigravity.effort {
            if !ANTIGRAVITY_EFFORT_LEVELS.contains(&effort.as_str()) {
                anyhow::bail!(
                    "agent.antigravity.effort must be one of: {}. Got '{}'. Remove the \
                     field to let agy use its own default.",
                    ANTIGRAVITY_EFFORT_LEVELS.join(", "),
                    effort
                );
            }
        }

        self.agent.barehand.validate("agent.barehand")
    }

    /// Validate every `[agent.profiles.<name>]` entry.
    ///
    /// Profile names share a namespace with built-in backends, so a name that
    /// collides with `AVAILABLE_AGENTS` is rejected (adding a future built-in
    /// with the same name as a user's profile would require renaming it).
    fn validate_agent_profiles(&self) -> Result<()> {
        use crate::agent_registry::AVAILABLE_AGENTS;

        for (name, profile) in &self.agent.profiles {
            if name.is_empty() {
                anyhow::bail!("agent.profiles: profile names must not be empty.");
            }
            if name.chars().any(char::is_whitespace) {
                anyhow::bail!(
                    "agent.profiles.\"{}\": profile names must not contain whitespace.",
                    name
                );
            }
            if name.starts_with('-') {
                anyhow::bail!(
                    "agent.profiles.{}: profile names must not start with '-' \
                     (it would be parsed as a flag by --agent).",
                    name
                );
            }
            if AVAILABLE_AGENTS.contains(&name.as_str()) {
                anyhow::bail!(
                    "agent.profiles.{name}: profile name collides with the built-in \
                     agent '{name}'. Configure the built-in via [agent.{name}] or \
                     rename the profile."
                );
            }

            let backend = profile.backend.as_str();
            if !AVAILABLE_AGENTS.contains(&backend) {
                anyhow::bail!(
                    "agent.profiles.{}.backend '{}' is not a known backend. Available: {}",
                    name,
                    profile.backend,
                    AVAILABLE_AGENTS.join(", ")
                );
            }

            if let Some(binary) = &profile.binary {
                if binary.trim().is_empty() {
                    anyhow::bail!(
                        "agent.profiles.{}.binary must not be empty. Remove the field to \
                         inherit [agent.{}] binary.",
                        name,
                        backend
                    );
                }
            }
            if let Some(model) = &profile.model {
                if model.trim().is_empty() {
                    anyhow::bail!(
                        "agent.profiles.{}.model must not be empty. Remove the field to \
                         inherit [agent.{}] model.",
                        name,
                        backend
                    );
                }
            }

            if let Some(effort) = &profile.effort {
                let levels = match backend {
                    "antigravity" => ANTIGRAVITY_EFFORT_LEVELS,
                    "barehand" => BAREHAND_EFFORT_LEVELS,
                    _ => anyhow::bail!(
                        "agent.profiles.{}.effort is only supported for backends \
                         \"antigravity\" and \"barehand\" (this profile uses \"{}\").",
                        name,
                        backend
                    ),
                };
                if !levels.contains(&effort.as_str()) {
                    anyhow::bail!(
                        "agent.profiles.{}.effort must be one of: {}. Got '{}'.",
                        name,
                        levels.join(", "),
                        effort
                    );
                }
            }

            if let Some(thinking) = &profile.thinking {
                if backend != "pi" {
                    anyhow::bail!(
                        "agent.profiles.{}.thinking is only supported for backend \
                         \"pi\" (this profile uses \"{}\").",
                        name,
                        backend
                    );
                }
                if !PI_THINKING_LEVELS.contains(&thinking.as_str()) {
                    anyhow::bail!(
                        "agent.profiles.{}.thinking must be one of: {}. Got '{}'.",
                        name,
                        PI_THINKING_LEVELS.join(", "),
                        thinking
                    );
                }
            }

            let barehand = BarehandAgentConfig {
                binary: None,
                provider: profile.provider.clone(),
                model: None,
                effort: None,
                api_base: profile.api_base.clone(),
                api_key_env: profile.api_key_env.clone(),
                max_turns: profile.max_turns,
                max_cost: profile.max_cost,
            };
            if backend == "barehand" {
                barehand.validate(&format!("agent.profiles.{name}"))?;
            } else {
                for (field, is_set) in [
                    ("provider", barehand.provider.is_some()),
                    ("api_base", barehand.api_base.is_some()),
                    ("api_key_env", barehand.api_key_env.is_some()),
                    ("max_turns", barehand.max_turns.is_some()),
                    ("max_cost", barehand.max_cost.is_some()),
                ] {
                    if is_set {
                        anyhow::bail!(
                            "agent.profiles.{name}.{field} is only supported for backend \
                             \"barehand\" (this profile uses \"{backend}\")."
                        );
                    }
                }
            }

            if let Some(turns) = profile.ci_fix_max_turns {
                if backend != "claude" {
                    anyhow::bail!(
                        "agent.profiles.{}.ci_fix_max_turns is only supported for backend \
                         \"claude\" (this profile uses \"{}\").",
                        name,
                        backend
                    );
                }
                if turns == 0 {
                    anyhow::bail!(
                        "agent.profiles.{}.ci_fix_max_turns must be a positive integer \
                         (got 0). Remove the field to inherit [agent.claude] \
                         ci_fix_max_turns.",
                        name
                    );
                }
            }

            // Pi: check the merged (model, thinking) pair after inheritance, so
            // an inherited `model = "...:high"` can't silently conflict with a
            // profile's `thinking = "low"` (or vice versa).
            if backend == "pi" {
                let model = profile.model.as_ref().or(self.agent.pi.model.as_ref());
                let thinking = profile
                    .thinking
                    .as_ref()
                    .or(self.agent.pi.thinking.as_ref());
                if let (Some(model), Some(thinking)) = (model, thinking) {
                    if let Some(suffix) = pi_model_thinking_suffix(model) {
                        if suffix != thinking {
                            anyhow::bail!(
                                "agent.profiles.{}: effective Pi model '{}' has a \
                                 \":<thinking>\" suffix ('{}') that conflicts with the \
                                 effective thinking level ('{}'). Values not set on the \
                                 profile are inherited from [agent.pi]; set only one, or \
                                 make them match.",
                                name,
                                model,
                                suffix,
                                thinking
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Validate the `[github_hosts.*]` section.
    ///
    /// Runs independently of daemon validation because these entries drive
    /// URL parsing used by every command — a misconfigured `web_url` would
    /// silently cause web UI URLs to be rejected without the user learning
    /// why, so this runs in both `load()` and `load_partial()`.
    ///
    /// Rejects:
    /// - Empty / malformed `host` or `web_url` values.
    /// - Two entries with the same API `host`. This also means that at most
    ///   one entry supplies the agent settings for a host.
    /// - Two entries whose derived `web_url` hostnames collide — either with
    ///   each other, or with a different entry's API `host`. Such collisions
    ///   make [`HostRegistry::canonical_host`] ambiguous and the resolution
    ///   order-dependent on `HashMap` iteration.
    fn validate_github_hosts(&self) -> Result<()> {
        // Visit entries in sorted order so error messages are deterministic
        // regardless of the underlying `HashMap` iteration order.
        let mut names: Vec<&String> = self.github_hosts.keys().collect();
        names.sort();

        // Pass 1: validate each entry in isolation and collect the API host
        // owner map. DNS hostnames are case-insensitive, so duplicates are
        // detected using a lowercased key to match how callers compare hosts
        // (see `build_repo_entry` in `src/commands/init.rs`).
        let mut api_hosts: HashMap<String, &str> = HashMap::new();
        for name in &names {
            let gh_host = &self.github_hosts[*name];
            if gh_host.host.is_empty() {
                anyhow::bail!("[github_hosts.{}]: 'host' must not be empty", name);
            }
            // A port here would silently never match anything: `split_github_url`
            // strips the port off a remote's authority before comparing, so a
            // `host = "ghe.example.com:8443"` entry would be invisible to
            // `all_url_hosts` and `parse_github_remote`. Reject it loudly and
            // say where the port does belong, rather than normalizing it away
            // and leaving the user's stated port with no effect.
            if gh_host.host.contains(':') {
                anyhow::bail!(
                    "[github_hosts.{}]: 'host' value '{}' must not include a port — a host's \
                     identity is portless. Put the port in the repository's git remote URL \
                     (e.g. https://{}/owner/repo), which is where gru reads it from.",
                    name,
                    gh_host.host,
                    gh_host.host
                );
            }
            if !gh_host.host.contains('.') {
                anyhow::bail!(
                    "[github_hosts.{}]: 'host' value '{}' does not look like a hostname (no dot)",
                    name,
                    gh_host.host
                );
            }
            let host_key = gh_host.host.to_ascii_lowercase();
            if let Some(existing_name) = api_hosts.get(&host_key) {
                anyhow::bail!(
                    "[github_hosts.{}]: duplicate host '{}' (already defined by [github_hosts.{}])",
                    name,
                    gh_host.host,
                    existing_name
                );
            }
            api_hosts.insert(host_key, name);

            if let Some(web_url) = &gh_host.web_url {
                validate_web_url(name, web_url)?;
            }
        }

        // Pass 2: check that derived web_url hostnames don't collide with
        // other entries' API or web_url hosts.
        let mut web_url_hosts: HashMap<String, &str> = HashMap::new();
        for name in &names {
            let gh_host = &self.github_hosts[*name];
            let Some(web_url) = &gh_host.web_url else {
                continue;
            };
            // Pass 1 already validated the web_url, so the extraction succeeds.
            let web_host = web_url_to_host(web_url)
                .expect("validate_web_url ensures web_url_to_host returns Some");

            let web_host_key = web_host.to_ascii_lowercase();

            // Trivial: a web_url whose hostname equals this entry's own API
            // host is redundant but unambiguous — allow it.
            if web_host_key == gh_host.host.to_ascii_lowercase() {
                continue;
            }

            // Collides with a different entry's API host?
            if let Some(other_name) = api_hosts.get(&web_host_key) {
                if *other_name != name.as_str() {
                    anyhow::bail!(
                        "[github_hosts.{}]: 'web_url' hostname '{}' collides with the 'host' of [github_hosts.{}]",
                        name,
                        web_host,
                        other_name
                    );
                }
            }

            // Collides with another entry's web_url hostname?
            if let Some(other_name) = web_url_hosts.get(&web_host_key) {
                anyhow::bail!(
                    "[github_hosts.{}]: 'web_url' hostname '{}' is also used by [github_hosts.{}]",
                    name,
                    web_host,
                    other_name
                );
            }
            web_url_hosts.insert(web_host_key, name);
        }

        Ok(())
    }

    /// `agent` and `review_agent` of every `[github_hosts.<name>]` must name a
    /// built-in backend or a profile.
    ///
    /// Separate from [`Self::validate_github_hosts`], which also runs for
    /// host-only lookups: a wrong agent name must not break those.
    fn validate_host_agents(&self) -> Result<()> {
        let mut names: Vec<&String> = self.github_hosts.keys().collect();
        names.sort();
        for name in names {
            self.validate_agent_overrides(
                &format!("[github_hosts.{name}]"),
                &self.github_hosts[name].agent_overrides(),
            )?;
        }
        Ok(())
    }

    /// The agents named in `section`'s overrides must be built-in backends or
    /// profiles.
    fn validate_agent_overrides(&self, section: &str, overrides: &AgentOverrides) -> Result<()> {
        for (field, name) in [
            ("agent", overrides.agent),
            ("review_agent", overrides.review_agent),
        ] {
            let Some(name) = name else { continue };
            if !crate::agent_registry::AVAILABLE_AGENTS.contains(&name)
                && !self.agent.profiles.contains_key(name)
            {
                anyhow::bail!(
                    "{}: unknown {} '{}'. Available: {}",
                    section,
                    field,
                    name,
                    self.agent.available_agent_names().join(", ")
                );
            }
        }
        Ok(())
    }

    /// Validate every `[repos."<spec>"]` entry.
    ///
    /// Keys must parse with [`parse_repo_entry_with_hosts`] (named hosts must
    /// exist in `[github_hosts]`), no two keys may name the same canonical
    /// `(host, owner, repo)`, and `agent`, when set, must name a built-in
    /// backend or an `[agent.profiles.<name>]` profile.
    fn validate_repo_overrides(&self) -> Result<()> {
        let registry = HostRegistry::from_config(self);
        let mut seen: HashMap<(String, String, String), &str> = HashMap::new();
        for spec in sorted_repo_keys(self) {
            if let Some((name, _)) = spec.split_once(':') {
                if !name.is_empty()
                    && !name.contains('.')
                    && !name.contains('/')
                    && !self.github_hosts.contains_key(name)
                {
                    anyhow::bail!(
                        "[repos.\"{}\"]: unknown host name '{}'. Add a [github_hosts.{}] \
                         section to config.toml, or use the 'host/owner/repo' form (a \
                         'name:' prefix must be a [github_hosts] name; a hostname, with or \
                         without a port, goes before the first '/')",
                        spec,
                        name,
                        name
                    );
                }
            }
            let Some((host, owner, repo)) = parse_repo_entry_with_hosts(spec, &self.github_hosts)
            else {
                anyhow::bail!(
                    "[repos.\"{}\"]: invalid repo spec. Expected 'owner/repo', \
                     'host/owner/repo', or 'name:owner/repo'",
                    spec
                );
            };
            // `parse_repo_entry_with_hosts` is lenient (it's shared with remote
            // parsing), so keys like "git@github.com:o/r", "o/r.git" or
            // " o/r" would parse but never match a real repo, silently leaving
            // the override unused. Reject them here.
            if let Some(problem) = repo_key_problem(&host, &owner, &repo) {
                anyhow::bail!(
                    "[repos.\"{}\"]: {}. Expected 'owner/repo', 'host/owner/repo', or \
                     'name:owner/repo'",
                    spec,
                    problem
                );
            }
            let key = canonical_repo_key(&registry, &host, &owner, &repo);
            if let Some(other) = seen.get(&key) {
                anyhow::bail!(
                    "[repos.\"{}\"]: names the same repository as [repos.\"{}\"] ({}/{}/{})",
                    spec,
                    other,
                    key.0,
                    key.1,
                    key.2
                );
            }
            seen.insert(key, spec);

            self.validate_agent_overrides(
                &format!("[repos.\"{spec}\"]"),
                &self.repos[spec].agent_overrides(),
            )?;
        }
        Ok(())
    }

    /// The agent configured for `(host, owner, repo)`, if any:
    /// `[repos."<spec>"] agent`, then `[github_hosts.<name>] agent`.
    ///
    /// Both the config keys and the inputs are normalized by
    /// `canonical_repo_key` before comparing: `:port` is stripped, a
    /// configured `web_url` hostname is mapped to its API host
    /// ([`HostRegistry::api_host_for_web_alias`], then
    /// [`HostRegistry::canonical_host`]), and everything is compared
    /// case-insensitively.
    pub(crate) fn agent_for_repo(&self, host: &str, owner: &str, repo: &str) -> Option<&str> {
        self.repo_setting(host, owner, repo, |o| o.agent)
    }

    /// The agent for automated self-reviews and the merge judge in `(host,
    /// owner, repo)`: `[repos."<spec>"] review_agent`, then
    /// `[github_hosts.<name>] review_agent`, then `[agent] review_agent`.
    /// `None` means none is set, so the usual agent resolution applies.
    pub(crate) fn review_agent_for_repo(
        &self,
        host: &str,
        owner: &str,
        repo: &str,
    ) -> Option<&str> {
        self.repo_setting(host, owner, repo, |o| o.review_agent)
            .or(self.agent.review_agent.as_deref())
    }

    /// Whether new Minions in `(host, owner, repo)` may ask questions:
    /// `[repos."<spec>"] questions`, then `[github_hosts.<name>] questions`,
    /// then `[agent] questions`.
    fn questions_for_repo(&self, host: &str, owner: &str, repo: &str) -> bool {
        self.repo_setting(host, owner, repo, |o| o.questions)
            .unwrap_or(self.agent.questions)
    }

    /// Looks up a setting for `(host, owner, repo)` in the matching `[repos.*]`
    /// entry, then, if it isn't set there, in the host's `[github_hosts.*]`
    /// entry. Uses the canonicalization described at [`Self::agent_for_repo`].
    fn repo_setting<'a, T>(
        &'a self,
        host: &str,
        owner: &str,
        repo: &str,
        get: impl Fn(AgentOverrides<'a>) -> Option<T>,
    ) -> Option<T> {
        let registry = HostRegistry::from_config(self);
        let wanted = canonical_repo_key(&registry, host, owner, repo);
        let repo_value = sorted_repo_keys(self).find_map(|spec| {
            let (h, o, r) = parse_repo_entry_with_hosts(spec, &self.github_hosts)?;
            if canonical_repo_key(&registry, &h, &o, &r) == wanted {
                get(self.repos[spec].agent_overrides())
            } else {
                None
            }
        });
        // `validate_github_hosts` rejects a second entry for the same host, so
        // at most one matches.
        repo_value.or_else(|| {
            self.github_hosts
                .values()
                .find(|h| h.host.eq_ignore_ascii_case(&wanted.0))
                .and_then(|h| get(h.agent_overrides()))
        })
    }

    /// The agent for a new Minion or stateless command in `(host, owner,
    /// repo)` when `--agent` wasn't passed: `[repos."<spec>"] agent`, then
    /// `[github_hosts.<name>] agent`, then `[agent] default`.
    pub(crate) fn default_agent_for_repo(&self, host: &str, owner: &str, repo: &str) -> &str {
        self.agent_for_repo(host, owner, repo)
            .unwrap_or(&self.agent.default)
    }

    /// `[repos.*]` entries that share `(owner, repo)` with a `daemon.repos`
    /// entry on a different host, as `(repos_key, daemon_entry)` pairs.
    ///
    /// Usually means a GHES user wrote `[repos."corp/svc"]` (github.com)
    /// instead of `[repos."corp:corp/svc"]`. `[repos.*]` entries with no
    /// `daemon.repos` counterpart are intentional non-Lab overrides and are
    /// not reported.
    pub(crate) fn repo_override_host_mismatches(&self) -> Vec<(String, String)> {
        let registry = HostRegistry::from_config(self);
        let mut out = Vec::new();
        for spec in sorted_repo_keys(self) {
            let Some((h, o, r)) = parse_repo_entry_with_hosts(spec, &self.github_hosts) else {
                continue;
            };
            let key = canonical_repo_key(&registry, &h, &o, &r);
            let mut exact = false;
            let mut mismatch: Option<&String> = None;
            for entry in &self.daemon.repos {
                let Some((dh, downer, drepo)) =
                    parse_repo_entry_with_hosts(entry, &self.github_hosts)
                else {
                    continue;
                };
                let dkey = canonical_repo_key(&registry, &dh, &downer, &drepo);
                if dkey == key {
                    exact = true;
                } else if dkey.1 == key.1 && dkey.2 == key.2 && mismatch.is_none() {
                    mismatch = Some(entry);
                }
            }
            if let (false, Some(entry)) = (exact, mismatch) {
                out.push((spec.clone(), entry.clone()));
            }
        }
        out
    }

    /// What to tell the user about each of [`Self::repo_override_host_mismatches`].
    pub(crate) fn repo_override_warnings(&self) -> Vec<String> {
        self.repo_override_host_mismatches()
            .into_iter()
            .map(|(spec, entry)| {
                format!(
                    "[repos.\"{spec}\"] names the same owner/repo as daemon.repos entry '{entry}' \
                     but on a different host, so it won't apply to that repo. Use the same host \
                     form as the daemon.repos entry (e.g. [repos.\"{entry}\"])."
                )
            })
            .collect()
    }

    /// The repos in `daemon.repos`, then those only in `[repos.*]`, each once:
    /// the spec as written, and `(host, owner, repo)`.
    pub(crate) fn configured_repos(&self) -> Vec<(&str, (String, String, String))> {
        let registry = HostRegistry::from_config(self);
        let mut seen = std::collections::HashSet::new();
        self.daemon
            .repos
            .iter()
            .chain(sorted_repo_keys(self))
            .filter_map(|spec| {
                let (host, owner, repo) = parse_repo_entry_with_hosts(spec, &self.github_hosts)?;
                seen.insert(canonical_repo_key(&registry, &host, &owner, &repo))
                    .then_some((spec.as_str(), (host, owner, repo)))
            })
            .collect()
    }

    /// Get poll interval as Duration
    pub(crate) fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.daemon.poll_interval_secs)
    }

    /// Get maximum poll interval as Duration for adaptive backoff
    pub fn poll_interval_max(&self) -> Duration {
        Duration::from_secs(self.daemon.poll_interval_max_secs)
    }

    /// Merge with CLI overrides
    pub(crate) fn with_overrides(
        mut self,
        repos: Option<Vec<String>>,
        poll_interval_secs: Option<u64>,
        max_slots: Option<usize>,
    ) -> Self {
        if let Some(repos) = repos {
            self.daemon.repos = repos;
        }

        if let Some(interval) = poll_interval_secs {
            self.daemon.poll_interval_secs = interval;
            // Ensure max stays >= base so validation won't reject the override
            if self.daemon.poll_interval_max_secs < interval {
                self.daemon.poll_interval_max_secs = interval;
            }
        }

        if let Some(slots) = max_slots {
            self.daemon.max_slots = slots;
        }

        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn config_with_ghe(repos: &[&str]) -> LabConfig {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = repos.iter().map(|r| r.to_string()).collect();
        config
    }

    #[test]
    fn test_strip_host_port() {
        assert_eq!(strip_host_port("ghe.example.com:8443"), "ghe.example.com");
        assert_eq!(strip_host_port("ghe.example.com"), "ghe.example.com");
        // Non-numeric or empty suffixes are left alone rather than truncated.
        assert_eq!(strip_host_port("ghe.example.com:"), "ghe.example.com:");
        assert_eq!(strip_host_port("ghe.example.com:x1"), "ghe.example.com:x1");
    }

    #[test]
    fn test_parse_repo_entry_tolerates_corrupted_ported_entry() {
        let hosts = HashMap::new();
        assert_eq!(
            parse_repo_entry_with_hosts("ghe.example.com:8443/owner/repo", &hosts),
            Some((
                "ghe.example.com".to_string(),
                "owner".to_string(),
                "repo".to_string()
            ))
        );
    }

    #[test]
    fn test_canonical_host_is_case_insensitive() {
        let registry = HostRegistry::from_config(&config_with_ghe(&[]));
        assert_eq!(
            registry.canonical_host("GHE.Example.COM"),
            Some("ghe.example.com".to_string())
        );
        assert_eq!(
            registry.canonical_host("GitHub.com"),
            Some("github.com".to_string())
        );
        assert_eq!(registry.canonical_host("gitlab.com"), None);
    }

    #[test]
    fn test_configured_host_for_repo_prefers_exact_repo() {
        let config = config_with_ghe(&["ghe:acme/tools", "acme/widgets"]);
        assert_eq!(
            configured_host_for_repo(&config, "acme", Some("widgets")),
            Some(("github.com".to_string(), HostMatch::Exact))
        );
        assert_eq!(
            configured_host_for_repo(&config, "acme", Some("tools")),
            Some(("ghe.example.com".to_string(), HostMatch::Exact))
        );
    }

    #[test]
    fn test_configured_host_for_repo_falls_back_to_owner_match() {
        let config = config_with_ghe(&["ghe:acme/tools"]);
        assert_eq!(
            configured_host_for_repo(&config, "acme", Some("unlisted")),
            Some(("ghe.example.com".to_string(), HostMatch::OwnerOnly))
        );
        assert_eq!(configured_host_for_repo(&config, "other", None), None);
    }

    #[test]
    fn test_configured_host_for_repo_is_case_insensitive() {
        let config = config_with_ghe(&["ghe:Acme/Tools"]);
        assert_eq!(
            configured_host_for_repo(&config, "aCME", Some("tOOLS")),
            Some(("ghe.example.com".to_string(), HostMatch::Exact))
        );
    }

    #[test]
    fn test_parse_valid_config() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo1", "owner/repo2"]
poll_interval_secs = 60
max_slots = 4
label = "gru-ready"
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();

        assert_eq!(config.daemon.repos, vec!["owner/repo1", "owner/repo2"]);
        assert_eq!(config.daemon.poll_interval_secs, 60);
        assert_eq!(config.daemon.max_slots, 4);
        assert_eq!(config.daemon.label, "gru-ready");
    }

    #[test]
    fn test_default_values() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();

        assert_eq!(config.daemon.poll_interval_secs, 30);
        assert_eq!(config.daemon.max_slots, 2);
        assert_eq!(config.daemon.label, "gru:todo");
        assert_eq!(config.daemon.max_resume_attempts, 3);
        assert_eq!(config.daemon.archive_ttl_hours, 24);
        assert!(config.daemon.clean_build_output);
        assert!(config.daemon.clean_worktrees);
        assert_eq!(config.daemon.clean_worktrees_grace_mins, 60);
        assert_eq!(config.daemon.min_free_disk_gb, 10);
        assert_eq!(config.daemon.build_jobs, default_build_jobs());
        assert!(config.daemon.build_jobs > 0);
    }

    #[test]
    fn test_disk_settings_custom() {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                b"[daemon]\nrepos = [\"owner/repo\"]\nclean_build_output = false\n\
                  clean_worktrees = false\nclean_worktrees_grace_mins = 5\n\
                  min_free_disk_gb = 0\n",
            )
            .unwrap();
        let config = LabConfig::load(temp_file.path()).unwrap();
        assert!(!config.daemon.clean_build_output);
        assert!(!config.daemon.clean_worktrees);
        assert_eq!(config.daemon.clean_worktrees_grace_mins, 5);
        assert_eq!(config.daemon.min_free_disk_gb, 0);
    }

    #[test]
    fn test_build_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let _guard = set_test_config_path(path.clone());
        assert_eq!(build_jobs(), default_build_jobs());
        for jobs in [0, 6] {
            std::fs::write(&path, format!("[daemon]\nbuild_jobs = {jobs}\n")).unwrap();
            assert_eq!(build_jobs(), jobs);
        }
        let broken_agent = "[daemon]\nbuild_jobs = 0\n[agent]\ndefault = \"deleted\"\n";
        std::fs::write(&path, broken_agent).unwrap();
        assert_eq!(build_jobs(), 0);
        for bad in ["[daemon]\nbuild_jobs = -1\n", "[daemon\n", "[agent]\n"] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(build_jobs(), default_build_jobs());
        }
    }

    #[test]
    fn test_max_resume_attempts_custom() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
max_resume_attempts = 5
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.daemon.max_resume_attempts, 5);
    }

    #[test]
    fn test_default_archive_ttl_hours_constant() {
        assert_eq!(DEFAULT_ARCHIVE_TTL_HOURS, 24);
    }

    #[test]
    fn test_archive_ttl_hours_default() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.daemon.archive_ttl_hours, 24);
    }

    #[test]
    fn test_archive_ttl_hours_custom() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
archive_ttl_hours = 48
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.daemon.archive_ttl_hours, 48);
    }

    #[test]
    fn test_validate_zero_max_resume_attempts() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.max_resume_attempts = 0;

        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validate_empty_repos() {
        let config = LabConfig::default();
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validate_invalid_repo_format() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["invalid-repo".to_string()];

        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validate_zero_max_slots() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.max_slots = 0;

        assert!(config.validate().is_err());
    }

    #[test]
    fn test_daemon_logs_defaults_and_overrides() {
        let config: LabConfig = toml::from_str("[daemon]\nrepos = [\"o/r\"]\n").unwrap();
        assert_eq!(config.daemon.logs.lab_log_max_size_mb, 10);
        assert_eq!(config.daemon.logs.lab_log_max_files, 5);
        assert_eq!(config.daemon.logs.minion_log_retention_days, 30);
        assert_eq!(config.daemon.logs.archived_log_retention_days, 30);

        let config: LabConfig = toml::from_str(
            "[daemon]\nrepos = [\"o/r\"]\n[daemon.logs]\nlab_log_max_size_mb = 2\n\
             lab_log_max_files = 3\nminion_log_retention_days = 0\n\
             archived_log_retention_days = 7\n",
        )
        .unwrap();
        assert_eq!(config.daemon.logs.lab_log_max_size_mb, 2);
        assert_eq!(config.daemon.logs.lab_log_max_files, 3);
        assert_eq!(config.daemon.logs.minion_log_retention_days, 0);
        assert_eq!(config.daemon.logs.archived_log_retention_days, 7);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_zero_lab_log_limits() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.logs.lab_log_max_size_mb = 0;
        assert!(config.validate().is_err());

        config.daemon.logs.lab_log_max_size_mb = 10;
        config.daemon.logs.lab_log_max_files = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validate_poll_interval_max_less_than_base() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.poll_interval_secs = 60;
        config.daemon.poll_interval_max_secs = 30;

        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("poll_interval_max_secs"),
            "expected validation error about poll_interval_max_secs, got: {err}"
        );
    }

    #[test]
    fn test_default_poll_interval_max() {
        let config = DaemonConfig::default();
        assert_eq!(config.poll_interval_max_secs, 300);
    }

    #[test]
    fn test_with_overrides_bumps_max_when_base_exceeds_it() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.poll_interval_max_secs = 300;

        // CLI sets base higher than max — max should be bumped automatically
        let config = config.with_overrides(None, Some(600), None);
        assert_eq!(config.daemon.poll_interval_secs, 600);
        assert_eq!(config.daemon.poll_interval_max_secs, 600);
    }

    #[test]
    fn test_with_overrides() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo1".to_string()];

        let config =
            config.with_overrides(Some(vec!["owner/repo2".to_string()]), Some(60), Some(4));

        assert_eq!(config.daemon.repos, vec!["owner/repo2"]);
        assert_eq!(config.daemon.poll_interval_secs, 60);
        assert_eq!(config.daemon.max_slots, 4);
    }

    #[test]
    fn test_poll_interval() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["owner/repo".to_string()];
        config.daemon.poll_interval_secs = 45;

        assert_eq!(config.poll_interval(), Duration::from_secs(45));
    }

    #[test]
    fn test_agent_config_defaults() {
        let config = AgentConfig::default();
        assert_eq!(config.default, "claude");
        assert!(config.claude.binary.is_none());
    }

    #[test]
    fn test_agent_config_missing_section_defaults_to_claude() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.agent.default, "claude");
        assert!(config.agent.claude.binary.is_none());
    }

    #[test]
    fn test_agent_config_with_agent_section() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent]
default = "claude"

[agent.claude]
binary = "/usr/local/bin/claude"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.agent.default, "claude");
        assert_eq!(
            config.agent.claude.binary.as_deref(),
            Some("/usr/local/bin/claude")
        );
    }

    #[test]
    fn test_agent_config_pi_section_absent() {
        // Load a minimal TOML file with no [agent.pi] section through the
        // real deserialization path (rather than constructing AgentConfig
        // directly) so this test actually exercises `#[serde(default)]`
        // filling in PiAgentConfig, not just the Default impl.
        let config_toml = "[daemon]\nrepos = [\"owner/repo\"]\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert!(config.agent.pi.binary.is_none());
        assert!(config.agent.pi.model.is_none());
        assert!(config.agent.pi.thinking.is_none());
    }

    #[test]
    fn test_agent_config_pi_section_parses() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent.pi]
binary = "/opt/tools/pi"
model = "anthropic/claude-sonnet-5:high"
thinking = "high"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.agent.pi.binary.as_deref(), Some("/opt/tools/pi"));
        assert_eq!(
            config.agent.pi.model.as_deref(),
            Some("anthropic/claude-sonnet-5:high")
        );
        assert_eq!(config.agent.pi.thinking.as_deref(), Some("high"));
    }

    #[test]
    fn test_agent_config_codex_section_absent() {
        // Load a minimal TOML file with no [agent.codex] section through the
        // real deserialization path so this test exercises `#[serde(default)]`
        // filling in CodexAgentConfig, not just the Default impl.
        let config_toml = "[daemon]\nrepos = [\"owner/repo\"]\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert!(config.agent.codex.binary.is_none());
        assert!(config.agent.codex.model.is_none());
    }

    #[test]
    fn test_agent_config_codex_section_parses() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent.codex]
binary = "/opt/tools/codex"
model = "gpt-6-sol"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(
            config.agent.codex.binary.as_deref(),
            Some("/opt/tools/codex")
        );
        assert_eq!(config.agent.codex.model.as_deref(), Some("gpt-6-sol"));
    }

    #[test]
    fn test_agent_codex_binary_empty_is_rejected() {
        let config_toml = "[agent.codex]\nbinary = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.codex.binary"), "{}", msg);
    }

    #[test]
    fn test_agent_codex_model_empty_is_rejected() {
        let config_toml = "[agent.codex]\nmodel = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.codex.model"), "{}", msg);
    }

    #[test]
    fn test_agent_config_antigravity_section_absent() {
        let config_toml = "[daemon]\nrepos = [\"owner/repo\"]\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert!(config.agent.antigravity.binary.is_none());
        assert!(config.agent.antigravity.model.is_none());
        assert!(config.agent.antigravity.effort.is_none());
    }

    #[test]
    fn test_agent_config_antigravity_section_parses() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent.antigravity]
binary = "/opt/tools/agy"
model = "gemini-4-neon-high"
effort = "xhigh"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(
            config.agent.antigravity.binary.as_deref(),
            Some("/opt/tools/agy")
        );
        assert_eq!(
            config.agent.antigravity.model.as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(config.agent.antigravity.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn test_agent_antigravity_blank_fields_rejected() {
        for (field, value) in [
            ("binary", ""),
            ("binary", "   "),
            ("model", ""),
            ("model", " \t "),
        ] {
            let config_toml = format!("[agent.antigravity]\n{} = \"{}\"\n", field, value);
            let mut temp_file = NamedTempFile::new().unwrap();
            temp_file.write_all(config_toml.as_bytes()).unwrap();
            temp_file.flush().unwrap();

            let result = LabConfig::load_partial(temp_file.path());
            let msg = format!(
                "{}",
                result.expect_err(&format!("{} = {:?} should be rejected", field, value))
            );
            assert!(
                msg.contains(&format!("agent.antigravity.{}", field)),
                "{}",
                msg
            );
            if field == "binary" {
                assert!(msg.contains("\"agy\""), "{}", msg);
            }
        }
    }

    #[test]
    fn test_agent_antigravity_effort_invalid_is_rejected() {
        for effort in ["extreme", "off", "minimal", "HIGH", ""] {
            let config_toml = format!("[agent.antigravity]\neffort = \"{}\"\n", effort);
            let mut temp_file = NamedTempFile::new().unwrap();
            temp_file.write_all(config_toml.as_bytes()).unwrap();
            temp_file.flush().unwrap();

            let result = LabConfig::load_partial(temp_file.path());
            let msg = format!(
                "{}",
                result.expect_err(&format!("effort {:?} should be rejected", effort))
            );
            assert!(msg.contains("agent.antigravity.effort"), "{}", msg);
        }
    }

    #[test]
    fn test_agent_antigravity_effort_valid_levels_accepted() {
        for level in ANTIGRAVITY_EFFORT_LEVELS {
            let config_toml = format!("[agent.antigravity]\neffort = \"{}\"\n", level);
            let mut temp_file = NamedTempFile::new().unwrap();
            temp_file.write_all(config_toml.as_bytes()).unwrap();
            temp_file.flush().unwrap();

            let result = LabConfig::load_partial(temp_file.path());
            assert!(
                result.is_ok(),
                "level {} should be accepted: {:?}",
                level,
                result.err()
            );
        }
    }

    #[test]
    fn test_agent_pi_binary_empty_is_rejected() {
        let config_toml = "[agent.pi]\nbinary = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.pi.binary"), "{}", msg);
    }

    #[test]
    fn test_agent_claude_model_empty_is_rejected() {
        let config_toml = "[agent.claude]\nmodel = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.claude.model"), "{}", msg);
    }

    #[test]
    fn test_agent_pi_model_empty_is_rejected() {
        let config_toml = "[agent.pi]\nmodel = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.pi.model"), "{}", msg);
    }

    #[test]
    fn test_agent_pi_thinking_invalid_is_rejected() {
        let config_toml = "[agent.pi]\nthinking = \"extreme\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.pi.thinking"), "{}", msg);
    }

    #[test]
    fn test_agent_pi_thinking_valid_levels_accepted() {
        for level in PI_THINKING_LEVELS {
            let config_toml = format!("[agent.pi]\nthinking = \"{}\"\n", level);
            let mut temp_file = NamedTempFile::new().unwrap();
            temp_file.write_all(config_toml.as_bytes()).unwrap();
            temp_file.flush().unwrap();

            let result = LabConfig::load_partial(temp_file.path());
            assert!(
                result.is_ok(),
                "level {} should be accepted: {:?}",
                level,
                result.err()
            );
        }
    }

    #[test]
    fn test_agent_pi_model_thinking_suffix_conflict_is_rejected() {
        let config_toml =
            "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5:high\"\nthinking = \"low\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("agent.pi.model"), "{}", msg);
        assert!(msg.contains("agent.pi.thinking"), "{}", msg);
    }

    #[test]
    fn test_agent_pi_model_thinking_suffix_matching_is_accepted() {
        let config_toml =
            "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5:high\"\nthinking = \"high\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn test_agent_pi_model_without_thinking_suffix_ignores_thinking_check() {
        // "provider/id" with no ":<thinking>" suffix — the ':' check must not
        // misfire on a plain model string that happens to contain no colon,
        // nor treat an unrelated colon-suffix (not a thinking level) as a conflict.
        let config_toml = "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5\"\nthinking = \"low\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn test_agent_config_custom_default() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent]
default = "codex"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.agent.default, "codex");
    }

    #[test]
    fn test_agent_config_antigravity_default_accepted() {
        let config_toml =
            "[daemon]\nrepos = [\"owner/repo\"]\n\n[agent]\ndefault = \"antigravity\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.agent.default, "antigravity");
    }

    #[test]
    fn test_agent_config_unknown_default_rejected_by_load() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[agent]
default = "aider"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("Unknown agent.default 'aider'"), "{}", msg);
    }

    #[test]
    fn test_ci_fix_max_turns_parses() {
        let config_toml = "[agent.claude]\nci_fix_max_turns = 50\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load_partial(temp_file.path()).unwrap();
        assert_eq!(config.agent.claude.ci_fix_max_turns, Some(50));
    }

    #[test]
    fn test_ci_fix_max_turns_default_is_none() {
        let config = LabConfig::default();
        assert!(config.agent.claude.ci_fix_max_turns.is_none());
    }

    #[test]
    fn test_ci_fix_max_turns_zero_is_rejected_by_load_partial() {
        let config_toml = "[agent.claude]\nci_fix_max_turns = 0\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("ci_fix_max_turns"),
            "error should mention the field: {msg}"
        );
    }

    #[test]
    fn test_ci_fix_max_turns_zero_is_rejected_by_load() {
        // gru lab uses LabConfig::load() — ensure it also rejects ci_fix_max_turns = 0.
        let config_toml =
            "[daemon]\nrepos = [\"owner/repo\"]\n\n[agent.claude]\nci_fix_max_turns = 0\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("ci_fix_max_turns"),
            "error should mention the field: {msg}"
        );
    }

    #[test]
    fn test_empty_claude_binary_is_rejected_by_load_partial() {
        let config_toml = "[agent.claude]\nbinary = \"\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("agent.claude.binary"),
            "error should mention the field: {msg}"
        );
    }

    #[test]
    fn test_whitespace_only_claude_binary_is_rejected() {
        let config_toml = "[agent.claude]\nbinary = \"   \"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_merge_config_defaults() {
        let config = MergeConfig::default();
        assert_eq!(config.confidence_threshold, 8);
    }

    #[test]
    fn test_merge_config_missing_section_uses_defaults() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.merge.confidence_threshold, 8);
        assert_eq!(config.merge.policy_mode, PolicyMode::Enforce);
    }

    #[test]
    fn test_default_config_toml_is_valid_when_uncommented() {
        // Verify the config options parse as valid TOML when uncommented.
        // Skip header/description comments that aren't TOML config lines.
        let template = LabConfig::default_config_toml();
        let uncommented: String = template
            .lines()
            .map(|line| {
                let trimmed = line.trim();
                if let Some(stripped) = trimmed.strip_prefix("# ") {
                    // Only uncomment lines that look like TOML (key=val or [section])
                    let s = stripped.trim();
                    if s.starts_with('[') || s.contains(" = ") {
                        return stripped.to_string();
                    }
                    // Keep description comments as-is
                    format!("# {}", stripped)
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let config: LabConfig = toml::from_str(&uncommented)
            .expect("Default config template should be valid TOML when uncommented");
        assert_eq!(config.daemon.poll_interval_secs, 30);
        assert_eq!(config.daemon.max_slots, 2);
        assert_eq!(config.daemon.label, "gru:todo");
        assert_eq!(config.agent.default, "claude");
        assert_eq!(config.merge.confidence_threshold, 8);
    }

    #[test]
    fn test_write_default_config_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let created = LabConfig::write_default_config(&config_path).unwrap();
        assert!(created);
        assert!(config_path.exists());

        let contents = fs::read_to_string(&config_path).unwrap();
        assert!(contents.contains("[daemon]"));
        assert!(contents.contains("poll_interval_secs"));
    }

    #[test]
    fn test_write_default_config_skips_existing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        // Write custom content first
        fs::write(&config_path, "custom config").unwrap();

        let created = LabConfig::write_default_config(&config_path).unwrap();
        assert!(!created);

        // Verify content was not overwritten
        let contents = fs::read_to_string(&config_path).unwrap();
        assert_eq!(contents, "custom config");
    }

    #[test]
    fn test_write_default_config_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("nested").join("dir").join("config.toml");

        let created = LabConfig::write_default_config(&config_path).unwrap();
        assert!(created);
        assert!(config_path.exists());
    }

    #[test]
    fn test_merge_config_custom_threshold() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]

[merge]
confidence_threshold = 6
policy_mode = "observe"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.merge.confidence_threshold, 6);
        assert_eq!(config.merge.policy_mode, PolicyMode::Observe);
    }

    #[test]
    fn test_github_hosts_default() {
        let config = LabConfig::default();
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["github.com"]);
    }

    #[test]
    fn test_github_hosts_derived_from_repos() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo", "ghe.example.com/org/service", "git.corp.net/team/app"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["ghe.example.com", "git.corp.net", "github.com"]);
    }

    #[test]
    fn test_github_hosts_deduplicates() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo1", "ghe.example.com/org/svc1", "ghe.example.com/org/svc2"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["ghe.example.com", "github.com"]);
    }

    // --- parse_repo_entry tests ---

    /// Convenience wrapper for tests that don't need named host resolution.
    fn parse_repo_entry(spec: &str) -> Option<(String, String, String)> {
        parse_repo_entry_with_hosts(spec, &HashMap::new())
    }

    #[test]
    fn test_parse_repo_entry_owner_repo() {
        let result = parse_repo_entry("owner/repo");
        assert_eq!(
            result,
            Some((
                "github.com".to_string(),
                "owner".to_string(),
                "repo".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_repo_entry_host_owner_repo() {
        let result = parse_repo_entry("ghe.example.com/org/service");
        assert_eq!(
            result,
            Some((
                "ghe.example.com".to_string(),
                "org".to_string(),
                "service".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_repo_entry_named_host() {
        let mut hosts = HashMap::new();
        hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        let result = parse_repo_entry_with_hosts("netflix:corp/service", &hosts);
        assert_eq!(
            result,
            Some((
                "git.netflix.net".to_string(),
                "corp".to_string(),
                "service".to_string()
            ))
        );
    }

    #[test]
    fn test_parse_repo_entry_named_host_unknown_name() {
        let hosts = HashMap::new();
        assert_eq!(
            parse_repo_entry_with_hosts("netflix:corp/service", &hosts),
            None
        );
    }

    #[test]
    fn test_parse_repo_entry_named_host_empty_prefix() {
        let hosts = HashMap::new();
        assert_eq!(parse_repo_entry_with_hosts(":owner/repo", &hosts), None);
    }

    #[test]
    fn test_parse_repo_entry_named_host_invalid_rest() {
        let mut hosts = HashMap::new();
        hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        // Missing repo part
        assert_eq!(parse_repo_entry_with_hosts("netflix:corp", &hosts), None);
        // Empty owner
        assert_eq!(parse_repo_entry_with_hosts("netflix:/repo", &hosts), None);
        // Empty repo
        assert_eq!(parse_repo_entry_with_hosts("netflix:corp/", &hosts), None);
    }

    #[test]
    fn test_parse_repo_entry_no_dot_in_three_parts_rejected() {
        // "a/b/c" where "a" has no dot should be rejected (not a valid host)
        assert_eq!(parse_repo_entry("a/b/c"), None);
    }

    #[test]
    fn test_parse_repo_entry_empty_parts() {
        assert_eq!(parse_repo_entry(""), None);
        assert_eq!(parse_repo_entry("/repo"), None);
        assert_eq!(parse_repo_entry("owner/"), None);
        assert_eq!(parse_repo_entry("host.com//repo"), None);
        assert_eq!(parse_repo_entry("host.com/owner/"), None);
    }

    #[test]
    fn test_parse_repo_entry_too_many_slashes() {
        assert_eq!(parse_repo_entry("a/b/c/d"), None);
    }

    #[test]
    fn test_parse_repo_entry_single_segment() {
        assert_eq!(parse_repo_entry("justrepo"), None);
    }

    // --- HostRegistry tests ---

    #[test]
    fn test_host_registry_default_config() {
        let config = LabConfig::default();
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["github.com"]);
    }

    #[test]
    fn test_host_registry_from_config_with_github_hosts() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);
        // all_url_hosts includes both API host (git.netflix.net) and web UI host (github.netflix.net)
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(
            hosts,
            vec!["git.netflix.net", "github.com", "github.netflix.net"]
        );
    }

    #[test]
    fn test_configured_github_com_entry_keeps_its_web_url() {
        let mut config = LabConfig::default();
        // Cased differently on purpose: the built-in github.com default must
        // not shadow a configured entry just because the two are spelled
        // differently but resolve to the same host.
        config.github_hosts.insert(
            "gh".to_string(),
            GhHostConfig {
                host: "GitHub.com".to_string(),
                web_url: Some("https://ui.github.com".to_string()),
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["github.com", "ui.github.com"]);
        assert_eq!(
            registry.canonical_host("ui.github.com").as_deref(),
            Some("github.com")
        );
    }

    #[test]
    fn test_canonical_host_resolves_web_url_to_api_host() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);

        // Web UI hostname resolves to API host
        assert_eq!(
            registry.canonical_host("github.netflix.net").as_deref(),
            Some("git.netflix.net")
        );
        // API host resolves to itself
        assert_eq!(
            registry.canonical_host("git.netflix.net").as_deref(),
            Some("git.netflix.net")
        );
        // github.com is always recognized
        assert_eq!(
            registry.canonical_host("github.com").as_deref(),
            Some("github.com")
        );
        // Unknown hosts return None
        assert_eq!(registry.canonical_host("unknown.example.com"), None);
    }

    #[test]
    fn test_canonical_host_without_web_url() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);

        // Configured API host resolves to itself
        assert_eq!(
            registry.canonical_host("ghe.example.com").as_deref(),
            Some("ghe.example.com")
        );
        // No web URL is configured, so nothing maps here
        assert_eq!(registry.canonical_host("ghe-web.example.com"), None);
    }

    #[test]
    fn test_all_url_hosts_without_web_url() {
        // Without web_url, all_url_hosts returns the same set as the API hosts
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["ghe.example.com", "github.com"]);
    }

    #[test]
    fn test_all_url_hosts_web_url_with_port_and_path() {
        // Hostname extraction strips scheme, path, and port
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net:443/".to_string()),
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(
            hosts,
            vec!["git.netflix.net", "github.com", "github.netflix.net"]
        );
    }

    #[test]
    fn test_host_registry_includes_legacy_repo_hosts() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["ghe.example.com/org/repo".to_string()];
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["ghe.example.com", "github.com"]);
    }

    #[test]
    fn test_host_registry_includes_named_repo_hosts() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["netflix:corp/service".to_string()];
        let registry = HostRegistry::from_config(&config);
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["git.netflix.net", "github.com"]);
    }

    // --- Validation tests for named host references ---

    #[test]
    fn test_validate_named_host_reference_valid() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["netflix:corp/service".to_string()];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_named_host_reference_unknown() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["netflix:corp/service".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("Unknown host name 'netflix'"));
    }

    #[test]
    fn test_validate_named_host_reference_empty_prefix() {
        let mut config = LabConfig::default();
        config.daemon.repos = vec![":owner/repo".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("Empty host name prefix"));
    }

    #[test]
    fn test_validate_github_host_empty_host() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "bad".to_string(),
            GhHostConfig {
                host: "".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("'host' must not be empty"));
    }

    #[test]
    fn test_validate_github_host_no_dot() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "bad".to_string(),
            GhHostConfig {
                host: "localhost".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("does not look like a hostname"));
    }

    #[test]
    fn test_validate_github_host_rejects_port() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.example.com:8443".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["ghe:owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        // A ported entry would never match a remote, so it must not load
        // quietly — and the message has to say where the port does go.
        assert!(err.contains("must not include a port"), "{err}");
        assert!(err.contains("remote URL"), "{err}");
    }

    #[test]
    fn test_validate_github_host_duplicate_host() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "alpha".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.github_hosts.insert(
            "beta".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: Some("https://ghe.example.com".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("duplicate host 'ghe.example.com'"));
    }

    #[test]
    fn test_validate_github_host_duplicate_host_case_insensitive() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "alpha".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.github_hosts.insert(
            "beta".to_string(),
            GhHostConfig {
                host: "GHE.Example.COM".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("duplicate host"));
    }

    #[test]
    fn test_validate_github_host_rejects_web_url_missing_scheme() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("is not a valid URL"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_github_host_rejects_empty_web_url() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some(String::new()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("must not be empty"), "unexpected error: {err}");
    }

    #[test]
    fn test_validate_github_host_rejects_web_url_empty_hostname() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https:///path".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("is not a valid URL"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_github_host_rejects_web_url_no_dot() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "local".to_string(),
            GhHostConfig {
                host: "git.local.example.com".to_string(),
                web_url: Some("https://localhost".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("does not look like a hostname"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_github_host_accepts_valid_web_url() {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_github_host_rejects_duplicate_web_url_hosts() {
        // Two entries claim the same web_url hostname → canonical_host()
        // would resolve non-deterministically.
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "alpha".to_string(),
            GhHostConfig {
                host: "git.alpha.example.com".to_string(),
                web_url: Some("https://web.example.com".to_string()),
                ..Default::default()
            },
        );
        config.github_hosts.insert(
            "beta".to_string(),
            GhHostConfig {
                host: "git.beta.example.com".to_string(),
                web_url: Some("https://web.example.com".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("'web_url' hostname 'web.example.com' is also used by"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_github_host_rejects_web_url_colliding_with_other_api_host() {
        // One entry's web_url hostname equals another entry's API host →
        // ambiguous mapping.
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "alpha".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        config.github_hosts.insert(
            "beta".to_string(),
            GhHostConfig {
                host: "git.other.net".to_string(),
                web_url: Some("https://git.netflix.net".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("'web_url' hostname 'git.netflix.net' collides with the 'host'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_github_host_allows_web_url_equal_to_own_api_host() {
        // Redundant but unambiguous: web_url hostname matches this entry's
        // own API host. Allowed because it doesn't create ambiguity.
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://git.netflix.net".to_string()),
                ..Default::default()
            },
        );
        config.daemon.repos = vec!["owner/repo".to_string()];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_load_partial_validates_web_url() {
        // load_partial() must also reject a malformed web_url because URL
        // parsing is used by non-daemon commands like `gru do`.
        let config_toml = r#"
[github_hosts.netflix]
host = "git.netflix.net"
web_url = "github.netflix.net"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let err = LabConfig::load_partial(temp_file.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is not a valid URL"),
            "unexpected error: {err}"
        );
    }

    // --- Config parsing with github_hosts ---

    #[test]
    fn test_parse_config_with_github_hosts() {
        let config_toml = r#"
[github_hosts.netflix]
host = "git.netflix.net"
web_url = "https://github.netflix.net"

[daemon]
repos = ["netflix:corp/service"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        assert_eq!(config.github_hosts.len(), 1);
        let netflix = config.github_hosts.get("netflix").unwrap();
        assert_eq!(netflix.host, "git.netflix.net");
        assert_eq!(
            netflix.web_url.as_deref(),
            Some("https://github.netflix.net")
        );
        assert_eq!(config.daemon.repos, vec!["netflix:corp/service"]);
    }

    #[test]
    fn test_parse_config_github_hosts_without_web_url() {
        let config_toml = r#"
[github_hosts.corp]
host = "ghe.corp.com"

[daemon]
repos = ["corp:team/app"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load(temp_file.path()).unwrap();
        let corp = config.github_hosts.get("corp").unwrap();
        assert_eq!(corp.host, "ghe.corp.com");
        assert!(corp.web_url.is_none());
    }

    #[test]
    fn test_default_config_toml_contains_github_hosts_example() {
        let template = LabConfig::default_config_toml();
        assert!(template.contains("[github_hosts."));
        assert!(template.contains("host ="));
        assert!(template.contains("web_url ="));
    }

    #[test]
    fn config_example_parses() {
        let content = include_str!("../docs/config.example.toml");
        // Stop before the "Full GHES example" section to avoid duplicate table headers
        assert!(
            content.contains("Full GHES example"),
            "docs/config.example.toml must contain a 'Full GHES example' section; \
             update the sentinel if the heading changed"
        );
        let content = content.split("Full GHES example").next().unwrap();
        // Uncomment lines (strip repeated "# " prefixes to handle double-commented
        // lines like `# # web_url = ...`), then keep only TOML-meaningful lines.
        // This filters out descriptive prose while preserving section headers,
        // key = value pairs, array elements, and comments.
        let uncommented: String = content
            .lines()
            .map(|l| {
                let mut s = l;
                while let Some(stripped) = s.strip_prefix("# ") {
                    s = stripped;
                }
                s
            })
            .filter(|l| {
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') || t.starts_with('[') || t == "]" {
                    return true;
                }
                // key = value: key must be a bare TOML key, value must start
                // with a TOML value token
                if let Some(eq_pos) = t.find(" = ") {
                    let key = t[..eq_pos].trim();
                    let val = t[eq_pos + 3..].trim();
                    return !key.is_empty()
                        && key
                            .chars()
                            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
                        && (val.starts_with('"')
                            || val.starts_with('\'')
                            || val.starts_with('[')
                            || val.starts_with('{')
                            || val == "true"
                            || val == "false"
                            || val.starts_with(|c: char| c.is_ascii_digit()));
                }
                // Array string element: indented "value", or "value"
                if l.starts_with(' ') && t.starts_with('"') {
                    return t.ends_with("\",") || t.ends_with('"');
                }
                false
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Detects fields in the example that don't exist in LabConfig (e.g.,
        // renamed or stale fields), which plain toml::from_str ignores.
        let deserializer = toml::Deserializer::parse(&uncommented)
            .expect("docs/config.example.toml should be valid TOML");
        let (_config, ignored) = deserialize_with_unknown_keys(deserializer)
            .expect("docs/config.example.toml should parse against LabConfig");
        assert!(
            ignored.is_empty(),
            "docs/config.example.toml contains fields not recognized by LabConfig: {:?}",
            ignored
        );
    }

    #[test]
    fn test_load_partial_loads_config() {
        let config_toml = r#"
[agent]
default = "codex"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let config = LabConfig::load_partial(temp_file.path()).unwrap();
        assert_eq!(config.agent.default, "codex");
    }

    #[test]
    fn test_load_partial_nonexistent_file_returns_error() {
        let result = LabConfig::load_partial(Path::new("/nonexistent/config.toml"));
        assert!(result.is_err());
    }

    #[test]
    fn test_set_test_config_path_overrides_try_load() {
        let config_toml = r#"
[agent]
default = "codex"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
        let config = super::try_load_config().expect("should load from override path");
        assert_eq!(config.agent.default, "codex");
    }

    // `resolve_config_path` is tested directly below rather than by mutating
    // the real `GRU_CONFIG_PATH` process env var: env vars are process-global,
    // so a test that calls `std::env::set_var` could race under cargo test's
    // threaded runner against any other test calling `try_load_config()`
    // concurrently (this repo's `just test` uses cargo nextest, which is
    // process-per-test and wouldn't have this problem, but `cargo test` is
    // also supported). Parameterizing on the env var's value instead avoids
    // touching shared process state at all.

    #[test]
    fn test_resolve_config_path_uses_env_override_when_present() {
        let path = resolve_config_path(Some(std::ffi::OsString::from("/tmp/lab-config.toml")))
            .expect("should resolve from the override");
        assert_eq!(path, PathBuf::from("/tmp/lab-config.toml"));
    }

    #[test]
    fn test_resolve_config_path_falls_back_to_default_without_override() {
        let path =
            resolve_config_path(None).expect("should resolve the default ~/.gru/config.toml");
        assert_eq!(path, LabConfig::default_path().unwrap());
    }

    #[test]
    fn test_validate_agent_rejects_unknown_default() {
        let config_toml = r#"
[agent]
default = "test-agent"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::load_partial(temp_file.path());
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(
            msg.contains("Unknown agent.default 'test-agent'"),
            "{}",
            msg
        );
        assert!(msg.contains("claude"), "{}", msg);
        assert!(msg.contains("codex"), "{}", msg);
    }

    #[test]
    fn test_try_load_config_missing_file_returns_none() {
        // A path that doesn't exist returns None without any log output.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created.toml");

        let _guard = super::set_test_config_path(missing);
        assert!(super::try_load_config().is_none());
    }

    #[test]
    fn test_try_load_config_invalid_file_returns_none_and_logs() {
        // A file that exists but fails validation returns None. load_or_warn
        // emits the error via log::warn rather than swallowing it silently —
        // we can't easily capture the log in a unit test, but we can at
        // least confirm invalid config doesn't masquerade as valid.
        let mut temp_file = NamedTempFile::new().unwrap();
        let bad_config = r#"
[github_hosts.netflix]
host = "git.netflix.net"
web_url = "github.netflix.net"
"#;
        temp_file.write_all(bad_config.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
        assert!(
            super::try_load_config().is_none(),
            "try_load_config should return None when the file fails validation"
        );
    }

    #[test]
    fn test_load_host_registry_falls_back_when_config_invalid() {
        // When the config file is present but invalid, load_host_registry
        // falls back to the default registry rather than panicking.
        let mut temp_file = NamedTempFile::new().unwrap();
        let bad_config = r#"
[github_hosts.netflix]
host = "git.netflix.net"
web_url = ""
"#;
        temp_file.write_all(bad_config.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
        let registry = super::load_host_registry();
        // Default registry only has github.com — the malformed entry is
        // dropped rather than silently accepted.
        let mut hosts = registry.all_url_hosts();
        hosts.sort();
        assert_eq!(hosts, vec!["github.com"]);
    }

    #[test]
    fn test_set_test_config_path_guard_clears_on_drop() {
        let config_toml = "[agent]\ndefault = \"codex\"\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        {
            let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
            assert!(super::try_load_config().is_some());
        }

        // After guard drops, the override should be cleared
        super::TEST_CONFIG_PATH_OVERRIDE.with(|cell| {
            assert!(cell.borrow().is_none());
        });
    }

    #[test]
    fn test_add_repo_to_config_new_daemon_section() {
        // Config exists but has no [daemon] section
        let config_toml = "# My config\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::add_repo_to_config(temp_file.path(), "owner/repo").unwrap();
        assert!(result, "should return true when repo was added");

        let contents = fs::read_to_string(temp_file.path()).unwrap();
        assert!(contents.contains("# My config"), "should preserve comments");
        let reloaded: LabConfig = toml::from_str(&contents).unwrap();
        assert_eq!(reloaded.daemon.repos, vec!["owner/repo"]);
    }

    #[test]
    fn test_add_repo_to_config_existing_repos() {
        let config_toml = r#"
[daemon]
repos = ["foo/bar"]
poll_interval_secs = 60
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::add_repo_to_config(temp_file.path(), "baz/qux").unwrap();
        assert!(result);

        let contents = fs::read_to_string(temp_file.path()).unwrap();
        let reloaded: LabConfig = toml::from_str(&contents).unwrap();
        assert_eq!(reloaded.daemon.repos, vec!["foo/bar", "baz/qux"]);
        assert_eq!(
            reloaded.daemon.poll_interval_secs, 60,
            "should preserve other settings"
        );
    }

    #[test]
    fn test_add_repo_to_config_already_present() {
        let config_toml = r#"
[daemon]
repos = ["owner/repo"]
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::add_repo_to_config(temp_file.path(), "owner/repo").unwrap();
        assert!(!result, "should return false when repo already present");

        let contents = fs::read_to_string(temp_file.path()).unwrap();
        let reloaded: LabConfig = toml::from_str(&contents).unwrap();
        assert_eq!(reloaded.daemon.repos, vec!["owner/repo"]);
    }

    #[test]
    fn test_add_repo_to_config_with_host() {
        let config_toml = "# empty config\n";
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(config_toml.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let result = LabConfig::add_repo_to_config(temp_file.path(), "ghe.co/owner/repo").unwrap();
        assert!(result);

        let contents = fs::read_to_string(temp_file.path()).unwrap();
        let reloaded: LabConfig = toml::from_str(&contents).unwrap();
        assert_eq!(reloaded.daemon.repos, vec!["ghe.co/owner/repo"]);
    }

    #[test]
    fn test_add_repo_to_config_default_config_template() {
        // Simulate the flow: write_default_config then add_repo_to_config
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        LabConfig::write_default_config(&config_path).unwrap();
        let result = LabConfig::add_repo_to_config(&config_path, "owner/repo").unwrap();
        assert!(result);

        let contents = fs::read_to_string(&config_path).unwrap();
        // Comments from default template should be preserved
        assert!(contents.contains("# Gru configuration file"));
        // [daemon] section should appear after the header comment, not before
        let comment_pos = contents.find("# Gru configuration file").unwrap();
        let daemon_pos = contents.find("[daemon]").unwrap();
        assert!(
            comment_pos < daemon_pos,
            "[daemon] should appear after the file header comment"
        );
        let reloaded: LabConfig = toml::from_str(&contents).unwrap();
        assert_eq!(reloaded.daemon.repos, vec!["owner/repo"]);
    }

    // ── Agent profiles ([agent.profiles.<name>]) ──────────────────────

    #[cfg(unix)]
    #[test]
    fn test_try_load_merge_config_unreadable_metadata_is_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("locked");
        std::fs::create_dir(&sub).unwrap();
        let path = sub.join("config.toml");
        std::fs::write(&path, "[merge]\npolicy_mode = \"observe\"\n").unwrap();
        let _guard = set_test_config_path(path.clone());
        assert_eq!(
            try_load_merge_config().unwrap().unwrap().policy_mode,
            PolicyMode::Observe
        );
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = try_load_merge_config();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root can read through a 000 directory, so the check only means
        // something for a normal user.
        if !running_as_root() {
            assert!(result.is_err(), "{result:?}");
        }
        // A genuinely missing file is still "no config".
        let _guard = set_test_config_path(dir.path().join("missing.toml"));
        assert!(try_load_merge_config().unwrap().is_none());
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        // SAFETY: geteuid has no preconditions and can't fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn test_parse_merge_config_ignores_other_sections() {
        // An [agent] default naming a missing profile fails full loading but
        // must not discard the merge settings.
        let toml_str =
            "[agent]\ndefault = \"deleted-profile\"\n\n[merge]\npolicy_mode = \"observe\"\n";
        assert!(load_partial_str(toml_str).is_err());
        let merge = LabConfig::parse_merge_config(toml_str).unwrap();
        assert_eq!(merge.policy_mode, PolicyMode::Observe);
        // Absent [merge]: defaults.
        let merge = LabConfig::parse_merge_config("[daemon]\n").unwrap();
        assert_eq!(merge.policy_mode, PolicyMode::Enforce);
        // An invalid [merge] or file is an error, not a silent default.
        assert!(LabConfig::parse_merge_config("[merge]\npolicy_mode = \"maybe\"\n").is_err());
        assert!(LabConfig::parse_merge_config("not toml [").is_err());
    }

    fn load_partial_str(toml_str: &str) -> Result<LabConfig> {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(toml_str.as_bytes()).unwrap();
        temp_file.flush().unwrap();
        LabConfig::load_partial(temp_file.path())
    }

    fn profile_err(toml_str: &str) -> String {
        format!(
            "{:#}",
            load_partial_str(toml_str).expect_err("config should be rejected")
        )
    }

    #[test]
    fn test_agent_profiles_parse_all_fields() {
        let cfg = load_partial_str(
            r#"
[agent]
default = "agy-high"

[agent.profiles.agy-high]
backend = "antigravity"
binary = "/opt/agy"
model = "gemini-4-neon-high"
effort = "high"

[agent.profiles.pi-low]
backend = "pi"
thinking = "low"

[agent.profiles.claude-sonnet]
backend = "claude"
model = "sonnet"
ci_fix_max_turns = 40
"#,
        )
        .unwrap();
        assert_eq!(cfg.agent.default, "agy-high");
        let agy = &cfg.agent.profiles["agy-high"];
        assert_eq!(agy.backend, "antigravity");
        assert_eq!(agy.binary.as_deref(), Some("/opt/agy"));
        assert_eq!(agy.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(agy.effort.as_deref(), Some("high"));
        assert_eq!(
            cfg.agent.profiles["pi-low"].thinking.as_deref(),
            Some("low")
        );
        assert_eq!(
            cfg.agent.profiles["claude-sonnet"].ci_fix_max_turns,
            Some(40)
        );
        assert_eq!(
            cfg.agent.available_agent_names(),
            vec![
                "antigravity",
                "barehand",
                "claude",
                "codex",
                "pi",
                "agy-high",
                "claude-sonnet",
                "pi-low"
            ]
        );
    }

    #[test]
    fn test_agent_profiles_absent_is_empty() {
        let cfg = load_partial_str("[agent]\ndefault = \"claude\"\n").unwrap();
        assert!(cfg.agent.profiles.is_empty());
    }

    #[test]
    fn test_agent_profile_missing_backend_rejected() {
        let msg = profile_err("[agent.profiles.p]\nmodel = \"x\"\n");
        assert!(msg.contains("backend"), "{msg}");
    }

    #[test]
    fn test_agent_profile_unknown_field_rejected() {
        let msg = profile_err("[agent.profiles.p]\nbackend = \"claude\"\nmodle = \"x\"\n");
        assert!(msg.contains("modle"), "{msg}");
    }

    #[test]
    fn test_agent_profile_unknown_backend_rejected() {
        let msg = profile_err("[agent.profiles.p]\nbackend = \"gpt\"\n");
        assert!(msg.contains("agent.profiles.p.backend 'gpt'"), "{msg}");
        assert!(
            msg.contains("antigravity, barehand, claude, codex, pi"),
            "{msg}"
        );
    }

    #[test]
    fn test_agent_profile_name_rules() {
        let empty = profile_err("[agent.profiles.\"\"]\nbackend = \"claude\"\n");
        assert!(empty.contains("must not be empty"), "{empty}");

        let ws = profile_err("[agent.profiles.\"my profile\"]\nbackend = \"claude\"\n");
        assert!(ws.contains("whitespace"), "{ws}");

        let dash = profile_err("[agent.profiles.-fast]\nbackend = \"claude\"\n");
        assert!(dash.contains("must not start with '-'"), "{dash}");

        for builtin in crate::agent_registry::AVAILABLE_AGENTS {
            let msg = profile_err(&format!(
                "[agent.profiles.{builtin}]\nbackend = \"claude\"\n"
            ));
            assert!(msg.contains("collides with the built-in"), "{msg}");
        }
    }

    #[test]
    fn test_agent_profile_blank_binary_and_model_rejected() {
        let msg = profile_err("[agent.profiles.p]\nbackend = \"codex\"\nbinary = \"  \"\n");
        assert!(msg.contains("agent.profiles.p.binary"), "{msg}");
        let msg = profile_err("[agent.profiles.p]\nbackend = \"codex\"\nmodel = \"\"\n");
        assert!(msg.contains("agent.profiles.p.model"), "{msg}");
    }

    #[test]
    fn test_agent_profile_effort_only_for_supported_backends() {
        for backend in ["claude", "codex", "pi"] {
            let msg = profile_err(&format!(
                "[agent.profiles.p]\nbackend = \"{backend}\"\neffort = \"high\"\n"
            ));
            assert!(msg.contains("effort is only supported"), "{msg}");
        }
        let msg = profile_err("[agent.profiles.p]\nbackend = \"antigravity\"\neffort = \"huge\"\n");
        assert!(msg.contains("effort must be one of"), "{msg}");
        for level in ANTIGRAVITY_EFFORT_LEVELS {
            load_partial_str(&format!(
                "[agent.profiles.p]\nbackend = \"antigravity\"\neffort = \"{level}\"\n"
            ))
            .unwrap();
        }
    }

    #[test]
    fn test_agent_barehand_section_parses() {
        let cfg = load_partial_str(
            r#"
[agent]
default = "barehand"
review_agent = "barehand"

[agent.barehand]
binary = "/opt/bh"
provider = "anthropic"
model = "claude-opus-5-5"
effort = "minimal"
api_base = "http://127.0.0.1:9123"
api_key_env = "MY_KEY"
max_turns = 50
max_cost = 2.5

[repos."owner/repo"]
agent = "barehand"
review_agent = "barehand"
"#,
        )
        .unwrap();
        assert_eq!(cfg.agent.default, "barehand");
        assert_eq!(
            cfg.default_agent_for_repo("github.com", "owner", "repo"),
            "barehand"
        );
        assert_eq!(
            cfg.review_agent_for_repo("github.com", "owner", "repo"),
            Some("barehand")
        );
        let b = &cfg.agent.barehand;
        assert_eq!(b.binary.as_deref(), Some("/opt/bh"));
        assert_eq!(b.provider.as_deref(), Some("anthropic"));
        assert_eq!(b.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(b.effort.as_deref(), Some("minimal"));
        assert_eq!(b.api_base.as_deref(), Some("http://127.0.0.1:9123"));
        assert_eq!(b.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(b.max_turns, Some(50));
        assert_eq!(b.max_cost, Some(2.5));
    }

    #[test]
    fn test_agent_barehand_invalid_fields_rejected() {
        for (field, value) in [
            ("binary", "\" \""),
            ("model", "\"\""),
            ("api_base", "\"\""),
            ("api_key_env", "\"\""),
            ("provider", "\"gemini\""),
            ("effort", "\"huge\""),
            ("max_turns", "0"),
            ("max_cost", "0.0"),
            ("max_cost", "nan"),
        ] {
            let msg = profile_err(&format!("[agent.barehand]\n{field} = {value}\n"));
            assert!(msg.contains(&format!("agent.barehand.{field}")), "{msg}");
            let msg = profile_err(&format!(
                "[agent.profiles.p]\nbackend = \"barehand\"\n{field} = {value}\n"
            ));
            assert!(msg.contains(&format!("agent.profiles.p.{field}")), "{msg}");
        }
    }

    #[test]
    fn test_agent_profile_barehand_only_fields() {
        for (field, value) in [
            ("provider", "\"anthropic\""),
            ("api_base", "\"http://x\""),
            ("api_key_env", "\"K\""),
            ("max_turns", "5"),
            ("max_cost", "1.0"),
        ] {
            for backend in ["antigravity", "claude", "codex", "pi"] {
                let msg = profile_err(&format!(
                    "[agent.profiles.p]\nbackend = \"{backend}\"\n{field} = {value}\n"
                ));
                assert!(msg.contains(&format!("{field} is only supported")), "{msg}");
            }
            load_partial_str(&format!(
                "[agent.profiles.p]\nbackend = \"barehand\"\n{field} = {value}\n"
            ))
            .unwrap();
        }
    }

    #[test]
    fn test_agent_profile_thinking_only_for_pi() {
        for backend in ["antigravity", "barehand", "claude", "codex"] {
            let msg = profile_err(&format!(
                "[agent.profiles.p]\nbackend = \"{backend}\"\nthinking = \"high\"\n"
            ));
            assert!(msg.contains("thinking is only supported"), "{msg}");
        }
        let msg = profile_err("[agent.profiles.p]\nbackend = \"pi\"\nthinking = \"lots\"\n");
        assert!(msg.contains("thinking must be one of"), "{msg}");
        for level in PI_THINKING_LEVELS {
            load_partial_str(&format!(
                "[agent.profiles.p]\nbackend = \"pi\"\nthinking = \"{level}\"\n"
            ))
            .unwrap();
        }
    }

    #[test]
    fn test_agent_profile_ci_fix_max_turns_only_for_claude() {
        for backend in ["antigravity", "barehand", "codex", "pi"] {
            let msg = profile_err(&format!(
                "[agent.profiles.p]\nbackend = \"{backend}\"\nci_fix_max_turns = 5\n"
            ));
            assert!(msg.contains("ci_fix_max_turns is only supported"), "{msg}");
        }
        let msg = profile_err("[agent.profiles.p]\nbackend = \"claude\"\nci_fix_max_turns = 0\n");
        assert!(msg.contains("positive integer"), "{msg}");
        load_partial_str("[agent.profiles.p]\nbackend = \"claude\"\nci_fix_max_turns = 1\n")
            .unwrap();
    }

    #[test]
    fn test_agent_profile_pi_inherited_model_suffix_conflicts_with_profile_thinking() {
        let msg = profile_err(
            "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5:high\"\n\n\
             [agent.profiles.p]\nbackend = \"pi\"\nthinking = \"low\"\n",
        );
        assert!(msg.contains("agent.profiles.p"), "{msg}");
        assert!(msg.contains("conflicts"), "{msg}");
    }

    #[test]
    fn test_agent_profile_pi_model_suffix_conflicts_with_inherited_thinking() {
        let msg = profile_err(
            "[agent.pi]\nthinking = \"low\"\n\n\
             [agent.profiles.p]\nbackend = \"pi\"\nmodel = \"anthropic/claude-sonnet-5:high\"\n",
        );
        assert!(msg.contains("conflicts"), "{msg}");
    }

    #[test]
    fn test_agent_profile_pi_override_resolves_base_conflict() {
        // The profile's own model (no suffix) replaces the base model, so the
        // effective pair has no conflict.
        load_partial_str(
            "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5:high\"\n\n\
             [agent.profiles.p]\nbackend = \"pi\"\nmodel = \"openai/gpt-6\"\nthinking = \"low\"\n",
        )
        .unwrap();
        load_partial_str(
            "[agent.pi]\nmodel = \"anthropic/claude-sonnet-5:low\"\n\n\
             [agent.profiles.p]\nbackend = \"pi\"\nthinking = \"low\"\n",
        )
        .unwrap();
    }

    #[test]
    fn test_agent_default_accepts_profile_name() {
        load_partial_str(
            "[agent]\ndefault = \"fast\"\n\n[agent.profiles.fast]\nbackend = \"codex\"\n",
        )
        .unwrap();
        let msg = profile_err(
            "[agent]\ndefault = \"slow\"\n\n[agent.profiles.fast]\nbackend = \"codex\"\n",
        );
        assert!(msg.contains("Unknown agent.default 'slow'"), "{msg}");
        assert!(msg.contains("fast"), "{msg}");
    }

    #[test]
    fn test_invalid_profile_does_not_drop_github_hosts() {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                br#"
[github_hosts.corp]
host = "ghe.corp.com"

[agent.profiles.bad]
backend = "nope"
"#,
            )
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
        // Agent-level loading rejects the file...
        assert!(super::try_load_config().is_none());
        let strict = super::try_load_config_strict().expect_err("strict load should fail");
        assert!(
            format!("{strict:#}").contains("agent.profiles.bad"),
            "{strict:#}"
        );
        // ...but host lookups still see the GHES host.
        let mut hosts = super::load_host_registry().all_url_hosts();
        hosts.sort();
        assert!(hosts.contains(&"ghe.corp.com".to_string()), "{hosts:?}");
        assert!(super::try_load_host_config().is_some());
    }

    #[test]
    fn test_parse_level_profile_errors_do_not_drop_github_hosts() {
        for bad_profile in [
            "[agent.profiles.p]\nmodel = \"x\"\n", // missing backend
            "[agent.profiles.p]\nbackend = \"claude\"\nmodle = \"x\"\n", // unknown field
            "[agent.profiles.p]\nbackend = \"claude\"\nci_fix_max_turns = \"5\"\n", // wrong type
        ] {
            let mut temp_file = NamedTempFile::new().unwrap();
            let contents = format!(
                "[github_hosts.corp]\nhost = \"ghe.corp.com\"\n\n\
                 [daemon]\nrepos = [\"corp:org/repo\"]\n\n{bad_profile}"
            );
            temp_file.write_all(contents.as_bytes()).unwrap();
            temp_file.flush().unwrap();

            let _guard = super::set_test_config_path(temp_file.path().to_path_buf());
            assert!(super::try_load_config().is_none(), "{bad_profile}");
            let hosts = super::load_host_registry().all_url_hosts();
            assert!(
                hosts.contains(&"ghe.corp.com".to_string()),
                "{bad_profile}: {hosts:?}"
            );
            let host_cfg = super::try_load_host_config().expect("host config loads");
            assert_eq!(host_cfg.daemon.repos, vec!["corp:org/repo"]);
        }
    }

    #[test]
    fn test_raw_agent_default_reads_unvalidated_value() {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent]\ndefault = \"agy-high\"\n\n[agent.profiles.agy-high]\nbogus = 1\n")
            .unwrap();
        temp_file.flush().unwrap();
        assert_eq!(
            LabConfig::raw_agent_default(temp_file.path()).as_deref(),
            Some("agy-high")
        );
    }

    #[test]
    fn test_agent_resolution_ignores_errors_outside_agent_table() {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                br#"
[merge]
confidence_threshold = "high"

[github_hosts.bad]
host = ""

[agent.claude]
binary = "/opt/claude"
"#,
            )
            .unwrap();
        temp_file.flush().unwrap();
        let cfg = LabConfig::load_for_agent_resolution(temp_file.path()).unwrap();
        assert_eq!(cfg.agent.claude.binary.as_deref(), Some("/opt/claude"));

        // Errors inside [agent] are still reported.
        let mut bad_agent = NamedTempFile::new().unwrap();
        bad_agent
            .write_all(
                b"[merge]\nconfidence_threshold = \"high\"\n\n[agent.claude]\nbinary = \"\"\n",
            )
            .unwrap();
        bad_agent.flush().unwrap();
        let msg = format!(
            "{:#}",
            LabConfig::load_for_agent_resolution(bad_agent.path()).unwrap_err()
        );
        assert!(msg.contains("agent.claude.binary"), "{msg}");
    }

    #[test]
    fn test_load_for_agent_resolution_validates_quota_settings() {
        // `gru do` and its workers load config this way; the quota fields
        // must be checked here too, not only by the full Lab load.
        for (toml, field) in [
            (
                "[agent]\nquota_default_pause_mins = 0\n",
                "quota_default_pause_mins",
            ),
            (
                "[agent]\nquota_default_pause_mins = 999999\n",
                "quota_default_pause_mins",
            ),
            ("[agent]\nquota_fallback = \"nope\"\n", "quota_fallback"),
        ] {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(toml.as_bytes()).unwrap();
            file.flush().unwrap();
            let msg = format!(
                "{:#}",
                LabConfig::load_for_agent_resolution(file.path()).unwrap_err()
            );
            assert!(msg.contains(field), "{toml}: {msg}");
        }
    }

    #[test]
    fn test_try_load_config_strict_missing_file_is_ok_none() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = super::set_test_config_path(dir.path().join("never-created.toml"));
        assert!(super::try_load_config_strict().unwrap().is_none());
    }

    // ── Per-repo settings ([repos."<spec>"]) ─────────────────────────

    const REPOS_BASE: &str = r#"
[github_hosts.corp]
host = "ghe.corp.com"
web_url = "https://github.corp.com"

[agent]
default = "claude"

[agent.profiles.agy-high]
backend = "antigravity"
effort = "high"
"#;

    fn repos_cfg(extra: &str) -> Result<LabConfig> {
        load_partial_str(&format!("{REPOS_BASE}\n{extra}"))
    }

    #[test]
    fn test_repos_parse_all_spec_formats() {
        let cfg = repos_cfg(
            r#"
[repos."fotoetienne/barehand"]
agent = "agy-high"

[repos."corp:org/svc"]
agent = "codex"

[repos."ghe.other.com/team/tool"]
agent = "pi"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.agent_for_repo("github.com", "fotoetienne", "barehand"),
            Some("agy-high")
        );
        assert_eq!(
            cfg.agent_for_repo("ghe.corp.com", "org", "svc"),
            Some("codex")
        );
        assert_eq!(
            cfg.agent_for_repo("ghe.other.com", "team", "tool"),
            Some("pi")
        );
        assert_eq!(cfg.agent_for_repo("github.com", "fotoetienne", "gru"), None);
        // Same owner/repo on another host doesn't match.
        assert_eq!(
            cfg.agent_for_repo("ghe.corp.com", "fotoetienne", "barehand"),
            None
        );
    }

    #[test]
    fn test_repos_absent_is_empty() {
        let cfg = repos_cfg("").unwrap();
        assert!(cfg.repos.is_empty());
        assert_eq!(cfg.agent_for_repo("github.com", "a", "b"), None);
        assert_eq!(cfg.default_agent_for_repo("github.com", "a", "b"), "claude");
    }

    #[test]
    fn test_repos_entry_without_agent_falls_back_to_default() {
        let cfg = repos_cfg("[repos.\"a/b\"]\n").unwrap();
        assert_eq!(cfg.agent_for_repo("github.com", "a", "b"), None);
        assert_eq!(cfg.default_agent_for_repo("github.com", "a", "b"), "claude");
    }

    #[test]
    fn test_questions_for_repo() {
        let cfg = repos_cfg("[repos.\"a/b\"]\nquestions = false\n").unwrap();
        assert!(!cfg.questions_for_repo("github.com", "A", "b"));
        assert!(cfg.questions_for_repo("github.com", "a", "other"));

        let cfg =
            load_partial_str("[agent]\nquestions = false\n[repos.\"a/b\"]\nquestions = true\n")
                .unwrap();
        assert!(cfg.questions_for_repo("github.com", "a", "b"));
        assert!(!cfg.questions_for_repo("github.com", "a", "other"));
    }

    #[test]
    fn test_trusted_bots() {
        let parse = |bots: &str| load_partial_str(&format!("[agent]\ntrusted_bots = {bots}\n"));
        let config = parse(r#"["coderabbitai", "my-app[bot]"]"#).unwrap();
        assert_eq!(config.agent.trusted_bots, ["coderabbitai", "my-app[bot]"]);
        assert!(load_partial_str("[agent]\n")
            .unwrap()
            .agent
            .trusted_bots
            .is_empty());
        let err = format!("{:#}", parse(r#"["*"]"#).unwrap_err());
        assert!(err.contains("isn't an account name"), "{err}");

        // Read even if another setting is wrong.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[agent]\ndefault = \"gone\"\ntrusted_bots = [\"a\"]\n",
        )
        .unwrap();
        let _guard = set_test_config_path(path.clone());
        assert_eq!(trusted_bots(), ["a"]);
        // The Lab ignores the current config, as do its workers.
        assert_eq!(trusted_bots_path(None), Some(path.clone()));
        let default = LabConfig::default_path().ok();
        assert_eq!(trusted_bots_path(Some(None)), default);
        let given = Path::new("/lab.toml");
        assert_eq!(trusted_bots_path(Some(Some(given))), Some(given.into()));
        // Kept while the file can't be read or is gone.
        fs::write(&path, "[agent]\ntrusted_bots = 1\n").unwrap();
        assert_eq!(trusted_bots(), ["a"]);
        fs::remove_file(&path).unwrap();
        assert_eq!(trusted_bots(), ["a"]);
        fs::write(&path, "[agent]\n").unwrap();
        assert!(trusted_bots().is_empty());
        fs::remove_file(&path).unwrap();
        assert!(trusted_bots().is_empty());
    }

    #[test]
    fn test_question_timeout() {
        let parse = |value: &str| {
            load_partial_str(&format!("[agent]\nquestion_timeout = {value}\n"))
                .map(|config| config.agent.question_timeout)
        };
        let mins = |n: u64| QuestionTimeout(Some(Duration::from_secs(n * 60)));
        assert_eq!(LabConfig::default().agent.question_timeout, mins(30));
        let unset = load_partial_str("[agent]\nquestions = true\n").unwrap();
        assert_eq!(unset.agent.question_timeout, mins(30));
        assert_eq!(parse("\"45m\"").unwrap(), mins(45));
        assert_eq!(parse("\"2h\"").unwrap(), mins(120));
        for off in ["0", "\"0\"", "\"0m\"", "\"none\"", "\"None\""] {
            assert_eq!(parse(off).unwrap(), QuestionTimeout(None), "{off}");
        }
        for bad in [
            "30", "0.5", "true", "-1", "\"30\"", "\"-5m\"", "\"m\"", "\"5µ\"", "\"soon\"",
        ] {
            let err = format!("{:#}", parse(bad).unwrap_err());
            assert!(err.contains("invalid question_timeout"), "{bad}: {err}");
        }
        for timeout in [mins(45), QuestionTimeout(None)] {
            let raw = RawQuestionTimeout::from(timeout);
            assert_eq!(QuestionTimeout::try_from(raw), Ok(timeout));
        }
    }

    #[test]
    fn test_agent_for_repo_canonical_matching() {
        let cfg = repos_cfg(
            r#"
[repos."Corp:Org/Svc"]
agent = "agy-high"

[repos."Owner/Repo"]
agent = "codex"
"#,
        );
        // "Corp" isn't a defined host name (names are case-sensitive keys).
        assert!(cfg.is_err());

        let cfg = repos_cfg(
            r#"
[repos."corp:Org/Svc"]
agent = "agy-high"

[repos."Owner/Repo"]
agent = "codex"
"#,
        )
        .unwrap();
        // Case-insensitive host/owner/repo.
        assert_eq!(
            cfg.agent_for_repo("GHE.Corp.COM", "org", "SVC"),
            Some("agy-high")
        );
        // `:port` is stripped from the lookup host.
        assert_eq!(
            cfg.agent_for_repo("ghe.corp.com:8443", "org", "svc"),
            Some("agy-high")
        );
        // A web_url hostname maps to its API host.
        assert_eq!(
            cfg.agent_for_repo("github.corp.com", "org", "svc"),
            Some("agy-high")
        );
        assert_eq!(
            cfg.agent_for_repo("GitHub.com", "owner", "repo"),
            Some("codex")
        );
    }

    #[test]
    fn test_agent_for_repo_ported_key_matches() {
        let cfg = repos_cfg("[repos.\"ghe.corp.com:8443/org/svc\"]\nagent = \"pi\"\n").unwrap();
        assert_eq!(cfg.agent_for_repo("ghe.corp.com", "org", "svc"), Some("pi"));
        assert_eq!(
            cfg.agent_for_repo("github.corp.com:443", "org", "svc"),
            Some("pi")
        );
    }

    #[test]
    fn test_repos_rejects_duplicate_canonical_keys() {
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"Owner/Repo\"]\nagent = \"pi\"\n\
             [repos.\"github.com/owner/repo\"]\nagent = \"codex\"\n"
        ));
        assert!(msg.contains("names the same repository"), "{msg}");

        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"corp:org/svc\"]\nagent = \"pi\"\n\
             [repos.\"ghe.corp.com/org/svc\"]\nagent = \"codex\"\n"
        ));
        assert!(msg.contains("names the same repository"), "{msg}");

        // web_url hostname form collides with the API host form too.
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"github.corp.com/org/svc\"]\nagent = \"pi\"\n\
             [repos.\"corp:org/svc\"]\nagent = \"codex\"\n"
        ));
        assert!(msg.contains("names the same repository"), "{msg}");
    }

    #[test]
    fn test_repos_rejects_unknown_host_name() {
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"nope:org/svc\"]\nagent = \"pi\"\n"
        ));
        assert!(msg.contains("unknown host name 'nope'"), "{msg}");
    }

    #[test]
    fn test_repos_rejects_malformed_specs() {
        for spec in [
            "just-a-name",
            "a/b/c/d",
            "/repo",
            "owner/",
            "nodot/owner/repo",
            ":o/r",
        ] {
            let msg = profile_err(&format!(
                "{REPOS_BASE}\n[repos.\"{spec}\"]\nagent = \"pi\"\n"
            ));
            assert!(msg.contains("invalid repo spec"), "{spec}: {msg}");
        }
    }

    #[test]
    fn test_repos_rejects_unknown_agent() {
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"a/b\"]\nagent = \"agy-low\"\n"
        ));
        assert!(msg.contains("unknown agent 'agy-low'"), "{msg}");
        assert!(msg.contains("agy-high"), "lists profiles: {msg}");
    }

    const REVIEW_BASE: &str = r#"
[agent]
default = "claude"
review_agent = "claude-opus"

[agent.profiles.claude-opus]
backend = "claude"
model = "claude-opus-5-5"

[repos."fotoetienne/verso"]
agent = "claude"
review_agent = "pi"

[repos."fotoetienne/plain"]
agent = "claude"
"#;

    #[test]
    fn test_review_agent_parses_at_both_levels() {
        let cfg = load_partial_str(REVIEW_BASE).unwrap();
        assert_eq!(cfg.agent.review_agent.as_deref(), Some("claude-opus"));
        assert_eq!(
            cfg.repos["fotoetienne/verso"].review_agent.as_deref(),
            Some("pi")
        );
        assert!(cfg.repos["fotoetienne/plain"].review_agent.is_none());
    }

    #[test]
    fn test_review_agent_resolution_order() {
        let cfg = load_partial_str(REVIEW_BASE).unwrap();
        // Repo over global.
        assert_eq!(
            cfg.review_agent_for_repo("github.com", "fotoetienne", "verso"),
            Some("pi")
        );
        // Repo without review_agent falls back to global.
        assert_eq!(
            cfg.review_agent_for_repo("github.com", "fotoetienne", "plain"),
            Some("claude-opus")
        );
        // Unlisted repo falls back to global.
        assert_eq!(
            cfg.review_agent_for_repo("github.com", "other", "repo"),
            Some("claude-opus")
        );
        // Nothing set: None, so existing agent resolution applies.
        let none = load_partial_str("[agent]\ndefault = \"claude\"\n").unwrap();
        assert_eq!(
            none.review_agent_for_repo("github.com", "fotoetienne", "verso"),
            None
        );
    }

    #[test]
    fn test_review_agent_rejects_unknown_global() {
        let msg = profile_err("[agent]\ndefault = \"claude\"\nreview_agent = \"nope\"\n");
        assert!(msg.contains("Unknown agent.review_agent 'nope'"), "{msg}");
    }

    #[test]
    fn test_review_agent_validated_by_agent_resolution_loader() {
        let mut f = NamedTempFile::new().unwrap();
        write!(f, "[agent]\nreview_agent = \"nope\"\n").unwrap();
        f.flush().unwrap();
        let err = LabConfig::load_for_agent_resolution(f.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("Unknown agent.review_agent 'nope'"),
            "{err:#}"
        );
    }

    #[test]
    fn test_review_agent_rejects_unknown_repo() {
        let msg = profile_err(
            "[agent]\ndefault = \"claude\"\n\n[repos.\"a/b\"]\nreview_agent = \"nope\"\n",
        );
        assert!(msg.contains("unknown review_agent 'nope'"), "{msg}");
    }

    #[test]
    fn test_repos_rejects_unknown_field() {
        let msg = profile_err(&format!("{REPOS_BASE}\n[repos.\"a/b\"]\nagnet = \"pi\"\n"));
        assert!(msg.contains("agnet"), "{msg}");
    }

    #[test]
    fn test_repos_validated_by_full_load() {
        let mut temp_file = NamedTempFile::new().unwrap();
        write!(
            temp_file,
            "[daemon]\nrepos = [\"a/b\"]\n\n[repos.\"a/b\"]\nagent = \"nope\"\n"
        )
        .unwrap();
        temp_file.flush().unwrap();
        let err = LabConfig::load(temp_file.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown agent 'nope'"),
            "{err:#}"
        );
    }

    #[test]
    fn test_repos_bad_agent_does_not_drop_github_hosts() {
        let mut temp_file = NamedTempFile::new().unwrap();
        write!(
            temp_file,
            "{REPOS_BASE}\n[repos.\"ghe.solo.com/org/svc\"]\nagnet = \"typo\"\n"
        )
        .unwrap();
        temp_file.flush().unwrap();
        let cfg = LabConfig::load_hosts_only(temp_file.path()).unwrap();
        let registry = HostRegistry::from_config(&cfg);
        assert_eq!(
            registry.canonical_host("ghe.corp.com").as_deref(),
            Some("ghe.corp.com")
        );
        assert_eq!(
            registry.canonical_host("ghe.solo.com").as_deref(),
            Some("ghe.solo.com")
        );
    }

    #[test]
    fn test_repos_register_hosts_and_configured_host() {
        let cfg = repos_cfg("[repos.\"ghe.solo.com/org/svc\"]\nagent = \"pi\"\n").unwrap();
        let registry = HostRegistry::from_config(&cfg);
        assert_eq!(
            registry.canonical_host("GHE.solo.com").as_deref(),
            Some("ghe.solo.com")
        );
        assert_eq!(
            configured_host_for_repo(&cfg, "Org", Some("SVC")),
            Some(("ghe.solo.com".to_string(), HostMatch::ExactRepoOverride))
        );
        // [repos.*] keys are not owner-level host hints for sibling repos.
        assert_eq!(configured_host_for_repo(&cfg, "org", Some("other")), None);
        assert_eq!(configured_host_for_repo(&cfg, "org", None), None);
    }

    #[test]
    fn test_configured_host_daemon_exact_beats_repos_owner_only() {
        let mut cfg = repos_cfg("[repos.\"ghe.solo.com/org/other\"]\n").unwrap();
        cfg.daemon.repos = vec!["org/svc".to_string()];
        assert_eq!(
            configured_host_for_repo(&cfg, "org", Some("svc")),
            Some(("github.com".to_string(), HostMatch::Exact))
        );
    }

    #[test]
    fn test_repos_do_not_enroll_lab_polling() {
        let cfg = repos_cfg("[repos.\"a/b\"]\nagent = \"pi\"\n").unwrap();
        assert!(cfg.daemon.repos.is_empty());
    }

    #[test]
    fn test_repo_override_host_mismatches() {
        let mut cfg = repos_cfg(
            r#"
[repos."org/svc"]
agent = "pi"

[repos."corp:org/ok"]
agent = "pi"

[repos."solo/thing"]
agent = "pi"
"#,
        )
        .unwrap();
        cfg.daemon.repos = vec![
            "corp:org/svc".to_string(),
            "ghe.corp.com/org/ok".to_string(),
        ];
        assert_eq!(
            cfg.repo_override_host_mismatches(),
            vec![("org/svc".to_string(), "corp:org/svc".to_string())]
        );
    }

    #[test]
    fn test_repo_override_no_mismatch_when_exact_entry_also_exists() {
        let mut cfg = repos_cfg("[repos.\"org/svc\"]\nagent = \"pi\"\n").unwrap();
        cfg.daemon.repos = vec!["org/svc".to_string(), "corp:org/svc".to_string()];
        assert!(cfg.repo_override_host_mismatches().is_empty());
    }

    #[test]
    fn test_repos_rejects_empty_agent() {
        let msg = profile_err(&format!("{REPOS_BASE}\n[repos.\"a/b\"]\nagent = \"\"\n"));
        assert!(msg.contains("unknown agent ''"), "{msg}");
    }

    #[test]
    fn test_repos_rejects_ported_duplicate() {
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"ghe.corp.com:8443/org/svc\"]\nagent = \"pi\"\n\
             [repos.\"ghe.corp.com/org/svc\"]\nagent = \"codex\"\n"
        ));
        assert!(msg.contains("names the same repository"), "{msg}");
    }

    #[test]
    fn test_repos_web_url_key_resolves_to_api_host() {
        let cfg = repos_cfg("[repos.\"github.corp.com/org/svc\"]\nagent = \"pi\"\n").unwrap();
        assert_eq!(
            configured_host_for_repo(&cfg, "org", Some("svc")),
            Some(("ghe.corp.com".to_string(), HostMatch::ExactRepoOverride))
        );
        assert_eq!(cfg.agent_for_repo("ghe.corp.com", "org", "svc"), Some("pi"));
    }

    #[test]
    fn test_daemon_repos_web_url_host_still_registered_as_is() {
        let mut cfg = repos_cfg("").unwrap();
        cfg.daemon.repos = vec!["github.corp.com/org/svc".to_string()];
        let registry = HostRegistry::from_config(&cfg);
        assert_eq!(
            registry.canonical_host("github.corp.com").as_deref(),
            Some("github.corp.com")
        );
    }

    #[test]
    fn test_agent_resolution_loader_ignores_broken_repos() {
        let mut temp_file = NamedTempFile::new().unwrap();
        write!(
            temp_file,
            "{REPOS_BASE}\n[repos.\"nope:o/r\"]\nagent = \"zzz\"\n"
        )
        .unwrap();
        temp_file.flush().unwrap();
        assert!(LabConfig::load_partial(temp_file.path()).is_err());
        let cfg = LabConfig::load_for_agent_resolution(temp_file.path()).unwrap();
        assert!(cfg.agent.profiles.contains_key("agy-high"));
    }

    const HOST_AGENTS: &str = r#"
[github_hosts.corp]
host = "GHE.corp.com"
web_url = "https://github.corp.com"
agent = "claude-work"
review_agent = "codex"
questions = false

[github_hosts.public]
host = "github.com"
agent = "pi"

[github_hosts.plain]
host = "ghe.plain.com"

[agent]
default = "claude"
review_agent = "barehand"

[agent.profiles.claude-work]
backend = "claude"
"#;

    #[test]
    fn test_host_agent_settings_without_repos() {
        let cfg = load_partial_str(HOST_AGENTS).unwrap();
        assert!(cfg.repos.is_empty() && cfg.daemon.repos.is_empty());
        // Ignoring case and port, and by the web_url hostname.
        for host in [
            "ghe.corp.com",
            "Ghe.Corp.Com:8443",
            "github.corp.com",
            "GitHub.corp.com:443",
        ] {
            assert_eq!(cfg.default_agent_for_repo(host, "o", "r"), "claude-work");
            assert_eq!(cfg.review_agent_for_repo(host, "o", "r"), Some("codex"));
            assert!(!cfg.questions_for_repo(host, "o", "r"));
        }
        // An entry for github.com; what it doesn't set comes from [agent].
        assert_eq!(cfg.default_agent_for_repo("GitHub.com", "o", "r"), "pi");
        assert_eq!(
            cfg.review_agent_for_repo("github.com", "o", "r"),
            Some("barehand")
        );
        assert!(cfg.questions_for_repo("github.com", "o", "r"));
        // A host without agent settings, and an unknown one.
        for host in ["ghe.plain.com", "ghe.other.com"] {
            assert_eq!(cfg.agent_for_repo(host, "o", "r"), None);
            assert_eq!(cfg.default_agent_for_repo(host, "o", "r"), "claude");
            assert_eq!(cfg.review_agent_for_repo(host, "o", "r"), Some("barehand"));
            assert!(cfg.questions_for_repo(host, "o", "r"));
        }
    }

    #[test]
    fn test_host_agent_settings_fall_back_field_by_field() {
        let cfg = load_partial_str(&format!(
            "{HOST_AGENTS}\n[repos.\"corp:o/asks\"]\nquestions = true\n\
             [repos.\"corp:o/agent\"]\nagent = \"pi\"\n\
             [repos.\"github.corp.com/o/review\"]\nreview_agent = \"claude\"\n\
             [repos.\"corp:o/empty\"]\n"
        ))
        .unwrap();
        let settings = |repo: &str| {
            let host = "ghe.corp.com";
            (
                cfg.default_agent_for_repo(host, "o", repo),
                cfg.review_agent_for_repo(host, "o", repo).unwrap(),
                cfg.questions_for_repo(host, "o", repo),
            )
        };
        assert_eq!(settings("asks"), ("claude-work", "codex", true));
        assert_eq!(settings("agent"), ("pi", "codex", false));
        assert_eq!(settings("review"), ("claude-work", "claude", false));
        assert_eq!(settings("empty"), ("claude-work", "codex", false));
        assert_eq!(settings("unlisted"), ("claude-work", "codex", false));
    }

    #[test]
    fn test_host_agent_applies_to_legacy_daemon_web_alias_entry() {
        // The entry registers the web hostname as a host of its own.
        let cfg = load_partial_str(&format!(
            "{HOST_AGENTS}\n[daemon]\nrepos = [\"github.corp.com/o/r\"]\n"
        ))
        .unwrap();
        for host in ["github.corp.com", "ghe.corp.com"] {
            assert_eq!(cfg.default_agent_for_repo(host, "o", "r"), "claude-work");
        }
    }

    #[test]
    fn test_host_rejects_unknown_agents() {
        for field in ["agent", "review_agent"] {
            for name in ["nope", ""] {
                let toml = format!(
                    "[github_hosts.corp]\nhost = \"ghe.corp.com\"\n{field} = \"{name}\"\n\
                     [daemon]\nrepos = [\"a/b\"]\n"
                );
                let expected = format!("[github_hosts.corp]: unknown {field} '{name}'");
                let msg = profile_err(&toml);
                assert!(msg.contains(&expected), "{msg}");

                // `gru lab` refuses to start.
                let mut file = NamedTempFile::new().unwrap();
                file.write_all(toml.as_bytes()).unwrap();
                let err = LabConfig::load(file.path()).unwrap_err();
                assert!(format!("{err:#}").contains(&expected), "{err:#}");
            }
        }
    }

    #[test]
    fn test_unknown_host_keys_are_warned_about() {
        let toml = "[github_hosts.corp]\nhost = \"ghe.corp.com\"\nagnet = \"pi\"\n\
                    [github_hosts.other]\nhost = \"ghe.other.com\"\nreview-agent = \"pi\"\n";
        // Still loads, as before.
        assert!(load_partial_str(toml).is_ok());
        let warnings = unknown_host_key_warnings(toml);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("[github_hosts.corp]: ignoring unknown key 'agnet'"));
        assert!(
            warnings[1].starts_with("[github_hosts.other]: ignoring unknown key 'review-agent'")
        );

        // Every field of GhHostConfig is known.
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "corp".to_string(),
            GhHostConfig {
                host: "ghe.corp.com".to_string(),
                web_url: Some("https://github.corp.com".to_string()),
                agent: Some("pi".to_string()),
                review_agent: Some("pi".to_string()),
                questions: Some(true),
            },
        );
        let toml = toml::to_string(&config).unwrap();
        assert!(toml.contains("questions"), "{toml}");
        assert_eq!(unknown_host_key_warnings(&toml), Vec::<String>::new());
    }

    #[test]
    fn test_load_lists_unknown_keys() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(
            b"typo = 1\n[daemon]\nrepos = [\"a/b\"]\nmax_slotz = 9\n[daemon.logs]\nx = 1\n\
              [github_hosts.\"my host\"]\nhost = \"ghe.corp.com\"\nweb_urll = \"x\"\n",
        )
        .unwrap();
        let mut keys = LabConfig::load(file.path()).unwrap().unknown_keys;
        keys.sort();
        assert_eq!(
            keys,
            [
                "daemon.logs.x",
                "daemon.max_slotz",
                "github_hosts.\"my host\".web_urll",
                "typo"
            ]
        );
    }

    #[test]
    fn test_redact_hides_credentials_only() {
        for (text, expected) in [
            ("'https://u:se'cret@h.com/o/r'.", "'https://***@h.com/o/r'."),
            ("repo 'u:se'cret@h.com/o/r'", "repo '***@h.com/o/r'"),
            (
                "[repos.\"tok@h.com/o/r\"]: x",
                "[repos.\"***@h.com/o/r\"]: x",
            ),
            ("'git@github.com:o/r'", "'git@github.com:o/r'"),
            ("ssh://git@h.com/o/r", "ssh://git@h.com/o/r"),
            ("[repos.\"o/r\"]: no 'x'", "[repos.\"o/r\"]: no 'x'"),
        ] {
            assert_eq!(redact(text), expected);
        }
    }

    #[test]
    fn test_load_names_unknown_keys_in_validation_errors() {
        let load_err = |toml: &str| {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(toml.as_bytes()).unwrap();
            format!("{:#}", LabConfig::load(file.path()).unwrap_err())
        };
        let err = load_err("[daemon]\nrepoz = [\"a/b\"]\n");
        assert!(err.contains("No repositories configured"), "{err}");
        assert!(err.contains("daemon.repoz"), "{err}");

        let err = load_err("[daemon]\nrepos = []\n");
        assert!(!err.contains("doesn't know"), "{err}");
    }

    #[test]
    fn test_load_parse_errors_show_the_line() {
        for toml in ["[daemon\n", "[daemon]\nmax_slots = \"two\"\n"] {
            let mut file = NamedTempFile::new().unwrap();
            file.write_all(toml.as_bytes()).unwrap();
            let expected = toml::from_str::<LabConfig>(toml).unwrap_err().to_string();
            assert!(expected.contains(" | "), "{expected}");
            let err = format!("{:#}", LabConfig::load(file.path()).unwrap_err());
            assert!(err.contains(&expected), "{err}");
        }
    }

    #[test]
    fn test_configured_repos_lists_each_repo_once() {
        let config: LabConfig = toml::from_str(
            "[github_hosts.corp]\nhost = \"ghe.corp.com\"\n\
             [daemon]\nrepos = [\"a/b\", \"corp:x/y\"]\n\
             [repos.\"A/B\"]\n[repos.\"ghe.corp.com/x/y\"]\n[repos.\"c/d\"]\n",
        )
        .unwrap();
        let specs: Vec<&str> = config.configured_repos().iter().map(|r| r.0).collect();
        assert_eq!(specs, ["a/b", "corp:x/y", "c/d"]);
    }

    #[test]
    fn test_conflicting_host_entries_are_rejected() {
        let msg = profile_err(
            "[github_hosts.a]\nhost = \"ghe.corp.com\"\nagent = \"pi\"\n\
             [github_hosts.b]\nhost = \"GHE.corp.com\"\nagent = \"codex\"\n",
        );
        assert!(msg.contains("[github_hosts.b]: duplicate host"), "{msg}");
        assert!(msg.contains("[github_hosts.a]"), "{msg}");
    }

    #[test]
    fn test_bad_host_agent_breaks_neither_hosts_nor_agent_resolution() {
        for bad in ["agent = \"nope\"", "review_agent = 1", "questions = \"no\""] {
            let mut file = NamedTempFile::new().unwrap();
            write!(
                file,
                "[github_hosts.corp]\nhost = \"ghe.corp.com\"\n{bad}\n\
                 [agent.profiles.work]\nbackend = \"claude\"\n"
            )
            .unwrap();
            assert!(LabConfig::load_partial(file.path()).is_err(), "{bad}");
            let hosts = LabConfig::load_hosts_only(file.path()).unwrap();
            assert_eq!(hosts.github_hosts["corp"].host, "ghe.corp.com");
            // `gru do --agent work`, or resuming a Minion with that agent.
            let agents = LabConfig::load_for_agent_resolution(file.path()).unwrap();
            assert!(agents.agent.profiles.contains_key("work"));
        }
    }

    #[test]
    fn test_conflicting_repos_hosts_are_ambiguous() {
        let cfg = repos_cfg(
            "[repos.\"org/svc\"]\nagent = \"pi\"\n[repos.\"ghe.corp.com/org/svc\"]\nagent = \"codex\"\n",
        )
        .unwrap();
        assert_eq!(configured_host_for_repo(&cfg, "org", Some("svc")), None);
        assert_eq!(configured_host_for_repo(&cfg, "org", Some("other")), None);
        // The agent lookup still picks by the actual host.
        assert_eq!(cfg.agent_for_repo("github.com", "org", "svc"), Some("pi"));
        assert_eq!(
            cfg.agent_for_repo("ghe.corp.com", "org", "svc"),
            Some("codex")
        );
    }

    #[test]
    fn test_daemon_web_alias_entry_matches_named_repos_key() {
        let mut cfg = repos_cfg("[repos.\"corp:org/svc\"]\nagent = \"pi\"\n").unwrap();
        cfg.daemon.repos = vec!["github.corp.com/org/svc".to_string()];
        // Lab dispatch passes the raw daemon.repos host.
        assert_eq!(
            cfg.agent_for_repo("github.corp.com", "org", "svc"),
            Some("pi")
        );
        assert!(cfg.repo_override_host_mismatches().is_empty());
        // Legacy registry behavior is unchanged.
        let registry = HostRegistry::from_config(&cfg);
        assert_eq!(
            registry.canonical_host("github.corp.com").as_deref(),
            Some("github.corp.com")
        );
    }

    #[test]
    fn test_web_alias_duplicates_rejected_with_legacy_daemon_entry() {
        let mut temp_file = NamedTempFile::new().unwrap();
        write!(
            temp_file,
            "{REPOS_BASE}\n[daemon]\nrepos = [\"github.corp.com/org/svc\"]\n\n\
             [repos.\"github.corp.com/org/svc\"]\nagent = \"pi\"\n\
             [repos.\"corp:org/svc\"]\nagent = \"codex\"\n"
        )
        .unwrap();
        temp_file.flush().unwrap();
        let err = LabConfig::load(temp_file.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("names the same repository"),
            "{err:#}"
        );
    }

    #[test]
    fn test_configured_host_maps_web_alias_even_when_registered_by_daemon_repos() {
        // A legacy web-form daemon.repos entry registers github.corp.com as a
        // host of its own; GH_HOST must still be the API host.
        let mut cfg = repos_cfg("[repos.\"github.corp.com/org/svc\"]\nagent = \"pi\"\n").unwrap();
        cfg.daemon.repos = vec!["github.corp.com/org/other".to_string()];
        assert_eq!(
            configured_host_for_repo(&cfg, "org", Some("svc")),
            Some(("ghe.corp.com".to_string(), HostMatch::ExactRepoOverride))
        );
        assert_eq!(
            configured_host_for_repo(&cfg, "org", Some("other")),
            Some(("ghe.corp.com".to_string(), HostMatch::Exact))
        );
    }

    #[test]
    fn test_repos_rejects_keys_that_parse_but_cannot_match() {
        for (spec, needle) in [
            ("git@github.com:o/r", "owner 'git@github.com:o'"),
            ("o/r.git", "ends in '.git'"),
            (" o/r", "owner ' o'"),
            ("o/r ", "repo 'r '"),
            ("o/r#1", "repo 'r#1'"),
            ("ghe_corp.com/o/r", "host 'ghe_corp.com'"),
            ("o/..", "repo '..'"),
        ] {
            let msg = profile_err(&format!(
                "{REPOS_BASE}\n[repos.\"{spec}\"]\nagent = \"pi\"\n"
            ));
            assert!(msg.contains(needle), "{spec}: {msg}");
        }
        // Valid names with dots, underscores and dashes are fine, including
        // Enterprise Managed User owners like `alice_acme`.
        let cfg = repos_cfg(
            "[repos.\"my-org/my_repo.rs\"]\nagent = \"pi\"\n\
             [repos.\"alice_acme/project\"]\nagent = \"codex\"\n",
        )
        .unwrap();
        assert_eq!(
            cfg.agent_for_repo("github.com", "my-org", "my_repo.rs"),
            Some("pi")
        );
        assert_eq!(
            cfg.agent_for_repo("github.com", "Alice_Acme", "project"),
            Some("codex")
        );
    }

    #[test]
    fn test_empty_repos_table_is_valid_host_hint() {
        // Intentional: an empty table is allowed (future per-repo fields) and
        // still acts as an exact-repo host hint and a duplicate-check key.
        let cfg = repos_cfg("[repos.\"ghe.solo.com/org/svc\"]\n").unwrap();
        assert_eq!(cfg.agent_for_repo("ghe.solo.com", "org", "svc"), None);
        assert_eq!(
            configured_host_for_repo(&cfg, "org", Some("svc")),
            Some(("ghe.solo.com".to_string(), HostMatch::ExactRepoOverride))
        );
        let msg = profile_err(&format!(
            "{REPOS_BASE}\n[repos.\"org/svc\"]\n[repos.\"github.com/org/svc\"]\n"
        ));
        assert!(msg.contains("names the same repository"), "{msg}");
    }
}
