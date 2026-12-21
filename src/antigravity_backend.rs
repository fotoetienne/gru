//! Google Antigravity CLI (`agy`) backend implementation for the `AgentBackend` trait.
//!
//! Spawns `agy --output-format stream-json ... --print=<prompt>` and maps its
//! NDJSON event stream to normalized `AgentEvent`s. Event shapes were verified
//! against `agy` v1.5.18 (see `plans/ANTIGRAVITY_BACKEND_PLAN.md`, Sections 2–3):
//!
//! - `init` → `AgentEvent::Started` (+ `AgentEvent::ModelInfo` when `init.model` is set)
//! - `step_update` (`agent_response`, `ACTIVE`) → `AgentEvent::TextDelta`
//! - `step_update` (`agent_response`, first `ACTIVE` without text) → `AgentEvent::Thinking`
//! - `step_update` (`agent_response`, `DONE`) → final `TextDelta` + `AgentEvent::MessageComplete`
//! - `step_update` (`tool`, `ACTIVE`) → `AgentEvent::ToolUse` (deduplicated per `step_index`)
//! - `step_update` (`tool`, `DONE` / `ERROR`) → `AgentEvent::ToolResult`
//! - `step_update` (`user_input` / `system_message` / `checkpoint`) → no display events
//! - `result` → `AgentEvent::Finished` (preceded by `AgentEvent::Error` on non-success)
//!
//! ## Token usage
//!
//! `step_update.usage` is per-step, while `result.usage` is cumulative across
//! the *whole conversation* — on `--conversation` resume it includes every
//! prior turn. The backend therefore sums step usage for the current
//! invocation and reports that sum once on `Finished` (`MessageComplete`
//! carries `usage: None`), falling back to `result.usage` only when the run is
//! provably a fresh conversation. `thinking_tokens` is a subset of
//! `output_tokens` and is not added on top; `cache_read_tokens` is excluded
//! from `input_tokens` and maps to `cache_read_input_tokens`.
//!
//! ## Sessions
//!
//! `agy` ignores Gru's pre-generated session ID and assigns its own
//! `conversation_id`, reported in the `init` event. The backend records it
//! (see `captured_session_id`) so the runner can persist it; resume and
//! `gru attach` then continue that conversation via `--conversation <uuid>`.
//! `gru chat` stays unsupported: `agy` has no system-prompt flag.

use crate::agent::{AgentBackend, AgentEvent, TokenUsage};
use crate::display_utils::{shorten_path, truncate_string};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::process::Command as TokioCommand;
use uuid::Uuid;

/// Per-invocation session settings override passed on every headless run.
///
/// Disables `agy`'s terminal sandbox for the session only (never persisted),
/// overriding a user-global `enableTerminalSandbox: true`. The sandbox blocks
/// reads of `~/.config/gh/config.yml` and writes to external bare-repo gitdirs
/// under `~/.gru/repos/`, both of which Minions need.
const SANDBOX_OVERRIDE_SETTINGS: &str = r#"{"enableTerminalSandbox":false}"#;

/// Step types that carry no user-visible output (prompt echo, internal
/// bookkeeping). Their `usage`, if any, is still accounted.
const SILENT_STEP_TYPES: &[&str] = &["user_input", "system_message", "checkpoint"];

/// Per-stream parser state, cleared by `reset_usage()` before every spawn.
#[derive(Debug, Default)]
struct StreamState {
    /// Sum of every `step_update.usage` seen in this invocation.
    accumulated_usage: TokenUsage,
    /// Whether any `step_update.usage` was folded into `accumulated_usage`.
    saw_step_usage: bool,
    /// Whether any `step_update` with a `step_index` has been seen yet.
    saw_first_step: bool,
    /// Set if the first observed `step_update` had `step_index > 0` — a
    /// stream-derived signal that this is a resumed conversation.
    saw_nonzero_step_index: bool,
    /// `step_index` values already announced via `ToolUse`.
    seen_tool_steps: HashSet<u64>,
    /// `step_index` values whose `ToolResult` has already been emitted.
    finished_tool_steps: HashSet<u64>,
    /// `step_index` values whose usage has already been folded in.
    usage_steps: HashSet<u64>,
    /// `agent_response` steps whose start has been reported.
    started_response_steps: HashSet<u64>,
    /// `agent_response` `step_index` values that already reached `DONE`.
    finished_response_steps: HashSet<u64>,
    /// Whether any non-empty `TextDelta` has been emitted (gates the
    /// `result.response` fallback).
    saw_text_delta: bool,
}

