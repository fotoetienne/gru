//! Claude Code backend implementation for the `AgentBackend` trait.
//!
//! Wraps the existing Claude Code CLI integration (`stream.rs` parsing,
//! `claude_runner.rs` command building) behind the normalized `AgentBackend`
//! interface. This is the first concrete backend and should produce identical
//! behavior to the pre-refactor code paths.
//!
//! Now consumed by `agent_runner.rs` and the command modules.

use crate::agent::{AgentBackend, AgentEvent, LineScope, TokenUsage as AgentTokenUsage};
use crate::agent_quota::{LimitReport, QuotaExhausted};
use crate::claude_runner;
use crate::display_utils::{shorten_path, truncate_string};
use crate::stream::{self, ClaudeEvent, ContentBlock, ContentDelta, StreamOutput};
use std::path::Path;
use std::sync::Mutex;
use tokio::process::Command as TokioCommand;
use uuid::Uuid;

/// Buffered state for a tool invocation whose input JSON is still arriving.
struct ToolBuffer {
    tool_name: String,
    tool_use_id: String,
    input_json: String,
}

/// Claude Code CLI backend.
///
/// Implements `AgentBackend` by delegating to the existing Claude CLI invocation
/// flags and Anthropic Messages API stream parsing.
///
/// The backend buffers `ContentBlockStart(ToolUse)` and `InputJsonDelta` events
/// internally, emitting a single `AgentEvent::ToolUse` with a populated
/// `input_summary` when `ContentBlockStop` arrives. This eliminates the UX
/// regression of showing "Tool: Bash" instead of "Run: git status".
pub(crate) struct ClaudeBackend {
    tool_buffer: Mutex<Option<ToolBuffer>>,
    /// Maximum agent turns for CI fix invocations. `None` means no limit.
    ci_fix_max_turns: Option<u32>,
    /// Path or name of the Claude Code CLI binary to invoke (`agent.claude.binary` in config).
    binary: String,
    /// Model to pass via `--model` (`agent.claude.model` in config). `None` lets
    /// the Claude Code CLI use its own default.
    model: Option<String>,
}

impl Default for ClaudeBackend {
    fn default() -> Self {
        Self {
            tool_buffer: Mutex::new(None),
            ci_fix_max_turns: None,
            binary: "claude".to_string(),
            model: None,
        }
    }
}

impl ClaudeBackend {
    pub(crate) fn new(
        ci_fix_max_turns: Option<u32>,
        binary: Option<String>,
        model: Option<String>,
    ) -> Self {
        Self {
            tool_buffer: Mutex::new(None),
            ci_fix_max_turns,
            binary: binary.unwrap_or_else(|| "claude".to_string()),
            model,
        }
    }

    /// Returns a command pre-configured with the flags common to all
    /// non-interactive Claude invocations (print, text output, no permissions
    /// prompt, piped stdio). Callers add turn limits and the prompt argument.
    fn base_noninteractive_cmd(&self, worktree_path: &Path) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--print")
            .arg("--output-format")
            .arg("text")
            .arg("--dangerously-skip-permissions");
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        cmd.current_dir(worktree_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        cmd
    }

    /// Map a `ClaudeEvent` to an `AgentEvent`, using internal state to buffer
    /// tool invocations until their input JSON is complete.
    fn map_event(&self, event: &ClaudeEvent) -> Option<AgentEvent> {
        match event {
            ClaudeEvent::MessageStart { message } => {
                let agent_usage = message.usage.as_ref().map(|u| AgentTokenUsage {
                    input_tokens: u.input_tokens,
                    cache_creation_input_tokens: u.cache_creation_input_tokens,
                    cache_read_input_tokens: u.cache_read_input_tokens,
                    ..Default::default()
                });
                Some(AgentEvent::Started { usage: agent_usage })
            }

            ClaudeEvent::ContentBlockStart { content_block, .. } => match content_block {
                ContentBlock::ToolUse { name, id } => {
                    // Buffer the tool — don't emit yet. We'll emit on ContentBlockStop
                    // once we have the full input JSON for a meaningful summary.
                    let mut buf = self.tool_buffer.lock().unwrap_or_else(|e| e.into_inner());
                    *buf = Some(ToolBuffer {
                        tool_name: name.clone(),
                        tool_use_id: id.clone(),
                        input_json: String::new(),
                    });
                    None
                }
                ContentBlock::Text { .. } => None,
                ContentBlock::Unknown => None,
            },

            ClaudeEvent::ContentBlockDelta { delta, .. } => match delta {
                ContentDelta::TextDelta { text } => {
                    Some(AgentEvent::TextDelta { text: text.clone() })
                }
                ContentDelta::InputJsonDelta { partial_json } => {
                    // Accumulate into the tool buffer
                    let mut buf = self.tool_buffer.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref mut tb) = *buf {
                        tb.input_json.push_str(partial_json);
                    }
                    None
                }
                ContentDelta::Unknown => None,
            },

            ClaudeEvent::ContentBlockStop { .. } => {
                // If we have a buffered tool, emit it now with a formatted summary
                let mut buf = self.tool_buffer.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tb) = buf.take() {
                    let summary = format_tool_summary(&tb.tool_name, &tb.input_json);
                    Some(AgentEvent::ToolUse {
                        tool_name: tb.tool_name,
                        tool_use_id: tb.tool_use_id,
                        input_summary: Some(summary),
                    })
                } else {
                    // Text block ended — no event needed (text was already emitted via TextDelta)
                    None
                }
            }

