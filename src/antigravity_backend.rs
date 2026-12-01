//! Antigravity CLI (`agy`) backend implementation for the `AgentBackend` trait.
//!
//! Maps the NDJSON stream from `agy --output-format stream-json` (verified
//! against `agy` v1.5.18; see `plans/ANTIGRAVITY_BACKEND_PLAN.md`) to
//! normalized `AgentEvent`s:
//!
//! - `init` → `AgentEvent::Started` (+ `AgentEvent::ModelInfo` when
//!   `init.model` is present)
//! - `step_update` with `step_type == "agent_response"`:
//!   - `ACTIVE` → `AgentEvent::TextDelta`
//!   - `DONE` → `AgentEvent::TextDelta` (final unstreamed chunk, if any) +
//!     `AgentEvent::MessageComplete`
//! - `step_update` with `step_type == "tool"`:
//!   - `ACTIVE` → `AgentEvent::ToolUse` (once per `step_index`)
//!   - `DONE` / `ERROR` → `AgentEvent::ToolResult`
//! - `step_update` with `step_type` in `user_input | system_message |
//!   checkpoint` → no display events (usage is still accounted)
//! - `result` → `AgentEvent::Finished` (preceded by `AgentEvent::Error` when
//!   `status != "SUCCESS"`)
//!
//! ## Token usage
//!
//! `step_update.usage` is per-step, but `result.usage` is cumulative across
//! the *whole conversation* — on a resumed conversation it includes every
//! prior turn. The backend therefore sums this invocation's step usages and
//! reports that sum on `Finished`, falling back to `result.usage` only when
//! the run is provably a fresh conversation. `thinking_tokens` is a subset of
//! `output_tokens` and is not added again; `cache_read_tokens` is reported
//! separately from `input_tokens` (mapped to `cache_read_input_tokens`).
//!
//! `MessageComplete` always carries `usage: None` so the runner accounts
//! tokens exactly once, from `Finished`.
//!
//! ## Session handling
//!
//! `agy` assigns its own `conversation_id` and has no way to pre-assign one,
//! so the Gru-generated `session_id` passed to `build_command` is ignored.
//! Resume and attach (`build_resume_command`,
//! `build_interactive_resume_command`) return `None` until conversation-ID
//! capture lands. `agy` has no system-prompt flag or setting, so
//! `build_interactive_command` also returns `None`.

use crate::agent::{AgentBackend, AgentEvent, TokenUsage};
use crate::display_utils::{shorten_path, truncate_string};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::process::Command as TokioCommand;
use uuid::Uuid;

/// Overrides a user-global `enableTerminalSandbox: true` (or `agentMode:
/// "auto"`) for this session only. The sandbox blocks writes to external
/// bare-repo gitdirs under `~/.gru/repos/` and reads of
/// `~/.config/gh/config.yml`, which every Minion needs.
const SANDBOX_OFF_SETTINGS: &str = r#"{"enableTerminalSandbox":false}"#;

/// Antigravity CLI backend.
pub(crate) struct AntigravityBackend {
    /// Path or name of the `agy` binary (`agent.antigravity.binary`).
    binary: String,
    /// Model slug passed via `--model` (e.g. `gemini-4-neon-high`). `None`
    /// lets `agy` use its own default.
    model: Option<String>,
    /// Reasoning effort passed via `--effort` (`low|medium|high|xhigh|max`).
    effort: Option<String>,
    /// Whether the most recently built streaming command resumes an existing
    /// conversation. Set by the command builders, which run *before*
    /// `run_agent_with_stream_monitoring` calls `reset_usage()`, so it is
    /// deliberately not cleared there. Like the rest of the per-instance
    /// state, this assumes one invocation at a time per backend instance.
    command_is_resume: AtomicBool,
    /// Per-stream parser state, cleared by `reset_usage()`.
    stream: Mutex<StreamState>,
}

/// Parser state scoped to a single `agy` process's output stream.
#[derive(Debug, Default)]
struct StreamState {
    /// Sum of `step_update.usage` for this invocation.
    accumulated_usage: TokenUsage,
    /// Whether any `step_update` carried usage (selects `accumulated_usage`
    /// over the cumulative `result.usage`).
    saw_step_usage: bool,
    /// Whether a `step_update` with a `step_index` has been observed yet.
    saw_first_step: bool,
    /// Set when the first observed `step_update` has `step_index > 0` — a
    /// stream-derived signal that this is a resumed conversation.
    saw_nonzero_step_index: bool,
    /// Tool `step_index` values already announced via `ToolUse`; `agy` may
    /// send several `ACTIVE` updates for one tool step.
    seen_tool_steps: HashSet<u64>,
    /// Tool `step_index` values whose `ToolResult` was already emitted, so a
    /// repeated `DONE`/`ERROR` update doesn't report the result twice.
    finished_tool_steps: HashSet<u64>,
    /// Whether any `agent_response` text was streamed (gates the
    /// `result.response` fallback so text isn't printed twice).
    saw_text_delta: bool,
}

impl AntigravityBackend {
    pub(crate) fn new(
        binary: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Self {
        Self {
            binary: binary.unwrap_or_else(|| "agy".to_string()),
            model,
            effort,
            command_is_resume: AtomicBool::new(false),
            stream: Mutex::new(StreamState::default()),
        }
    }

    /// Builds the shared headless prefix:
    ///
    /// ```text
    /// <binary> --output-format <fmt> --dangerously-skip-permissions \
    ///   --disable-slash-commands --settings '{"enableTerminalSandbox":false}' \
    ///   [--model <m>] [--effort <e>]
    /// ```
    ///
    /// plus cwd, `GH_HOST`, and env scrubbing. Callers append the prompt
    /// (`--print=<prompt>` or `--input-format text`) and stdio afterwards so
    /// model flags always precede it.
    ///
    /// `--disable-slash-commands` is required: without it, a prompt starting
    /// with `/` is intercepted by the CLI and never reaches the model.
    fn headless_command(
        &self,
        output_format: &str,
        worktree_path: &Path,
        github_host: &str,
    ) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--output-format")
            .arg(output_format)
            .arg("--dangerously-skip-permissions")
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(SANDBOX_OFF_SETTINGS);
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        if let Some(effort) = &self.effort {
            cmd.arg("--effort").arg(effort);
        }
        cmd.current_dir(worktree_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .env("GH_HOST", github_host)
            // Keep the gru->worker handshake vars out of agy and its tool
            // subprocesses, so a `gru` command the agent runs behaves as a
            // standalone invocation.
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        cmd
    }

    /// Fresh autonomous stream-json command shared by `build_command` and
    /// `build_ci_fix_command`.
    fn fresh_stream_command(
        &self,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.command_is_resume.store(false, Ordering::SeqCst);
        let mut cmd = self.headless_command("stream-json", worktree_path, github_host);
        // `-p`/`--print` takes a value; the `=` form keeps prompts that start
        // with `-` (e.g. YAML frontmatter `---`) from being parsed as flags.
        cmd.arg(format!("--print={prompt}"))
            .stdin(std::process::Stdio::null());
        cmd
    }
}

impl AgentBackend for AntigravityBackend {
    fn name(&self) -> &str {
        "antigravity"
    }

