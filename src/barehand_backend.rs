//! Barehand CLI backend implementation for the `AgentBackend` trait.
//!
//! Spawns `barehand --json --prompt=<prompt>`
//! ([Barehand](https://github.com/fotoetienne/barehand)) and maps its JSONL
//! event stream to normalized `AgentEvent`s:
//!
//! - `session_start` → `AgentEvent::Started` + `AgentEvent::ModelInfo`
//! - `reasoning_delta` → `AgentEvent::Thinking`
//! - `stream_reset` / `retry` / `recovery` → `AgentEvent::Thinking` without
//!   text (another model request follows)
//! - `text_delta` → `AgentEvent::TextDelta`
//! - `assistant_message` → `AgentEvent::TextDelta`, only when the turn's text
//!   wasn't streamed
//! - `usage` (one per model call) → `AgentEvent::MessageComplete`, held until
//!   the next event because `assistant_message` comes after `usage`
//! - `tool_call` → `AgentEvent::ToolUse`
//! - `tool_result` → `AgentEvent::ToolResult`
//! - `error` → `AgentEvent::Error`
//! - `session_end` → `AgentEvent::Finished` (preceded by `AgentEvent::Error`
//!   when the run stopped early for a reason not reported yet)
//!
//! Barehand runs its `bash` tool without approval prompts, so there is no
//! permission-bypass flag to pass.
//!
//! ## Token usage
//!
//! `usage` events carry one call's counts, while their `total` and
//! `session_end.usage` cover the whole session, including the runs before a
//! resume. The backend sums the per-call counts, so a resumed run doesn't
//! count earlier runs again. Barehand's `input_tokens` includes cached and
//! cache-write tokens; those are subtracted here to match `TokenUsage`.
//!
//! ## Sessions
//!
//! Barehand assigns its own session ID (`20261219-053045-6a118d`), reported in
//! `session_start`. Gru stores session IDs as UUIDs, so the backend packs that
//! ID losslessly into a UUID (see `encode_session_id`) and unpacks it again
//! when building resume commands.

use crate::agent::{AgentBackend, AgentEvent, TokenUsage};
use crate::config::BarehandAgentConfig;
use crate::display_utils::truncate_string;
use anyhow::Context;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use tokio::process::Command as TokioCommand;
use uuid::Uuid;

const DEFAULT_BINARY: &str = "barehand";

/// Per-stream parser state, cleared by `reset_usage()` before every spawn.
#[derive(Debug, Default)]
struct StreamState {
    /// Input, cache, and cost totals of this invocation. `output_tokens` stays
    /// 0: callers already add it up from each `MessageComplete`.
    accumulated_usage: TokenUsage,
    /// Set once a call's cost was unknown. The total is then unknown too.
    cost_unknown: bool,
    /// Turn whose reply text has been streamed as `text_delta`s.
    streamed_turn: Option<u64>,
    /// Whether text was streamed since the last `MessageComplete`.
    open_text: bool,
    /// Usage of a finished model call whose `MessageComplete` is still held.
    pending_complete: Option<TokenUsage>,
    /// Message of the last `error` event.
    last_error: Option<String>,
}

/// Barehand CLI backend.
pub(crate) struct BarehandBackend {
    /// `[agent.barehand]` settings. Unset fields leave the choice to
    /// Barehand's own `~/.barehand/config.json`.
    config: BarehandAgentConfig,
    /// Session ID of the current invocation, in its UUID form.
    /// Cleared by `reset_session()`, not `reset_usage()`.
    captured_session_id: Mutex<Option<String>>,
    state: Mutex<StreamState>,
}

impl BarehandBackend {
    pub(crate) fn new(config: BarehandAgentConfig) -> Self {
        Self {
            config,
            captured_session_id: Mutex::new(None),
            state: Mutex::new(StreamState::default()),
        }
    }

    fn binary(&self) -> &str {
        self.config.binary.as_deref().unwrap_or(DEFAULT_BINARY)
    }

    /// Appends the provider and model flags, which every command takes.
    fn add_model_args(&self, cmd: &mut TokioCommand) {
        for (flag, value) in [
            ("--provider", &self.config.provider),
            ("--model", &self.config.model),
            ("--effort", &self.config.effort),
            ("--api-base", &self.config.api_base),
            ("--api-key-env", &self.config.api_key_env),
        ] {
            if let Some(value) = value {
                cmd.arg(flag).arg(value);
            }
        }
    }

    /// Appends the run limits. Fresh interactive sessions don't get them.
    /// Barehand saves the limits in the session, so an attached Minion has them
    /// anyway; passing them again lets a raised limit take effect.
    fn add_limit_args(&self, cmd: &mut TokioCommand) {
        if let Some(max_turns) = self.config.max_turns {
            cmd.arg("--max-turns").arg(max_turns.to_string());
        }
        if let Some(max_cost) = self.config.max_cost {
            cmd.arg("--max-cost").arg(max_cost.to_string());
        }
    }

    /// Builds a `--json` run: a fresh session, or a resume of `session`.
    fn build_stream_command(
        &self,
        session: Option<&Uuid>,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        let mut cmd = TokioCommand::new(self.binary());
        if let Some(id) = session {
            cmd.arg("--resume").arg(decode_session_id(id));
        }
        cmd.arg("--json");
        self.add_model_args(&mut cmd);
        self.add_limit_args(&mut cmd);
        cmd.arg(prompt_flag(prompt))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        apply_common_env(&mut cmd, worktree_path, Some(github_host));
        cmd
    }

