//! Agent backend registry for resolving agent names to backend implementations.
//!
//! Provides validation and construction of `AgentBackend` instances from
//! user-provided agent names (e.g., `--agent claude`).

use crate::agent::AgentBackend;
use crate::antigravity_backend::AntigravityBackend;
use crate::barehand_backend::BarehandBackend;
use crate::claude_backend::ClaudeBackend;
use crate::codex_backend::CodexBackend;
use crate::config::{AgentProfileConfig, BarehandAgentConfig};
use crate::pi_backend::PiBackend;

/// Known agent backend names.
pub(crate) const AVAILABLE_AGENTS: &[&str] = &["antigravity", "barehand", "claude", "codex", "pi"];

/// Default agent name when none is specified.
pub(crate) const DEFAULT_AGENT: &str = "claude";

/// Per-backend config overrides threaded through `construct_backend`.
///
/// Fields are ignored by backends that don't use them (e.g. `pi_model` and
/// `codex_model` are ignored when constructing the `claude` backend).
#[derive(Default)]
struct AgentOverrides {
    claude_ci_fix_max_turns: Option<u32>,
    claude_binary: Option<String>,
    claude_model: Option<String>,
    pi_binary: Option<String>,
    pi_model: Option<String>,
    pi_thinking: Option<String>,
    codex_binary: Option<String>,
    codex_model: Option<String>,
    antigravity_binary: Option<String>,
    antigravity_model: Option<String>,
    antigravity_effort: Option<String>,
    barehand: BarehandAgentConfig,
}

/// Constructs a backend for `agent_name` with the given per-backend config overrides.
///
/// This is the single source of truth for mapping an `AVAILABLE_AGENTS` entry to
/// its `AgentBackend` implementation; both `resolve_backend` and
/// `all_process_names` route through it so adding a backend only requires
/// updating `AVAILABLE_AGENTS` and this match.
fn construct_backend(agent_name: &str, overrides: AgentOverrides) -> Option<Box<dyn AgentBackend>> {
    match agent_name {
        "claude" => Some(Box::new(ClaudeBackend::new(
            overrides.claude_ci_fix_max_turns,
            overrides.claude_binary,
            overrides.claude_model,
        ))),
        "codex" => Some(Box::new(CodexBackend::new(
            overrides.codex_binary,
            overrides.codex_model,
        ))),
        "pi" => Some(Box::new(PiBackend::new(
            overrides.pi_binary,
            overrides.pi_model,
            overrides.pi_thinking,
        ))),
        "antigravity" => Some(Box::new(AntigravityBackend::new(
            overrides.antigravity_binary,
            overrides.antigravity_model,
            overrides.antigravity_effort,
        ))),
        "barehand" => Some(Box::new(BarehandBackend::new(overrides.barehand))),
        _ => None,
    }
}