            ClaudeEvent::MessageDelta { delta, usage } => {
                let agent_usage = usage.as_ref().map(|u| AgentTokenUsage {
                    output_tokens: u.output_tokens,
                    ..Default::default()
                });
                Some(AgentEvent::MessageComplete {
                    stop_reason: delta.stop_reason.clone(),
                    usage: agent_usage,
                })
            }

            ClaudeEvent::MessageStop => Some(AgentEvent::MessageComplete {
                stop_reason: None,
                usage: None,
            }),

            ClaudeEvent::Error { error } => Some(AgentEvent::Error {
                message: error.message.clone(),
            }),

            ClaudeEvent::Ping => Some(AgentEvent::Ping),
        }
    }
}

impl AgentBackend for ClaudeBackend {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn install_url(&self) -> Option<&'static str> {
        Some("https://claude.com/claude-code")
    }

    fn yolo_args(&self) -> Vec<&'static str> {
        vec!["--dangerously-skip-permissions"]
    }

    fn process_names(&self) -> &[&str] {
        &["claude"]
    }

    fn binary(&self) -> &str {
        &self.binary
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Claude Code reports usage limits in its final `result` record
    /// (`"is_error": true`, message in `result`) and in a synthetic assistant
    /// message (`"model": "<synthetic>"`), neither of which maps to
    /// `AgentEvent::Error`.
    ///
    /// An error `result` can also carry the model's last prose, which may
    /// discuss usage limits without hitting one. Claude Code's limit notices
    /// are a single short line, so longer or multi-line results are skipped.
    fn quota_error_text(&self, line: &str) -> Option<String> {
        /// Longest error `result` treated as a possible limit notice.
        const MAX_NOTICE_LEN: usize = 300;
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        match value.get("type").and_then(|t| t.as_str())? {
            "result" if value.get("is_error").and_then(|e| e.as_bool()) == Some(true) => {
                let text = value.get("result")?.as_str()?.trim();
                (text.len() <= MAX_NOTICE_LEN && !text.contains('\n')).then(|| text.to_string())
            }
            "assistant" => {
                let message = value.get("message")?;
                if message.get("model").and_then(|m| m.as_str()) != Some("<synthetic>") {
                    return None;
                }
                let text: Vec<&str> = message
                    .get("content")?
                    .as_array()?
                    .iter()
                    .filter(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                    .collect();
                (!text.is_empty()).then(|| text.join("\n"))
            }
            _ => None,
        }
    }

    /// Claude Code writes a `rate_limit_event` before the limit message:
    ///
    /// ```json
    /// {"type":"rate_limit_event","rate_limit_info":{"status":"rejected",
    ///  "resetsAt":1797998041,"rateLimitType":"seven_day_opus","isUsingOverage":false}}
    /// ```
    ///
    /// For limit types whose scope isn't known, only the reset time is used,
    /// and the message text says what is limited. A transient 429 is also `rejected` but has no
    /// `rateLimitType`. With `isUsingOverage` the request goes through on
    /// paid extra usage, so it counts as served, like `allowed`.
    fn quota_limit(&self, line: &str) -> Option<LimitReport> {
        if !line.contains("rate_limit_event") {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        if value.get("type")?.as_str()? != "rate_limit_event" {
            return None;
        }
        let info = value.get("rate_limit_info")?;
        let limit_type = info.get("rateLimitType")?.as_str()?;
        let on_extra_usage = info.get("isUsingOverage").and_then(|v| v.as_bool()) == Some(true);
        match info.get("status")?.as_str()? {
            "rejected" if !on_extra_usage => {}
            "rejected" | "allowed" | "allowed_warning" => {
                return Some(LimitReport::Served(limit_type.to_string()));
            }
            _ => return None,
        }
        let resets_at = info.get("resetsAt").and_then(|v| v.as_i64());
        let now = chrono::Utc::now();
        let model = match limit_type {
            "five_hour" | "seven_day" => None,
            "seven_day_opus" => Some("opus"),
            "seven_day_sonnet" => Some("sonnet"),
            // E.g. `seven_day_overage_included`, shown as "your Fable limit".
            _ => {
                return Some(LimitReport::Unscoped {
                    limit_type: limit_type.to_string(),
                    reset_at: crate::agent_quota::plausible_reset(resets_at?, now)?,
                });
            }
        };
        Some(LimitReport::Exhausted(QuotaExhausted::structured(
            limit_type,
            model,
            resets_at,
            format!("Claude usage limit reached ({limit_type})"),
            now,
        )))
    }

    fn build_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        claude_runner::build_claude_command(
            &self.binary,
            worktree_path,
            session_id,
            prompt,
            github_host,
            self.model.as_deref(),
        )
    }

    fn parse_events(&self, line: &str) -> Vec<AgentEvent> {
        let stream_outputs = stream::parse_line(line.trim());
        stream_outputs
            .into_iter()
            .filter_map(|output| match output {
                StreamOutput::Event(ref claude_event) => self.map_event(claude_event),
                StreamOutput::ToolResult(ref tool_result) => {
                    let content = match &tool_result.content {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    Some(AgentEvent::ToolResult {
                        tool_use_id: tool_result.tool_use_id.clone(),
                        content,
                        is_error: tool_result.is_error,
                    })
                }
            })
            .collect()
    }

    /// Claude Code marks subagent lines with `parent_tool_use_id`, and lists
    /// every live background task in `background_tasks_changed` each time the
    /// set changes.
    fn line_scope(&self, line: &str) -> LineScope {
        if !line.contains("parent_tool_use_id") && !line.contains("background_tasks_changed") {
            return LineScope::default();
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return LineScope::default();
        };
        let text = |value: &serde_json::Value, key: &str| {
            value.get(key).and_then(|v| v.as_str()).map(str::to_string)
        };
        let background_agents = (text(&value, "subtype").as_deref()
            == Some("background_tasks_changed"))
        .then(|| value.get("tasks").and_then(|t| t.as_array()))
        .flatten()
        .map(|tasks| {
            // Background shells are `local_bash`; their work shows up in the
            // process tree.
            tasks
                .iter()
                .any(|task| text(task, "task_type").is_some_and(|t| t.ends_with("_agent")))
        });
        LineScope {
            subagent: text(&value, "parent_tool_use_id"),
            background_agents,
        }
    }

    fn build_resume_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        prompt: &str,
        github_host: &str,
    ) -> Option<TokioCommand> {
        Some(claude_runner::build_claude_resume_command(
            &self.binary,
            worktree_path,
            session_id,
            prompt,
            github_host,
            self.model.as_deref(),
        ))
    }

    fn build_interactive_resume_command(
        &self,
        worktree_path: &Path,
        session_id: &Uuid,
        github_host: &str,
    ) -> Option<TokioCommand> {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--resume").arg(session_id.to_string());
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        cmd.current_dir(worktree_path)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .env("GH_HOST", crate::github::gh_endpoint(github_host))
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        Some(cmd)
    }

    fn build_interactive_command(
        &self,
        cwd: &Path,
        system_prompt: &str,
        initial_prompt: Option<&str>,
        github_host: Option<&str>,
    ) -> Option<TokioCommand> {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--system-prompt").arg(system_prompt);
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        if let Some(prompt) = initial_prompt {
            // Argument terminator so prompts like "-h" aren't parsed as flags.
            cmd.arg("--").arg(prompt);
        }
        cmd.current_dir(cwd)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            // Same scrub as build_interactive_resume_command: a user-facing
            // session must not inherit the gru->worker handshake vars, or a
            // `gru do` launched from inside it would defer gru:failed
            // labeling to a retry queue that isn't watching it.
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        if let Some(host) = github_host {
            cmd.env("GH_HOST", crate::github::gh_endpoint(host));
        }
        Some(cmd)
    }

    fn build_oneshot_command(
        &self,
        worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        let mut cmd = self.base_noninteractive_cmd(worktree_path);
        cmd.arg("--max-turns")
            .arg("1")
            .arg(prompt_arg)
            .env("GH_HOST", crate::github::gh_endpoint(github_host));
        cmd
    }

    /// No built-in tools (`--tools ""`) and no `--dangerously-skip-permissions`,
    /// so untrusted PR content can't reach Bash or any other tool.
    fn build_judge_command(
        &self,
        _worktree_path: &Path,
        prompt_arg: &str,
        github_host: &str,
    ) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--print")
            .arg("--output-format")
            .arg("text")
            .arg("--tools")
            .arg("")
            // Hooks, MCP servers, and skills from the judged repo's checkout
            // aren't "tools" and would still load; only user settings apply.
            .arg("--setting-sources")
            .arg("user")
            // User-level hooks run independently of `--tools`.
            .arg("--settings")
            .arg(r#"{"disableAllHooks":true}"#)
            .arg("--strict-mcp-config")
            .arg("--disable-slash-commands");
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        cmd.arg("--max-turns")
            .arg("1")
            .arg(prompt_arg)
            // Not the judged checkout: its CLAUDE.md is attacker-controlled
            // on a fork PR and would otherwise be loaded as context.
            .current_dir(crate::agent::judge_scratch_dir())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV)
            .env("GH_HOST", crate::github::gh_endpoint(github_host));
        cmd
    }

    fn build_ci_fix_command(
        &self,
        worktree_path: &Path,
        prompt: &str,
        github_host: &str,
    ) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.binary);
        cmd.arg("--print")
            .arg("--verbose")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--include-partial-messages")
            .arg("--dangerously-skip-permissions");
        if let Some(max_turns) = self.ci_fix_max_turns {
            cmd.arg("--max-turns").arg(max_turns.to_string());
        }
        if let Some(model) = &self.model {
            cmd.arg("--model").arg(model);
        }
        cmd.arg(prompt)
            .current_dir(worktree_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .env("GH_HOST", crate::github::gh_endpoint(github_host))
            .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
            .env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        cmd
    }
}