    /// Shared tail of the plain-text one-shot commands. Barehand prints only
    /// the final reply on stdout and reads the prompt from stdin for `-`.
    fn finish_oneshot(
        &self,
        mut cmd: TokioCommand,
        cwd: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.add_model_args(&mut cmd);
        self.add_limit_args(&mut cmd);
        cmd.arg(prompt_flag(prompt_arg))
            .stdin(if prompt_arg == "-" {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        apply_common_env(&mut cmd, cwd, Some(github_host));
        cmd
    }

    /// Records the ID from `session_start`. An ID in an unknown format is
    /// skipped with a warning: it can't be stored, and the runner would abort
    /// the run over it. Only resume and attach are then refused.
    fn capture_session_id(&self, event: &Value) {
        let Some(id) = str_field(event, "session_id") else {
            return;
        };
        match encode_session_id(id) {
            Some(uuid) => {
                *self.captured_session_id.lock().unwrap() = Some(uuid.to_string());
            }
            None => log::warn!(
                "barehand reported a session ID in an unknown format ('{id}'); \
                 resume will be unavailable"
            ),
        }
    }

    fn parse_line(&self, line: &str) -> Vec<AgentEvent> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let mut state = self.state.lock().unwrap();
        let event_type = str_field(&event, "type").unwrap_or_default();
        let completed = state.pending_complete.take().map(|usage| {
            state.open_text = false;
            message_complete(Some(usage))
        });
        let mut events = self.map_event(&mut state, event_type, &event);
        if let Some(completed) = completed {
            // The reply text belongs to the message that `usage` finished.
            let at = if event_type == "assistant_message" {
                events.len()
            } else {
                0
            };
            events.insert(at, completed);
        }
        events
    }

    fn map_event(
        &self,
        state: &mut StreamState,
        event_type: &str,
        event: &Value,
    ) -> Vec<AgentEvent> {
        match event_type {
            "session_start" => {
                self.capture_session_id(event);
                vec![
                    AgentEvent::Started { usage: None },
                    AgentEvent::ModelInfo {
                        provider: str_field(event, "provider").map(str::to_string),
                        model: str_field(event, "model").map(str::to_string),
                    },
                ]
            }
            "reasoning_delta" => vec![AgentEvent::Thinking {
                text: str_field(event, "text").map(str::to_string),
            }],
            // The response so far is discarded and requested again.
            "stream_reset" | "recovery" => {
                state.streamed_turn = None;
                let mut events = Vec::with_capacity(2);
                if std::mem::take(&mut state.open_text) {
                    // Ends the discarded text, so it isn't joined with the
                    // new response's.
                    events.push(message_complete(None));
                }
                events.push(AgentEvent::Thinking { text: None });
                events
            }
            "retry" => vec![AgentEvent::Thinking { text: None }],
            "text_delta" => {
                state.streamed_turn = u64_field(event, "turn");
                state.open_text = true;
                text_event(event)
            }
            "assistant_message" => {
                let turn = u64_field(event, "turn");
                if turn.is_some() && state.streamed_turn == turn {
                    Vec::new()
                } else {
                    text_event(event)
                }
            }
            "usage" => {
                let usage = parse_usage(event);
                add_usage(state, &usage);
                state.pending_complete = Some(usage);
                Vec::new()
            }
            "tool_call" => parse_tool_call(event),
            "tool_result" => parse_tool_result(event),
            "error" => {
                let message = str_field(event, "message")
                    .unwrap_or("Barehand error")
                    .to_string();
                state.last_error = Some(message.clone());
                vec![AgentEvent::Error { message }]
            }
            "session_end" => {
                let mut events = Vec::with_capacity(2);
                if let Some(message) = early_stop_message(event, state.last_error.as_deref()) {
                    events.push(AgentEvent::Error { message });
                }
                events.push(AgentEvent::Finished {
                    usage: Some(state.accumulated_usage.clone()),
                });
                events
            }
            _ => Vec::new(),
        }
    }
}

impl AgentBackend for BarehandBackend {
    fn name(&self) -> &str {
        "barehand"
    }

    fn config_key(&self) -> &str {
        "barehand"
    }

    fn process_names(&self) -> &[&str] {
        &["barehand"]
    }

    fn binary(&self) -> &str {
        BarehandBackend::binary(self)
    }

    fn model(&self) -> Option<&str> {
        self.config.model.as_deref()
    }

    /// Barehand assigns its own session ID, so Gru's pre-generated
    /// `session_id` is ignored here.
    fn build_command(
        &self,
        worktree_path: &Path,
        _session_id: &Uuid,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.build_stream_command(None, worktree_path, prompt, github_host)
    }

    fn parse_events(&self, line: &str) -> Vec<AgentEvent> {
        self.parse_line(line.trim())
    }

    /// `session_id` must be the captured ID; callers check
    /// `is_session_established` before resuming.
    fn build_resume_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        prompt: &str,
        github_host: &str,
    ) -> Option<TokioCommand> {
        Some(self.build_stream_command(Some(session_id), worktree_path, prompt, github_host))
    }