/// Antigravity CLI backend.
pub(crate) struct AntigravityBackend {
    /// Path or name of the `agy` binary (`agent.antigravity.binary` in config).
    binary: String,
    /// Model slug passed via `--model` (e.g. `gemini-4-neon-high`). `None`
    /// lets `agy` use its own default.
    model: Option<String>,
    /// Reasoning effort passed via `--effort` (`low|medium|high|xhigh|max`).
    effort: Option<String>,
    /// Whether the most recently built command resumes an existing
    /// conversation. Owned by the command builders and deliberately *not*
    /// cleared by `reset_usage()`: callers build the command before the
    /// runner calls `reset_usage()`, so clearing it there would lose the
    /// signal that suppresses the cumulative `result.usage` fallback.
    command_is_resume: AtomicBool,
    /// `conversation_id` reported by the current invocation's `init` event.
    /// Cleared by `reset_session()`, not `reset_usage()`.
    captured_session_id: Mutex<Option<String>>,
    state: Mutex<StreamState>,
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
            captured_session_id: Mutex::new(None),
            state: Mutex::new(StreamState::default()),
        }
    }

    /// Starts a headless command with the flags shared by every invocation.
    ///
    /// `conversation`, when set, continues that conversation via
    /// `--conversation <uuid>`. `--model`/`--effort` are appended here so they
    /// always precede the prompt (`--print=<prompt>`), which callers add last.
    fn base_command(&self, conversation: Option<&Uuid>, output_format: &str) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.binary);
        if let Some(id) = conversation {
            cmd.arg("--conversation").arg(id.to_string());
        }
        cmd.arg("--output-format")
            .arg(output_format)
            .arg("--dangerously-skip-permissions")
            // Without this, prompts starting with `/` are intercepted as CLI
            // slash commands and never reach the model.
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(SANDBOX_OVERRIDE_SETTINGS);
        self.add_model_args(&mut cmd);
        cmd
    }

    fn finish_oneshot(
        mut cmd: TokioCommand,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        if prompt_arg == "-" {
            cmd.arg("--input-format").arg("text");
            cmd.stdin(std::process::Stdio::piped());
        } else {
            cmd.arg(format!("--print={prompt_arg}"));
            cmd.stdin(std::process::Stdio::null());
        }
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        apply_common_env(&mut cmd, worktree_path, github_host);
        cmd
    }

    fn add_model_args(&self, cmd: &mut TokioCommand) {
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        if let Some(effort) = &self.effort {
            cmd.arg("--effort").arg(effort);
        }
    }

    /// Builds a stream-json command: a fresh run when `conversation` is
    /// `None`, otherwise a resume of that conversation.
    fn build_stream_command(
        &self,
        conversation: Option<&Uuid>,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.command_is_resume
            .store(conversation.is_some(), Ordering::SeqCst);
        let mut cmd = self.base_command(conversation, "stream-json");
        // `--print` takes a value; the `=` form keeps prompts that start with
        // `-` (e.g. YAML frontmatter `---`) from being parsed as flags.
        cmd.arg(format!("--print={prompt}"));
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        apply_common_env(&mut cmd, worktree_path, github_host);
        cmd
    }

    fn parse_line(&self, line: &str) -> Vec<AgentEvent> {
        if line.is_empty() {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        match value.get("event").and_then(Value::as_str) {
            Some("init") => {
                self.capture_conversation_id(value.get("conversation_id"));
                parse_init(value.get("init"))
            }
            Some("step_update") => match value.get("step_update") {
                Some(step) if step.is_object() => self.parse_step_update(step),
                _ => Vec::new(),
            },
            Some("result") => match value.get("result") {
                Some(result) if result.is_object() => self.parse_result(result),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Records `init.conversation_id`. Non-UUID IDs are skipped with a warning
    /// rather than captured: every resume path parses the ID as a UUID, and
    /// the runner aborts the run if persisting a captured ID fails. Skipping
    /// leaves the session unestablished, so only resume/attach are refused.
    fn capture_conversation_id(&self, id: Option<&Value>) {
        let Some(id) = non_empty_str(id) else {
            return;
        };
        if Uuid::parse_str(id).is_err() {
            log::warn!(
                "agy reported a non-UUID conversation_id '{id}'; resume will be unavailable"
            );
            return;
        }
        *self.captured_session_id.lock().unwrap() = Some(id.to_string());
    }

    fn parse_step_update(&self, step: &Value) -> Vec<AgentEvent> {
        let mut state = self.state.lock().unwrap();
        let step_index = step.get("step_index").and_then(Value::as_u64);
        let step_state = step.get("state").and_then(Value::as_str).unwrap_or("");
        let step_type = step.get("step_type").and_then(Value::as_str).unwrap_or("");

        if let Some(index) = step_index {
            if !state.saw_first_step {
                state.saw_first_step = true;
                state.saw_nonzero_step_index = index > 0;
            }
        }

        // Silent steps account usage in any state (checkpoints carry usage);
        // other steps only once they reach a terminal state. Each step's
        // usage is counted at most once, so repeated updates for the same
        // `step_index` can't inflate the total.
        let fold_usage = SILENT_STEP_TYPES.contains(&step_type) || step_state != "ACTIVE";
        if fold_usage {
            if let Some(usage) = parse_usage(step.get("usage")) {
                // `map_or(true, ..)` rather than `is_none_or`, which needs
                // Rust 1.82; the crate's minimum is 1.73.
                #[allow(clippy::unnecessary_map_or)]
                let first_usage = step_index.map_or(true, |i| state.usage_steps.insert(i));
                if first_usage {
                    add_usage(&mut state.accumulated_usage, &usage);
                    state.saw_step_usage = true;
                }
            }
        }

        match step_type {
            "agent_response" => {
                // A replayed DONE would repeat its final text chunk and
                // MessageComplete, so only the first DONE per step counts.
                if step_state == "DONE" {
                    if let Some(i) = step_index {
                        if !state.finished_response_steps.insert(i) {
                            return Vec::new();
                        }
                    }
                }
                // `map_or(true, ..)` as above, for Rust 1.73.
                #[allow(clippy::unnecessary_map_or)]
                let first_update =
                    step_index.map_or(true, |i| state.started_response_steps.insert(i));
                let mut events = Vec::with_capacity(2);
                if step_state == "ACTIVE" || step_state == "DONE" {
                    if let Some(text) = non_empty_str(step.get("text_delta")) {
                        state.saw_text_delta = true;
                        events.push(AgentEvent::TextDelta {
                            text: text.to_string(),
                        });
                    } else if step_state == "ACTIVE" && first_update {
                        // The model is working but has no text yet. Reported
                        // once per step, so the silence watchdog knows the
                        // agent is waiting on the model.
                        events.push(AgentEvent::Thinking { text: None });
                    }
                }
                if step_state == "DONE" {
                    events.push(AgentEvent::MessageComplete {
                        stop_reason: Some("end_turn".to_string()),
                        // Accounted once on `Finished`; see module docs.
                        usage: None,
                    });
                }
                events
            }
            "tool" => parse_tool_step(&mut state, step, step_index, step_state),
            _ => Vec::new(),
        }
    }

    fn parse_result(&self, result: &Value) -> Vec<AgentEvent> {
        let mut state = self.state.lock().unwrap();
        let status = result.get("status").and_then(Value::as_str);

        let usage = if state.saw_step_usage {
            Some(state.accumulated_usage.clone())
        } else {
            // A missing `num_turns` can't prove the conversation is new, so
            // it suppresses the fallback rather than risk double-counting.
            let num_turns = result.get("num_turns").and_then(Value::as_u64);
            let fresh = !self.command_is_resume.load(Ordering::SeqCst)
                && !state.saw_nonzero_step_index
                && num_turns.is_some_and(|n| n <= 1);
            // `result.usage` is cumulative across the whole conversation, so
            // it is only this invocation's usage when the conversation is new.
            if fresh {
                parse_usage(result.get("usage"))
            } else {
                None
            }
        };

        let mut events = Vec::with_capacity(2);
        if status == Some("SUCCESS") {
            if !state.saw_text_delta {
                if let Some(text) = non_empty_str(result.get("response")) {
                    state.saw_text_delta = true;
                    events.push(AgentEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
        } else {
            events.push(AgentEvent::Error {
                message: result_error_message(result, status),
            });
        }
        events.push(AgentEvent::Finished { usage });
        events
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
    /// resolved name; `agy` covers direct wrapper invocations.
    fn process_names(&self) -> &[&str] {
        &["antigravity", "agy"]
    }

    fn binary(&self) -> &str {
        &self.binary
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// `agy` assigns its own `conversation_id`, so Gru's pre-generated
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

    /// `session_id` must be the captured `conversation_id`; callers check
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

    /// Opens `agy`'s TUI on the captured conversation. Headless-only flags
    /// (`--print`, `--output-format`, `--disable-slash-commands`, the sandbox
    /// override) are omitted, so the TUI uses the user's own `agy` settings;
    /// `gru attach --yolo` appends `yolo_args()`.
    fn build_interactive_resume_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        github_host: &str,
    ) -> Option<TokioCommand> {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--conversation").arg(session_id.to_string());
        self.add_model_args(&mut cmd);
        cmd.stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        apply_common_env(&mut cmd, worktree_path, github_host);
        Some(cmd)
    }

    /// `agy` has no system-prompt flag or settings key, so a fresh
    /// interactive session with a custom system prompt isn't possible.
    fn build_interactive_command(
        &self,
        _cwd: &Path,
        _system_prompt: &str,
        _initial_prompt: Option<&str>,
        _github_host: Option<&str>,
    ) -> Option<TokioCommand> {
        None
    }

    /// When `prompt_arg` is `"-"`, the prompt is read from stdin via
    /// `--input-format text` with no `--print` flag: `agy -p -` would send the
    /// literal string `"-"` as the prompt.
    fn build_oneshot_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.command_is_resume.store(false, Ordering::SeqCst);
        let cmd = self.base_command(None, "text");
        Self::finish_oneshot(cmd, worktree_path, prompt_arg, github_host)
    }

    /// `agy` has no flag that removes its tools, so the judge runs without
    /// `--dangerously-skip-permissions` (tool requests aren't auto-approved),
    /// with the terminal sandbox forced on (`--sandbox`) and in `plan` mode.
    /// `plan` mode is only known to restrict edits; it may still allow
    /// read-only shell commands, so `--sandbox` is what actually confines the
    /// agent. Not smoke-run in print mode: if it hangs, the judge times out
    /// and the PR is escalated.
    fn build_judge_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.command_is_resume.store(false, Ordering::SeqCst);
        // The judge runs from a scratch dir, so lookups must be resolved
        // against the worktree first; see `resolve_judge_binary`.
        let program = resolve_judge_binary(&self.binary, worktree_path, std::env::var_os("PATH"));
        let mut cmd = TokioCommand::new(program);
        cmd.arg("--output-format")
            .arg("text")
            .arg("--disable-slash-commands")
            .arg("--sandbox")
            .arg("--mode")
            .arg("plan");
        self.add_model_args(&mut cmd);
        let mut cmd = Self::finish_oneshot(cmd, worktree_path, prompt_arg, github_host);
        // `agy` keeps file-read tools, so don't start it in the judged
        // checkout: injected PR text could otherwise ask for local secrets
        // there. The judge prompt is self-contained and needs no worktree.
        cmd.current_dir(crate::agent::judge_scratch_dir());
        cmd
    }

    /// Identical to `build_command`: fresh `agy` runs never share
    /// conversation history, so CI-fix invocations are stateless.
    fn build_ci_fix_command(
        &self,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        self.build_stream_command(None, worktree_path, prompt, github_host)
    }

    fn yolo_args(&self) -> Vec<&'static str> {
        vec!["--dangerously-skip-permissions"]
    }

    fn install_url(&self) -> Option<&'static str> {
        Some("https://antigravity.google/docs/install")
    }

    fn final_usage(&self) -> Option<TokenUsage> {
        let state = self.state.lock().unwrap();
        state
            .saw_step_usage
            .then(|| state.accumulated_usage.clone())
    }

    /// Clears per-stream parser state. `command_is_resume` is preserved — it
    /// describes the command already built for this invocation.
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

/// Resolves an agent binary against the worktree, for judges that run from a
/// scratch dir. A relative path-containing override (`./agy-wrapper`) is joined
/// to the worktree; a bare name is resolved via `path_var` with relative or
/// empty PATH entries counting as the worktree, so a planted binary in the
/// scratch/temp dir can never be found. An unresolvable bare name is returned
/// as-is so the spawn error names it.
pub(crate) fn resolve_judge_binary(
    binary: &str,
    worktree_path: &Path,
    path_var: Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    let binary = Path::new(binary);
    if !binary.is_relative() {
        binary.to_path_buf()
    } else if binary.components().count() > 1 {
        worktree_path.join(binary)
    } else {
        which::which_in(binary, path_var, worktree_path).unwrap_or_else(|_| binary.to_path_buf())
    }
}

/// Applies the cwd/env settings shared by every command.
fn apply_common_env(cmd: &mut TokioCommand, worktree_path: &Path, github_host: &str) {
    cmd.current_dir(worktree_path)
        // Keep the gru->worker handshake vars from leaking into `agy` and its
        // tool subprocesses, where a nested `gru` command would defer failure
        // labeling or load the lab's worker config.
        .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
        .env_remove(crate::labels::GRU_CONFIG_PATH_ENV)
        .env("GH_HOST", crate::github::gh_endpoint(github_host));
}

// ---------------------------------------------------------------------------
// Event parsing helpers
// ---------------------------------------------------------------------------

fn parse_init(init: Option<&Value>) -> Vec<AgentEvent> {
    let mut events = vec![AgentEvent::Started { usage: None }];
    if let Some(model) = init.and_then(|i| non_empty_str(i.get("model"))) {
        events.push(AgentEvent::ModelInfo {
            provider: None,
            model: Some(model.to_string()),
        });
    }
    events
}

/// Maps a `tool` step update to `ToolUse` / `ToolResult` events.
///
/// Steps without a `step_index` are skipped: it is the only identifier that
/// ties a tool's `ACTIVE` and `DONE` updates together.
fn parse_tool_step(
    state: &mut StreamState,
    step: &Value,
    step_index: Option<u64>,
    step_state: &str,
) -> Vec<AgentEvent> {
    let Some(step_index) = step_index else {
        return Vec::new();
    };
    let tool_info = step.get("tool_info");
    let tool_name = non_empty_str(step.get("tool_name"))
        .or_else(|| tool_info.and_then(|t| non_empty_str(t.get("name"))))
        .unwrap_or("unknown")
        .to_string();
    let tool_use_id = step_index.to_string();

    let mut events = Vec::with_capacity(2);
    let terminal = step_state == "DONE" || step_state == "ERROR";
    if step_state == "ACTIVE" || terminal {
        // Fast tools may skip ACTIVE and only report DONE, so announce the
        // tool the first time any update for its step is seen.
        if state.seen_tool_steps.insert(step_index) {
            let params = tool_info.and_then(|t| t.get("parameters"));
            events.push(AgentEvent::ToolUse {
                tool_name: tool_name.clone(),
                tool_use_id: tool_use_id.clone(),
                input_summary: Some(format_tool_summary(&tool_name, params)),
            });
        }
    }

    let output = tool_info
        .and_then(|t| t.get("output"))
        .and_then(Value::as_str);
    let error = tool_info
        .and_then(|t| t.get("error"))
        .filter(|e| !e.is_null());
    if terminal && !state.finished_tool_steps.insert(step_index) {
        // Replayed terminal update: the result was already reported.
        return events;
    }
    match step_state {
        "DONE" => {
            let content = output.unwrap_or_default().to_string();
            let is_error = error.is_some() || is_nonzero_command_exit(&tool_name, &content);
            events.push(AgentEvent::ToolResult {
                tool_use_id,
                content,
                is_error,
            });
        }
        "ERROR" => {
            let content = error
                .and_then(|e| non_empty_str(e.get("message")).or_else(|| e.as_str()))
                .or(output.filter(|o| !o.is_empty()))
                .unwrap_or("tool error")
                .to_string();
            events.push(AgentEvent::ToolResult {
                tool_use_id,
                content,
                is_error: true,
            });
        }
        _ => {}
    }
    events
}

/// Returns `true` when a `run_command` result reports a non-zero exit code.
///
/// `agy` reports shell failures as `state: "DONE"` with no `tool_info.error`;
/// the exit code only appears in a CLI-generated header line
/// (`Command exited with code N.`). Only the header — the text before the
/// `Command output:` / `No output from the command.` delimiter — is checked,
/// so command stdout echoing that phrase can't spoof the result.
fn is_nonzero_command_exit(tool_name: &str, content: &str) -> bool {
    if tool_name != "run_command" {
        return false;
    }
    let header_end = ["Command output:", "No output from the command."]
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

/// Extracts the user-facing message for a non-success `result`.
fn result_error_message(result: &Value, status: Option<&str>) -> String {
    let error = result.get("error").and_then(|e| {
        e.as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| non_empty_str(e.get("message")))
    });
    if let Some(error) = error {
        return error.to_string();
    }
    if let Some(reason) = non_empty_str(result.get("finished_reason")) {
        return format!("Antigravity run ended: {reason}");
    }
    match status.filter(|s| !s.is_empty()) {
        Some(status) => format!("Antigravity run ended with status {status}"),
        None => "Antigravity run ended without a status".to_string(),
    }
}

/// Parses an `agy` usage object, returning `None` when it is absent,
/// malformed, or carries none of the known token fields.
///
/// `thinking_tokens` is a subset of `output_tokens` and is intentionally
/// ignored; `cache_read_tokens` is reported separately from `input_tokens`.
fn parse_usage(usage: Option<&Value>) -> Option<TokenUsage> {
    let usage = usage?.as_object()?;
    let field = |name: &str| usage.get(name).and_then(Value::as_u64);
    let input = field("input_tokens");
    let output = field("output_tokens");
    let cache_read = field("cache_read_tokens");
    if input.is_none() && output.is_none() && cache_read.is_none() {
        return None;
    }
    Some(TokenUsage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        cache_creation_input_tokens: None,
        cache_read_input_tokens: cache_read,
        cost: None,
    })
}

fn add_usage(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens += usage.input_tokens;
    total.output_tokens += usage.output_tokens;
    if let Some(cache_read) = usage.cache_read_input_tokens {
        *total.cache_read_input_tokens.get_or_insert(0) += cache_read;
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Formats a tool-call summary for display. Covers both the tool names `agy`
/// advertises in `init.tools` (`view_file`, `write_to_file`, ...) and the
/// names models actually emit (`read_file`, `write_file`, ...).
fn format_tool_summary(tool_name: &str, params: Option<&Value>) -> String {
    let param = |keys: &[&str]| -> Option<String> {
        let params = params?;
        keys.iter()
            .find_map(|k| non_empty_str(params.get(*k)))
            .map(str::to_string)
    };
    match tool_name {
        "run_command" => match param(&["CommandLine"]) {
            Some(cmd) => format!("Run: {}", truncate_string(&cmd, 60)),
            None => "Run: command".to_string(),
        },
        "read_file" | "view_file" => match param(&["Path", "AbsolutePath"]) {
            Some(path) => format!("Read: {}", shorten_path(&path)),
            None => "Read: file".to_string(),
        },
        "edit_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "notebook_edit"
        | "sed_file" => match param(&["Path", "TargetFile"]) {
            Some(path) => format!("Edit: {}", shorten_path(&path)),
            None => "Edit: file".to_string(),
        },
        "write_file" | "write_to_file" => match param(&["Path", "TargetFile"]) {
            Some(path) => format!("Write: {}", shorten_path(&path)),
            None => "Write: file".to_string(),
        },
        _ => format!("Tool: {tool_name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runner::accumulate_token_usage;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    const CONV: &str = "84e0fbf5-2c71-48c8-89ba-36fe1611968c";

    fn backend() -> AntigravityBackend {
        AntigravityBackend::new(None, None, None)
    }

    fn args(cmd: &TokioCommand) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn worktree() -> PathBuf {
        PathBuf::from("/tmp/worktree")
    }

    fn assert_common_env(cmd: &TokioCommand, host: &str) {
        let inner = cmd.as_std();
        assert_eq!(inner.get_current_dir(), Some(worktree().as_path()));
        let envs: Vec<_> = inner.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GH_HOST"), Some(OsStr::new(host)))));
        for var in [
            crate::labels::GRU_RETRY_PARENT_ENV,
            crate::labels::GRU_CONFIG_PATH_ENV,
        ] {
            assert!(
                envs.contains(&(OsStr::new(var), None)),
                "{var} must be removed"
            );
        }
    }

    fn assert_headless_flags(a: &[String], output_format: &str) {
        let pos = a.iter().position(|x| x == "--output-format").unwrap();
        assert_eq!(a[pos + 1], output_format);
        assert!(a.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(a.contains(&"--disable-slash-commands".to_string()));
        let pos = a.iter().position(|x| x == "--settings").unwrap();
        assert_eq!(a[pos + 1], r#"{"enableTerminalSandbox":false}"#);
    }

    fn step(body: &str) -> String {
        format!(r#"{{"event":"step_update","step_update":{{"conversation_id":"{CONV}",{body}}}}}"#)
    }

    fn usage_json(input: u64, output: u64, thinking: u64, cache: u64) -> String {
        format!(
            r#"{{"input_tokens":{input},"output_tokens":{output},"thinking_tokens":{thinking},"cache_read_tokens":{cache},"total_tokens":{}}}"#,
            input + output
        )
    }

    fn result_line(status: &str, num_turns: u64, usage: &str, extra: &str) -> String {
        format!(
            r#"{{"event":"result","result":{{"conversation_id":"{CONV}","status":"{status}","num_turns":{num_turns},"usage":{usage}{extra}}}}}"#
        )
    }

    fn usage(input: u64, output: u64, cache: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(cache),
            cost: None,
        }
    }

    fn finished_usage(events: &[AgentEvent]) -> Option<TokenUsage> {
        match events.last() {
            Some(AgentEvent::Finished { usage }) => usage.clone(),
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    // --- Metadata -----------------------------------------------------------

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

    // --- Command builders ---------------------------------------------------

    #[test]
    fn test_build_command_default() {
        let b = backend();
        let cmd = b.build_command(&worktree(), &Uuid::nil(), "fix the bug", "github.com");
        assert_eq!(cmd.as_std().get_program(), "agy");
        let a = args(&cmd);
        assert_headless_flags(&a, "stream-json");
        assert_eq!(a.last().unwrap(), "--print=fix the bug");
        assert!(!a.contains(&"--model".to_string()));
        assert!(!a.contains(&"--effort".to_string()));
        assert!(!a.iter().any(|x| x == "--conversation"));
        assert_common_env(&cmd, "github.com");
    }

    #[test]
    fn test_build_command_configured_binary_model_effort() {
        let b = AntigravityBackend::new(
            Some("/opt/tools/agy".to_string()),
            Some("gemini-4-neon-high".to_string()),
            Some("xhigh".to_string()),
        );
        let cmd = b.build_command(&worktree(), &Uuid::nil(), "go", "ghe.example.com");
        assert_eq!(cmd.as_std().get_program(), "/opt/tools/agy");
        let a = args(&cmd);
        let model = a.iter().position(|x| x == "--model").unwrap();
        let effort = a.iter().position(|x| x == "--effort").unwrap();
        assert_eq!(a[model + 1], "gemini-4-neon-high");
        assert_eq!(a[effort + 1], "xhigh");
        let print = a.iter().position(|x| x.starts_with("--print=")).unwrap();
        assert_eq!(print, a.len() - 1);
        assert!(model < print && effort < print);
        assert_common_env(&cmd, "ghe.example.com");
    }

    #[test]
    fn test_build_command_flag_like_prompts_stay_in_print_value() {
        let b = backend();
        for prompt in ["-h", "---\ntitle: x\n---\nbody", "/help"] {
            let cmd = b.build_command(&worktree(), &Uuid::nil(), prompt, "github.com");
            let a = args(&cmd);
            assert_eq!(a.last().unwrap(), &format!("--print={prompt}"));
            assert!(!a.contains(&prompt.to_string()));
        }
    }

    #[test]
    fn test_build_ci_fix_command() {
        let b = AntigravityBackend::new(None, Some("m".to_string()), None);
        let cmd = b.build_ci_fix_command(&worktree(), "fix CI", "github.com");
        let a = args(&cmd);
        assert_headless_flags(&a, "stream-json");
        assert!(!a.iter().any(|x| x == "--conversation"));
        assert_eq!(a.last().unwrap(), "--print=fix CI");
        assert!(a.iter().position(|x| x == "--model").unwrap() < a.len() - 1);
        assert_common_env(&cmd, "github.com");
    }

    #[test]
    fn test_build_oneshot_command_stdin_sentinel() {
        let b = AntigravityBackend::new(None, Some("m".to_string()), Some("low".to_string()));
        let cmd = b.build_oneshot_command(&worktree(), "-", "github.com");
        let a = args(&cmd);
        assert_headless_flags(&a, "text");
        assert!(!a.iter().any(|x| x.starts_with("--print") || x == "-p"));
        assert!(!a.contains(&"-".to_string()));
        assert_eq!(&a[a.len() - 2..], ["--input-format", "text"]);
        assert!(a.iter().position(|x| x == "--effort").unwrap() < a.len() - 2);
        assert_common_env(&cmd, "github.com");
    }

    #[test]
    fn test_build_oneshot_command_literal_prompt() {
        let b = backend();
        let cmd = b.build_oneshot_command(&worktree(), "judge this", "github.com");
        let a = args(&cmd);
        assert_headless_flags(&a, "text");
        assert!(!a.contains(&"--input-format".to_string()));
        assert_eq!(a.last().unwrap(), "--print=judge this");
        assert_common_env(&cmd, "github.com");
    }

    #[test]
    fn test_build_judge_command_does_not_grant_tool_execution() {
        let b = AntigravityBackend::new(None, Some("m".to_string()), None);
        let cmd = b.build_judge_command(&worktree(), "-", "github.com");
        let a = args(&cmd);
        assert!(!a.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!a.iter().any(|x| x == "--settings"));
        assert!(a.contains(&"--sandbox".to_string()));
        assert!(a.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(a.contains(&"--disable-slash-commands".to_string()));
        assert_eq!(&a[a.len() - 2..], ["--input-format", "text"]);
        let cwd = cmd.as_std().get_current_dir().expect("cwd");
        assert_ne!(
            cwd,
            worktree().as_path(),
            "judge must not run in the checkout"
        );
        assert!(cwd.starts_with(std::env::temp_dir()) && cwd != std::env::temp_dir());
        assert_eq!(
            std::fs::read_dir(cwd).unwrap().count(),
            0,
            "scratch dir is empty"
        );
        assert!(cmd
            .as_std()
            .get_envs()
            .any(|(k, v)| k == "GH_HOST" && v.is_some()));

        let literal = b.build_judge_command(&worktree(), "judge this", "github.com");
        assert_eq!(args(&literal).last().unwrap(), "--print=judge this");
    }

    #[test]
    fn test_build_judge_command_resolves_relative_binary_against_worktree() {
        let rel = AntigravityBackend::new(Some("./agy-wrapper".to_string()), None, None);
        let cmd = rel.build_judge_command(&worktree(), "-", "github.com");
        assert_eq!(
            cmd.as_std().get_program(),
            worktree().join("./agy-wrapper").as_os_str()
        );

        // A bare name that PATH can't resolve falls back to the bare name.
        let bare = AntigravityBackend::new(Some("gru-no-such-agy".to_string()), None, None);
        let cmd = bare.build_judge_command(&worktree(), "-", "github.com");
        assert_eq!(cmd.as_std().get_program(), "gru-no-such-agy");

        // A bare name found only via a relative PATH entry resolves into the
        // worktree, never the scratch dir.
        let wt = tempfile::tempdir().unwrap();
        let exe = wt.path().join("gru-test-agy");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            let prog = resolve_judge_binary("gru-test-agy", wt.path(), Some(".".into()));
            assert!(
                prog.is_absolute() && prog.starts_with(wt.path()),
                "{prog:?}"
            );
        }
    }

    #[test]
    fn test_build_resume_command() {
        let b = AntigravityBackend::new(
            Some("/opt/agy".to_string()),
            Some("gemini-4-neon-high".to_string()),
            Some("high".to_string()),
        );
        let id = Uuid::parse_str(CONV).unwrap();
        let cmd = b
            .build_resume_command(&worktree(), &id, "-continue", "ghe.example.com")
            .expect("resume is supported");
        assert_eq!(cmd.as_std().get_program(), "/opt/agy");
        let a = args(&cmd);
        assert_eq!(a[0], "--conversation");
        assert_eq!(a[1], CONV);
        assert_headless_flags(&a, "stream-json");
        let pos = a.iter().position(|x| x == "--model").unwrap();
        assert_eq!(a[pos + 1], "gemini-4-neon-high");
        let pos = a.iter().position(|x| x == "--effort").unwrap();
        assert_eq!(a[pos + 1], "high");
        assert_eq!(a.last().unwrap(), "--print=-continue");
        assert!(b.command_is_resume.load(Ordering::SeqCst));
        assert_common_env(&cmd, "ghe.example.com");
    }

    #[test]
    fn test_build_interactive_resume_command() {
        let b = AntigravityBackend::new(None, Some("m".to_string()), Some("low".to_string()));
        let id = Uuid::parse_str(CONV).unwrap();
        let cmd = b
            .build_interactive_resume_command(&worktree(), &id, "github.com")
            .expect("interactive resume is supported");
        assert_eq!(cmd.as_std().get_program(), "agy");
        assert_eq!(
            args(&cmd),
            vec!["--conversation", CONV, "--model", "m", "--effort", "low"]
        );
        assert_common_env(&cmd, "github.com");

        let cmd = backend()
            .build_interactive_resume_command(&worktree(), &id, "github.com")
            .unwrap();
        assert_eq!(args(&cmd), vec!["--conversation", CONV]);
    }

    #[test]
    fn test_yolo_args_and_fresh_interactive_unsupported() {
        let b = backend();
        assert_eq!(b.yolo_args(), vec!["--dangerously-skip-permissions"]);
        assert!(b
            .build_interactive_command(&worktree(), "sys", Some("hi"), None)
            .is_none());
    }

    #[test]
    fn test_session_capture_and_reset() {
        let b = backend();
        assert!(b.assigns_session_id());
        assert_eq!(b.captured_session_id(), None);

        // Non-init events don't capture, even with a conversation_id.
        b.parse_events(&step(
            r#""step_index":0,"state":"DONE","step_type":"user_input""#,
        ));
        assert_eq!(b.captured_session_id(), None);

        b.parse_events(&format!(
            r#"{{"event":"init","conversation_id":"{CONV}","init":{{"model":"m"}}}}"#
        ));
        assert_eq!(b.captured_session_id().as_deref(), Some(CONV));

        // reset_usage leaves the captured ID alone; reset_session clears it.
        b.reset_usage();
        assert_eq!(b.captured_session_id().as_deref(), Some(CONV));
        b.reset_session();
        assert_eq!(b.captured_session_id(), None);

        // Missing, empty, or non-UUID IDs capture nothing.
        for line in [
            r#"{"event":"init","init":{}}"#,
            r#"{"event":"init","conversation_id":"","init":{}}"#,
            r#"{"event":"init","conversation_id":"not-a-uuid","init":{}}"#,
        ] {
            assert_eq!(
                b.parse_events(line),
                vec![AgentEvent::Started { usage: None }]
            );
            assert_eq!(b.captured_session_id(), None, "{line}");
        }
    }

    #[test]
    fn test_builders_clear_command_is_resume() {
        let b = backend();
        type Build = fn(&AntigravityBackend);
        let builders: [Build; 3] = [
            |b| {
                b.build_command(&worktree(), &Uuid::nil(), "p", "github.com");
            },
            |b| {
                b.build_ci_fix_command(&worktree(), "p", "github.com");
            },
            |b| {
                b.build_oneshot_command(&worktree(), "-", "github.com");
            },
        ];
        for build in builders {
            b.command_is_resume.store(true, Ordering::SeqCst);
            build(&b);
            assert!(!b.command_is_resume.load(Ordering::SeqCst));
        }
    }

    // --- init ---------------------------------------------------------------

    #[test]
    fn test_init_with_model() {
        let line = format!(
            r#"{{"event":"init","conversation_id":"{CONV}","init":{{"model":"gemini-3.8-flash-medium","cwd":"/tmp/probe","tools":["run_command","view_file"],"permission_mode":"always-proceed"}}}}"#
        );
        assert_eq!(
            backend().parse_events(&line),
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
    fn test_init_without_model() {
        let line = format!(
            r#"{{"event":"init","conversation_id":"{CONV}","init":{{"cwd":"/tmp/probe","tools":[]}}}}"#
        );
        assert_eq!(
            backend().parse_events(&line),
            vec![AgentEvent::Started { usage: None }]
        );
    }

    // --- Silent steps -------------------------------------------------------

    #[test]
    fn test_silent_steps_emit_nothing_but_fold_usage() {
        let b = backend();
        for step_type in ["user_input", "system_message"] {
            let line = step(&format!(
                r#""step_index":0,"state":"DONE","step_type":"{step_type}""#
            ));
            assert!(b.parse_events(&line).is_empty());
        }
        assert_eq!(b.final_usage(), None);

        let line = step(&format!(
            r#""step_index":3,"state":"DONE","step_type":"checkpoint","usage":{}"#,
            usage_json(100, 20, 5, 300)
        ));
        assert!(b.parse_events(&line).is_empty());
        assert_eq!(b.final_usage(), Some(usage(100, 20, 300)));
    }

    // --- agent_response -----------------------------------------------------

    #[test]
    fn test_agent_response_deltas_and_done() {
        let b = backend();
        let active = |text: &str| {
            step(&format!(
                r#""step_index":11,"state":"ACTIVE","step_type":"agent_response","text_delta":{}"#,
                serde_json::to_string(text).unwrap()
            ))
        };
        assert_eq!(
            b.parse_events(&active("Fixed ")),
            vec![AgentEvent::TextDelta {
                text: "Fixed ".to_string()
            }]
        );
        assert!(b.parse_events(&active("")).is_empty());

        let done = step(&format!(
            r#""step_index":11,"state":"DONE","step_type":"agent_response","text_delta":"it 1).\n","duration_seconds":3.0,"usage":{}"#,
            usage_json(2197, 138, 62, 12613)
        ));
        assert_eq!(
            b.parse_events(&done),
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
        // thinking_tokens (62) is a subset of output_tokens, not added on top.
        assert_eq!(b.final_usage(), Some(usage(2197, 138, 12613)));
    }

    #[test]
    fn test_textless_agent_response_start_is_thinking() {
        let b = backend();
        let response = |index: u64, state: &str| {
            step(&format!(
                r#""step_index":{index},"state":"{state}","step_type":"agent_response""#
            ))
        };
        let thinking = vec![AgentEvent::Thinking { text: None }];
        assert_eq!(b.parse_events(&response(4, "ACTIVE")), thinking);
        assert!(b.parse_events(&response(4, "ACTIVE")).is_empty());
        assert_eq!(b.parse_events(&response(4, "DONE")).len(), 1);
        assert!(
            b.parse_events(&response(4, "ACTIVE")).is_empty(),
            "a replay must not look like a new response"
        );
        assert_eq!(b.parse_events(&response(5, "ACTIVE")), thinking);
    }

    #[test]
    fn test_replayed_agent_response_done_ignored() {
        let b = backend();
        let done = step(
            r#""step_index":6,"state":"DONE","step_type":"agent_response","text_delta":"bye""#,
        );
        assert_eq!(b.parse_events(&done).len(), 2);
        assert!(b.parse_events(&done).is_empty());
        b.reset_usage();
        assert_eq!(b.parse_events(&done).len(), 2, "reset clears dedup");
    }

    #[test]
    fn test_agent_response_done_without_text_delta() {
        let b = backend();
        let done = step(&format!(
            r#""step_index":1,"state":"DONE","step_type":"agent_response","usage":{}"#,
            usage_json(10, 5, 0, 0)
        ));
        assert_eq!(
            b.parse_events(&done),
            vec![AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: None,
            }]
        );
    }

    #[test]
    fn test_active_usage_not_folded() {
        let b = backend();
        let line = step(&format!(
            r#""step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"x","usage":{}"#,
            usage_json(10, 5, 0, 0)
        ));
        b.parse_events(&line);
        assert_eq!(b.final_usage(), None);
    }

    // --- tools --------------------------------------------------------------

    #[test]
    fn test_tool_active_dedup_and_summary() {
        let b = backend();
        let line = step(
            r#""step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/sample.txt"}}"#,
        );
        assert_eq!(
            b.parse_events(&line),
            vec![AgentEvent::ToolUse {
                tool_name: "read_file".to_string(),
                tool_use_id: "2".to_string(),
                input_summary: Some("Read: /tmp/sample.txt".to_string()),
            }]
        );
        assert!(b.parse_events(&line).is_empty(), "duplicate ACTIVE");

        let done = step(
            r#""step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/sample.txt"},"output":"hello"}"#,
        );
        assert_eq!(
            b.parse_events(&done),
            vec![AgentEvent::ToolResult {
                tool_use_id: "2".to_string(),
                content: "hello".to_string(),
                is_error: false,
            }]
        );
    }

    #[test]
    fn test_tool_done_without_active_announces_tool_and_empty_output() {
        let b = backend();
        let done = step(
            r#""step_index":4,"state":"DONE","step_type":"tool","tool_name":"edit_file","duration_seconds":0.71,"tool_info":{"name":"edit_file","parameters":{"Path":"/tmp/sample.txt"}}"#,
        );
        assert_eq!(
            b.parse_events(&done),
            vec![
                AgentEvent::ToolUse {
                    tool_name: "edit_file".to_string(),
                    tool_use_id: "4".to_string(),
                    input_summary: Some("Edit: /tmp/sample.txt".to_string()),
                },
                AgentEvent::ToolResult {
                    tool_use_id: "4".to_string(),
                    content: String::new(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn test_tool_name_falls_back_to_tool_info() {
        let b = backend();
        let line = step(
            r#""step_index":5,"state":"ACTIVE","step_type":"tool","tool_info":{"name":"write_to_file","parameters":{"TargetFile":"/a/b/c/d.rs"}}"#,
        );
        match b.parse_events(&line).as_slice() {
            [AgentEvent::ToolUse {
                tool_name,
                input_summary,
                ..
            }] => {
                assert_eq!(tool_name, "write_to_file");
                assert_eq!(input_summary.as_deref(), Some("Write: .../b/c/d.rs"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn test_format_tool_summary_all_names() {
        let p = |v: Value| format_tool_summary(v["name"].as_str().unwrap(), v.get("params"));
        let cases = [
            (
                serde_json::json!({"name":"run_command","params":{"CommandLine":"cargo test"}}),
                "Run: cargo test",
            ),
            (serde_json::json!({"name":"run_command"}), "Run: command"),
            (
                serde_json::json!({"name":"view_file","params":{"AbsolutePath":"/x.rs"}}),
                "Read: /x.rs",
            ),
            (
                serde_json::json!({"name":"replace_file_content","params":{"TargetFile":"/x.rs"}}),
                "Edit: /x.rs",
            ),
            (
                serde_json::json!({"name":"multi_replace_file_content","params":{"TargetFile":"/x.rs"}}),
                "Edit: /x.rs",
            ),
            (
                serde_json::json!({"name":"notebook_edit","params":{"Path":"/n.ipynb"}}),
                "Edit: /n.ipynb",
            ),
            (
                serde_json::json!({"name":"sed_file","params":{"Path":"/x.rs"}}),
                "Edit: /x.rs",
            ),
            (
                serde_json::json!({"name":"write_file","params":{"Path":"/x.rs"}}),
                "Write: /x.rs",
            ),
            (serde_json::json!({"name":"write_file"}), "Write: file"),
            (
                serde_json::json!({"name":"update_steps"}),
                "Tool: update_steps",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(p(input), expected);
        }
    }

    fn run_command_done(index: u64, output: &str) -> String {
        step(&format!(
            r#""step_index":{index},"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.05,"tool_info":{{"name":"run_command","parameters":{{"CommandLine":"x"}},"output":{}}}"#,
            serde_json::to_string(output).unwrap()
        ))
    }

    fn tool_result_is_error(events: &[AgentEvent]) -> bool {
        match events.last() {
            Some(AgentEvent::ToolResult { is_error, .. }) => *is_error,
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn test_run_command_exit_codes() {
        let b = backend();
        let exit1 = "Created At: 2026-11-29T22:42:15-05:00\nCompleted At: 2026-11-29T22:42:15-05:00\nCommand exited with code 1.\n\nNo output from the command.";
        let events = b.parse_events(&run_command_done(10, exit1));
        assert_eq!(
            events[0],
            AgentEvent::ToolUse {
                tool_name: "run_command".to_string(),
                tool_use_id: "10".to_string(),
                input_summary: Some("Run: x".to_string()),
            }
        );
        assert!(tool_result_is_error(&events));

        let ok = "Created At: x\nCommand exited with code 0.\n\nCommand output:\nok\r\n";
        assert!(!tool_result_is_error(
            &b.parse_events(&run_command_done(8, ok))
        ));

        let spoof = "Created At: x\nCommand exited with code 0.\n\nCommand output:\nCommand exited with code 1.\n";
        assert!(!tool_result_is_error(
            &b.parse_events(&run_command_done(9, spoof))
        ));

        let exit2_with_output = "Command exited with code 2.\n\nCommand output:\nerror: boom\n";
        assert!(tool_result_is_error(
            &b.parse_events(&run_command_done(12, exit2_with_output))
        ));
    }

    #[test]
    fn test_exit_header_without_delimiter_is_checked() {
        assert!(is_nonzero_command_exit(
            "run_command",
            "Created At: x\nCommand exited with code 127."
        ));
        assert!(!is_nonzero_command_exit(
            "run_command",
            "Command exited with code 0."
        ));
    }

    #[test]
    fn test_tool_step_without_index_ignored() {
        let b = backend();
        let line = step(r#""state":"ACTIVE","step_type":"tool","tool_name":"run_command""#);
        assert!(b.parse_events(&line).is_empty());
    }

    #[test]
    fn test_replayed_tool_done_emits_single_result() {
        let b = backend();
        let done = run_command_done(7, "Command exited with code 0.\n\nCommand output:\nok\n");
        assert_eq!(b.parse_events(&done).len(), 2);
        assert!(b.parse_events(&done).is_empty());
    }

    #[test]
    fn test_repeated_step_usage_counted_once() {
        let b = backend();
        let checkpoint = |state: &str| {
            step(&format!(
                r#""step_index":3,"state":"{state}","step_type":"checkpoint","usage":{}"#,
                usage_json(100, 20, 0, 300)
            ))
        };
        b.parse_events(&checkpoint("ACTIVE"));
        b.parse_events(&checkpoint("DONE"));
        let done = step(&format!(
            r#""step_index":4,"state":"DONE","step_type":"agent_response","usage":{}"#,
            usage_json(10, 1, 0, 0)
        ));
        b.parse_events(&done);
        b.parse_events(&done);
        assert_eq!(b.final_usage(), Some(usage(110, 21, 300)));
    }

    #[test]
    fn test_missing_num_turns_suppresses_result_usage_fallback() {
        let b = backend();
        let events = b.parse_events(&format!(
            r#"{{"event":"result","result":{{"status":"SUCCESS","usage":{}}}}}"#,
            usage_json(5, 5, 0, 0)
        ));
        assert_eq!(finished_usage(&events), None);
    }

    #[test]
    fn test_exit_header_ignored_for_other_tools() {
        assert!(!is_nonzero_command_exit(
            "read_file",
            "Command exited with code 1."
        ));
    }

    #[test]
    fn test_tool_error_state() {
        let b = backend();
        let line = step(
            r#""step_index":15,"state":"ERROR","step_type":"tool","tool_name":"read_file","duration_seconds":0.02,"tool_info":{"name":"read_file","parameters":{"Path":"/tmp/missing.txt"},"error":{"type":"TOOL_ERROR","message":"file does not exist"}}"#,
        );
        let events = b.parse_events(&line);
        assert_eq!(
            events.last().unwrap(),
            &AgentEvent::ToolResult {
                tool_use_id: "15".to_string(),
                content: "file does not exist".to_string(),
                is_error: true,
            }
        );

        let bare = step(r#""step_index":16,"state":"ERROR","step_type":"tool","tool_name":"x""#);
        match b.parse_events(&bare).last() {
            Some(AgentEvent::ToolResult {
                content, is_error, ..
            }) => {
                assert_eq!(content, "tool error");
                assert!(*is_error);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn test_tool_done_with_error_object_is_error() {
        let b = backend();
        let line = step(
            r#""step_index":3,"state":"DONE","step_type":"tool","tool_name":"edit_file","tool_info":{"error":{"message":"nope"}}"#,
        );
        assert!(tool_result_is_error(&b.parse_events(&line)));
    }

    // --- result -------------------------------------------------------------

    #[test]
    fn test_result_success_fresh_falls_back_to_result_usage() {
        let b = backend();
        let line = result_line(
            "SUCCESS",
            1,
            &usage_json(25063, 890, 630, 60878),
            r#","response":"Done.\n","duration_seconds":20.0"#,
        );
        assert_eq!(
            b.parse_events(&line),
            vec![
                AgentEvent::TextDelta {
                    text: "Done.\n".to_string()
                },
                AgentEvent::Finished {
                    usage: Some(usage(25063, 890, 60878))
                },
            ]
        );
    }

    #[test]
    fn test_result_response_suppressed_after_text_delta() {
        let b = backend();
        b.parse_events(&step(
            r#""step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Done.""#,
        ));
        let events = b.parse_events(&result_line("SUCCESS", 1, "{}", r#","response":"Done.""#));
        assert_eq!(events, vec![AgentEvent::Finished { usage: None }]);
    }

    #[test]
    fn test_result_error_statuses() {
        let cases = [
            (
                r#","finished_reason":"error","error":"invalid model selection""#,
                "invalid model selection",
            ),
            (
                r#","finished_reason":"print_timeout""#,
                "Antigravity run ended: print_timeout",
            ),
            (
                r#","finished_reason":"interrupted","error":"interrupted""#,
                "interrupted",
            ),
        ];
        for (extra, expected) in cases {
            let b = backend();
            let events = b.parse_events(&result_line("ERROR", 1, &usage_json(10, 2, 0, 0), extra));
            assert_eq!(
                events,
                vec![
                    AgentEvent::Error {
                        message: expected.to_string()
                    },
                    AgentEvent::Finished {
                        usage: Some(usage(10, 2, 0))
                    },
                ]
            );
        }

        let b = backend();
        let events = b.parse_events(r#"{"event":"result","result":{"status":"CANCELED"}}"#);
        assert_eq!(
            events,
            vec![
                AgentEvent::Error {
                    message: "Antigravity run ended with status CANCELED".to_string()
                },
                AgentEvent::Finished { usage: None },
            ]
        );
    }

    #[test]
    fn test_interrupted_result_keeps_partial_step_usage() {
        let b = backend();
        b.parse_events(&step(&format!(
            r#""step_index":1,"state":"DONE","step_type":"agent_response","usage":{}"#,
            usage_json(500, 40, 0, 1000)
        )));
        let events = b.parse_events(&result_line(
            "ERROR",
            1,
            &usage_json(900, 80, 0, 2000),
            r#","error":"interrupted""#,
        ));
        assert_eq!(finished_usage(&events), Some(usage(500, 40, 1000)));
    }

    // --- Defensive parsing --------------------------------------------------

    #[test]
    fn test_ignored_lines() {
        let b = backend();
        for line in [
            "",
            "   ",
            "not json",
            "[1,2]",
            r#"{"event":"command_result","command_result":{}}"#,
            r#"{"event":"step_update"}"#,
            r#"{"event":"step_update","step_update":"oops"}"#,
            r#"{"event":"result"}"#,
            r#"{"no_event":true}"#,
        ] {
            assert!(b.parse_events(line).is_empty(), "{line:?}");
        }
        assert!(b
            .parse_events(&step(
                r#""step_index":1,"state":"DONE","step_type":"mystery""#
            ))
            .is_empty());
    }

    #[test]
    fn test_malformed_usage_does_not_drop_events() {
        let b = backend();
        let done =
            step(r#""step_index":1,"state":"DONE","step_type":"agent_response","usage":"garbage""#);
        assert_eq!(
            b.parse_events(&done),
            vec![AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: None,
            }]
        );
        let events = b.parse_events(&result_line("SUCCESS", 1, r#"{"input_tokens":"x"}"#, ""));
        assert_eq!(events, vec![AgentEvent::Finished { usage: None }]);
    }

    // --- Usage accounting ---------------------------------------------------

    fn run_pipeline(b: &AntigravityBackend, lines: &[String]) -> (TokenUsage, Vec<AgentEvent>) {
        let mut total = TokenUsage::default();
        let mut all = Vec::new();
        for line in lines {
            for event in b.parse_events(line) {
                accumulate_token_usage(&mut total, &event);
                all.push(event);
            }
        }
        (total, all)
    }

    #[test]
    fn test_full_pipeline_no_double_counting() {
        let b = backend();
        b.build_command(&worktree(), &Uuid::nil(), "p", "github.com");
        b.reset_usage();
        let lines = vec![
            format!(
                r#"{{"event":"init","conversation_id":"{CONV}","init":{{"model":"gemini-3.8-flash-medium"}}}}"#
            ),
            step(r#""step_index":0,"state":"DONE","step_type":"user_input""#),
            step(&format!(
                r#""step_index":1,"state":"DONE","step_type":"agent_response","usage":{}"#,
                usage_json(20000, 600, 500, 40000)
            )),
            step(
                r#""step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"cargo test"}}"#,
            ),
            run_command_done(2, "Command exited with code 0.\n\nCommand output:\nok\n"),
            step(&format!(
                r#""step_index":3,"state":"DONE","step_type":"checkpoint","usage":{}"#,
                usage_json(1000, 50, 0, 8265)
            )),
            step(
                r#""step_index":4,"state":"ACTIVE","step_type":"agent_response","text_delta":"Do""#,
            ),
            step(&format!(
                r#""step_index":4,"state":"DONE","step_type":"agent_response","text_delta":"ne.\n","usage":{}"#,
                usage_json(4063, 240, 130, 12613)
            )),
            result_line(
                "SUCCESS",
                1,
                &usage_json(25063, 890, 630, 60878),
                r#","response":"Done.\n""#,
            ),
        ];
        let (total, events) = run_pipeline(&b, &lines);
        assert_eq!(total, usage(25063, 890, 60878));
        assert_eq!(finished_usage(&events), Some(usage(25063, 890, 60878)));
        // result.response is not re-emitted after streamed deltas.
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Done.\n");
    }

    #[test]
    fn test_resumed_turn_reports_delta_not_cumulative() {
        let b = backend();
        b.command_is_resume.store(true, Ordering::SeqCst);
        b.reset_usage();
        let lines = vec![
            step(r#""step_index":12,"state":"DONE","step_type":"user_input""#),
            step(&format!(
                r#""step_index":13,"state":"DONE","step_type":"agent_response","usage":{}"#,
                usage_json(10000, 141, 40, 6000)
            )),
            step(&format!(
                r#""step_index":14,"state":"DONE","step_type":"agent_response","text_delta":"ok","usage":{}"#,
                usage_json(6855, 100, 20, 6655)
            )),
            result_line("SUCCESS", 2, &usage_json(41918, 1131, 700, 73533), ""),
        ];
        let (total, events) = run_pipeline(&b, &lines);
        assert_eq!(total, usage(16855, 241, 12655));
        assert_eq!(finished_usage(&events), Some(usage(16855, 241, 12655)));
    }

    #[test]
    fn test_resumed_zero_step_usage_emits_none() {
        // Stream-derived resume detection: num_turns == 2 and step_index > 0,
        // even without the builder flag.
        let b = backend();
        let lines = vec![
            step(r#""step_index":12,"state":"DONE","step_type":"user_input""#),
            result_line(
                "ERROR",
                2,
                &usage_json(41918, 1131, 700, 73533),
                r#","error":"interrupted""#,
            ),
        ];
        let (total, events) = run_pipeline(&b, &lines);
        assert_eq!(finished_usage(&events), None);
        assert_eq!(total, TokenUsage::default());

        // Nonzero first step_index alone suppresses the fallback.
        let b = backend();
        b.parse_events(&step(
            r#""step_index":12,"state":"DONE","step_type":"user_input""#,
        ));
        let events = b.parse_events(&result_line("SUCCESS", 1, &usage_json(1, 1, 0, 0), ""));
        assert_eq!(finished_usage(&events), None);
    }

    #[test]
    fn test_command_is_resume_survives_reset_then_fresh_build_restores_fallback() {
        let b = backend();
        let id = Uuid::parse_str(CONV).unwrap();
        let result_only = result_line("SUCCESS", 1, &usage_json(41918, 1131, 700, 73533), "");

        for build in [
            |b: &AntigravityBackend| {
                b.build_command(&worktree(), &Uuid::nil(), "p", "github.com");
            },
            |b: &AntigravityBackend| {
                b.build_ci_fix_command(&worktree(), "p", "github.com");
            },
        ] {
            // Resumed command built, then the runner resets before spawn: a
            // result-only exit must not report cumulative `result.usage`.
            b.build_resume_command(&worktree(), &id, "p", "github.com")
                .unwrap();
            b.reset_usage();
            assert!(b.command_is_resume.load(Ordering::SeqCst));
            assert_eq!(finished_usage(&b.parse_events(&result_only)), None);

            // A fresh build restores the fallback.
            build(&b);
            b.reset_usage();
            assert_eq!(
                finished_usage(&b.parse_events(&result_only)),
                Some(usage(41918, 1131, 73533))
            );
        }
    }

    #[test]
    fn test_final_usage_eof_fallback() {
        let b = backend();
        assert_eq!(b.final_usage(), None);
        b.parse_events(&step(&format!(
            r#""step_index":1,"state":"DONE","step_type":"agent_response","usage":{}"#,
            usage_json(100, 10, 0, 50)
        )));
        b.parse_events(&step(&format!(
            r#""step_index":2,"state":"DONE","step_type":"agent_response","usage":{}"#,
            usage_json(200, 20, 0, 70)
        )));
        assert_eq!(b.final_usage(), Some(usage(300, 30, 120)));
    }

    #[test]
    fn test_reset_usage_clears_stream_state_for_reused_instance() {
        let b = backend();
        let tool_active = step(
            r#""step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"ls"}}"#,
        );
        let first = vec![
            step(r#""step_index":0,"state":"DONE","step_type":"user_input""#),
            tool_active.clone(),
            step(&format!(
                r#""step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"hi","usage":{}"#,
                usage_json(100, 10, 0, 50)
            )),
        ];
        run_pipeline(&b, &first);
        assert!(b.final_usage().is_some());

        // Retry #2 crashes before emitting anything: no leaked usage.
        b.reset_usage();
        assert_eq!(b.final_usage(), None);

        // Retry #3 reuses step indexes and relies on the response fallback.
        b.reset_usage();
        assert!(b.parse_events(&first[0]).is_empty());
        let events = b.parse_events(&tool_active);
        assert!(
            matches!(events.as_slice(), [AgentEvent::ToolUse { tool_use_id, .. }] if tool_use_id == "1")
        );
        let events = b.parse_events(&result_line(
            "SUCCESS",
            1,
            &usage_json(7, 3, 0, 0),
            r#","response":"fresh""#,
        ));
        assert_eq!(
            events,
            vec![
                AgentEvent::TextDelta {
                    text: "fresh".to_string()
                },
                AgentEvent::Finished {
                    usage: Some(usage(7, 3, 0))
                },
            ]
        );
    }

    #[test]
    fn test_reset_clears_nonzero_step_index_detection() {
        let b = backend();
        b.parse_events(&step(
            r#""step_index":5,"state":"DONE","step_type":"user_input""#,
        ));
        b.reset_usage();
        b.parse_events(&step(
            r#""step_index":0,"state":"DONE","step_type":"user_input""#,
        ));
        let events = b.parse_events(&result_line("SUCCESS", 1, &usage_json(1, 2, 0, 3), ""));
        assert_eq!(finished_usage(&events), Some(usage(1, 2, 3)));
    }

    #[test]
    fn test_quota_error_result_is_detected() {
        let b = backend();
        let line = r#"{"event":"result","result":{"status":"ERROR","error":"Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h18m13s."}}"#;
        let message = b
            .parse_events(line)
            .into_iter()
            .find_map(|e| match e {
                AgentEvent::Error { message } => Some(message),
                _ => None,
            })
            .expect("error event");
        let hit = crate::agent_quota::detect_quota_text(&message).expect("quota");
        let secs = hit
            .reset_at
            .unwrap()
            .signed_duration_since(chrono::Utc::now())
            .num_seconds();
        assert!((4 * 3600 + 18 * 60..=4 * 3600 + 18 * 60 + 13).contains(&secs));
    }

    #[test]
    fn test_quota_warning_line_is_detected() {
        // agy prints the warning as plain text (not JSON), which the runner
        // checks directly.
        let line = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h18m13s.";
        assert!(backend().parse_events(line).is_empty());
        assert!(crate::agent_quota::detect_quota_text(line)
            .and_then(|h| h.reset_at)
            .is_some());
    }
}