/// Returns the deduplicated process names declared by every registered agent
/// backend, without loading user config (backends are constructed with no
/// overrides since only their static `process_names()` are needed here).
/// Because this routes through `construct_backend` against `AVAILABLE_AGENTS`,
/// adding a backend there automatically covers it here too.
///
/// Used by `gru stop` to recognize agents whose worker is already gone; it
/// covers all backends instead of hardcoding specific process names.
pub(crate) fn all_process_names() -> Vec<String> {
    let mut names: Vec<String> = AVAILABLE_AGENTS
        .iter()
        .filter_map(|name| construct_backend(name, AgentOverrides::default()))
        .flat_map(|backend| {
            backend
                .process_names()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Resolves the agent name to use when the user did not pass `--agent`.
///
/// Prefers `config.agent.default` (from `~/.gru/config.toml`); falls back to
/// `DEFAULT_AGENT` when no config is present.
///
/// When the config file exists but fails to load, returns the raw
/// `[agent] default` string if one can be read, rather than silently
/// switching to `DEFAULT_AGENT`; the subsequent [`resolve_agent`] call then
/// reports the real config error.
pub(crate) fn resolve_default_agent_name() -> String {
    match crate::config::try_load_config_strict() {
        Ok(Some(c)) => c.agent.default,
        Ok(None) => DEFAULT_AGENT.to_string(),
        // `resolve_agent` reports the load error for whatever name this
        // returns, so don't log it a second time here.
        Err(_) => {
            crate::config::try_raw_agent_default().unwrap_or_else(|| DEFAULT_AGENT.to_string())
        }
    }
}

/// Resolves the agent name to use for a repository when the user did not
/// pass `--agent`: `[repos."<spec>"] agent`, then `[github_hosts.<name>]
/// agent`, then `[agent] default`, then `DEFAULT_AGENT`.
///
/// `target` is `(host, owner, repo)`; pass `None` when the target repo or its
/// host is unknown, which skips the lookup by repo and host.
/// `host` may carry a `:port` or be a `web_url` hostname; it's normalized
/// before matching.
///
/// Config load failures behave like [`resolve_default_agent_name`]: the raw
/// `[agent] default` is returned so the later [`resolve_agent`] call reports
/// the real error, and a warning notes that the repo and host settings were skipped.
pub(crate) fn resolve_default_agent_name_for_repo(target: Option<(&str, &str, &str)>) -> String {
    let Some((host, owner, repo)) = target else {
        return resolve_default_agent_name();
    };
    match crate::config::try_load_config_strict() {
        Ok(Some(c)) => c.default_agent_for_repo(host, owner, repo).to_string(),
        Ok(None) => DEFAULT_AGENT.to_string(),
        Err(err) => {
            // Printed directly rather than via `log::warn!` so `--quiet`
            // can't hide that a repo or host override was skipped: the command
            // is about to run a different agent than configured.
            eprintln!(
                "⚠️  Failed to load config.toml ({:#}); ignoring [repos.*] and \
                 [github_hosts.*] agent overrides and using [agent] default.",
                err
            );
            crate::config::try_raw_agent_default().unwrap_or_else(|| DEFAULT_AGENT.to_string())
        }
    }
}

/// Resolves the agent for a repo's automated self-reviews and merge judge:
/// `[repos."<spec>"] review_agent`, then `[github_hosts.<name>] review_agent`,
/// then `[agent] review_agent`.
///
/// `None` means none is set (or config can't be loaded), so callers keep
/// the usual agent resolution. A config load failure logs a warning.
pub(crate) fn resolve_review_agent_name(host: &str, owner: &str, repo: &str) -> Option<String> {
    match crate::config::try_load_config_strict() {
        Ok(Some(c)) => c
            .review_agent_for_repo(host, owner, repo)
            .map(str::to_string),
        Ok(None) => None,
        Err(err) => {
            log::warn!(
                "Failed to load config.toml ({:#}); ignoring review_agent settings.",
                err
            );
            None
        }
    }
}

/// Picks the agent name for a command targeting `(host, owner, repo)`:
/// the explicit `--agent` value when given, else
/// [`resolve_default_agent_name_for_repo`].
pub(crate) fn agent_name_for_target(
    explicit: Option<&str>,
    target: Option<(&str, &str, &str)>,
) -> String {
    match explicit {
        Some(name) => name.to_string(),
        None => resolve_default_agent_name_for_repo(target),
    }
}

/// Fails fast on an explicit `--agent` value that doesn't resolve, before
/// any GitHub API calls. `None` (no `--agent`) is always OK.
pub(crate) fn validate_explicit_agent(explicit: Option<&str>) -> anyhow::Result<()> {
    if let Some(name) = explicit {
        resolve_agent(name)?;
    }
    Ok(())
}

/// Resolves the Claude Code CLI binary path/name to invoke.
///
/// Used by the entry points that still reference `claude` directly rather than
/// going through `resolve_backend`'s `ClaudeBackend`: the legacy no-session-id
/// `gru attach` fallback, `gru init`'s doctor check, and `gru stop`'s
/// search for agents whose worker is gone. Reads `[agent.claude] binary` from config, falling back to
/// `"claude"` (resolved via `$PATH`) when unset or no config is present.
pub(crate) fn configured_claude_binary() -> String {
    crate::config::try_load_agent_config_lenient()
        .and_then(|c| c.agent.claude.binary)
        .unwrap_or_else(|| "claude".to_string())
}

/// Resolves the configured Claude Code model override, if any.
///
/// Mirrors `configured_claude_binary` for the legacy no-session-id `gru attach`
/// fallback, which spawns `claude` directly rather than through
/// `ClaudeBackend`.
/// Reads `[agent.claude] model` from config; `None` when unset or no config
/// is present, letting the Claude Code CLI use its own default.
pub(crate) fn configured_claude_model() -> Option<String> {
    crate::config::try_load_agent_config_lenient().and_then(|c| c.agent.claude.model)
}

/// Resolves the Pi CLI binary path/name to invoke.
///
/// Used by `gru stop`'s search for agents whose worker is gone
/// (`src/commands/stop.rs`), so that it knows a custom `[agent.pi] binary` —
/// mirrors `configured_claude_binary` for the same reason: without it, a
/// non-default binary's process wouldn't be found or terminated. Reads
/// `[agent.pi] binary` from config, falling back to `"pi"` (resolved via
/// `$PATH`) when unset or no config is present.
pub(crate) fn configured_pi_binary() -> String {
    crate::config::try_load_agent_config_lenient()
        .and_then(|c| c.agent.pi.binary)
        .unwrap_or_else(|| "pi".to_string())
}

/// Resolves the Codex CLI binary path/name to invoke.
///
/// Mirrors `configured_claude_binary`/`configured_pi_binary` so a custom
/// `[agent.codex] binary` basename is known to `gru stop`'s search for agents
/// whose worker is gone (`src/commands/stop.rs`) — without it, a non-default
/// binary's process wouldn't be found or terminated. Reads `[agent.codex]
/// binary` from config, falling back to `"codex"` (resolved via `$PATH`)
/// when unset or no config is present.
pub(crate) fn configured_codex_binary() -> String {
    crate::config::try_load_agent_config_lenient()
        .and_then(|c| c.agent.codex.binary)
        .unwrap_or_else(|| "codex".to_string())
}

/// Resolves the Antigravity CLI binary path/name to invoke.
///
/// Mirrors `configured_codex_binary` so a custom `[agent.antigravity] binary`
/// basename is known to `gru stop`'s search for agents whose worker is gone and
/// checked by `gru init`'s prerequisite check. Reads `[agent.antigravity]
/// binary` from config, falling back to `"agy"` (resolved via `$PATH`) when
/// unset or no config is present.
pub(crate) fn configured_antigravity_binary() -> String {
    crate::config::try_load_agent_config_lenient()
        .and_then(|c| c.agent.antigravity.binary)
        .unwrap_or_else(|| "agy".to_string())
}

/// Resolves the Barehand CLI binary path/name to invoke.
///
/// Mirrors `configured_codex_binary` for `gru stop`'s process matching and
/// `gru init`'s prerequisite check. Reads `[agent.barehand] binary` from
/// config, falling back to `"barehand"` (resolved via `$PATH`) when unset or
/// no config is present.
pub(crate) fn configured_barehand_binary() -> String {
    crate::config::try_load_agent_config_lenient()
        .and_then(|c| c.agent.barehand.binary)
        .unwrap_or_else(|| "barehand".to_string())
}

/// Builds the error for an agent that has no interactive entry point.
///
/// Used by the REPL commands (`gru chat`, `gru pm`, `gru tpm`) when the
/// resolved backend returns `None` from
/// `AgentBackend::build_interactive_command`, so the user gets an actionable
/// message naming both the command and the agent instead of a spawn failure.
pub(crate) fn interactive_unsupported_error(command: &str, agent_name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Agent '{}' does not support interactive sessions, so `gru {}` cannot run with it. \
         Use `--agent claude`, `--agent pi`, or `--agent barehand`, or change [repos.\"<owner>/<repo>\"] agent, \
         [github_hosts.<name>] agent or [agent] default in config.toml.",
        agent_name,
        command
    )
}

/// An agent name resolved to a concrete backend.
///
/// `backend_name` is always the canonical built-in name (one of
/// `AVAILABLE_AGENTS`); `profile_name` is set when the user selected a named
/// `[agent.profiles.<name>]` preset. Callers that persist a `MinionInfo`
/// record `backend_name` in `agent_name` and `profile_name` in
/// `agent_profile`.
pub(crate) struct ResolvedAgent {
    pub(crate) backend: Box<dyn AgentBackend>,
    pub(crate) backend_name: String,
    pub(crate) profile_name: Option<String>,
}

impl std::fmt::Debug for ResolvedAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedAgent")
            .field("backend", &self.backend.name())
            .field("backend_name", &self.backend_name)
            .field("profile_name", &self.profile_name)
            .finish()
    }
}

/// Builds the base `[agent.<backend>]` overrides from config (all `None`
/// when no config is loaded).
fn base_overrides(config: Option<&crate::config::LabConfig>) -> AgentOverrides {
    let Some(c) = config else {
        return AgentOverrides::default();
    };
    let a = &c.agent;
    AgentOverrides {
        claude_ci_fix_max_turns: a.claude.ci_fix_max_turns,
        claude_binary: a.claude.binary.clone(),
        claude_model: a.claude.model.clone(),
        pi_binary: a.pi.binary.clone(),
        pi_model: a.pi.model.clone(),
        pi_thinking: a.pi.thinking.clone(),
        codex_binary: a.codex.binary.clone(),
        codex_model: a.codex.model.clone(),
        antigravity_binary: a.antigravity.binary.clone(),
        antigravity_model: a.antigravity.model.clone(),
        antigravity_effort: a.antigravity.effort.clone(),
        barehand: a.barehand.clone(),
    }
}

/// Layers a profile on top of the base overrides for its backend using
/// `profile.field.or(base.field)` — a profile can override a base field but
/// not unset it.
fn apply_profile(mut o: AgentOverrides, profile: &AgentProfileConfig) -> AgentOverrides {
    fn layer(base: &mut Option<String>, value: &Option<String>) {
        if value.is_some() {
            base.clone_from(value);
        }
    }
    match profile.backend.as_str() {
        "claude" => {
            layer(&mut o.claude_binary, &profile.binary);
            layer(&mut o.claude_model, &profile.model);
            o.claude_ci_fix_max_turns = profile.ci_fix_max_turns.or(o.claude_ci_fix_max_turns);
        }
        "codex" => {
            layer(&mut o.codex_binary, &profile.binary);
            layer(&mut o.codex_model, &profile.model);
        }
        "pi" => {
            layer(&mut o.pi_binary, &profile.binary);
            layer(&mut o.pi_model, &profile.model);
            layer(&mut o.pi_thinking, &profile.thinking);
        }
        "antigravity" => {
            layer(&mut o.antigravity_binary, &profile.binary);
            layer(&mut o.antigravity_model, &profile.model);
            layer(&mut o.antigravity_effort, &profile.effort);
        }
        "barehand" => {
            layer(&mut o.barehand.binary, &profile.binary);
            layer(&mut o.barehand.provider, &profile.provider);
            layer(&mut o.barehand.model, &profile.model);
            layer(&mut o.barehand.effort, &profile.effort);
            layer(&mut o.barehand.api_base, &profile.api_base);
            layer(&mut o.barehand.api_key_env, &profile.api_key_env);
            o.barehand.max_turns = profile.max_turns.or(o.barehand.max_turns);
            o.barehand.max_cost = profile.max_cost.or(o.barehand.max_cost);
        }
        _ => {}
    }
    o
}

/// Resolves `name` against an already-loaded config: built-in backend names
/// first, then `[agent.profiles.<name>]`. Pure so it's testable without
/// touching the filesystem.
pub(crate) fn resolve_agent_with_config(
    name: &str,
    config: Option<&crate::config::LabConfig>,
) -> anyhow::Result<ResolvedAgent> {
    if AVAILABLE_AGENTS.contains(&name) {
        let backend = construct_backend(name, base_overrides(config))
            .expect("name validated against AVAILABLE_AGENTS above");
        return Ok(ResolvedAgent {
            backend,
            backend_name: name.to_string(),
            profile_name: None,
        });
    }

    if let Some(profile) = config.and_then(|c| c.agent.profiles.get(name)) {
        let overrides = apply_profile(base_overrides(config), profile);
        let backend = construct_backend(&profile.backend, overrides).ok_or_else(|| {
            // Unreachable after validate_agent, but don't panic on a config
            // that bypassed validation.
            anyhow::anyhow!(
                "Agent profile '{}' uses unknown backend '{}'. Available: {}",
                name,
                profile.backend,
                AVAILABLE_AGENTS.join(", ")
            )
        })?;
        return Ok(ResolvedAgent {
            backend,
            backend_name: profile.backend.clone(),
            profile_name: Some(name.to_string()),
        });
    }

    let available = match config {
        Some(c) => c.agent.available_agent_names().join(", "),
        None => AVAILABLE_AGENTS.join(", "),
    };
    anyhow::bail!("Unknown agent '{}'. Available: {}", name, available);
}

/// Resolves an agent name (built-in backend or `[agent.profiles.<name>]`)
/// to a concrete backend plus its canonical backend/profile names.
///
/// A config file that exists but fails to parse or validate is reported as
/// the error, for built-in names as well as profiles. Falling back to
/// defaults would let a typo in an unused profile silently drop
/// `[agent.<backend>] binary`/`model` for every run, and for profile names
/// it would surface as a misleading "Unknown agent '<profile>'".
///
/// Callers that only need a backend's static properties (e.g. `gru stop`'s
/// process names) should use [`builtin_process_names`] so a broken config
/// can't block them.
pub(crate) fn resolve_agent(name: &str) -> anyhow::Result<ResolvedAgent> {
    let config = crate::config::try_load_agent_config().map_err(|e| {
        e.context(format!(
            "Cannot resolve agent '{}': config.toml failed to load",
            name
        ))
    })?;
    resolve_agent_with_config(name, config.as_ref())
}

/// Resolves an agent name to a concrete `AgentBackend` implementation.
///
/// Thin wrapper over [`resolve_agent`] for callers that don't persist the
/// agent identity. Returns an error with available agents listed if the name
/// is unknown.
pub(crate) fn resolve_backend(agent_name: &str) -> anyhow::Result<Box<dyn AgentBackend>> {
    resolve_agent(agent_name).map(|r| r.backend)
}

/// Like [`resolve_backend`], but takes agent overrides from an already-loaded
/// config instead of reloading it. Used by the Lab, whose config may come
/// from `--config <path>` rather than the process default.
pub(crate) fn resolve_backend_with_config(
    agent_name: &str,
    config: Option<&crate::config::LabConfig>,
) -> anyhow::Result<Box<dyn AgentBackend>> {
    resolve_agent_with_config(agent_name, config).map(|r| r.backend)
}

/// Resolves the agent a Minion was recorded with (`MinionInfo.agent_name` /
/// `agent_profile`), for resume, attach, and `gru do` auto-resume.
///
/// The recorded identity always wins over `--agent` or the current config
/// default. If the recorded profile was deleted from `config.toml` or was
/// repointed at a different backend, logs a warning and falls back to the
/// recorded `agent_name` so an existing Minion is never stranded. A config
/// file that fails to load is reported as an error (as in
/// [`resolve_agent`]) rather than resuming with silently dropped settings.
pub(crate) fn resolve_recorded_agent(
    agent_name: &str,
    agent_profile: Option<&str>,
) -> anyhow::Result<ResolvedAgent> {
    let Some(profile) = agent_profile else {
        return resolve_agent(agent_name);
    };
    let config = crate::config::try_load_agent_config().map_err(|e| {
        e.context(format!(
            "Cannot resolve recorded agent profile '{}': config.toml failed to load",
            profile
        ))
    })?;
    resolve_recorded_with_config(agent_name, profile, config.as_ref())
}

/// The backend, binary and model agent `name` runs on: what quota pauses are
/// matched against (see `agent_quota`). A name that doesn't resolve maps to a
/// target of that name, which nothing pauses.
pub(crate) fn quota_target(
    name: &str,
    config: Option<&crate::config::LabConfig>,
) -> crate::agent_quota::QuotaTarget {
    match resolve_agent_with_config(name, config) {
        Ok(resolved) => crate::agent_quota::QuotaTarget::of(&*resolved.backend),
        Err(_) => crate::agent_quota::QuotaTarget {
            backend: name.to_string(),
            binary: name.to_string(),
            model: None,
        },
    }
}

/// The `--agent` value that makes a child `gru` command (e.g. `gru review`)
/// run on the agent a Minion was recorded with.
///
/// Mirrors [`resolve_recorded_agent`]: the recorded profile name is used when
/// it still exists in `config` and points at the recorded backend; otherwise
/// (no profile, deleted, or repointed at another backend) the recorded
/// backend name is used.
pub(crate) fn recorded_agent_cli_name(
    agent_name: &str,
    agent_profile: Option<&str>,
    config: Option<&crate::config::LabConfig>,
) -> String {
    match (agent_profile, config) {
        (Some(profile), Some(c))
            if c.agent
                .profiles
                .get(profile)
                .is_some_and(|p| p.backend == agent_name) =>
        {
            profile.to_string()
        }
        _ => agent_name.to_string(),
    }
}

/// Static process names of a built-in backend, without loading config.
///
/// Returns an empty list for unknown names. Used where a broken config must
/// not prevent finding agent processes (e.g. `gru stop`).
pub(crate) fn builtin_process_names(agent_name: &str) -> Vec<String> {
    construct_backend(agent_name, AgentOverrides::default())
        .map(|b| b.process_names().iter().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

/// Pure core of [`resolve_recorded_agent`] once a config has been loaded.
fn resolve_recorded_with_config(
    agent_name: &str,
    profile: &str,
    config: Option<&crate::config::LabConfig>,
) -> anyhow::Result<ResolvedAgent> {
    match config.and_then(|c| c.agent.profiles.get(profile)) {
        Some(p) if p.backend == agent_name => resolve_agent_with_config(profile, config),
        Some(p) => {
            log::warn!(
                "Agent profile '{}' now uses backend '{}', but this Minion was started \
                 with backend '{}'; resuming with '{}' base settings instead.",
                profile,
                p.backend,
                agent_name,
                agent_name
            );
            resolve_agent_with_config(agent_name, config)
        }
        None => {
            log::warn!(
                "Agent profile '{}' is no longer defined in config.toml; resuming with \
                 backend '{}' base settings instead.",
                profile,
                agent_name
            );
            resolve_agent_with_config(agent_name, config)
        }
    }
}

/// Binary overrides configured on `[agent.profiles.*]` entries, optionally
/// filtered to one backend. Used by `gru stop`'s process matching and
/// `gru init`'s prerequisite check so profile-only binaries are covered.
///
/// Like the `configured_*_binary` helpers, returns nothing when the config
/// fails to load (the failure is logged by `try_load_agent_config_lenient`).
///
/// Returns `(profile_name, backend, binary)` triples in profile-name order.
pub(crate) fn configured_profile_binaries(backend: Option<&str>) -> Vec<(String, String, String)> {
    crate::config::try_load_agent_config_lenient()
        .map(|c| profile_binaries_from(&c, backend))
        .unwrap_or_default()
}

fn profile_binaries_from(
    config: &crate::config::LabConfig,
    backend: Option<&str>,
) -> Vec<(String, String, String)> {
    config
        .agent
        .profiles
        .iter()
        .filter(|(_, p)| backend.map_or(true, |b| p.backend == b))
        .filter_map(|(name, p)| {
            p.binary
                .clone()
                .map(|bin| (name.clone(), p.backend.clone(), bin))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_backend_with_config_uses_given_config() {
        let mut config = crate::config::LabConfig::default();
        config.agent.claude.binary = Some("/custom/bin/claude".to_string());
        let backend = resolve_backend_with_config("claude", Some(&config)).unwrap();
        let cmd = backend.build_oneshot_command(std::path::Path::new("/tmp"), "-", "github.com");
        assert_eq!(cmd.as_std().get_program(), "/custom/bin/claude");
    }

    #[test]
    fn test_resolve_backend_with_config_rejects_unknown_agent() {
        assert!(resolve_backend_with_config("nope", None).is_err());
    }

    #[test]
    fn test_resolve_claude() {
        let backend = resolve_backend("claude").unwrap();
        assert_eq!(backend.name(), "claude-code");
    }

    #[test]
    fn test_resolve_codex() {
        let backend = resolve_backend("codex").unwrap();
        assert_eq!(backend.name(), "codex");
    }

    #[test]
    fn test_resolve_pi() {
        let backend = resolve_backend("pi").unwrap();
        assert_eq!(backend.name(), "pi");
    }

    #[test]
    fn test_resolve_antigravity() {
        let backend = resolve_backend("antigravity").unwrap();
        assert_eq!(backend.name(), "antigravity");
    }

    #[test]
    fn test_resolve_barehand() {
        let backend = resolve_backend("barehand").unwrap();
        assert_eq!(backend.name(), "barehand");
    }

    #[test]
    fn test_barehand_profile_layers_over_base_settings() {
        let cfg = parse_config(
            "[agent.barehand]\nbinary = \"/opt/bh\"\nprovider = \"anthropic\"\nmodel = \"m1\"\n\
             max_turns = 9\nmax_cost = 1.5\n\n\
             [agent.profiles.bh-gpt]\nbackend = \"barehand\"\nprovider = \"openai-responses\"\n\
             model = \"gpt-6-sol\"\neffort = \"low\"\napi_base = \"http://x\"\n\
             api_key_env = \"K\"\nmax_cost = 3.0\n",
        );
        let args = |name: &str| {
            let r = resolve_agent_with_config(name, Some(&cfg)).unwrap();
            assert_eq!(r.backend_name, "barehand");
            let cmd = r.backend.build_command(
                std::path::Path::new("/tmp"),
                &uuid::Uuid::nil(),
                "p",
                "github.com",
            );
            assert_eq!(cmd.as_std().get_program(), "/opt/bh");
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            args("barehand"),
            "--json --provider anthropic --model m1 --max-turns 9 --max-cost 1.5 --prompt=p"
        );
        assert_eq!(
            args("bh-gpt"),
            "--json --provider openai-responses --model gpt-6-sol --effort low \
             --api-base http://x --api-key-env K --max-turns 9 --max-cost 3 --prompt=p"
        );
    }

    #[test]
    fn test_configured_barehand_binary() {
        let empty = write_config("");
        {
            let _guard = crate::config::set_test_config_path(empty.path().to_path_buf());
            assert_eq!(configured_barehand_binary(), "barehand");
        }
        let custom = write_config("[agent.barehand]\nbinary = \"/opt/tools/bh\"\n");
        let _guard = crate::config::set_test_config_path(custom.path().to_path_buf());
        assert_eq!(configured_barehand_binary(), "/opt/tools/bh");
    }

    #[test]
    fn test_interactive_unsupported_error_names_command_and_agent() {
        let msg = interactive_unsupported_error("tpm", "codex").to_string();
        assert!(msg.contains("codex"), "{msg}");
        assert!(msg.contains("gru tpm"), "{msg}");
    }

    #[test]
    fn test_resolve_unknown_fails() {
        let result = resolve_backend("foo");
        assert!(result.is_err());
        let msg = format!("{}", result.err().unwrap());
        assert!(msg.contains("Unknown agent 'foo'"));
        assert!(msg.contains("Available: antigravity, barehand, claude, codex, pi"));
    }

    #[test]
    fn test_default_agent_is_valid() {
        assert!(resolve_backend(DEFAULT_AGENT).is_ok());
    }

    #[test]
    fn test_available_agents_contains_default() {
        assert!(AVAILABLE_AGENTS.contains(&DEFAULT_AGENT));
    }

    #[test]
    fn test_resolve_default_agent_name_uses_config_default() {
        use std::io::Write;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent]\ndefault = \"codex\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let agent_name = resolve_default_agent_name();
        assert_eq!(agent_name, "codex");

        let backend = resolve_backend(&agent_name).unwrap();
        assert_eq!(backend.name(), "codex");
    }

    const PER_REPO_CONFIG: &[u8] = b"[github_hosts.corp]\nhost = \"ghe.corp.com\"\n\n\
[agent]\ndefault = \"codex\"\n\n\
[agent.profiles.agy-high]\nbackend = \"antigravity\"\n\n\
[repos.\"fotoetienne/barehand\"]\nagent = \"agy-high\"\n\n\
[repos.\"corp:org/svc\"]\nagent = \"pi\"\n";

    #[test]
    fn test_agent_precedence_cli_then_repo_then_default() {
        use std::io::Write;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file.write_all(PER_REPO_CONFIG).unwrap();
        temp_file.flush().unwrap();
        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let barehand = Some(("github.com", "fotoetienne", "barehand"));
        // --agent wins over everything.
        assert_eq!(agent_name_for_target(Some("claude"), barehand), "claude");
        // Then [repos."<spec>"] agent.
        assert_eq!(agent_name_for_target(None, barehand), "agy-high");
        // Then [agent] default for repos without an override.
        assert_eq!(
            agent_name_for_target(None, Some(("github.com", "fotoetienne", "gru"))),
            "codex"
        );
        // Unknown target (e.g. outside a repo): [agent] default.
        assert_eq!(agent_name_for_target(None, None), "codex");
        // Hosts from `resolve_interactive_gh_host` may carry a port.
        assert_eq!(
            agent_name_for_target(None, Some(("ghe.corp.com:8443", "Org", "Svc"))),
            "pi"
        );

        let resolved = resolve_agent(&agent_name_for_target(None, barehand)).unwrap();
        assert_eq!(resolved.backend_name, "antigravity");
        assert_eq!(resolved.profile_name.as_deref(), Some("agy-high"));
    }

    #[test]
    fn test_agent_precedence_with_host_agent() {
        use std::io::Write;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            b"[github_hosts.corp]\nhost = \"ghe.corp.com\"\nagent = \"codex\"\n\
              review_agent = \"barehand\"\n\
              [repos.\"corp:org/svc\"]\nagent = \"pi\"\n",
        )
        .unwrap();
        let _guard = crate::config::set_test_config_path(file.path().to_path_buf());

        let listed = Some(("ghe.corp.com", "org", "svc"));
        let unlisted = Some(("ghe.corp.com", "org", "new"));
        assert_eq!(agent_name_for_target(Some("claude"), unlisted), "claude");
        assert_eq!(agent_name_for_target(None, listed), "pi");
        assert_eq!(agent_name_for_target(None, unlisted), "codex");
        assert_eq!(
            agent_name_for_target(None, Some(("github.com", "org", "new"))),
            DEFAULT_AGENT
        );
        assert_eq!(
            resolve_review_agent_name("ghe.corp.com", "org", "svc").as_deref(),
            Some("barehand")
        );
    }

    #[test]
    fn test_agent_precedence_falls_back_to_builtin_without_config() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_config_path(dir.path().join("missing.toml"));
        assert_eq!(
            agent_name_for_target(None, Some(("github.com", "a", "b"))),
            DEFAULT_AGENT
        );
    }

    #[test]
    fn test_validate_explicit_agent() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_config_path(dir.path().join("missing.toml"));
        assert!(validate_explicit_agent(None).is_ok());
        assert!(validate_explicit_agent(Some("codex")).is_ok());
        let err = validate_explicit_agent(Some("nope")).unwrap_err();
        assert!(err.to_string().contains("Unknown agent 'nope'"), "{err}");
    }

    #[test]
    fn test_resolve_default_agent_name_falls_back_without_config() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created.toml");
        let _guard = crate::config::set_test_config_path(missing);

        assert_eq!(resolve_default_agent_name(), DEFAULT_AGENT);
    }

    #[test]
    fn test_resolve_backend_forwards_configured_binary() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent.claude]\nbinary = \"/opt/tools/claude\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        // Exercise resolve_backend() itself (not ClaudeBackend::new() directly) so
        // this test fails if resolve_backend ever stops reading
        // config.agent.claude.binary before constructing the backend.
        let backend = resolve_backend("claude").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        assert_eq!(cmd.as_std().get_program(), "/opt/tools/claude");
    }

    #[test]
    fn test_resolve_backend_forwards_configured_claude_model() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent.claude]\nmodel = \"claude-opus-5-5\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let backend = resolve_backend("claude").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        let inner = cmd.as_std();
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--model".as_ref()));
        assert!(args.contains(&"claude-opus-5-5".as_ref()));
    }

    #[test]
    fn test_resolve_backend_forwards_configured_pi_settings() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                b"[agent.pi]\nbinary = \"/opt/tools/pi\"\nmodel = \"anthropic/claude-sonnet-5\"\nthinking = \"high\"\n",
            )
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let backend = resolve_backend("pi").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        let inner = cmd.as_std();
        assert_eq!(inner.get_program(), "/opt/tools/pi");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--model".as_ref()));
        assert!(args.contains(&"anthropic/claude-sonnet-5".as_ref()));
        assert!(args.contains(&"--thinking".as_ref()));
        assert!(args.contains(&"high".as_ref()));
    }

    #[test]
    fn test_resolve_backend_forwards_configured_codex_binary() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent.codex]\nbinary = \"/opt/tools/codex\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        // Exercise resolve_backend() itself (not CodexBackend::new() directly) so
        // this test fails if resolve_backend ever stops reading
        // config.agent.codex.binary before constructing the backend.
        let backend = resolve_backend("codex").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        assert_eq!(cmd.as_std().get_program(), "/opt/tools/codex");
    }

    #[test]
    fn test_resolve_backend_forwards_configured_codex_model() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent.codex]\nmodel = \"gpt-6-sol\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let backend = resolve_backend("codex").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        let inner = cmd.as_std();
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        let pos = args
            .iter()
            .position(|a| *a == "-m")
            .expect("-m should be present when agent.codex.model is set");
        assert_eq!(args[pos + 1], "gpt-6-sol");
    }

    #[test]
    fn test_resolve_backend_forwards_configured_antigravity_settings() {
        use std::io::Write;
        use uuid::Uuid;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                b"[agent.antigravity]\nbinary = \"/opt/tools/agy\"\nmodel = \"gemini-4-neon\"\neffort = \"high\"\n",
            )
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        let backend = resolve_backend("antigravity").unwrap();
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &Uuid::nil(),
            "prompt",
            "github.com",
        );
        let inner = cmd.as_std();
        assert_eq!(inner.get_program(), "/opt/tools/agy");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        let model_pos = args
            .iter()
            .position(|a| *a == "--model")
            .expect("--model should be present when agent.antigravity.model is set");
        assert_eq!(args[model_pos + 1], "gemini-4-neon");
        let effort_pos = args
            .iter()
            .position(|a| *a == "--effort")
            .expect("--effort should be present when agent.antigravity.effort is set");
        assert_eq!(args[effort_pos + 1], "high");
    }

    #[test]
    fn test_configured_antigravity_binary_falls_back_to_agy() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("never-created.toml");
        let _guard = crate::config::set_test_config_path(missing);

        assert_eq!(configured_antigravity_binary(), "agy");
    }

    #[test]
    fn test_configured_antigravity_binary_uses_override() {
        use std::io::Write;

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        temp_file
            .write_all(b"[agent.antigravity]\nbinary = \"/opt/tools/agy-wrapper\"\n")
            .unwrap();
        temp_file.flush().unwrap();

        let _guard = crate::config::set_test_config_path(temp_file.path().to_path_buf());

        assert_eq!(configured_antigravity_binary(), "/opt/tools/agy-wrapper");
    }

    // ── Agent profiles ────────────────────────────────────────────────

    fn write_config(toml_str: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(toml_str.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn test_recorded_agent_cli_name() {
        let cfg = parse_config(
            "[agent.profiles.agy-high]\nbackend = \"antigravity\"\n\n\
             [agent.profiles.moved]\nbackend = \"claude\"\n",
        );
        let name = |agent: &str, profile: Option<&str>, c: Option<&crate::config::LabConfig>| {
            recorded_agent_cli_name(agent, profile, c)
        };
        // Valid profile wins over its backend.
        assert_eq!(
            name("antigravity", Some("agy-high"), Some(&cfg)),
            "agy-high"
        );
        // No profile recorded: backend name.
        assert_eq!(name("claude", None, Some(&cfg)), "claude");
        // Profile deleted, or no config at all: backend name.
        assert_eq!(name("antigravity", Some("gone"), Some(&cfg)), "antigravity");
        assert_eq!(name("antigravity", Some("agy-high"), None), "antigravity");
        // Profile now points at a different backend: recorded backend.
        assert_eq!(
            name("antigravity", Some("moved"), Some(&cfg)),
            "antigravity"
        );
    }

    fn parse_config(toml_str: &str) -> crate::config::LabConfig {
        toml::from_str(toml_str).unwrap()
    }

    fn command_args(backend: &dyn AgentBackend) -> (String, Vec<String>) {
        let cmd = backend.build_command(
            std::path::Path::new("/tmp/worktree"),
            &uuid::Uuid::nil(),
            "prompt",
            "github.com",
        );
        let inner = cmd.as_std();
        (
            inner.get_program().to_string_lossy().into_owned(),
            inner
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        )
    }

    fn arg_after(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .map(|i| args[i + 1].clone())
    }

    const PROFILE_CONFIG: &str = r#"
[agent.antigravity]
binary = "/opt/homebrew/bin/agy"
model = "gemini-base"
effort = "low"

[agent.claude]
binary = "/opt/claude"
model = "opus"

[agent.profiles.agy-high]
backend = "antigravity"
effort = "high"

[agent.profiles.claude-sonnet]
backend = "claude"
model = "sonnet"
"#;

    #[test]
    fn test_resolve_builtin_has_no_profile() {
        let r = resolve_agent_with_config("claude", None).unwrap();
        assert_eq!(r.backend_name, "claude");
        assert!(r.profile_name.is_none());
    }

    #[test]
    fn test_resolve_profile_inherits_and_overrides_base() {
        let cfg = parse_config(PROFILE_CONFIG);
        let r = resolve_agent_with_config("agy-high", Some(&cfg)).unwrap();
        assert_eq!(r.backend_name, "antigravity");
        assert_eq!(r.profile_name.as_deref(), Some("agy-high"));
        let (program, args) = command_args(&*r.backend);
        // binary and model inherited from [agent.antigravity]...
        assert_eq!(program, "/opt/homebrew/bin/agy");
        assert_eq!(arg_after(&args, "--model").as_deref(), Some("gemini-base"));
        // ...effort overridden by the profile.
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("high"));

        let r = resolve_agent_with_config("claude-sonnet", Some(&cfg)).unwrap();
        assert_eq!(r.backend_name, "claude");
        let (program, args) = command_args(&*r.backend);
        assert_eq!(program, "/opt/claude");
        assert_eq!(arg_after(&args, "--model").as_deref(), Some("sonnet"));
    }

    #[test]
    fn test_resolve_builtin_ignores_profiles() {
        let cfg = parse_config(PROFILE_CONFIG);
        let r = resolve_agent_with_config("antigravity", Some(&cfg)).unwrap();
        let (_, args) = command_args(&*r.backend);
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("low"));
    }

    #[test]
    fn test_apply_profile_ci_fix_max_turns() {
        let cfg = parse_config(
            "[agent.claude]\nci_fix_max_turns = 10\n\n\
             [agent.profiles.a]\nbackend = \"claude\"\nci_fix_max_turns = 3\n\n\
             [agent.profiles.b]\nbackend = \"claude\"\n",
        );
        let a = apply_profile(base_overrides(Some(&cfg)), &cfg.agent.profiles["a"]);
        assert_eq!(a.claude_ci_fix_max_turns, Some(3));
        let b = apply_profile(base_overrides(Some(&cfg)), &cfg.agent.profiles["b"]);
        assert_eq!(b.claude_ci_fix_max_turns, Some(10));
    }

    #[test]
    fn test_apply_profile_pi_fields() {
        let cfg = parse_config(
            "[agent.pi]\nbinary = \"/opt/pi\"\nmodel = \"a/b\"\n\n\
             [agent.profiles.p]\nbackend = \"pi\"\nthinking = \"max\"\n",
        );
        let o = apply_profile(base_overrides(Some(&cfg)), &cfg.agent.profiles["p"]);
        assert_eq!(o.pi_binary.as_deref(), Some("/opt/pi"));
        assert_eq!(o.pi_model.as_deref(), Some("a/b"));
        assert_eq!(o.pi_thinking.as_deref(), Some("max"));
    }

    #[test]
    fn test_resolve_unknown_lists_profiles() {
        let cfg = parse_config(PROFILE_CONFIG);
        let msg = resolve_agent_with_config("nope", Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("Unknown agent 'nope'"), "{msg}");
        assert!(msg.contains("agy-high"), "{msg}");
        assert!(msg.contains("claude-sonnet"), "{msg}");
    }

    #[test]
    fn test_resolve_agent_reads_profile_from_config_file() {
        let f = write_config(PROFILE_CONFIG);
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let r = resolve_agent("agy-high").unwrap();
        assert_eq!(r.backend_name, "antigravity");
        assert_eq!(r.profile_name.as_deref(), Some("agy-high"));
        assert_eq!(
            resolve_backend("claude-sonnet").unwrap().name(),
            "claude-code"
        );
    }

    #[test]
    fn test_resolve_profile_surfaces_config_error() {
        // A broken profile elsewhere in the file must surface the real error,
        // not "Unknown agent 'agy-high'".
        let f = write_config(
            "[agent.profiles.agy-high]\nbackend = \"antigravity\"\n\n\
             [agent.profiles.broken]\nbackend = \"claude\"\neffort = \"high\"\n",
        );
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let msg = format!("{:#}", resolve_agent("agy-high").unwrap_err());
        assert!(!msg.contains("Unknown agent"), "{msg}");
        assert!(msg.contains("agent.profiles.broken.effort"), "{msg}");
    }

    #[test]
    fn test_resolve_builtin_surfaces_config_error_instead_of_dropping_settings() {
        // A typo in an unused profile must not silently make `claude` run
        // without its configured [agent.claude] binary.
        let f = write_config(
            "[agent.claude]\nbinary = \"/opt/claude\"\n\n\
             [agent.profiles.unused]\nbackend = \"claude\"\neffort = \"high\"\n",
        );
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let msg = format!("{:#}", resolve_agent("claude").unwrap_err());
        assert!(msg.contains("Cannot resolve agent 'claude'"), "{msg}");
        assert!(msg.contains("agent.profiles.unused.effort"), "{msg}");
        // Static process-name lookups still work.
        assert!(builtin_process_names("antigravity").contains(&"agy".to_string()));
    }

    #[test]
    fn test_resolve_default_agent_name_can_be_profile() {
        let f = write_config(&format!(
            "[agent]\ndefault = \"agy-high\"\n{PROFILE_CONFIG}"
        ));
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let name = resolve_default_agent_name();
        assert_eq!(name, "agy-high");
        assert_eq!(resolve_agent(&name).unwrap().backend_name, "antigravity");
    }

    #[test]
    fn test_recorded_profile_resolves_when_present() {
        let cfg = parse_config(PROFILE_CONFIG);
        let r = resolve_recorded_with_config("antigravity", "agy-high", Some(&cfg)).unwrap();
        assert_eq!(r.profile_name.as_deref(), Some("agy-high"));
        let (_, args) = command_args(&*r.backend);
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("high"));
    }

    #[test]
    fn test_recorded_profile_missing_falls_back_to_backend() {
        let cfg = parse_config("[agent.antigravity]\neffort = \"low\"\n");
        let r = resolve_recorded_with_config("antigravity", "agy-high", Some(&cfg)).unwrap();
        assert_eq!(r.backend_name, "antigravity");
        assert!(r.profile_name.is_none());
        let (_, args) = command_args(&*r.backend);
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("low"));

        // No config file at all behaves the same.
        let r = resolve_recorded_with_config("antigravity", "agy-high", None).unwrap();
        assert_eq!(r.backend_name, "antigravity");
    }

    #[test]
    fn test_recorded_profile_repointed_falls_back_to_recorded_backend() {
        // agy-high now points at claude, but the Minion ran on antigravity.
        let cfg = parse_config("[agent.profiles.agy-high]\nbackend = \"claude\"\n");
        let r = resolve_recorded_with_config("antigravity", "agy-high", Some(&cfg)).unwrap();
        assert_eq!(r.backend_name, "antigravity");
        assert!(r.profile_name.is_none());
        assert_eq!(r.backend.name(), "antigravity");
    }

    #[test]
    fn test_deleted_default_profile_does_not_block_recorded_or_explicit_agents() {
        // `[agent] default` still names `agy-high`, which was deleted.
        let f = write_config(
            "[agent]\ndefault = \"agy-high\"\n\n\
             [agent.antigravity]\neffort = \"low\"\n",
        );
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());

        // Resume/attach of a Minion recorded with the deleted profile falls
        // back to its backend, keeping [agent.antigravity] settings.
        let r = resolve_recorded_agent("antigravity", Some("agy-high")).unwrap();
        assert_eq!(r.backend_name, "antigravity");
        assert!(r.profile_name.is_none());
        let (_, args) = command_args(&*r.backend);
        assert_eq!(arg_after(&args, "--effort").as_deref(), Some("low"));

        // Explicit built-in names still resolve.
        assert!(resolve_agent("claude").is_ok());

        // Using the stale default reports it clearly.
        let name = resolve_default_agent_name();
        assert_eq!(name, "agy-high");
        let msg = resolve_agent(&name).unwrap_err().to_string();
        assert!(msg.contains("Unknown agent 'agy-high'"), "{msg}");
    }

    #[test]
    fn test_configured_binaries_survive_stale_default_profile() {
        let f = write_config(
            "[agent]\ndefault = \"gone\"\n\n\
             [agent.antigravity]\nbinary = \"/opt/agy\"\n\n\
             [agent.profiles.cc]\nbackend = \"claude\"\nbinary = \"/opt/cc\"\n",
        );
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        assert_eq!(configured_antigravity_binary(), "/opt/agy");
        let bins: Vec<String> = configured_profile_binaries(None)
            .into_iter()
            .map(|(_, _, b)| b)
            .collect();
        assert_eq!(bins, vec!["/opt/cc"]);
    }

    #[test]
    fn test_resolve_recorded_agent_with_broken_config_reports_error() {
        let f = write_config("[agent.profiles.agy-high]\nbackend = \"nope\"\n");
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let msg = format!(
            "{:#}",
            resolve_recorded_agent("antigravity", Some("agy-high")).unwrap_err()
        );
        assert!(msg.contains("agent.profiles.agy-high.backend"), "{msg}");
        assert!(resolve_recorded_agent("antigravity", None).is_err());
    }

    #[test]
    fn test_resolve_recorded_agent_without_profile_uses_backend() {
        let f = write_config(PROFILE_CONFIG);
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let r = resolve_recorded_agent("claude", None).unwrap();
        assert_eq!(r.backend_name, "claude");
        assert!(r.profile_name.is_none());
    }

    #[test]
    fn test_resolve_profile_with_unvalidated_backend_errors() {
        // A config that bypassed validation must error, not panic.
        let cfg = parse_config("[agent.profiles.p]\nbackend = \"gpt\"\n");
        let msg = resolve_agent_with_config("p", Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("unknown backend 'gpt'"), "{msg}");
    }

    #[test]
    fn test_resolve_default_agent_name_keeps_profile_default_when_config_invalid() {
        let f = write_config(
            "[agent]\ndefault = \"agy-high\"\n\n\
             [agent.profiles.agy-high]\nbackend = \"antigravity\"\neffort = \"bogus\"\n",
        );
        let _guard = crate::config::set_test_config_path(f.path().to_path_buf());
        let name = resolve_default_agent_name();
        assert_eq!(name, "agy-high");
        // ...so resolution surfaces the actual config error.
        let msg = format!("{:#}", resolve_agent(&name).unwrap_err());
        assert!(msg.contains("agent.profiles.agy-high.effort"), "{msg}");
    }

    #[test]
    fn test_profile_binaries_from_filters_by_backend() {
        let cfg = parse_config(
            "[agent.profiles.a]\nbackend = \"antigravity\"\nbinary = \"/opt/agy-a\"\n\n\
             [agent.profiles.b]\nbackend = \"claude\"\nbinary = \"/opt/cc-b\"\n\n\
             [agent.profiles.c]\nbackend = \"antigravity\"\n",
        );
        let all: Vec<String> = profile_binaries_from(&cfg, None)
            .into_iter()
            .map(|(_, _, b)| b)
            .collect();
        assert_eq!(all, vec!["/opt/agy-a", "/opt/cc-b"]);
        let agy = profile_binaries_from(&cfg, Some("antigravity"));
        assert_eq!(
            agy,
            vec![(
                "a".to_string(),
                "antigravity".to_string(),
                "/opt/agy-a".to_string()
            )]
        );
    }
}