    fn build_interactive_resume_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        github_host: &str,
    ) -> Option<TokioCommand> {
        let mut cmd = TokioCommand::new(self.binary());
        cmd.arg("--resume").arg(decode_session_id(session_id));
        self.add_model_args(&mut cmd);
        self.add_limit_args(&mut cmd);
        inherit_stdio(&mut cmd);
        apply_common_env(&mut cmd, worktree_path, Some(github_host));
        Some(cmd)
    }

    fn build_interactive_command(
        &self,
        cwd: &Path,
        system_prompt: &str,
        initial_prompt: Option<&str>,
        github_host: Option<&str>,
    ) -> Option<TokioCommand> {
        let mut cmd = TokioCommand::new(self.binary());
        cmd.arg("--append-system-prompt").arg(system_prompt);
        self.add_model_args(&mut cmd);
        if let Some(prompt) = initial_prompt {
            // Argument terminator so prompts like "-h" aren't parsed as flags.
            cmd.arg("--").arg(prompt);
        }
        inherit_stdio(&mut cmd);
        apply_common_env(&mut cmd, cwd, github_host);
        Some(cmd)
    }

    fn build_oneshot_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        let cmd = TokioCommand::new(self.binary());
        self.finish_oneshot(cmd, worktree_path, prompt_arg, github_host)
    }

    /// `--no-tools` offers the model no tools, and Barehand fails the run
    /// rather than execute a tool call the model makes anyway.
    fn build_judge_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        // The judge runs from a scratch dir, so the binary must be resolved
        // against the worktree first; see `resolve_judge_binary`.
        let program = crate::antigravity_backend::resolve_judge_binary(
            self.binary(),
            worktree_path,
            std::env::var_os("PATH"),
        );
        let mut cmd = TokioCommand::new(program);
        cmd.arg("--no-tools");
        // Not the judged checkout: if the user trusts its folder, Barehand
        // would load the PR's own AGENTS.md as instructions.
        let cwd = crate::agent::judge_scratch_dir();
        self.finish_oneshot(cmd, &cwd, prompt_arg, github_host)
    }

    /// Same as `build_command`: every fresh run gets its own session, so CI
    /// fixes share no history.
    fn build_ci_fix_command(
        &self,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.build_stream_command(None, worktree_path, prompt, github_host)
    }

    fn preflight(&self, cmd: &TokioCommand) -> anyhow::Result<()> {
        let cmd = cmd.as_std();
        let cwd = cmd
            .get_current_dir()
            .context("Barehand command has no working directory")?;
        let mut args = cmd.get_args();
        let session = args
            .find(|a| *a == "--resume")
            .and_then(|_| args.next())
            .and_then(|id| id.to_str());
        check_workdir(&barehand_home(), session, cwd)
    }

    fn install_url(&self) -> Option<&'static str> {
        Some("https://github.com/fotoetienne/barehand")
    }

    fn final_usage(&self) -> Option<TokenUsage> {
        let state = self.state.lock().unwrap();
        let mut usage = state.accumulated_usage.clone();
        // The stream ended before the held `MessageComplete` went out, so the
        // caller hasn't counted that call's output yet.
        if let Some(pending) = &state.pending_complete {
            usage.output_tokens += pending.output_tokens;
        }
        Some(usage)
    }

    fn reset_usage(&self) {
        *self.state.lock().unwrap() = StreamState::default();
    }

    fn captured_session_id(&self) -> Option<String> {
        self.captured_session_id.lock().unwrap().clone()
    }

    fn reset_session(&self) {
        *self.captured_session_id.lock().unwrap() = None;
    }

    fn assigns_session_id(&self) -> bool {
        true
    }
}

/// The `=` form keeps prompts that start with `-` (e.g. YAML frontmatter
/// `---`) from being rejected as flags, which `-p <prompt>` would do.
fn prompt_flag(prompt: &str) -> String {
    format!("--prompt={prompt}")
}

fn inherit_stdio(cmd: &mut TokioCommand) {
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
}

/// Applies the cwd/env settings shared by every command. `github_host` is
/// `None` only for fresh interactive sessions with no known host.
fn apply_common_env(cmd: &mut TokioCommand, cwd: &Path, github_host: Option<&str>) {
    cmd.current_dir(cwd)
        // Keep the gru->worker handshake vars from leaking into Barehand and
        // its tool subprocesses, where a nested `gru` command would defer
        // failure labeling or load the lab's worker config.
        .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
        .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
    if let Some(host) = github_host {
        cmd.env("GH_HOST", crate::github::gh_endpoint(host));
    }
}

// ---------------------------------------------------------------------------
// Working directory check
// ---------------------------------------------------------------------------

/// Barehand's home directory, found the way Barehand finds it.
fn barehand_home() -> PathBuf {
    if let Some(home) = std::env::var_os("BAREHAND_HOME") {
        return PathBuf::from(home);
    }
    std::env::var_os("HOME").map_or_else(
        || PathBuf::from(".barehand"),
        |home| Path::new(&home).join(".barehand"),
    )
}

/// Fails if Barehand would work in a directory other than `cwd`.
///
/// A `workdir` in Barehand's config replaces the directory it was started in,
/// and no flag overrides it. Minions would then share one checkout, and the
/// judge would leave its empty directory. A resumed session uses the `workdir`
/// saved in the session, which wins over the user's config.
///
/// A config that can't be read or parsed is an error too: Barehand rejects it
/// as well, and guessing here could let a `workdir` through.
fn check_workdir(home: &Path, session: Option<&str>, cwd: &Path) -> anyhow::Result<()> {
    // Barehand resolves relative paths against the directory it starts in.
    let home = cwd.join(home);
    let session_config = session.map(|id| home.join("sessions").join(id).join("config.json"));
    for path in session_config.into_iter().chain([home.join("config.json")]) {
        let Some(workdir) = configured_workdir(&path)? else {
            continue;
        };
        let same = match (cwd.join(&workdir).canonicalize(), cwd.canonicalize()) {
            (Ok(workdir), Ok(cwd)) => workdir == cwd,
            _ => false,
        };
        anyhow::ensure!(
            same,
            "Barehand would work in '{}' instead of '{}', because `workdir` is set in {}. \
             Gru needs each run to stay in its own directory. Remove `workdir` from that file.",
            workdir.display(),
            cwd.display(),
            path.display()
        );
        return Ok(());
    }
    Ok(())
}

/// The `workdir` set in a Barehand `config.json`. `None` if it isn't set or
/// the file doesn't exist.
fn configured_workdir(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let config: Value = serde_json::from_slice(&raw)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    match config.get("workdir") {
        None => Ok(None),
        Some(Value::String(workdir)) => Ok(Some(PathBuf::from(workdir))),
        Some(_) => anyhow::bail!("`workdir` in {} is not a string", path.display()),
    }
}

// ---------------------------------------------------------------------------
// Session IDs
// ---------------------------------------------------------------------------

/// Packs a Barehand session ID (`YYYYMMDD-HHMMSS-xxxxxx`, with `x` lowercase
/// hex) into a version 8 (custom format) UUID:
///
/// ```text
/// 20261219-053045-6a118d  →  20261219-0530-8450-8000-0000006a118d
/// ```
///
/// Returns `None` for any other format. Gru's own IDs are version 4, so the
/// two can't be confused.
fn encode_session_id(id: &str) -> Option<Uuid> {
    let mut parts = id.split('-');
    let (date, time, suffix) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
    let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if parts.next().is_some()
        || !digits(date, 8)
        || !digits(time, 6)
        || suffix.len() != 6
        || !suffix.bytes().all(lower_hex)
    {
        return None;
    }
    let (hhmm, ss) = time.split_at(4);
    Uuid::parse_str(&format!("{date}-{hhmm}-8{ss}0-8000-000000{suffix}")).ok()
}