    fn config_key(&self) -> &str {
        "antigravity"
    }

    /// Homebrew's `agy` is a symlink to `.../antigravity`, so `ps` shows the
    /// resolved name; list both so `gru stop`'s process scan matches either.
    fn process_names(&self) -> &[&str] {
        &["antigravity", "agy"]
    }

    fn build_command(
        &self,
        worktree_path: &Path,
        _session_id: &Uuid,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.fresh_stream_command(worktree_path, prompt, github_host)
    }

    fn parse_events(&self, line: &str) -> Vec<AgentEvent> {
        let mut state = self.stream.lock().unwrap();
        parse_agy_event(
            line.trim(),
            &mut state,
            self.command_is_resume.load(Ordering::SeqCst),
        )
    }

    fn build_resume_command(
        &self,
        _worktree_path: &Path,
        _session_id: &Uuid,
        _prompt: &str,
        _github_host: &str,
    ) -> Option<TokioCommand> {
        None
    }

    fn build_interactive_resume_command(
        &self,
        _worktree_path: &Path,
        _session_id: &Uuid,
        _github_host: &str,
    ) -> Option<TokioCommand> {
        None
    }

    fn build_interactive_command(
        &self,
        _cwd: &Path,
        _system_prompt: &str,
        _initial_prompt: Option<&str>,
        _github_host: Option<&str>,
    ) -> Option<TokioCommand> {
        None
    }

    /// `agy -p -` treats `-` as a literal prompt, so the stdin sentinel maps
    /// to `--input-format text` with no `--print`, which reads the prompt
    /// from stdin.
    fn build_oneshot_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.command_is_resume.store(false, Ordering::SeqCst);
        let mut cmd = self.headless_command("text", worktree_path, github_host);
        if prompt_arg == "-" {
            cmd.arg("--input-format")
                .arg("text")
                .stdin(std::process::Stdio::piped());
        } else {
            cmd.arg(format!("--print={prompt_arg}"))
                .stdin(std::process::Stdio::null());
        }
        cmd
    }

    fn build_ci_fix_command(
        &self,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.fresh_stream_command(worktree_path, prompt, github_host)
    }

    fn install_url(&self) -> Option<&'static str> {
        Some("https://antigravity.google/docs/install")
    }

    fn final_usage(&self) -> Option<TokenUsage> {
        let state = self.stream.lock().unwrap();
        state
            .saw_step_usage
            .then(|| state.accumulated_usage.clone())
    }

    fn reset_usage(&self) {
        *self.stream.lock().unwrap() = StreamState::default();
    }
}

// ---------------------------------------------------------------------------
// Event parsing
// ---------------------------------------------------------------------------