// ---------------------------------------------------------------------------
// Tool input formatting (Claude-specific tool schemas)
// ---------------------------------------------------------------------------

/// Formats a human-readable summary of a tool call from its name and input JSON.
fn format_tool_summary(tool_name: &str, input_json: &str) -> String {
    let input: serde_json::Value = match serde_json::from_str(input_json) {
        Ok(v) => v,
        Err(_) => return format!("Tool: {}", tool_name),
    };

    match tool_name {
        "Bash" => {
            if let Some(command) = input.get("command").and_then(|c| c.as_str()) {
                let truncated = truncate_string(command, 60);
                format!("Run: {}", truncated)
            } else {
                "Run: bash command".to_string()
            }
        }
        "Read" => {
            if let Some(file_path) = input.get("file_path").and_then(|f| f.as_str()) {
                format!("Read: {}", shorten_path(file_path))
            } else {
                "Read: file".to_string()
            }
        }
        "Write" => {
            if let Some(file_path) = input.get("file_path").and_then(|f| f.as_str()) {
                format!("Write: {}", shorten_path(file_path))
            } else {
                "Write: file".to_string()
            }
        }
        "Edit" => {
            if let Some(file_path) = input.get("file_path").and_then(|f| f.as_str()) {
                format!("Edit: {}", shorten_path(file_path))
            } else {
                "Edit: file".to_string()
            }
        }
        "Grep" => {
            if let Some(pattern) = input.get("pattern").and_then(|p| p.as_str()) {
                let truncated = truncate_string(pattern, 40);
                format!("Search: {}", truncated)
            } else {
                "Search: pattern".to_string()
            }
        }
        "Glob" => {
            if let Some(pattern) = input.get("pattern").and_then(|p| p.as_str()) {
                let truncated = truncate_string(pattern, 40);
                format!("Find: {}", truncated)
            } else {
                "Find: files".to_string()
            }
        }
        "Task" | "Agent" => {
            if let Some(description) = input.get("description").and_then(|d| d.as_str()) {
                let truncated = truncate_string(description, 50);
                format!("Task: {}", truncated)
            } else {
                "Task: running agent".to_string()
            }
        }
        "TodoWrite" => "Update todos".to_string(),
        "AskUserQuestion" => "Asking question...".to_string(),
        _ => format!("Tool: {}", tool_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> ClaudeBackend {
        ClaudeBackend::default()
    }

    /// Assert that parse_events returns exactly one event and return it.
    fn single(events: Vec<AgentEvent>) -> AgentEvent {
        assert_eq!(
            events.len(),
            1,
            "expected exactly one event, got {}",
            events.len()
        );
        events.into_iter().next().unwrap()
    }

    #[test]
    fn test_name() {
        assert_eq!(backend().name(), "claude-code");
    }

    #[test]
    fn test_yolo_args() {
        assert_eq!(
            backend().yolo_args(),
            vec!["--dangerously-skip-permissions"]
        );
    }

    #[test]
    fn test_build_command_produces_expected_args() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();
        let cmd = b.build_command(&path, &session_id, "fix the bug", "github.com");
        let inner = cmd.as_std();

        assert_eq!(inner.get_program(), "claude");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--print".as_ref()));
        assert!(args.contains(&"--verbose".as_ref()));
        assert!(args.contains(&"--session-id".as_ref()));
        assert!(args.contains(&"--output-format".as_ref()));
        assert!(args.contains(&"stream-json".as_ref()));
        assert!(args.contains(&"--include-partial-messages".as_ref()));
        assert!(args.contains(&"--dangerously-skip-permissions".as_ref()));
        assert!(args.contains(&"fix the bug".as_ref()));
        assert_eq!(*args.last().unwrap(), std::ffi::OsStr::new("fix the bug"));
        assert!(!args.contains(&"--resume".as_ref()));

        // Verify GH_HOST is set
        let envs: Vec<_> = inner.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == "GH_HOST" && *v == Some("github.com".as_ref())),
            "GH_HOST should be set on the command"
        );
    }

    #[test]
    fn test_build_command_sets_ghe_host() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();
        let cmd = b.build_command(&path, &session_id, "fix the bug", "github.example.com");
        let inner = cmd.as_std();

        let envs: Vec<_> = inner.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == "GH_HOST" && *v == Some("github.example.com".as_ref())),
            "GH_HOST should be set to the GHE host"
        );
    }

    #[test]
    fn test_build_command_sets_ported_gh_host() {
        // A host no other test uses: the endpoint table is process-wide.
        let host = "ported-claude-backend.ghe.test";
        let mut config = crate::config::LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            crate::config::GhHostConfig {
                host: host.to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        let registry = crate::config::HostRegistry::from_config(&config);
        crate::github::record_gh_endpoint_from_remote(
            &format!("https://{host}:8443/owner/repo.git"),
            &registry,
        );

        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let cmd = b.build_command(&path, &Uuid::nil(), "fix the bug", host);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.iter().any(|(k, v)| *k == "GH_HOST"
                && *v == Some("ported-claude-backend.ghe.test:8443".as_ref())),
            "GH_HOST should carry the learned port: {envs:?}"
        );
    }

    #[test]
    fn test_build_resume_command_uses_resume_flag() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();
        let cmd = b
            .build_resume_command(&path, &session_id, "continue", "github.com")
            .expect("resume should be supported");
        let inner = cmd.as_std();

        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--resume".as_ref()));
        assert!(!args.contains(&"--session-id".as_ref()));
    }

    #[test]
    fn test_resume_is_supported() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp");
        let id = Uuid::nil();
        assert!(b
            .build_resume_command(&path, &id, "p", "github.com")
            .is_some());
    }

    #[test]
    fn test_build_interactive_resume_command() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();
        let cmd = b
            .build_interactive_resume_command(&path, &session_id, "github.com")
            .expect("interactive resume should be supported");
        let inner = cmd.as_std();

        assert_eq!(inner.get_program(), "claude");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--resume".as_ref()));
        assert!(args.contains(&session_id.to_string().as_ref()));
        // Interactive mode should NOT have --print or --output-format
        assert!(!args.contains(&"--print".as_ref()));
        assert!(!args.contains(&"--output-format".as_ref()));
        assert!(!args.contains(&"stream-json".as_ref()));
    }

    #[test]
    fn test_build_interactive_command_sets_gh_host() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/project");
        let cmd = b
            .build_interactive_command(&path, "sys", None, Some("ghe.example.com"))
            .expect("claude supports interactive sessions");
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == "GH_HOST" && *v == Some("ghe.example.com".as_ref())));
    }

    #[test]
    fn test_build_interactive_command_without_host_leaves_gh_host_unset() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/project");
        let cmd = b
            .build_interactive_command(&path, "sys", None, None)
            .expect("claude supports interactive sessions");
        // Not even as a removal: an unresolved host must leave whatever the
        // user's environment already says alone.
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(!envs.iter().any(|(k, _)| *k == "GH_HOST"));
    }

    #[test]
    fn test_build_interactive_command_shape() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/project");
        let cmd = b
            .build_interactive_command(&path, "you are a PM", None, None)
            .expect("claude supports interactive sessions");
        let inner = cmd.as_std();

        assert_eq!(inner.get_program(), "claude");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert_eq!(args, vec!["--system-prompt", "you are a PM"]);
        // Interactive mode must not request headless/streaming output.
        assert!(!args.contains(&"--print".as_ref()));
        assert!(!args.contains(&"--output-format".as_ref()));
        assert!(!args.contains(&"stream-json".as_ref()));
        assert_eq!(inner.get_current_dir(), Some(path.as_path()));

        // The gru->worker handshake vars must not leak into a user-facing
        // session; env_remove surfaces as (key, None) in get_envs().
        let envs: Vec<_> = inner.get_envs().collect();
        for key in [
            crate::labels::GRU_RETRY_PARENT_ENV,
            crate::labels::GRU_CONFIG_PATH_ENV,
        ] {
            assert!(
                envs.iter().any(|(k, v)| *k == key && v.is_none()),
                "{key} should be removed"
            );
        }
    }

    #[test]
    fn test_build_judge_command_disables_tools_and_permission_bypass() {
        let b = ClaudeBackend::new(None, None, None);
        let cmd = b.build_judge_command(std::path::Path::new("/tmp/w"), "-", "github.com");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let i = args.iter().position(|a| a == "--tools").expect("--tools");
        assert_eq!(
            args[i + 1],
            "",
            "--tools must be empty to disable all tools"
        );
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(args.windows(2).any(|w| w == ["--setting-sources", "user"]));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--settings", r#"{"disableAllHooks":true}"#]));
        assert!(args.windows(2).any(|w| w == ["--max-turns", "1"]));
        assert_eq!(args.last().unwrap(), "-");
        let cwd = cmd.as_std().get_current_dir().expect("cwd");
        assert_ne!(cwd, std::path::Path::new("/tmp/w"));
        assert_eq!(std::fs::read_dir(cwd).unwrap().count(), 0);
        assert!(cmd
            .as_std()
            .get_envs()
            .any(|(k, v)| k == "GH_HOST" && v.is_some()));
    }

    #[test]
    fn test_build_interactive_command_initial_prompt_after_terminator() {
        let b = ClaudeBackend::new(None, None, Some("claude-opus-5-5".to_string()));
        let path = std::path::PathBuf::from("/tmp/project");
        let cmd = b
            .build_interactive_command(&path, "sys", Some("-h"), None)
            .unwrap();
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--system-prompt",
                "sys",
                "--model",
                "claude-opus-5-5",
                "--",
                "-h"
            ]
        );
    }

    #[test]
    fn test_build_oneshot_command_produces_expected_args() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let cmd = b.build_oneshot_command(&path, "fix the tests", "github.com");
        let inner = cmd.as_std();

        assert_eq!(inner.get_program(), "claude");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--print".as_ref()));
        assert!(args.contains(&"--output-format".as_ref()));
        assert!(args.contains(&"text".as_ref()));
        assert!(args.contains(&"--max-turns".as_ref()));
        assert!(args.contains(&"1".as_ref()));
        assert!(args.contains(&"--dangerously-skip-permissions".as_ref()));
        assert!(args.contains(&"fix the tests".as_ref()));
        // Should NOT have session-id, verbose, or stream-json
        assert!(!args.contains(&"--session-id".as_ref()));
        assert!(!args.contains(&"--verbose".as_ref()));
        assert!(!args.contains(&"stream-json".as_ref()));

        let envs: Vec<_> = inner.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(k, v)| *k == "GH_HOST" && *v == Some("github.com".as_ref())),
            "GH_HOST should be set on the oneshot command"
        );
    }

    #[test]
    fn test_build_ci_fix_command_produces_expected_args() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let cmd = b.build_ci_fix_command(&path, "fix the CI", "github.com");
        let inner = cmd.as_std();

        assert_eq!(inner.get_program(), "claude");
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--print".as_ref()));
        assert!(args.contains(&"--verbose".as_ref()));
        assert!(args.contains(&"--output-format".as_ref()));
        assert!(args.contains(&"stream-json".as_ref()));
        assert!(args.contains(&"--include-partial-messages".as_ref()));
        assert!(args.contains(&"--dangerously-skip-permissions".as_ref()));
        assert!(args.contains(&"fix the CI".as_ref()));
        // Should NOT have session-id; max-turns absent when ci_fix_max_turns is None
        assert!(!args.contains(&"--session-id".as_ref()));
        assert!(!args.contains(&"--max-turns".as_ref()));
        // Should NOT use text output format
        assert!(!args.contains(&"text".as_ref()));
        // GH_HOST should be set
        let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = inner.get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == "GH_HOST" && v.map(|v| v == "github.com").unwrap_or(false)));
    }

    #[test]
    fn test_build_ci_fix_command_applies_max_turns() {
        let b = ClaudeBackend::new(Some(10), None, None);
        let path = std::path::PathBuf::from("/tmp/worktree");
        let cmd = b.build_ci_fix_command(&path, "fix the CI", "github.com");
        let inner = cmd.as_std();

        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--max-turns".as_ref()));
        assert!(args.contains(&"10".as_ref()));
    }

    #[test]
    fn test_binary_override_used_for_all_commands() {
        let b = ClaudeBackend::new(None, Some("/opt/tools/claude".to_string()), None);
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();

        assert_eq!(
            b.build_command(&path, &session_id, "p", "github.com")
                .as_std()
                .get_program(),
            "/opt/tools/claude"
        );
        assert_eq!(
            b.build_resume_command(&path, &session_id, "p", "github.com")
                .unwrap()
                .as_std()
                .get_program(),
            "/opt/tools/claude"
        );
        assert_eq!(
            b.build_interactive_resume_command(&path, &session_id, "github.com")
                .unwrap()
                .as_std()
                .get_program(),
            "/opt/tools/claude"
        );
        assert_eq!(
            b.build_oneshot_command(&path, "p", "github.com")
                .as_std()
                .get_program(),
            "/opt/tools/claude"
        );
        assert_eq!(
            b.build_ci_fix_command(&path, "p", "github.com")
                .as_std()
                .get_program(),
            "/opt/tools/claude"
        );
    }

    #[test]
    fn test_model_override_applied_to_all_commands() {
        let b = ClaudeBackend::new(None, None, Some("claude-opus-5-5".to_string()));
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();

        let assert_has_model = |cmd: &TokioCommand| {
            let args: Vec<&std::ffi::OsStr> = cmd.as_std().get_args().collect();
            assert!(args.contains(&"--model".as_ref()));
            assert!(args.contains(&"claude-opus-5-5".as_ref()));
        };

        assert_has_model(&b.build_command(&path, &session_id, "p", "github.com"));
        assert_has_model(
            &b.build_resume_command(&path, &session_id, "p", "github.com")
                .unwrap(),
        );
        assert_has_model(
            &b.build_interactive_resume_command(&path, &session_id, "github.com")
                .unwrap(),
        );
        assert_has_model(&b.build_oneshot_command(&path, "p", "github.com"));
        assert_has_model(&b.build_ci_fix_command(&path, "p", "github.com"));
    }

    #[test]
    fn test_no_model_override_omits_flag() {
        let b = backend();
        let path = std::path::PathBuf::from("/tmp/worktree");
        let session_id = Uuid::nil();
        let cmd = b.build_command(&path, &session_id, "p", "github.com");
        let args: Vec<&std::ffi::OsStr> = cmd.as_std().get_args().collect();
        assert!(!args.contains(&"--model".as_ref()));
    }

    // ---- parse_event tests ----

    #[test]
    fn test_parse_event_message_start() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}}"#;
        let event = single(b.parse_events(line));
        assert!(matches!(event, AgentEvent::Started { usage: None }));
    }

    #[test]
    fn test_parse_event_tool_use_buffered_until_stop() {
        let b = backend();

        // ContentBlockStart(ToolUse) should NOT emit — it buffers
        let start_line = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"Bash","id":"toolu_1"}}}"#;
        assert!(b.parse_events(start_line).is_empty());

        // InputJsonDelta should accumulate
        let delta_line = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"git status\"}"}}}"#;
        assert!(b.parse_events(delta_line).is_empty());

        // ContentBlockStop should emit ToolUse with summary
        let stop_line =
            r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
        let event = single(b.parse_events(stop_line));
        match event {
            AgentEvent::ToolUse {
                tool_name,
                tool_use_id,
                input_summary,
            } => {
                assert_eq!(tool_name, "Bash");
                assert_eq!(tool_use_id, "toolu_1");
                assert_eq!(input_summary, Some("Run: git status".to_string()));
            }
            other => panic!("Expected ToolUse, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_event_tool_use_multi_delta() {
        let b = backend();

        let start = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"Read","id":"toolu_2"}}}"#;
        assert!(b.parse_events(start).is_empty());

        // Two partial JSON deltas
        let delta1 = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\""}}}"#;
        assert!(b.parse_events(delta1).is_empty());

        let delta2 = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"src/main.rs\"}"}}}"#;
        assert!(b.parse_events(delta2).is_empty());

        let stop = r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
        let event = single(b.parse_events(stop));
        match event {
            AgentEvent::ToolUse { input_summary, .. } => {
                assert_eq!(input_summary, Some("Read: src/main.rs".to_string()));
            }
            other => panic!("Expected ToolUse, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_event_text_delta() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello world"}}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::TextDelta {
                text: "Hello world".to_string(),
            }
        );
    }

    #[test]
    fn test_parse_event_text_block_stop_returns_none() {
        let b = backend();
        // ContentBlockStop with no buffered tool = text block end = None
        let line = r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
        assert!(b.parse_events(line).is_empty());
    }

    #[test]
    fn test_parse_event_message_delta() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}}"#;
        let event = single(b.parse_events(line));
        match event {
            AgentEvent::MessageComplete { stop_reason, usage } => {
                assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(usage.unwrap().output_tokens, 42);
            }
            other => panic!("Expected MessageComplete, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_event_message_delta_no_usage() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"}}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: None,
            }
        );
    }

    #[test]
    fn test_parse_event_error() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"error","error":{"type":"api_error","message":"rate limited"}}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::Error {
                message: "rate limited".to_string(),
            }
        );
    }

    #[test]
    fn test_parse_event_ping() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"ping"}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(event, AgentEvent::Ping);
    }

    #[test]
    fn test_parse_event_tool_result_from_verbose() {
        let b = backend();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_123","content":"file contents","is_error":false}]}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::ToolResult {
                tool_use_id: "toolu_123".to_string(),
                content: "file contents".to_string(),
                is_error: false,
            }
        );
    }

    #[test]
    fn test_parse_event_tool_result_error() {
        let b = backend();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_456","content":"command not found","is_error":true}]}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::ToolResult {
                tool_use_id: "toolu_456".to_string(),
                content: "command not found".to_string(),
                is_error: true,
            }
        );
    }

    #[test]
    fn test_parse_events_multiple_tool_results() {
        let b = backend();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"output A","is_error":false},{"type":"tool_result","tool_use_id":"toolu_2","content":"output B","is_error":true}]}}"#;
        let events = b.parse_events(line);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            AgentEvent::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: "output A".to_string(),
                is_error: false,
            }
        );
        assert_eq!(
            events[1],
            AgentEvent::ToolResult {
                tool_use_id: "toolu_2".to_string(),
                content: "output B".to_string(),
                is_error: true,
            }
        );
    }

    #[test]
    fn test_parse_event_raw_line_returns_none() {
        let b = backend();
        assert!(b.parse_events("some random output").is_empty());
    }

    #[test]
    fn test_parse_event_empty_line_returns_none() {
        let b = backend();
        assert!(b.parse_events("").is_empty());
        assert!(b.parse_events("   ").is_empty());
    }

    #[test]
    fn test_parse_event_message_stop_produces_completion() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"message_stop"}}"#;
        let event = single(b.parse_events(line));
        assert_eq!(
            event,
            AgentEvent::MessageComplete {
                stop_reason: None,
                usage: None,
            }
        );
    }

    #[test]
    fn test_parse_event_text_content_block_start_returns_none() {
        let b = backend();
        let line = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#;
        assert!(b.parse_events(line).is_empty());
    }

    #[test]
    fn test_parse_event_tool_names_preserved() {
        let b = backend();
        for tool in &["Bash", "Read", "Write", "Edit", "Glob", "Grep", "Agent"] {
            // Start tool block
            let start = format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","name":"{}","id":"t1"}}}}}}"#,
                tool
            );
            assert!(b.parse_events(&start).is_empty()); // buffered

            // Stop block — emits ToolUse
            let stop = r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
            let event = single(b.parse_events(stop));
            match event {
                AgentEvent::ToolUse { tool_name, .. } => {
                    assert_eq!(tool_name, *tool);
                }
                other => panic!("Expected ToolUse for {}, got {:?}", tool, other),
            }
        }
    }

    // ---- format_tool_summary tests ----

    #[test]
    fn test_format_tool_summary_bash() {
        let result = format_tool_summary("Bash", r#"{"command":"git status"}"#);
        assert_eq!(result, "Run: git status");
    }

    #[test]
    fn test_format_tool_summary_bash_long() {
        let result = format_tool_summary(
            "Bash",
            r#"{"command":"git commit -m 'This is a very long commit message that should be truncated'"}"#,
        );
        assert!(result.starts_with("Run: git commit"));
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_format_tool_summary_read() {
        let result = format_tool_summary("Read", r#"{"file_path":"src/main.rs"}"#);
        assert_eq!(result, "Read: src/main.rs");
    }

    #[test]
    fn test_format_tool_summary_edit_long_path() {
        let result = format_tool_summary(
            "Edit",
            r#"{"file_path":"/Users/test/projects/gru/src/commands/fix.rs"}"#,
        );
        assert_eq!(result, "Edit: .../src/commands/fix.rs");
    }

    #[test]
    fn test_format_tool_summary_grep() {
        let result = format_tool_summary("Grep", r#"{"pattern":"TODO"}"#);
        assert_eq!(result, "Search: TODO");
    }

    #[test]
    fn test_format_tool_summary_unknown_tool() {
        let result = format_tool_summary("CustomTool", r#"{"foo":"bar"}"#);
        assert_eq!(result, "Tool: CustomTool");
    }

    #[test]
    fn test_format_tool_summary_invalid_json() {
        let result = format_tool_summary("Bash", "not valid json");
        assert_eq!(result, "Tool: Bash");
    }

    #[test]
    fn test_quota_error_text_from_error_result() {
        let b = backend();
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached|1760000000","session_id":"x"}"#;
        let text = b.quota_error_text(line).expect("error result text");
        assert_eq!(text, "Claude AI usage limit reached|1760000000");
        assert!(crate::agent_quota::detect_quota_text(&text).is_some());
    }

    #[test]
    fn test_quota_error_text_from_synthetic_assistant_message() {
        let b = backend();
        let line = r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"5-hour limit reached ∙ resets 3pm"}]}}"#;
        let text = b.quota_error_text(line).expect("synthetic text");
        let hit = crate::agent_quota::detect_quota_text(&text).expect("quota");
        assert!(hit.reset_at.is_some());
    }

    /// Records Claude Code 2.1.352 writes to stdout when the 5-hour quota is
    /// exhausted (captured with `--output-format stream-json`; usage and ID
    /// fields trimmed).
    #[test]
    fn test_quota_error_text_from_five_hour_limit_records() {
        use chrono::{Local, TimeZone};
        // A fixed date, so the test can't land on a daylight-saving gap.
        let local = |h, m| Local.with_ymd_and_hms(2026, 6, 15, h, m, 0).unwrap();
        let b = backend();
        let msg = "You've hit your 5-hour limit · resets 3:40am (America/New_York)";
        let assistant = r#"{"type":"assistant","message":{"id":"m","model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","stop_sequence":"","type":"message","content":[{"type":"text","text":"You've hit your 5-hour limit · resets 3:40am (America/New_York)"}]},"parent_tool_use_id":null,"session_id":"s","error":"rate_limit","is_api_error_message":true,"api_error_status":429,"api_error":"usage_limit_reached"}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":true,"num_turns":1,"terminal_reason":"api_error","api_error_status":429,"api_error":"usage_limit_reached","result":"You've hit your 5-hour limit · resets 3:40am (America/New_York)","session_id":"s"}"#;
        for line in [assistant, result] {
            let text = b.quota_error_text(line).expect("limit text");
            assert_eq!(text, msg);
            let hit = crate::agent_quota::detect_quota_text_at(&text, local(1, 0)).expect("quota");
            assert_eq!(hit.reset_at, Some(local(3, 40).to_utc()));
        }
    }

    #[test]
    fn test_quota_limit_from_rate_limit_events() {
        let b = backend();
        let resets_at = chrono::Utc::now().timestamp() + 3600;
        let event = |status: &str, limit: &str, overage: bool| {
            b.quota_limit(&format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":{resets_at},"rateLimitType":"{limit}","isUsingOverage":{overage}}}}}"#
            ))
        };
        for (limit, model) in [
            ("five_hour", None),
            ("seven_day", None),
            ("seven_day_opus", Some("opus")),
            ("seven_day_sonnet", Some("sonnet")),
        ] {
            let Some(LimitReport::Exhausted(hit)) = event("rejected", limit, false) else {
                panic!("{limit}");
            };
            assert_eq!(hit.model.as_deref(), model, "{limit}");
            assert_eq!(hit.reset_at.map(|t| t.timestamp()), Some(resets_at));
        }
        // Not exhausted, or still served on paid extra usage.
        for (status, overage) in [
            ("allowed", false),
            ("allowed_warning", false),
            ("rejected", true),
        ] {
            let served = LimitReport::Served("five_hour".to_string());
            assert_eq!(event(status, "five_hour", overage), Some(served));
        }
        // The type doesn't say what is limited, but its reset time counts.
        let Some(LimitReport::Unscoped { reset_at, .. }) =
            event("rejected", "seven_day_overage_included", false)
        else {
            panic!("expected an unscoped report");
        };
        assert_eq!(reset_at.timestamp(), resets_at);
        // A transient 429 has no limit type.
        let transient = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false}}"#;
        assert!(b.quota_limit(transient).is_none());
        // The same text inside another record is not an event.
        let quoted =
            r#"{"type":"user","message":{"content":"rate_limit_event rejected five_hour"}}"#;
        assert!(b.quota_limit(quoted).is_none());
    }

    #[test]
    fn test_quota_error_text_ignores_successful_results_and_real_messages() {
        let b = backend();
        // A successful result whose text happens to mention a usage limit.
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"Added usage limit handling"}"#;
        assert!(b.quota_error_text(ok).is_none());
        // A real model turn discussing usage limits.
        let real = r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"usage limit reached"}]}}"#;
        assert!(b.quota_error_text(real).is_none());
        // Tool results never count.
        let tool = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"usage limit reached","is_error":true}]}}"#;
        assert!(b.quota_error_text(tool).is_none());
    }

    #[test]
    fn test_quota_error_text_skips_prose_in_error_results() {
        let b = backend();
        // Multi-line model prose in an error result.
        let prose = r#"{"type":"result","subtype":"success","is_error":true,"result":"Done.\n\nI added handling for when the usage limit reached message appears."}"#;
        assert!(b.quota_error_text(prose).is_none());
        // A long single-line summary.
        let long = format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"result":"usage limit reached {}"}}"#,
            "x".repeat(400)
        );
        assert!(b.quota_error_text(&long).is_none());
    }

    #[test]
    fn test_line_scope() {
        let backend = ClaudeBackend::default();
        let scope = |line: &str| backend.line_scope(line);

        let main =
            r#"{"type":"stream_event","event":{"type":"message_start"},"parent_tool_use_id":null}"#;
        assert_eq!(scope(main), LineScope::default());
        assert_eq!(scope("not json: parent_tool_use_id"), LineScope::default());

        let subagent = r#"{"type":"user","message":{"role":"user","content":[]},"parent_tool_use_id":"toolu_1"}"#;
        assert_eq!(scope(subagent).subagent.as_deref(), Some("toolu_1"));

        let tasks = |types: &[&str]| {
            let tasks: Vec<_> = types
                .iter()
                .map(|t| serde_json::json!({"task_id": "x", "task_type": t}))
                .collect();
            let line = serde_json::json!({
                "type": "system", "subtype": "background_tasks_changed", "tasks": tasks,
            });
            scope(&line.to_string()).background_agents
        };
        assert_eq!(tasks(&["local_bash", "local_agent"]), Some(true));
        assert_eq!(tasks(&["local_bash"]), Some(false));
        assert_eq!(tasks(&[]), Some(false));
    }
}