/// Reverses `encode_session_id`. A UUID that isn't a packed Barehand ID is
/// returned as text, which makes `barehand --resume` report an unknown
/// session.
fn decode_session_id(uuid: &Uuid) -> String {
    let text = uuid.to_string();
    let id = format!(
        "{}-{}{}-{}",
        &text[0..8],
        &text[9..13],
        &text[15..17],
        &text[30..36]
    );
    if encode_session_id(&id).as_ref() == Some(uuid) {
        id
    } else {
        text
    }
}

// ---------------------------------------------------------------------------
// Event parsing helpers
// ---------------------------------------------------------------------------

/// Non-empty string field of an event.
fn str_field<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn u64_field(event: &Value, key: &str) -> Option<u64> {
    event.get(key).and_then(Value::as_u64)
}

/// Whether tool calls follow isn't known at this point, so there is no stop
/// reason to give.
fn message_complete(usage: Option<TokenUsage>) -> AgentEvent {
    AgentEvent::MessageComplete {
        stop_reason: None,
        usage,
    }
}

fn text_event(event: &Value) -> Vec<AgentEvent> {
    str_field(event, "text")
        .map(|text| AgentEvent::TextDelta {
            text: text.to_string(),
        })
        .into_iter()
        .collect()
}

/// Usage of one model call, from a `usage` event.
fn parse_usage(event: &Value) -> TokenUsage {
    let cached = u64_field(event, "cached_tokens");
    let cache_write = u64_field(event, "cache_write_tokens");
    TokenUsage {
        input_tokens: u64_field(event, "input_tokens")
            .unwrap_or(0)
            .saturating_sub(cached.unwrap_or(0))
            .saturating_sub(cache_write.unwrap_or(0)),
        output_tokens: u64_field(event, "output_tokens").unwrap_or(0),
        cache_creation_input_tokens: cache_write,
        cache_read_input_tokens: cached,
        cost: event.get("cost_usd").and_then(Value::as_f64),
    }
}

fn add_usage(state: &mut StreamState, usage: &TokenUsage) {
    let total = &mut state.accumulated_usage;
    total.input_tokens += usage.input_tokens;
    if let Some(tokens) = usage.cache_creation_input_tokens {
        *total.cache_creation_input_tokens.get_or_insert(0) += tokens;
    }
    if let Some(tokens) = usage.cache_read_input_tokens {
        *total.cache_read_input_tokens.get_or_insert(0) += tokens;
    }
    match usage.cost {
        Some(cost) if !state.cost_unknown => *total.cost.get_or_insert(0.0) += cost,
        // Report no cost rather than one that leaves out some calls.
        _ => {
            state.cost_unknown = true;
            total.cost = None;
        }
    }
}

fn parse_tool_call(event: &Value) -> Vec<AgentEvent> {
    let tool_name = str_field(event, "tool").unwrap_or("unknown").to_string();
    let input_summary = match str_field(event, "command") {
        Some(command) => format!("Run: {}", truncate_string(command, 60)),
        None => format!("Tool: {tool_name}"),
    };
    vec![AgentEvent::ToolUse {
        tool_use_id: call_id(event),
        tool_name,
        input_summary: Some(input_summary),
    }]
}

fn parse_tool_result(event: &Value) -> Vec<AgentEvent> {
    // `exit_code` is null when nothing ran, or a signal or the timeout ended
    // the command, so anything but 0 is a failure.
    let succeeded = event.get("exit_code").and_then(Value::as_i64) == Some(0)
        && str_field(event, "error").is_none()
        && event.get("killed").and_then(Value::as_bool) != Some(true);
    vec![AgentEvent::ToolResult {
        tool_use_id: call_id(event),
        content: str_field(event, "output").unwrap_or_default().to_string(),
        is_error: !succeeded,
    }]
}

/// Barehand rejects calls without an ID before running them, so the fallback
/// only covers schema drift.
fn call_id(event: &Value) -> String {
    str_field(event, "call_id").unwrap_or("unknown").to_string()
}