/// Parses one line of `agy` NDJSON into normalized events, updating
/// per-stream state. Unknown events, non-JSON, and blank lines yield nothing.
fn parse_agy_event(
    line: &str,
    state: &mut StreamState,
    command_is_resume: bool,
) -> Vec<AgentEvent> {
    if line.is_empty() {
        return Vec::new();
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    match event.get("event").and_then(Value::as_str) {
        Some("init") => parse_init(event.get("init")),
        Some("step_update") => match event.get("step_update") {
            Some(step) if step.is_object() => parse_step_update(step, state),
            _ => Vec::new(),
        },
        Some("result") => match event.get("result") {
            Some(result) if result.is_object() => parse_result(result, state, command_is_resume),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn parse_init(init: Option<&Value>) -> Vec<AgentEvent> {
    let mut events = vec![AgentEvent::Started { usage: None }];
    let model = init
        .and_then(|i| i.get("model"))
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    if let Some(model) = model {
        events.push(AgentEvent::ModelInfo {
            provider: None,
            model: Some(model.to_string()),
        });
    }
    events
}

fn parse_step_update(step: &Value, state: &mut StreamState) -> Vec<AgentEvent> {
    let step_index = step.get("step_index").and_then(Value::as_u64);
    if let (Some(index), false) = (step_index, state.saw_first_step) {
        state.saw_first_step = true;
        state.saw_nonzero_step_index = index > 0;
    }

    let step_type = step.get("step_type").and_then(Value::as_str).unwrap_or("");
    let step_state = step.get("state").and_then(Value::as_str).unwrap_or("");

    match step_type {
        "user_input" | "system_message" | "checkpoint" => {
            fold_step_usage(step, state);
            Vec::new()
        }
        "agent_response" => {
            let text = step
                .get("text_delta")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            match step_state {
                "ACTIVE" => match text {
                    Some(text) => {
                        state.saw_text_delta = true;
                        vec![AgentEvent::TextDelta {
                            text: text.to_string(),
                        }]
                    }
                    None => Vec::new(),
                },
                "DONE" => {
                    fold_step_usage(step, state);
                    let mut events = Vec::with_capacity(2);
                    // DONE's text_delta is the final unstreamed chunk, not a
                    // repeat of the ACTIVE chunks.
                    if let Some(text) = text {
                        state.saw_text_delta = true;
                        events.push(AgentEvent::TextDelta {
                            text: text.to_string(),
                        });
                    }
                    events.push(AgentEvent::MessageComplete {
                        stop_reason: Some("end_turn".to_string()),
                        usage: None,
                    });
                    events
                }
                _ => Vec::new(),
            }
        }
        "tool" => {
            let Some(index) = step_index else {
                // Without a step_index there is no way to pair ToolUse with
                // ToolResult.
                return Vec::new();
            };
            parse_tool_step(step, step_state, index, state)
        }
        _ => Vec::new(),
    }
}

fn parse_tool_step(
    step: &Value,
    step_state: &str,
    index: u64,
    state: &mut StreamState,
) -> Vec<AgentEvent> {
    let tool_info = step.get("tool_info");
    let tool_name = step
        .get("tool_name")
        .and_then(Value::as_str)
        .or_else(|| {
            tool_info
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown");
    let tool_use_id = index.to_string();

    let tool_use = |state: &mut StreamState| -> Option<AgentEvent> {
        if !state.seen_tool_steps.insert(index) {
            return None;
        }
        Some(AgentEvent::ToolUse {
            tool_name: tool_name.to_string(),
            tool_use_id: tool_use_id.clone(),
            input_summary: Some(format_tool_summary(
                tool_name,
                tool_info.and_then(|t| t.get("parameters")),
            )),
        })
    };

    let output = tool_info
        .and_then(|t| t.get("output"))
        .and_then(Value::as_str);
    let error = tool_info
        .and_then(|t| t.get("error"))
        .filter(|e| !e.is_null());
    let error_message = error.and_then(|e| e.get("message").and_then(Value::as_str).or(e.as_str()));

    if step_state == "ACTIVE" {
        return tool_use(state).into_iter().collect();
    }
    if !matches!(step_state, "DONE" | "ERROR") || !state.finished_tool_steps.insert(index) {
        return Vec::new();
    }

    let result = match step_state {
        "DONE" => {
            let content = output.or(error_message).unwrap_or_default().to_string();
            let is_error = error.is_some() || is_nonzero_command_exit(tool_name, &content);
            AgentEvent::ToolResult {
                tool_use_id: tool_use_id.clone(),
                content,
                is_error,
            }
        }
        _ => AgentEvent::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: error_message.or(output).unwrap_or("tool error").to_string(),
            is_error: true,
        },
    };

    // A fast tool can finish without an ACTIVE update ever being emitted;
    // announce it first so the ToolResult has a matching ToolUse.
    let mut events: Vec<AgentEvent> = tool_use(state).into_iter().collect();
    events.push(result);
    events
}

fn parse_result(result: &Value, state: &StreamState, command_is_resume: bool) -> Vec<AgentEvent> {
    let usage = if state.saw_step_usage {
        Some(state.accumulated_usage.clone())
    } else {
        // `result.usage` is cumulative over the whole conversation, so it is
        // only this invocation's usage when the conversation is fresh. On a
        // resumed run with no step usage, report nothing rather than
        // re-counting prior turns.
        let num_turns = result.get("num_turns").and_then(Value::as_u64).unwrap_or(0);
        let fresh = !command_is_resume && !state.saw_nonzero_step_index && num_turns <= 1;
        if fresh {
            result.get("usage").and_then(parse_usage)
        } else {
            None
        }
    };

    let status = result.get("status").and_then(Value::as_str);
    let mut events = Vec::with_capacity(2);
    if status == Some("SUCCESS") {
        let response = result
            .get("response")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty());
        if let (Some(response), false) = (response, state.saw_text_delta) {
            events.push(AgentEvent::TextDelta {
                text: response.to_string(),
            });
        }
    } else {
        let non_empty = |key: &str| {
            result
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let message = non_empty("error")
            .or_else(|| non_empty("finished_reason"))
            .or(status.filter(|s| !s.is_empty()))
            .unwrap_or("agy run failed")
            .to_string();
        events.push(AgentEvent::Error { message });
    }
    events.push(AgentEvent::Finished { usage });
    events
}

/// Converts an `agy` usage object into `TokenUsage`. Returns `None` when the
/// value isn't an object or carries none of the known token fields, so an
/// empty or schema-drifted object can't masquerade as real (zero) usage.
/// `thinking_tokens` is already part of `output_tokens` and is ignored.
fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    let obj = usage.as_object()?;
    let field = |key: &str| obj.get(key).and_then(Value::as_u64);
    if ["input_tokens", "output_tokens", "cache_read_tokens"]
        .iter()
        .all(|k| field(k).is_none())
    {
        return None;
    }
    Some(TokenUsage {
        input_tokens: field("input_tokens").unwrap_or(0),
        output_tokens: field("output_tokens").unwrap_or(0),
        cache_creation_input_tokens: None,
        cache_read_input_tokens: field("cache_read_tokens"),
        cost: None,
    })
}

/// Adds a step's `usage` (if any) to the invocation's running total.
fn fold_step_usage(step: &Value, state: &mut StreamState) {
    let Some(usage) = step.get("usage").and_then(parse_usage) else {
        return;
    };
    state.saw_step_usage = true;
    let total = &mut state.accumulated_usage;
    total.input_tokens += usage.input_tokens;
    total.output_tokens += usage.output_tokens;
    if let Some(cache_read) = usage.cache_read_input_tokens {
        *total.cache_read_input_tokens.get_or_insert(0) += cache_read;
    }
}

/// Whether a `run_command` result reports a non-zero exit code.
///
/// `agy` reports a failed shell command as `state == "DONE"` with no
/// `tool_info.error`; the only signal is a CLI-generated
/// `Command exited with code N.` header line. Only the header — the text
/// before the `Command output:` / `No output from the command.` delimiter,
/// or before the first blank line if neither delimiter is present — is
/// inspected, so command stdout can't spoof (or mask) the exit status.
fn is_nonzero_command_exit(tool_name: &str, content: &str) -> bool {
    if tool_name != "run_command" {
        return false;
    }
    let header_end = ["Command output:", "No output from the command.", "\n\n"]
        .iter()
        .filter_map(|delim| content.find(delim))
        .min()
        .unwrap_or(content.len());
    content[..header_end].lines().any(|line| {
        line.trim()
            .strip_prefix("Command exited with code ")
            .and_then(|rest| rest.strip_suffix('.'))
            .and_then(|code| code.trim().parse::<i64>().ok())
            .is_some_and(|code| code != 0)
    })
}

/// Formats a tool-call summary for display. Covers both the tool names `agy`
/// advertises in `init.tools` (`view_file`, `write_to_file`, ...) and the
/// names models actually emit (`read_file`, `edit_file`, `write_file`, ...).
fn format_tool_summary(tool_name: &str, params: Option<&Value>) -> String {
    let param = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| params.and_then(|p| p.get(*k)).and_then(Value::as_str))
    };
    match tool_name {
        "run_command" => match param(&["CommandLine"]) {
            Some(cmd) => format!("Run: {}", truncate_string(cmd, 60)),
            None => "Run: command".to_string(),
        },
        "read_file" | "view_file" => match param(&["Path", "AbsolutePath"]) {
            Some(path) => format!("Read: {}", shorten_path(path)),
            None => "Read: file".to_string(),
        },
        "edit_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "notebook_edit"
        | "sed_file" => match param(&["Path", "TargetFile"]) {
            Some(path) => format!("Edit: {}", shorten_path(path)),
            None => "Edit: file".to_string(),
        },
        "write_file" | "write_to_file" => match param(&["Path", "TargetFile"]) {
            Some(path) => format!("Write: {}", shorten_path(path)),
            None => "Write: file".to_string(),
        },
        _ => format!("Tool: {}", tool_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runner::accumulate_token_usage;
    use std::ffi::OsStr;

    // Verified `agy` v1.5.18 NDJSON shapes (PR 0 probes).
    const INIT: &str = r#"{"event":"init","conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","init":{"model":"gemini-3.8-flash-medium","cwd":"/tmp/probe","tools":["run_command","view_file","write_to_file","replace_file_content"],"permission_mode":"always-proceed"}}"#;
    const INIT_NO_MODEL: &str = r#"{"event":"init","conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","init":{"cwd":"/tmp/probe","tools":["run_command"],"permission_mode":"always-proceed"}}"#;
    const USER_INPUT: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":0,"state":"DONE","step_type":"user_input"}}"#;
    const TOOL_READ_ACTIVE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/sample.txt"}}}}"#;
    const TOOL_EDIT_DONE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":4,"state":"DONE","step_type":"tool","tool_name":"edit_file","duration_seconds":0.71,"tool_info":{"name":"edit_file","parameters":{"Path":"/tmp/sample.txt"}}}}"#;
    const TOOL_RUN_OK: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":8,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.05,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo ok"},"output":"Created At: 2026-11-29T22:42:15-05:00\nCompleted At: 2026-11-29T22:42:15-05:00\nCommand exited with code 0.\n\nCommand output:\nok\r\n"}}}"#;
    const TOOL_RUN_EXIT_1: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":10,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.05,"tool_info":{"name":"run_command","parameters":{"CommandLine":"false"},"output":"Created At: 2026-11-29T22:42:15-05:00\nCompleted At: 2026-11-29T22:42:15-05:00\nCommand exited with code 1.\n\nNo output from the command."}}}"#;
    const TOOL_RUN_SPOOF: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":12,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo 'Command exited with code 1.'"},"output":"Created At: 2026-11-29T22:42:15-05:00\nCompleted At: 2026-11-29T22:42:15-05:00\nCommand exited with code 0.\n\nCommand output:\nCommand exited with code 1.\r\n"}}}"#;
    const TOOL_READ_ERROR: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":15,"state":"ERROR","step_type":"tool","tool_name":"read_file","duration_seconds":0.02,"tool_info":{"name":"read_file","parameters":{"Path":"/tmp/missing.txt"},"error":{"type":"TOOL_ERROR","message":"file does not exist"}}}}"#;
    const RESPONSE_DONE: &str = r#"{"event":"step_update","step_update":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","step_index":11,"state":"DONE","step_type":"agent_response","text_delta":"it 1).\n","duration_seconds":3.0,"usage":{"input_tokens":2197,"output_tokens":138,"thinking_tokens":62,"cache_read_tokens":12613,"total_tokens":2335}}}"#;
    const RESULT_SUCCESS: &str = r#"{"event":"result","result":{"conversation_id":"84e0fbf5-2c71-48c8-89ba-36fe1611968c","status":"SUCCESS","response":"Done.\n","duration_seconds":20.0,"num_turns":1,"usage":{"input_tokens":25063,"output_tokens":890,"thinking_tokens":630,"cache_read_tokens":60878,"total_tokens":25953}}}"#;

    fn backend() -> AntigravityBackend {
        AntigravityBackend::new(None, None, None)
    }

    fn worktree() -> std::path::PathBuf {
        std::path::PathBuf::from("/tmp/worktree")
    }

    fn args(cmd: &TokioCommand) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn step(json: &str) -> String {
        format!(r#"{{"event":"step_update","step_update":{json}}}"#)
    }

    fn single(events: Vec<AgentEvent>) -> AgentEvent {
        assert_eq!(events.len(), 1, "expected one event, got {events:?}");
        events.into_iter().next().unwrap()
    }

    fn usage(input: u64, output: u64, cache_read: Option<u64>) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: cache_read,
            ..TokenUsage::default()
        }
    }

    /// Feeds lines through parse_events -> accumulate_token_usage, the same
    /// path `run_agent_with_stream_monitoring` takes, including the
    /// `final_usage()` EOF fallback.
    fn run_pipeline(b: &AntigravityBackend, lines: &[&str]) -> (Vec<AgentEvent>, TokenUsage) {
        b.reset_usage();
        let mut total = TokenUsage::default();
        let mut all = Vec::new();
        let mut got_finished_usage = false;
        for line in lines {
            for event in b.parse_events(line) {
                if matches!(event, AgentEvent::Finished { usage: Some(_) }) {
                    got_finished_usage = true;
                }
                accumulate_token_usage(&mut total, &event);
                all.push(event);
            }
        }
        if !got_finished_usage {
            if let Some(u) = b.final_usage() {
                accumulate_token_usage(&mut total, &AgentEvent::Finished { usage: Some(u) });
            }
        }
        (all, total)
    }

    // ---- metadata ----

    #[test]
    fn test_metadata() {
        let b = backend();
        assert_eq!(b.name(), "antigravity");
        assert_eq!(b.config_key(), "antigravity");
        assert_eq!(b.process_names(), &["antigravity", "agy"]);
        assert_eq!(
            b.install_url(),
            Some("https://antigravity.google/docs/install")
        );
    }

    // ---- command builders ----

    const BASE_STREAM_ARGS: &[&str] = &[
        "--output-format",
        "stream-json",
        "--dangerously-skip-permissions",
        "--disable-slash-commands",
        "--settings",
        r#"{"enableTerminalSandbox":false}"#,
    ];

    #[test]
    fn test_build_command_shape() {
        let b = backend();
        let cmd = b.build_command(&worktree(), &Uuid::nil(), "fix the bug", "ghe.example.com");
        assert_eq!(cmd.as_std().get_program(), "agy");
        let mut expected: Vec<String> = BASE_STREAM_ARGS.iter().map(|s| s.to_string()).collect();
        expected.push("--print=fix the bug".to_string());
        assert_eq!(args(&cmd), expected);
        assert_eq!(cmd.as_std().get_current_dir(), Some(worktree().as_path()));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GH_HOST"), Some(OsStr::new("ghe.example.com")))));
    }

    #[test]
    fn test_configured_binary_is_used() {
        let b = AntigravityBackend::new(Some("/opt/tools/agy".to_string()), None, None);
        let cmd = b.build_command(&worktree(), &Uuid::nil(), "x", "github.com");
        assert_eq!(cmd.as_std().get_program(), "/opt/tools/agy");
    }

    #[test]
    fn test_model_and_effort_precede_prompt() {
        let b = AntigravityBackend::new(
            None,
            Some("gemini-4-neon-high".to_string()),
            Some("xhigh".to_string()),
        );
        for cmd in [
            b.build_command(&worktree(), &Uuid::nil(), "p", "github.com"),
            b.build_ci_fix_command(&worktree(), "p", "github.com"),
        ] {
            let a = args(&cmd);
            assert_eq!(
                &a[BASE_STREAM_ARGS.len()..],
                &[
                    "--model",
                    "gemini-4-neon-high",
                    "--effort",
                    "xhigh",
                    "--print=p"
                ]
            );
        }
        let a = args(&b.build_oneshot_command(&worktree(), "-", "github.com"));
        assert_eq!(
            &a[a.len() - 6..],
            &[
                "--model",
                "gemini-4-neon-high",
                "--effort",
                "xhigh",
                "--input-format",
                "text"
            ]
        );
    }

    #[test]
    fn test_build_command_flag_like_prompts_stay_in_print_value() {
        let b = backend();
        for prompt in ["-h", "---\ntitle: x\n---\nbody", "/help"] {
            let cmd = b.build_command(&worktree(), &Uuid::nil(), prompt, "github.com");
            let a = args(&cmd);
            assert_eq!(a.last().unwrap(), &format!("--print={prompt}"));
            assert_eq!(a.len(), BASE_STREAM_ARGS.len() + 1);
        }
    }

    #[test]
    fn test_build_ci_fix_command_shape() {
        let b = backend();
        let cmd = b.build_ci_fix_command(&worktree(), "fix CI", "github.com");
        let mut expected: Vec<String> = BASE_STREAM_ARGS.iter().map(|s| s.to_string()).collect();
        expected.push("--print=fix CI".to_string());
        assert_eq!(args(&cmd), expected);
        assert_eq!(cmd.as_std().get_current_dir(), Some(worktree().as_path()));
    }

    #[test]
    fn test_build_oneshot_command_stdin_sentinel() {
        let b = backend();
        let cmd = b.build_oneshot_command(&worktree(), "-", "github.com");
        assert_eq!(
            args(&cmd),
            &[
                "--output-format",
                "text",
                "--dangerously-skip-permissions",
                "--disable-slash-commands",
                "--settings",
                r#"{"enableTerminalSandbox":false}"#,
                "--input-format",
                "text",
            ]
        );
        assert!(!args(&cmd).iter().any(|a| a.starts_with("--print")));
    }

    #[test]
    fn test_build_oneshot_command_literal_prompt() {
        let b = backend();
        let cmd = b.build_oneshot_command(&worktree(), "is this ready?", "github.com");
        let a = args(&cmd);
        assert_eq!(&a[..2], &["--output-format", "text"]);
        assert_eq!(a.last().unwrap(), "--print=is this ready?");
        assert!(!a.contains(&"--input-format".to_string()));
    }

    #[test]
    fn test_resume_and_interactive_unsupported() {
        let b = backend();
        assert!(b
            .build_resume_command(&worktree(), &Uuid::nil(), "p", "github.com")
            .is_none());
        assert!(b
            .build_interactive_resume_command(&worktree(), &Uuid::nil(), "github.com")
            .is_none());
        assert!(b
            .build_interactive_command(&worktree(), "sys", None, None)
            .is_none());
    }

    #[test]
    fn test_all_command_builders_set_host_and_remove_gru_env_vars() {
        let b = backend();
        for cmd in [
            b.build_command(&worktree(), &Uuid::nil(), "p", "ghe.example.com"),
            b.build_ci_fix_command(&worktree(), "p", "ghe.example.com"),
            b.build_oneshot_command(&worktree(), "p", "ghe.example.com"),
            b.build_oneshot_command(&worktree(), "-", "ghe.example.com"),
        ] {
            let envs: Vec<_> = cmd.as_std().get_envs().collect();
            assert!(envs.contains(&(OsStr::new("GH_HOST"), Some(OsStr::new("ghe.example.com")))));
            assert!(envs.contains(&(OsStr::new(crate::labels::GRU_RETRY_PARENT_ENV), None)));
            assert!(envs.contains(&(OsStr::new(crate::labels::GRU_CONFIG_PATH_ENV), None)));
            assert_eq!(cmd.as_std().get_current_dir(), Some(worktree().as_path()));
        }
    }

    #[test]
    fn test_fresh_builders_clear_command_is_resume() {
        let b = backend();
        b.command_is_resume.store(true, Ordering::SeqCst);
        b.build_command(&worktree(), &Uuid::nil(), "p", "github.com");
        assert!(!b.command_is_resume.load(Ordering::SeqCst));

        b.command_is_resume.store(true, Ordering::SeqCst);
        b.build_ci_fix_command(&worktree(), "p", "github.com");
        assert!(!b.command_is_resume.load(Ordering::SeqCst));

        b.command_is_resume.store(true, Ordering::SeqCst);
        b.build_oneshot_command(&worktree(), "p", "github.com");
        assert!(!b.command_is_resume.load(Ordering::SeqCst));
    }

    // ---- init ----

    #[test]
    fn test_parse_init_with_model() {
        let events = backend().parse_events(INIT);
        assert_eq!(
            events,
            vec![
                AgentEvent::Started { usage: None },
                AgentEvent::ModelInfo {
                    provider: None,
                    model: Some("gemini-3.8-flash-medium".to_string()),
                },
            ]
        );
    }

    #[test]
    fn test_parse_init_without_model() {
        assert_eq!(
            single(backend().parse_events(INIT_NO_MODEL)),
            AgentEvent::Started { usage: None }
        );
    }

    // ---- non-display steps ----

    #[test]
    fn test_non_display_steps_emit_nothing_but_fold_usage() {
        let b = backend();
        assert!(b.parse_events(USER_INPUT).is_empty());
        assert!(b
            .parse_events(&step(
                r#"{"step_index":1,"state":"DONE","step_type":"system_message","text_delta":"internal"}"#
            ))
            .is_empty());
        assert_eq!(b.final_usage(), None);
        assert!(b
            .parse_events(&step(
                r#"{"step_index":2,"state":"DONE","step_type":"checkpoint","usage":{"input_tokens":100,"output_tokens":20,"cache_read_tokens":5}}"#
            ))
            .is_empty());
        assert_eq!(b.final_usage(), Some(usage(100, 20, Some(5))));
    }

    // ---- agent_response ----

    #[test]
    fn test_agent_response_active_and_done() {
        let b = backend();
        assert_eq!(
            single(b.parse_events(&step(
                r#"{"step_index":11,"state":"ACTIVE","step_type":"agent_response","text_delta":"Fixed (ex"}"#
            ))),
            AgentEvent::TextDelta {
                text: "Fixed (ex".to_string()
            }
        );
        // Empty ACTIVE delta is ignored.
        assert!(b
            .parse_events(&step(
                r#"{"step_index":11,"state":"ACTIVE","step_type":"agent_response","text_delta":""}"#
            ))
            .is_empty());
        assert_eq!(
            b.parse_events(RESPONSE_DONE),
            vec![
                AgentEvent::TextDelta {
                    text: "it 1).\n".to_string()
                },
                AgentEvent::MessageComplete {
                    stop_reason: Some("end_turn".to_string()),
                    usage: None,
                },
            ]
        );
        assert_eq!(b.final_usage(), Some(usage(2197, 138, Some(12613))));
    }

    #[test]
    fn test_agent_response_done_without_text() {
        let b = backend();
        let events = b.parse_events(&step(
            r#"{"step_index":3,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":5}}"#,
        ));
        assert_eq!(
            single(events),
            AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: None,
            }
        );
        assert_eq!(b.final_usage(), Some(usage(10, 5, None)));
    }

    // ---- tools ----

    #[test]
    fn test_tool_active_emits_tool_use_once() {
        let b = backend();
        let expected = AgentEvent::ToolUse {
            tool_name: "read_file".to_string(),
            tool_use_id: "2".to_string(),
            input_summary: Some(format!("Read: {}", shorten_path("/tmp/sample.txt"))),
        };
        assert_eq!(single(b.parse_events(TOOL_READ_ACTIVE)), expected);
        assert!(b.parse_events(TOOL_READ_ACTIVE).is_empty());
    }

    #[test]
    fn test_tool_done_without_output() {
        let b = backend();
        b.parse_events(&step(
            r#"{"step_index":4,"state":"ACTIVE","step_type":"tool","tool_name":"edit_file","tool_info":{"name":"edit_file","parameters":{"Path":"/tmp/sample.txt"}}}"#,
        ));
        assert_eq!(
            single(b.parse_events(TOOL_EDIT_DONE)),
            AgentEvent::ToolResult {
                tool_use_id: "4".to_string(),
                content: String::new(),
                is_error: false,
            }
        );
    }

    #[test]
    fn test_tool_done_without_active_announces_tool_use_first() {
        let events = backend().parse_events(TOOL_EDIT_DONE);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            AgentEvent::ToolUse { tool_name, tool_use_id, .. }
                if tool_name == "edit_file" && tool_use_id == "4"
        ));
        assert!(
            matches!(&events[1], AgentEvent::ToolResult { tool_use_id, .. } if tool_use_id == "4")
        );
    }

    fn tool_result(events: Vec<AgentEvent>) -> (String, bool) {
        match events.into_iter().last().unwrap() {
            AgentEvent::ToolResult {
                content, is_error, ..
            } => (content, is_error),
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn test_run_command_exit_codes() {
        let (content, is_error) = tool_result(backend().parse_events(TOOL_RUN_OK));
        assert!(!is_error);
        assert!(content.contains("Command output:\nok"));

        let (_, is_error) = tool_result(backend().parse_events(TOOL_RUN_EXIT_1));
        assert!(is_error, "exit code 1 must be reported as an error");

        let (_, is_error) = tool_result(backend().parse_events(TOOL_RUN_SPOOF));
        assert!(
            !is_error,
            "stdout after the delimiter must not spoof the exit code"
        );
    }

    #[test]
    fn test_is_nonzero_command_exit() {
        assert!(is_nonzero_command_exit(
            "run_command",
            "Command exited with code 127.\n\nCommand output:\nnot found"
        ));
        assert!(!is_nonzero_command_exit(
            "run_command",
            "Command exited with code 0.\n\nCommand output:\nCommand exited with code 2."
        ));
        // Other tools are never classified by output text.
        assert!(!is_nonzero_command_exit(
            "read_file",
            "Command exited with code 1.\n"
        ));
        assert!(!is_nonzero_command_exit("run_command", ""));
        // Without the usual delimiters, only the text before the first blank
        // line counts as header.
        assert!(!is_nonzero_command_exit(
            "run_command",
            "Command exited with code 0.\n\nCommand exited with code 1."
        ));
        assert!(is_nonzero_command_exit(
            "run_command",
            "Created At: x\nCommand exited with code 3."
        ));
    }

    #[test]
    fn test_tool_error_state() {
        let b = backend();
        b.parse_events(&step(
            r#"{"step_index":15,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/missing.txt"}}}"#,
        ));
        assert_eq!(
            single(b.parse_events(TOOL_READ_ERROR)),
            AgentEvent::ToolResult {
                tool_use_id: "15".to_string(),
                content: "file does not exist".to_string(),
                is_error: true,
            }
        );

        // Missing error.message falls back to output, then "tool error".
        let (content, is_error) = tool_result(backend().parse_events(&step(
            r#"{"step_index":1,"state":"ERROR","step_type":"tool","tool_name":"x","tool_info":{"output":"boom"}}"#,
        )));
        assert_eq!((content.as_str(), is_error), ("boom", true));
        let (content, _) = tool_result(backend().parse_events(&step(
            r#"{"step_index":1,"state":"ERROR","step_type":"tool","tool_name":"x"}"#,
        )));
        assert_eq!(content, "tool error");
    }

    #[test]
    fn test_tool_done_with_error_and_no_output_uses_error_message() {
        let (content, is_error) = tool_result(backend().parse_events(&step(
            r#"{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"error":{"message":"denied"}}}"#,
        )));
        assert_eq!((content.as_str(), is_error), ("denied", true));
    }

    #[test]
    fn test_repeated_tool_done_emits_one_result() {
        let b = backend();
        assert_eq!(b.parse_events(TOOL_EDIT_DONE).len(), 2);
        assert!(b.parse_events(TOOL_EDIT_DONE).is_empty());
        assert_eq!(b.parse_events(TOOL_READ_ERROR).len(), 2);
        assert!(b.parse_events(TOOL_READ_ERROR).is_empty());
    }

    #[test]
    fn test_first_step_without_index_does_not_mask_resume_detection() {
        let b = backend();
        b.parse_events(&step(r#"{"state":"DONE","step_type":"user_input"}"#));
        b.parse_events(&step(
            r#"{"step_index":12,"state":"DONE","step_type":"user_input"}"#,
        ));
        let multi = r#"{"event":"result","result":{"status":"SUCCESS","num_turns":1,"usage":{"input_tokens":41918,"output_tokens":1131}}}"#;
        assert_eq!(
            b.parse_events(multi).last(),
            Some(&AgentEvent::Finished { usage: None })
        );
    }

    #[test]
    fn test_empty_step_usage_does_not_suppress_fresh_fallback() {
        let empty =
            step(r#"{"step_index":3,"state":"DONE","step_type":"agent_response","usage":{}}"#);
        let (_, total) = run_pipeline(&backend(), &[USER_INPUT, &empty, RESULT_SUCCESS]);
        assert_eq!(total, usage(25063, 890, Some(60878)));
    }

    #[test]
    fn test_agent_response_active_usage_is_ignored() {
        let b = backend();
        b.parse_events(&step(
            r#"{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"x","usage":{"input_tokens":9}}"#,
        ));
        assert_eq!(b.final_usage(), None);
    }

    #[test]
    fn test_tool_name_falls_back_to_tool_info_name() {
        let event = single(backend().parse_events(&step(
            r#"{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls"}}}"#,
        )));
        assert_eq!(
            event,
            AgentEvent::ToolUse {
                tool_name: "run_command".to_string(),
                tool_use_id: "1".to_string(),
                input_summary: Some("Run: ls".to_string()),
            }
        );
    }

    #[test]
    fn test_format_tool_summary() {
        let p = |json: &str| serde_json::from_str::<Value>(json).unwrap();
        assert_eq!(
            format_tool_summary("run_command", Some(&p(r#"{"CommandLine":"cargo test"}"#))),
            "Run: cargo test"
        );
        for name in ["read_file", "view_file"] {
            assert_eq!(
                format_tool_summary(name, Some(&p(r#"{"AbsolutePath":"/a/b.rs"}"#))),
                format!("Read: {}", shorten_path("/a/b.rs"))
            );
        }
        for name in [
            "edit_file",
            "replace_file_content",
            "multi_replace_file_content",
            "notebook_edit",
            "sed_file",
        ] {
            assert_eq!(
                format_tool_summary(name, Some(&p(r#"{"TargetFile":"/a/b.rs"}"#))),
                format!("Edit: {}", shorten_path("/a/b.rs"))
            );
        }
        for name in ["write_file", "write_to_file"] {
            assert_eq!(
                format_tool_summary(name, Some(&p(r#"{"Path":"/a/b.rs"}"#))),
                format!("Write: {}", shorten_path("/a/b.rs"))
            );
        }
        assert_eq!(format_tool_summary("run_command", None), "Run: command");
        assert_eq!(
            format_tool_summary("update_steps", None),
            "Tool: update_steps"
        );
    }

    // ---- result ----

    #[test]
    fn test_result_success_emits_response_when_not_streamed() {
        let events = backend().parse_events(RESULT_SUCCESS);
        assert_eq!(
            events,
            vec![
                AgentEvent::TextDelta {
                    text: "Done.\n".to_string()
                },
                AgentEvent::Finished {
                    usage: Some(usage(25063, 890, Some(60878))),
                },
            ]
        );
    }

    #[test]
    fn test_result_success_skips_response_after_streamed_text() {
        let b = backend();
        b.parse_events(RESPONSE_DONE);
        assert_eq!(
            single(b.parse_events(RESULT_SUCCESS)),
            AgentEvent::Finished {
                usage: Some(usage(2197, 138, Some(12613))),
            }
        );
    }

    #[test]
    fn test_result_error_variants() {
        let cases = [
            (
                r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","finished_reason":"error","error":"invalid model selection"}}"#,
                "invalid model selection",
            ),
            (
                r#"{"event":"result","result":{"status":"ERROR","finished_reason":"print_timeout","num_turns":1}}"#,
                "print_timeout",
            ),
            (
                r#"{"event":"result","result":{"status":"ERROR","error":"interrupted","finished_reason":"interrupted","num_turns":1,"usage":{"input_tokens":50,"output_tokens":7}}}"#,
                "interrupted",
            ),
            (
                r#"{"event":"result","result":{"status":"CANCELED"}}"#,
                "CANCELED",
            ),
        ];
        for (line, expected) in cases {
            let events = backend().parse_events(line);
            assert_eq!(events.len(), 2, "{line}");
            assert_eq!(
                events[0],
                AgentEvent::Error {
                    message: expected.to_string()
                }
            );
            assert!(matches!(events[1], AgentEvent::Finished { .. }));
        }
    }

    #[test]
    fn test_result_interrupted_keeps_partial_fresh_usage() {
        let events = backend().parse_events(
            r#"{"event":"result","result":{"status":"ERROR","error":"interrupted","num_turns":1,"usage":{"input_tokens":50,"output_tokens":7}}}"#,
        );
        assert_eq!(
            events[1],
            AgentEvent::Finished {
                usage: Some(usage(50, 7, None))
            }
        );
    }

    // ---- defensive parsing ----

    #[test]
    fn test_defensive_parsing() {
        let b = backend();
        for line in [
            "",
            "   ",
            "not json",
            "[1,2,3]",
            r#"{"event":"command_result","command_result":{"output":"help"}}"#,
            r#"{"event":"step_update"}"#,
            r#"{"event":"step_update","step_update":"oops"}"#,
            r#"{"event":"result","result":null}"#,
            r#"{"no_event":true}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"mystery"}}"#,
            r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_name":"x"}}"#,
        ] {
            assert!(b.parse_events(line).is_empty(), "{line:?}");
        }
        // A malformed usage object doesn't drop the MessageComplete signal.
        let events = b.parse_events(&step(
            r#"{"step_index":3,"state":"DONE","step_type":"agent_response","usage":"bad"}"#,
        ));
        assert!(matches!(single(events), AgentEvent::MessageComplete { .. }));
        assert_eq!(b.final_usage(), None);
    }

    // ---- usage accounting ----

    #[test]
    fn test_full_pipeline_no_double_counting() {
        let b = backend();
        let step_usage_a = step(
            r#"{"step_index":3,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":1000,"output_tokens":100,"thinking_tokens":40,"cache_read_tokens":500}}"#,
        );
        let (events, total) = run_pipeline(
            &b,
            &[
                INIT,
                USER_INPUT,
                TOOL_READ_ACTIVE,
                &step_usage_a,
                RESPONSE_DONE,
                RESULT_SUCCESS,
            ],
        );
        // Step sum, not the cumulative result.usage, and thinking_tokens is
        // not added on top of output_tokens.
        assert_eq!(total, usage(1000 + 2197, 100 + 138, Some(500 + 12613)));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Finished { usage: Some(_) })
        ));
    }

    #[test]
    fn test_fresh_run_without_step_usage_falls_back_to_result_usage() {
        let (_, total) = run_pipeline(&backend(), &[INIT, USER_INPUT, RESULT_SUCCESS]);
        assert_eq!(total, usage(25063, 890, Some(60878)));
    }

    #[test]
    fn test_resumed_turn_reports_delta_not_cumulative() {
        // Turn 2 of a resumed conversation: step_index continues from turn 1
        // and result.usage includes turn 1's tokens.
        let b = backend();
        b.command_is_resume.store(true, Ordering::SeqCst);
        let steps = [
            step(r#"{"step_index":12,"state":"DONE","step_type":"user_input"}"#),
            step(
                r#"{"step_index":13,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":8000,"output_tokens":100,"cache_read_tokens":6000}}"#,
            ),
            step(
                r#"{"step_index":15,"state":"DONE","step_type":"agent_response","text_delta":"ok","usage":{"input_tokens":8855,"output_tokens":141,"cache_read_tokens":6655}}"#,
            ),
        ];
        let result = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","num_turns":2,"usage":{"input_tokens":41918,"output_tokens":1131,"cache_read_tokens":73533}}}"#;
        let mut lines: Vec<&str> = steps.iter().map(String::as_str).collect();
        lines.push(result);
        let (_, total) = run_pipeline(&b, &lines);
        assert_eq!(total, usage(16855, 241, Some(12655)));
    }

    #[test]
    fn test_resumed_run_with_zero_step_usage_emits_no_usage() {
        let result = r#"{"event":"result","result":{"status":"ERROR","error":"interrupted","num_turns":1,"usage":{"input_tokens":41918,"output_tokens":1131}}}"#;

        // Builder-flagged resume (command_is_resume survives reset_usage).
        let b = backend();
        b.command_is_resume.store(true, Ordering::SeqCst);
        let (events, total) = run_pipeline(&b, &[result]);
        assert_eq!(events.last(), Some(&AgentEvent::Finished { usage: None }));
        assert_eq!(total, TokenUsage::default());

        // Stream-detected resume: first step_index > 0.
        let user_input = step(r#"{"step_index":12,"state":"DONE","step_type":"user_input"}"#);
        let (events, _) = run_pipeline(&backend(), &[&user_input, result]);
        assert_eq!(events.last(), Some(&AgentEvent::Finished { usage: None }));

        // More than one turn in the conversation.
        let multi_turn = r#"{"event":"result","result":{"status":"SUCCESS","num_turns":2,"usage":{"input_tokens":41918,"output_tokens":1131}}}"#;
        let (events, _) = run_pipeline(&backend(), &[USER_INPUT, multi_turn]);
        assert_eq!(events.last(), Some(&AgentEvent::Finished { usage: None }));
    }

    #[test]
    fn test_final_usage_eof_fallback() {
        let b = backend();
        assert_eq!(b.final_usage(), None);
        // Stream ends (e.g. killed) before any `result` event.
        let (_, total) = run_pipeline(&b, &[INIT, USER_INPUT, RESPONSE_DONE]);
        assert_eq!(total, usage(2197, 138, Some(12613)));
    }

    #[test]
    fn test_reset_usage_clears_stream_state_across_invocations() {
        let b = backend();
        b.command_is_resume.store(true, Ordering::SeqCst);
        let resumed_step = step(r#"{"step_index":7,"state":"DONE","step_type":"user_input"}"#);
        let tool_active = step(
            r#"{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"ls"}}}"#,
        );
        run_pipeline(&b, &[&resumed_step, &tool_active, RESPONSE_DONE]);
        assert!(b.final_usage().is_some());

        b.reset_usage();
        assert_eq!(b.final_usage(), None);
        // Builder-owned flag survives reset_usage().
        assert!(b.command_is_resume.load(Ordering::SeqCst));

        // Second, fresh invocation on the same instance reuses step_index 2.
        b.build_ci_fix_command(&worktree(), "p", "github.com");
        let (events, total) = run_pipeline(&b, &[USER_INPUT, &tool_active, RESULT_SUCCESS]);
        assert!(
            events.iter().any(
                |e| matches!(e, AgentEvent::ToolUse { tool_use_id, .. } if tool_use_id == "2")
            ),
            "repeated step_index must produce a fresh ToolUse: {events:?}"
        );
        // saw_text_delta was cleared, so the response fallback fires again.
        assert!(events.contains(&AgentEvent::TextDelta {
            text: "Done.\n".to_string()
        }));
        // Neither prior usage nor the prior resume detection leaks in.
        assert_eq!(total, usage(25063, 890, Some(60878)));
    }
}