/// Error to report for a `session_end` that isn't `done`.
///
/// `None` when an `error` event already said the same, or when the run was
/// interrupted by a signal. A usage-limit stop is always reported, worded so
/// that `agent_quota` recognizes it: some provider messages ("credit balance
/// is too low") don't name a limit.
fn early_stop_message(event: &Value, last_error: Option<&str>) -> Option<String> {
    let status = str_field(event, "status").unwrap_or("unknown");
    let summary = str_field(event, "summary").unwrap_or("no details");
    match status {
        "done" | "interrupted" => None,
        "stopped_usage_limit" => Some(format!("Usage limit reached: {summary}")),
        _ if last_error == Some(summary) => None,
        _ => Some(format!("Barehand stopped ({status}): {summary}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const SESSION_ID: &str = "20261221-022530-8329ea";
    const SESSION_UUID: &str = "20261221-0225-8300-8000-0000008329ea";

    // Lines captured from a real `barehand --json` run, shortened.
    const SESSION_START: &str = r#"{"ts":1797819930.456,"type":"session_start","session_id":"20261221-022530-8329ea","session_dir":"/tmp/s","provider":"anthropic","model":"claude-haiku-4-5"}"#;
    const USAGE_1: &str = r#"{"ts":1.0,"type":"usage","turn":1,"model":"claude-haiku-4-5-20251001","reported":true,"input_tokens":1231,"cached_tokens":200,"cache_write_tokens":31,"output_tokens":140,"reasoning_tokens":0,"cost_usd":0.002,"latency_s":1.9,"total":{"model_calls":1,"input_tokens":1231,"cached_tokens":200,"cache_write_tokens":31,"output_tokens":140,"reasoning_tokens":0,"complete":true,"cost_usd":0.002}}"#;
    const USAGE_2: &str = r#"{"ts":1.0,"type":"usage","turn":2,"model":"claude-haiku-4-5-20251001","reported":true,"input_tokens":1457,"cached_tokens":1000,"cache_write_tokens":0,"output_tokens":75,"reasoning_tokens":0,"cost_usd":0.001,"latency_s":1.0,"total":{"model_calls":9,"input_tokens":99999,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":9999,"reasoning_tokens":0,"complete":true,"cost_usd":9.0}}"#;
    const TOOL_CALL: &str = r#"{"ts":1.0,"type":"tool_call","turn":1,"call_id":"toolu_1","tool":"bash","command":"cargo test","arguments":"{\"command\":\"cargo test\"}"}"#;
    const DONE: &str = r#"{"ts":1.0,"type":"session_end","session_id":"20261221-022530-8329ea","status":"done","summary":"done","exit_code":0,"turns":2,"usage":{"model_calls":9,"input_tokens":99999,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":9999,"reasoning_tokens":0,"complete":true,"cost_usd":9.0}}"#;

    fn backend() -> BarehandBackend {
        BarehandBackend::new(BarehandAgentConfig::default())
    }

    fn configured() -> BarehandBackend {
        BarehandBackend::new(BarehandAgentConfig {
            binary: Some("/opt/tools/bh".to_string()),
            provider: Some("anthropic".to_string()),
            model: Some("claude-opus-5-5".to_string()),
            effort: Some("high".to_string()),
            api_base: Some("http://127.0.0.1:9123".to_string()),
            api_key_env: Some("MY_KEY".to_string()),
            max_turns: Some(50),
            max_cost: Some(2.5),
        })
    }

    const MODEL_ARGS: &[&str] = &[
        "--provider",
        "anthropic",
        "--model",
        "claude-opus-5-5",
        "--effort",
        "high",
        "--api-base",
        "http://127.0.0.1:9123",
        "--api-key-env",
        "MY_KEY",
    ];
    const LIMIT_ARGS: &[&str] = &["--max-turns", "50", "--max-cost", "2.5"];

    fn worktree() -> PathBuf {
        PathBuf::from("/tmp/worktree")
    }

    fn session_uuid() -> Uuid {
        Uuid::parse_str(SESSION_UUID).unwrap()
    }

    fn args(cmd: &TokioCommand) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// The value set for an env var: `None` if untouched, `Some(None)` if
    /// removed.
    fn env(cmd: &TokioCommand, key: &str) -> Option<Option<String>> {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    fn assert_common_env(cmd: &TokioCommand) {
        assert_eq!(env(cmd, "GH_HOST"), Some(Some("ghe.example.com".into())));
        assert_eq!(env(cmd, crate::labels::GRU_RETRY_PARENT_ENV), Some(None));
        assert_eq!(env(cmd, crate::labels::GRU_CONFIG_PATH_ENV), Some(None));
    }

    fn single(events: Vec<AgentEvent>) -> AgentEvent {
        assert_eq!(events.len(), 1, "{events:?}");
        events.into_iter().next().unwrap()
    }

    fn text(s: &str) -> AgentEvent {
        AgentEvent::TextDelta {
            text: s.to_string(),
        }
    }

    fn session_end(status: &str, summary: &str) -> String {
        serde_json::json!({"type": "session_end", "status": status, "summary": summary}).to_string()
    }

    // ── Commands ──────────────────────────────────────────────────────

    #[test]
    fn test_identity() {
        let b = backend();
        assert_eq!(b.name(), "barehand");
        assert_eq!(b.config_key(), "barehand");
        assert_eq!(b.process_names(), &["barehand"]);
        assert_eq!(
            b.install_url(),
            Some("https://github.com/fotoetienne/barehand")
        );
        assert!(b.yolo_args().is_empty());
        assert!(b.assigns_session_id());
        assert!(!b.resumes_latest_session());
    }

    #[test]
    fn test_build_command_defaults() {
        let cmd = backend().build_command(&worktree(), &Uuid::nil(), "fix it", "ghe.example.com");
        assert_eq!(cmd.as_std().get_program(), "barehand");
        assert_eq!(args(&cmd), ["--json", "--prompt=fix it"]);
        assert_eq!(cmd.as_std().get_current_dir(), Some(worktree().as_path()));
        assert_common_env(&cmd);
    }

    #[test]
    fn test_stream_commands_pass_configured_settings() {
        let b = configured();
        let expected = [&["--json"], MODEL_ARGS, LIMIT_ARGS, &["--prompt=---\nhi"]].concat();
        for cmd in [
            b.build_command(&worktree(), &Uuid::nil(), "---\nhi", "ghe.example.com"),
            b.build_ci_fix_command(&worktree(), "---\nhi", "ghe.example.com"),
        ] {
            assert_eq!(cmd.as_std().get_program(), "/opt/tools/bh");
            assert_eq!(args(&cmd), expected);
            assert_common_env(&cmd);
        }
    }

    #[test]
    fn test_build_resume_command_uses_barehand_session_id() {
        let cmd = backend()
            .build_resume_command(&worktree(), &session_uuid(), "go on", "ghe.example.com")
            .unwrap();
        assert_eq!(
            args(&cmd),
            ["--resume", SESSION_ID, "--json", "--prompt=go on"]
        );
        assert_common_env(&cmd);
    }

    #[test]
    fn test_build_interactive_resume_command() {
        let cmd = configured()
            .build_interactive_resume_command(&worktree(), &session_uuid(), "ghe.example.com")
            .unwrap();
        assert_eq!(
            args(&cmd),
            [&["--resume", SESSION_ID], MODEL_ARGS, LIMIT_ARGS].concat()
        );
        assert_common_env(&cmd);
    }

    #[test]
    fn test_build_interactive_command() {
        let cmd = backend()
            .build_interactive_command(
                &worktree(),
                "you are a PM",
                Some("-h"),
                Some("ghe.example.com"),
            )
            .unwrap();
        assert_eq!(
            args(&cmd),
            ["--append-system-prompt", "you are a PM", "--", "-h"]
        );
        assert_common_env(&cmd);

        let cmd = configured()
            .build_interactive_command(&worktree(), "sys", None, None)
            .unwrap();
        assert_eq!(
            args(&cmd),
            [&["--append-system-prompt", "sys"], MODEL_ARGS].concat()
        );
        assert_eq!(env(&cmd, "GH_HOST"), None);
    }

    #[test]
    fn test_build_oneshot_command() {
        let b = configured();
        for prompt in ["-", "summarize"] {
            let cmd = b.build_oneshot_command(&worktree(), prompt, "ghe.example.com");
            let prompt_arg = format!("--prompt={prompt}");
            assert_eq!(
                args(&cmd),
                [MODEL_ARGS, LIMIT_ARGS, &[prompt_arg.as_str()]].concat()
            );
            assert_eq!(cmd.as_std().get_current_dir(), Some(worktree().as_path()));
            assert_common_env(&cmd);
        }
    }

    #[test]
    fn test_build_judge_command_disables_tools_and_leaves_checkout() {
        let cmd = backend().build_judge_command(&worktree(), "-", "ghe.example.com");
        assert_eq!(args(&cmd), ["--no-tools", "--prompt=-"]);
        let cwd = cmd.as_std().get_current_dir().unwrap();
        assert_ne!(cwd, worktree());
        assert_common_env(&cmd);

        let cmd = configured().build_judge_command(&worktree(), "-", "ghe.example.com");
        assert_eq!(cmd.as_std().get_program(), "/opt/tools/bh");
        assert_eq!(
            args(&cmd),
            [&["--no-tools"], MODEL_ARGS, LIMIT_ARGS, &["--prompt=-"]].concat()
        );
    }

    #[test]
    fn test_judge_resolves_relative_binary_against_worktree() {
        let b = BarehandBackend::new(BarehandAgentConfig {
            binary: Some("./tools/bh".to_string()),
            ..Default::default()
        });
        let cmd = b.build_judge_command(&worktree(), "-", "github.com");
        assert_eq!(
            Path::new(cmd.as_std().get_program()),
            worktree().join("./tools/bh")
        );
    }

    /// Runs the real builder output, so it covers both the stdin sentinel and
    /// that stdin is a pipe.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_judge_command_pipes_stdin() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("barehand");
        std::fs::write(&bin, "#!/bin/sh\necho \"$*\"\ncat\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let b = BarehandBackend::new(BarehandAgentConfig {
            binary: Some(bin.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let mut child = b
            .build_judge_command(dir.path(), "-", "github.com")
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().expect("stdin should be piped");
        stdin.write_all(b"judge this").await.unwrap();
        drop(stdin);
        let out = child.wait_with_output().await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "--no-tools --prompt=-\njudge this"
        );
    }

    // ── Working directory check ───────────────────────────────────────

    /// A Barehand home, a worktree, and another directory.
    fn workdir_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let [home, cwd, other] = ["home", "worktree", "other"].map(|d| root.path().join(d));
        for dir in [&home.join("sessions").join(SESSION_ID), &cwd, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        (root, home, cwd, other)
    }

    fn write_workdir(path: &Path, workdir: &Path) {
        let config = serde_json::json!({"model": "m", "workdir": workdir});
        std::fs::write(path, config.to_string()).unwrap();
    }

    #[test]
    fn test_check_workdir_user_config() {
        let (_root, home, cwd, other) = workdir_fixture();
        let config = home.join("config.json");
        // No config, and a config without `workdir`.
        check_workdir(&home, None, &cwd).unwrap();
        std::fs::write(&config, r#"{"model": "m"}"#).unwrap();
        check_workdir(&home, None, &cwd).unwrap();
        // The same directory is fine, also as a relative path.
        for same in [cwd.as_path(), Path::new(".")] {
            write_workdir(&config, same);
            check_workdir(&home, None, &cwd).unwrap();
        }
        for bad in [other.as_path(), Path::new("/no/such/dir")] {
            write_workdir(&config, bad);
            let msg = check_workdir(&home, None, &cwd).unwrap_err().to_string();
            assert!(msg.contains(&config.display().to_string()), "{msg}");
            assert!(msg.contains(&bad.display().to_string()), "{msg}");
        }
    }

    #[test]
    fn test_check_workdir_saved_session_wins() {
        let (_root, home, cwd, other) = workdir_fixture();
        let user = home.join("config.json");
        let session = home.join("sessions").join(SESSION_ID).join("config.json");
        // `workdir` added to the user config after the session started.
        write_workdir(&user, &other);
        write_workdir(&session, &cwd);
        check_workdir(&home, Some(SESSION_ID), &cwd).unwrap();
        // Session started elsewhere, user config fixed since.
        write_workdir(&user, &cwd);
        write_workdir(&session, &other);
        let msg = check_workdir(&home, Some(SESSION_ID), &cwd)
            .unwrap_err()
            .to_string();
        assert!(msg.contains(&session.display().to_string()), "{msg}");
        // Nothing saved: the user config applies.
        std::fs::remove_file(&session).unwrap();
        write_workdir(&user, &other);
        assert!(check_workdir(&home, Some(SESSION_ID), &cwd).is_err());
    }

    #[test]
    fn test_check_workdir_rejects_unusable_config() {
        let (_root, home, cwd, _) = workdir_fixture();
        for raw in ["{", r#"{"workdir": 1}"#] {
            std::fs::write(home.join("config.json"), raw).unwrap();
            assert!(check_workdir(&home, None, &cwd).is_err(), "{raw}");
        }
    }

    /// Every command Gru spawns for a Minion or the judge is checked.
    #[test]
    fn test_preflight_covers_managed_commands() {
        let (_root, home, cwd, other) = workdir_fixture();
        let b = backend();
        let id = session_uuid();
        let commands = || {
            [
                b.build_command(&cwd, &id, "--resume", "github.com"),
                b.build_ci_fix_command(&cwd, "p", "github.com"),
                b.build_judge_command(&cwd, "-", "github.com"),
                b.build_resume_command(&cwd, &id, "p", "github.com")
                    .unwrap(),
                b.build_interactive_resume_command(&cwd, &id, "github.com")
                    .unwrap(),
            ]
        };
        temp_env::with_var("BAREHAND_HOME", Some(&home), || {
            for cmd in commands() {
                b.preflight(&cmd).unwrap();
            }
            write_workdir(&home.join("config.json"), &other);
            for cmd in commands() {
                assert!(b.preflight(&cmd).is_err(), "{cmd:?}");
            }
            // The resumes run in the session's own directory again.
            let session = home.join("sessions").join(SESSION_ID).join("config.json");
            write_workdir(&session, &cwd);
            let ok: Vec<bool> = commands().iter().map(|c| b.preflight(c).is_ok()).collect();
            assert_eq!(ok, [false, false, false, true, true]);
        });
    }

    #[test]
    fn test_runner_does_not_spawn_after_failed_preflight() {
        let (root, home, cwd, other) = workdir_fixture();
        write_workdir(&home.join("config.json"), &other);
        let ran = root.path().join("ran");
        let mut cmd = TokioCommand::new("touch");
        cmd.arg(&ran).current_dir(&cwd);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = temp_env::with_var("BAREHAND_HOME", Some(&home), || {
            runtime.block_on(crate::agent_runner::run_agent_with_stream_monitoring(
                cmd,
                &backend(),
                root.path(),
                None,
                None::<fn(&AgentEvent)>,
                None,
                None,
            ))
        });
        let msg = result.expect_err("run should be refused").to_string();
        assert!(msg.contains("workdir"), "{msg}");
        assert!(!ran.exists());
    }

    // ── Session IDs ───────────────────────────────────────────────────

    #[test]
    fn test_session_id_round_trip() {
        for id in [
            SESSION_ID,
            "20261219-053045-6a118d",
            "20991231-235959-ffffff",
            "20260101-000000-000000",
        ] {
            let uuid = encode_session_id(id).unwrap();
            assert_eq!(uuid.get_version_num(), 8, "{id}");
            assert_eq!(decode_session_id(&uuid), id);
        }
        assert_eq!(
            encode_session_id(SESSION_ID).unwrap().to_string(),
            SESSION_UUID
        );
    }

    #[test]
    fn test_encode_session_id_rejects_other_formats() {
        for id in [
            "",
            "abc",
            "20261221-022530",
            "20261221-022530-8329ea-1",
            "20261221-022530-8329EA",
            "20261221-022530-8329e",
            "2026122a-022530-8329ea",
            "20261221-02253x-8329ea",
            "20261221-02253é-8329ea",
            "7f0c6a2e-0000-4000-8000-000000000000",
        ] {
            assert_eq!(encode_session_id(id), None, "{id}");
        }
    }

    #[test]
    fn test_decode_session_id_leaves_other_uuids_alone() {
        for uuid in [Uuid::nil(), Uuid::new_v4()] {
            assert_eq!(decode_session_id(&uuid), uuid.to_string());
        }
    }

    #[test]
    fn test_session_id_captured_and_reset() {
        let b = backend();
        assert_eq!(b.captured_session_id(), None);
        b.parse_events(SESSION_START);
        assert_eq!(b.captured_session_id().as_deref(), Some(SESSION_UUID));
        b.reset_usage();
        assert!(b.captured_session_id().is_some());
        b.reset_session();
        assert_eq!(b.captured_session_id(), None);
    }

    #[test]
    fn test_unknown_session_id_format_is_not_captured() {
        let b = backend();
        let events = b.parse_events(r#"{"type":"session_start","session_id":"new-format"}"#);
        assert_eq!(events[0], AgentEvent::Started { usage: None });
        assert_eq!(b.captured_session_id(), None);
    }

    // ── Events ────────────────────────────────────────────────────────

    #[test]
    fn test_session_start() {
        assert_eq!(
            backend().parse_events(SESSION_START),
            [
                AgentEvent::Started { usage: None },
                AgentEvent::ModelInfo {
                    provider: Some("anthropic".to_string()),
                    model: Some("claude-haiku-4-5".to_string()),
                }
            ]
        );
    }

    #[test]
    fn test_reasoning_and_repeated_requests_are_thinking() {
        let b = backend();
        assert_eq!(
            single(b.parse_events(r#"{"type":"reasoning_delta","turn":1,"text":"hm"}"#)),
            AgentEvent::Thinking {
                text: Some("hm".to_string())
            }
        );
        for line in [
            r#"{"type":"retry","turn":1,"error":"503","delay_ms":5}"#,
            r#"{"type":"stream_reset","turn":1}"#,
            r#"{"type":"recovery","turn":1,"action":"rollback_edit","message":"m"}"#,
        ] {
            assert_eq!(
                single(b.parse_events(line)),
                AgentEvent::Thinking { text: None },
                "{line}"
            );
        }
    }

    #[test]
    fn test_assistant_message_only_reported_when_not_streamed() {
        let b = backend();
        let delta = |turn: u64| format!(r#"{{"type":"text_delta","turn":{turn},"text":"par"}}"#);
        let message =
            |turn: u64| format!(r#"{{"type":"assistant_message","turn":{turn},"text":"partial"}}"#);
        assert_eq!(single(b.parse_events(&delta(1))), text("par"));
        assert!(b.parse_events(&message(1)).is_empty());
        assert_eq!(single(b.parse_events(&message(2))), text("partial"));
        // The streamed text was discarded, and the new response came whole.
        b.parse_events(&delta(3));
        b.parse_events(r#"{"type":"stream_reset","turn":3}"#);
        assert_eq!(single(b.parse_events(&message(3))), text("partial"));
    }

    #[test]
    fn test_tool_call() {
        let b = backend();
        assert_eq!(
            single(b.parse_events(TOOL_CALL)),
            AgentEvent::ToolUse {
                tool_name: "bash".to_string(),
                tool_use_id: "toolu_1".to_string(),
                input_summary: Some("Run: cargo test".to_string()),
            }
        );
        let odd = r#"{"type":"tool_call","turn":1,"call_id":"c","tool":"web","command":null,"arguments":"{}"}"#;
        assert_eq!(
            single(b.parse_events(odd)),
            AgentEvent::ToolUse {
                tool_name: "web".to_string(),
                tool_use_id: "c".to_string(),
                input_summary: Some("Tool: web".to_string()),
            }
        );
    }

    #[test]
    fn test_tool_result() {
        let b = backend();
        for (fields, is_error) in [
            (r#""exit_code":0,"killed":false,"error":null"#, false),
            (r#""exit_code":1,"killed":false,"error":null"#, true),
            (r#""exit_code":null,"killed":true,"error":null"#, true),
            (r#""exit_code":null,"killed":false,"error":null"#, true),
            (r#""exit_code":null,"killed":false,"error":"no tool""#, true),
        ] {
            let line = format!(
                r#"{{"type":"tool_result","turn":1,"call_id":"toolu_1","tool":"bash","output":"out",{fields}}}"#
            );
            assert_eq!(
                single(b.parse_events(&line)),
                AgentEvent::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: "out".to_string(),
                    is_error,
                },
                "{fields}"
            );
        }
    }

    #[test]
    fn test_usage_and_cost_accumulate_per_call() {
        let b = backend();
        let mut total = TokenUsage::default();
        for line in [SESSION_START, USAGE_1, TOOL_CALL, USAGE_2, DONE] {
            for event in b.parse_events(line) {
                crate::agent_runner::accumulate_token_usage(&mut total, &event);
            }
        }
        // Per-call counts, not the session totals, which include earlier runs.
        assert_eq!(total.input_tokens, 1000 + 457);
        assert_eq!(total.output_tokens, 140 + 75);
        assert_eq!(total.cache_read_input_tokens, Some(1200));
        assert_eq!(total.cache_creation_input_tokens, Some(31));
        assert!((total.cost.unwrap() - 0.003).abs() < 1e-9);
    }

    #[test]
    fn test_usage_event_completes_message_before_tool_call() {
        let b = backend();
        assert!(b.parse_events(USAGE_1).is_empty());
        let events = b.parse_events(TOOL_CALL);
        assert_eq!(
            events[0],
            message_complete(Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 140,
                cache_creation_input_tokens: Some(31),
                cache_read_input_tokens: Some(200),
                cost: Some(0.002),
            }))
        );
        assert!(matches!(events[1], AgentEvent::ToolUse { .. }));
        assert_eq!(events.len(), 2);
    }

    /// With `"stream": false` the reply text only arrives after `usage`.
    #[test]
    fn test_unstreamed_reply_precedes_message_complete() {
        let b = backend();
        assert!(b.parse_events(USAGE_1).is_empty());
        let events =
            b.parse_events(r#"{"type":"assistant_message","turn":1,"text":"I'm blocked"}"#);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], text("I'm blocked"));
        assert!(matches!(
            events[1],
            AgentEvent::MessageComplete { usage: Some(_), .. }
        ));
    }

    #[test]
    fn test_stream_reset_ends_discarded_text() {
        let b = backend();
        b.parse_events(r#"{"type":"text_delta","turn":1,"text":"par"}"#);
        let reset = r#"{"type":"stream_reset","turn":1}"#;
        assert_eq!(
            b.parse_events(reset),
            [message_complete(None), AgentEvent::Thinking { text: None }]
        );
        // Nothing left to end.
        assert_eq!(
            single(b.parse_events(reset)),
            AgentEvent::Thinking { text: None }
        );
    }

    #[test]
    fn test_final_usage_includes_held_output_tokens() {
        let b = backend();
        b.parse_events(USAGE_1);
        assert_eq!(b.final_usage().unwrap().output_tokens, 140);
        b.parse_events(TOOL_CALL);
        assert_eq!(b.final_usage().unwrap().output_tokens, 0);
    }

    #[test]
    fn test_unknown_cost_of_one_call_hides_total() {
        let b = backend();
        b.parse_events(USAGE_1);
        assert_eq!(b.final_usage().unwrap().cost, Some(0.002));
        b.parse_events(
            r#"{"type":"usage","turn":2,"reported":true,"input_tokens":5,"output_tokens":1,"cost_usd":null}"#,
        );
        assert_eq!(b.final_usage().unwrap().cost, None);
        b.parse_events(USAGE_2);
        let usage = b.final_usage().unwrap();
        assert_eq!(usage.cost, None);
        assert_eq!(usage.input_tokens, 1000 + 5 + 457);
    }

    #[test]
    fn test_reset_usage_clears_totals() {
        let b = backend();
        b.parse_events(USAGE_1);
        b.reset_usage();
        assert_eq!(b.final_usage(), Some(TokenUsage::default()));
    }

    #[test]
    fn test_session_end_done_and_interrupted_only_finish() {
        for line in [
            DONE.to_string(),
            session_end("interrupted", "interrupted by SIGTERM"),
        ] {
            assert!(
                matches!(
                    single(backend().parse_events(&line)),
                    AgentEvent::Finished { usage: Some(_) }
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn test_session_end_reports_early_stop() {
        let events = backend().parse_events(&session_end("stopped_max_turns", "reached 50 turns"));
        assert_eq!(
            events[0],
            AgentEvent::Error {
                message: "Barehand stopped (stopped_max_turns): reached 50 turns".to_string()
            }
        );
        assert!(matches!(events[1], AgentEvent::Finished { .. }));
    }

    #[test]
    fn test_error_is_not_repeated_at_session_end() {
        let b = backend();
        assert_eq!(
            single(b.parse_events(r#"{"type":"error","turn":0,"message":"no API key"}"#)),
            AgentEvent::Error {
                message: "no API key".to_string()
            }
        );
        assert!(matches!(
            single(b.parse_events(&session_end("error", "no API key"))),
            AgentEvent::Finished { .. }
        ));
    }

    #[test]
    fn test_usage_limit_stop_is_detected_as_quota() {
        let b = backend();
        let message = "Your credit balance is too low";
        b.parse_events(&format!(
            r#"{{"type":"error","turn":1,"message":"{message}"}}"#
        ));
        let events = b.parse_events(&session_end("stopped_usage_limit", message));
        let AgentEvent::Error { message } = &events[0] else {
            panic!("expected an error, got {events:?}");
        };
        assert!(crate::agent_quota::detect_quota_text(message).is_some());
    }

    #[test]
    fn test_unrecognized_lines_are_ignored() {
        let b = backend();
        for line in [
            "",
            "barehand: done",
            "[1]",
            "{\"type\":\"session_en",
            r#"{"type":"response_completed","turn":1}"#,
            r#"{"type":"reasoning_part_done","turn":1}"#,
            r#"{"type":"something_new","turn":1}"#,
            r#"{"type":"text_delta","turn":1}"#,
        ] {
            assert!(b.parse_events(line).is_empty(), "{line}");
        }
    }
}
