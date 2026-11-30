# Antigravity (`agy`) Agent Backend Implementation Plan

**Status:** Ready for implementation — PR 0 live CLI capture spike complete (2026-11-29)
**Date:** 2026-11-26, revised 2026-11-29 (PR 0 verified)
**Relates to:** `plans/MULTI_AGENT_PRD.md`, `plans/PI_BACKEND_PLAN.md`, `docs/AGENTS.md`

## Summary

Add Google Antigravity CLI (`agy`, verified against v1.5.18) as a fourth `AgentBackend` alongside `claude`, `codex`, and `pi`, so Minions can run with `--agent antigravity` or `[agent] default = "antigravity"`.

### Decision: Direct CLI + `stream-json`, Not `agy acp`

Unlike Pi (`plans/PI_BACKEND_PLAN.md`), `agy` ships an ACP stdio server (`agy acp`). This plan deliberately integrates with `agy`'s native headless `--output-format stream-json` CLI rather than ACP because Gru's V1 `AgentBackend` trait is built around single-binary subprocess spawning and line-delimited JSON parsing (`src/agent_runner.rs`) with no ACP client runtime yet (ACP is slated for V2). Direct CLI integration matches `ClaudeBackend`, `CodexBackend`, and `PiBackend`, supports `gru attach` natively via `agy --conversation <id>`, and avoids introducing a new protocol stack before V2.

---

## 1. Findings from the Codebase

### `AgentBackend` Trait (`src/agent.rs:255-456`)

`AgentBackend: Send + Sync` defines **14 methods** — **9 required** (no default body) and **5 optional** (defaulted, per the convention in `docs/AGENTS.md:258`):

| Method | Location | Required? | Purpose & Notes |
|---|---|---|---|
| `name` | `src/agent.rs:257` | Required | Display name (`"antigravity"`). |
| `process_names` | `src/agent.rs:264` | Required | Process names for `gru stop`'s `pgrep -f` fallback. **Subtle coupling:** `spawn_error_context` (`src/agent.rs:223-227`) uses `process_names()[0]` as the `[agent.<key>]` config section name. See Sections 5 & 9. |
| `build_command` | `src/agent.rs:270-276` | Required | New autonomous stream-json session. Must set `GH_HOST`, `current_dir(worktree_path)`, piped stdout, and `env_remove` `GRU_RETRY_PARENT` and `GRU_CONFIG_PATH` (matching `src/claude_runner.rs:44-45`, `src/codex_backend.rs:221-222`, `src/pi_backend.rs:331-332`). |
| `parse_events` | `src/agent.rs:285` | Required | Parse one stdout line into `Vec<AgentEvent>`. Silently return `Vec::new()` on blank/non-JSON/unrecognized lines. |
| `build_resume_command` | `src/agent.rs:291-297` | Required | Autonomous resume (`Option<TokioCommand>`). Used by `gru resume`, `gru do` auto-resume, and PR review responses (`src/commands/fix/agent.rs:156-163`, `src/commands/fix/agent.rs:484-486`). |
| `build_interactive_resume_command` | `src/agent.rs:306-311` | Required | Interactive TUI resume (`Option<TokioCommand>`) for `gru attach` (`src/commands/attach.rs:167-182`). Inherited stdio, no `-p` or stream-json. |
| `build_interactive_command` | `src/agent.rs:336-342` | Required | Fresh interactive TUI session with `system_prompt` and optional `initial_prompt` (after `--`) for `gru chat`/`pm`/`tpm` (`src/commands/chat.rs:58-60`, `src/commands/pm.rs:61-70`). Return `None` if unsupported. |
| `build_oneshot_command` | `src/agent.rs:361-366` | Required | Single-turn plain-text invocation (used by `src/merge_judge.rs:828` with `prompt_arg = "-"` streaming prompt over stdin). Must support the `"-"` stdin sentinel. |
| `build_ci_fix_command` | `src/agent.rs:378-383` | Required | Stateless stream-json invocation for CI auto-fix (`src/ci.rs:963`). Must not reuse a session ID. |
| `yolo_args` | `src/agent.rs:392-394` | Optional (default `vec![]`) | Extra flags appended by `gru attach --yolo` (`src/commands/attach.rs:206-208`). |
| `install_url` | `src/agent.rs:402-404` | Optional (default `None`) | URL appended to `spawn_error_context`. |
| `final_usage` | `src/agent.rs:423-425` | Optional (default `None`) | EOF fallback called by `run_agent_with_stream_monitoring` (`src/agent_runner.rs:367-374`) if no `Finished { usage: Some(_) }` was emitted. |
| `reset_usage` | `src/agent.rs:443` | Optional (no-op) | Called unconditionally before spawning each invocation (`src/agent_runner.rs:222`) because backend instances are reused across CI-fix retries. |
| `sanitize_oneshot_output` | `src/agent.rs:453-455` | Optional (identity) | Strip launcher stdout chatter if any (used by `PiBackend`, `src/merge_judge.rs:860`). |

### `AgentEvent` & `TokenUsage` Model (`src/agent.rs:20-93, 138-150`)

- Variants: `Started { usage }`, `Thinking { text }`, `ToolUse { tool_name, tool_use_id, input_summary }`, `ToolResult { tool_use_id, content, is_error }`, `TextDelta { text }`, `MessageComplete { stop_reason, usage }`, `Finished { usage }`, `Error { message }`, `ModelInfo { provider, model }`, `Ping`.
- `TokenUsage` fields: `input_tokens: u64`, `output_tokens: u64`, `cache_creation_input_tokens: Option<u64>`, `cache_read_input_tokens: Option<u64>`, `cost: Option<f64>`.
- **Runner accounting rules (`src/agent_runner.rs:401-439`):**
  - `Started { usage }` adds `input_tokens`, cache fields, `cost` (ignores `output_tokens`).
  - `MessageComplete { usage }` adds **only** `output_tokens` (ignores `input_tokens`, cache fields, `cost`).
  - `Finished { usage }` adds **all** fields (`input_tokens`, `output_tokens`, cache fields, `cost`).
- **Phase detection coupling (`src/commands/fix/agent.rs:394-433`):** `is_edit_tool()` matches `"edit" | "write" | "notebookedit" | "file_change"` (case-insensitive) and `is_command_tool()` matches `"bash" | "command"`. `is_test_command()` strips an optional `"Run: "` prefix from `input_summary`. Antigravity tool names (e.g., `run_command`, `write_to_file`, `replace_file_content`, `write_file`, `edit_file`) will not trigger `Implementing`/`Testing` progress-comment transitions unless either normalized in the backend or added to those matchers.

### Comparison of Existing Backends

- **`ClaudeBackend` (`src/claude_backend.rs`):** Pre-assigns `--session-id <uuid>`, resumes via `--resume <uuid>`, buffers `ToolUse` JSON across `ContentBlockStart`/`InputJsonDelta`/`ContentBlockStop`, supports both `gru attach` and `gru chat`/`pm`/`tpm`, reports input usage on `Started` and output on `MessageComplete`.
- **`PiBackend` (`src/pi_backend.rs`):** Closest config/structure analogue (`binary`, `model`, `thinking` validated against `PI_THINKING_LEVELS`). Pre-assigns `--session-id <uuid>`, parses `usage` defensively via `serde_json::Value` (`src/pi_backend.rs:458-467`), accumulates per-turn input/cache/cost in `Mutex<TokenUsage>` and emits totals on `Finished` with `output_tokens: 0`, emits `ModelInfo`, supports `gru attach` and `gru chat`/`pm`/`tpm`.
- **`CodexBackend` (`src/codex_backend.rs`):** Closest behavioral analogue for session ID and interactive limits: ignores Gru's pre-generated `session_id`, returns `None` from both `build_interactive_resume_command` and `build_interactive_command`, uses `--dangerously-bypass-approvals-and-sandbox` because its sandbox blocks `~/.gru/repos/` gitdir writes and `gh` network calls (`src/codex_backend.rs:182-190`).

### Verified `agy` CLI Facts (local `agy` v1.5.18 + official CLI docs)

Live probes against `agy` v1.5.18 and official docs (`antigravity.google/docs/cli/{reference,headless}.md`) established:

- **`-p` / `--print` takes a string value**, NOT a boolean flag (`agy -p --model ... "hi"` fails with exit code 2). Passing `--print=<prompt>` avoids ambiguity when prompts start with `-` (e.g., YAML frontmatter `---` or `-h`).
- **Stdin in oneshot text mode:** `agy -p -` treats `"-"` as a literal prompt string, and `agy -p ""` exits `1` (`empty prompt`). **Passing `--input-format text` with NO `-p` flag** reads the prompt from stdin and outputs clean plain text on stdout (exit `0`).
- **`--effort`** accepts `low|medium|high|xhigh|max`.
- **`--mode`** accepts `accept-edits|auto|plan` (`"auto"` is default on v1.5.7+ where available and enables the terminal sandbox).
- **`--conversation`** (aliases `-r`, `--resume`) resumes by ID; `--continue` (`-c`) continues most recent.
- **`--print-timeout`** defaults to `0s` (waits until turn completes).
- **`--disable-slash-commands`** is **required** on headless runs: without it, prompts starting with `/` (e.g., `/help`) are intercepted by the CLI (`command_result` event, `num_turns: 0`, empty `conversation_id`) and never reach the model.
- **`--settings '{"enableTerminalSandbox":false}'`** overrides a user's global `enableTerminalSandbox: true` (or `agentMode: "auto"`) for the session only (never saved), preventing sandbox blocks on `~/.config/gh/config.yml` and external bare-repo gitdirs (`~/.gru/repos/`).
- **No `--system-prompt` flag and no system-prompt `settings.json` key exist** (verified in `agy --help` and `docs/cli/reference.md`).
- **Stderr vs stdout:** Startup/error diagnostics go to `stderr`, keeping `stdout` clean for NDJSON/text.
- **Process name & cleanup:** `/opt/homebrew/bin/agy` symlinks to `/opt/homebrew/Caskroom/antigravity-cli/<ver>/antigravity` (so `ps` `args` shows `.../antigravity`, not `agy`). The embedded language server runs in-process and shuts down cleanly on `SIGTERM` with zero orphaned child processes.

---

## 2. Event Mapping (`agy` NDJSON -> `AgentEvent`)

All event shapes below were verified live against `agy` v1.5.18 and `docs/cli/headless.md`:

| `agy` event | `step_type` / `state` / fields | Target `AgentEvent` | Status | Notes |
|---|---|---|---|---|
| `init` | `conversation_id`, `init.{cwd, tools, permission_mode, model?, agent?}` | `AgentEvent::Started { usage: None }` (+ `AgentEvent::ModelInfo { provider: None, model }` when `init.model` is present) | **Verified** | Capture `conversation_id` (UUID v4) internally (see Section 4). `init.model` is emitted only when `--model` was passed. |
| `step_update` | `step_type` in `"user_input" \| "system_message" \| "checkpoint"` | *(none — ignore display)* | **Verified** | Echo/internal steps; must not emit `TextDelta`. Still fold `step_update.usage` into `accumulated_usage` if present (`checkpoint` steps carry usage). |
| `step_update` | `step_type == "agent_response"`, `state == "ACTIVE"`, non-empty `text_delta` | `AgentEvent::TextDelta { text }` | **Verified** | Stream incremental assistant text; set `saw_text_delta = true`. Ignore empty/missing `text_delta`. |
| `step_update` | `step_type == "agent_response"`, `state == "DONE"` | `[TextDelta { text }]` (if `text_delta` non-empty) + `AgentEvent::MessageComplete { stop_reason: Some("end_turn"), usage: None }` | **Verified** | **Verified:** `DONE`'s `text_delta` is the final unstreamed chunk (NOT a repeat of prior chunks). Tool-calling turns emit `agent_response` `DONE` with no `text_delta` and only `usage`. Always fold `step_update.usage` into `accumulated_usage`; keep `MessageComplete.usage = None` so runner accounting happens once on `Finished`. |
| `step_update` | `step_type == "tool"`, `state == "ACTIVE"` (first seen for `step_index`) | `AgentEvent::ToolUse { tool_name, tool_use_id: step_index.to_string(), input_summary }` | **Verified** | Dedup via `seen_tool_steps: HashSet<u64>`. Read `tool_name` from `step_update.tool_name` (fallback `tool_info.name`) and args from `tool_info.parameters`. Format summaries: `Run: <CommandLine>`, `Read: <Path\|AbsolutePath>`, `Edit: <Path\|TargetFile>`, `Write: <Path\|TargetFile>`. |
| `step_update` | `step_type == "tool"`, `state == "DONE"` | `AgentEvent::ToolResult { tool_use_id: step_index.to_string(), content, is_error }` | **Verified** | `content` = `tool_info.output` (often omitted on `edit_file`/`write_file`, default `""`); `is_error = tool_info.error.is_some() \|\| is_nonzero_command_exit(tool_name, &content)`. Because `agy` reports non-zero shell exit codes via `state == "DONE"` with `"Command exited with code N."` in the CLI-generated header (no `tool_info.error`), checking that header (strictly before the `"Command output:"` / `"No output from the command."` delimiter so user stdout cannot spoof it) ensures `ProgressDisplay` (`src/progress.rs:196-210`) displays failed commands/tests as errors. |
| `step_update` | `step_type == "tool"`, `state == "ERROR"` | `AgentEvent::ToolResult { tool_use_id: step_index.to_string(), content, is_error: true }` | **Verified** | Tool failures (e.g., missing file) emit `state == "ERROR"` with `tool_info.error: { "type": "TOOL_ERROR", "message": "..." }`. Extract `error.message` (fallback `tool_info.output` / `"tool error"`). |
| `result` | `result.status == "SUCCESS"` | `[TextDelta { text: response }]` (only if `!saw_text_delta` & non-empty) + `AgentEvent::Finished { usage }` | **Verified** | **Critical usage rule:** `result.usage` is **cumulative across the entire conversation** (all prior turns included on `--conversation` resume). Emit `Some(accumulated_usage)` when `saw_step_usage` is true; fall back to `result.usage` **only for fresh conversations** (`!command_is_resume && !saw_nonzero_step_index && result.num_turns <= 1`). On resumed runs that end before any `step_update.usage` arrives, emit `usage: None` so prior-turn tokens are never double-counted. |
| `result` | `result.status != "SUCCESS"` (`ERROR`, `CANCELED`, `INTERRUPTED`, `INVALID`, `WAITING`, `RUNNING`) | `[AgentEvent::Error { message }, AgentEvent::Finished { usage }]` | **Verified** | Extract `message` from `result.error` (fallback `result.finished_reason` / `result.status`). Emit `Finished` using the same delta/fresh-only rule so partial usage from the current invocation is preserved (e.g., on `SIGTERM` or `--print-timeout`) without re-emitting prior-turn usage on resumed failures. |
| Unrecognized event / non-JSON (non-empty line) | — | `Vec::new()` | **Verified** | Silently skip (`command_result` if ever seen, unknown `step_type`, etc.); non-empty lines still count as liveness in `src/agent_runner.rs:333-337`. No separate top-level `error` event exists. |
| Blank / whitespace-only line | — | `Vec::new()` | **Verified** | Skipped by the runner before updating `last_event_time` (`src/agent_runner.rs:336`), so blank lines do **not** reset inactivity detection. |

### Token Usage Semantics (Verified)

Verified to the exact token across fresh and resumed (`--conversation`) multi-step runs:
- **Per-step vs cumulative:** Each `step_update.usage` is per-step; `result.usage` is cumulative across the **entire conversation** (Turn 1 `25063 in / 890 out / 60878 cache_read` + Turn 2 steps `16855 in / 241 out / 12655 cache_read` = Turn 2 `result.usage` `41918 in / 1131 out / 73533 cache_read`). Using `accumulated_usage` (this invocation's step sum) on `Finished`—and restricting the `result.usage` fallback to fresh conversations (`!command_is_resume && !saw_nonzero_step_index && result.num_turns <= 1`)—prevents double-counting prior turns on `gru resume` and PR review responses, even when a resumed run ends before any `step_update` arrives.
- **`thinking_tokens`:** Subset of `output_tokens` (`total_tokens == input_tokens + output_tokens`). Do **not** add `thinking_tokens` to `output_tokens`.
- **`cache_read_tokens`:** Excluded from `input_tokens` (matches Anthropic's convention). Map `input_tokens -> input_tokens`, `output_tokens -> output_tokens`, `cache_read_tokens -> Some(cache_read_input_tokens)` (when > 0 or present), `cache_creation_input_tokens: None`, `cost: None`.
- **No separate thinking step:** Reasoning occurs inside `agent_response` steps and is accounted in `usage.thinking_tokens`; `agy` does not emit a separate `thinking` `step_type`.

### Per-Invocation Parser State Reset

`AntigravityBackend` maintains two categories of mutable state with distinct lifetimes (because callers invoke `build_command` / `build_resume_command` *before* `run_agent_with_stream_monitoring` calls `backend.reset_usage()` at `src/agent_runner.rs:222`):

1. **Command-builder metadata (owned by command builders, NOT cleared by `reset_usage()`):**
   - `command_is_resume: AtomicBool` — set to `true` in `build_resume_command` and reset to `false` in `build_command` and `build_ci_fix_command`. Preserving this flag across `reset_usage()` ensures a resumed invocation that exits with only a `result` event (no `step_update` and `num_turns <= 1`) still suppresses the cumulative `result.usage` fallback, while a subsequent fresh invocation (`build_command` / `build_ci_fix_command`) on the same reused backend instance cleanly clears it.

2. **Per-stream accumulated state (cleared before every spawn in `reset_usage()` / `reset_session()`):**
   - `accumulated_usage: Mutex<TokenUsage>`
   - `saw_step_usage: AtomicBool` (selects per-invocation `accumulated_usage` over `result.usage`)
   - `saw_nonzero_step_index: AtomicBool` (stream-derived secondary resume detector: set if the first observed `step_update` has `step_index > 0`)
   - `seen_tool_steps: Mutex<HashSet<u64>>` (deduplicates repeated `ACTIVE` updates for a given `step_index`)
   - `saw_text_delta: AtomicBool` (gates the `result.response` fallback)
   - `captured_session_id: Mutex<Option<String>>`

Because `src/ci.rs` reuses a single `&dyn AgentBackend` across CI-fix retry attempts—and `run_agent_with_stream_monitoring` resets stream state before every spawn (`src/agent_runner.rs:222`)—clear `accumulated_usage`, `saw_step_usage`, `saw_nonzero_step_index`, `seen_tool_steps`, and `saw_text_delta` in `reset_usage()` (leaving `command_is_resume` intact), and clear `captured_session_id` in `reset_session()`. Otherwise retry #2+ would leak prior usage, misclassify stream-derived resume state, drop `ToolUse` events at matching `step_index` values, or suppress `result.response` fallback.

---

## 3. PR 0 Verified Probe Results & Command Shapes

All 8 probe groups were executed against live `agy` v1.5.18 on 2026-11-29:

1. **Tool calls, tool results & multi-turn usage (Resolved):**
   - `init.tools` advertises `view_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`, `notebook_edit`, `sed_file`, `run_command`, while Gemini 4 / 3.8 emitted `read_file`, `edit_file`, `write_file`, `run_command`, `update_steps`. Both naming sets must be recognized in `format_tool_summary()` and `is_edit_tool()` / `is_command_tool()`.
   - Real tool step shapes:
     - `{"event":"step_update","step_update":{"conversation_id":"...","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/tmp/sample.txt"}}}}`
     - `{"event":"step_update","step_update":{"conversation_id":"...","step_index":4,"state":"DONE","step_type":"tool","tool_name":"edit_file","duration_seconds":0.71,"tool_info":{"name":"edit_file","parameters":{"Path":"/tmp/sample.txt"}}}}` *(note: `output` omitted)*
     - `{"event":"step_update","step_update":{"conversation_id":"...","step_index":8,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.05,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo ok"},"output":"...\nCommand exited with code 0.\n\nCommand output:\nok\r\n"}}}`
     - `{"event":"step_update","step_update":{"conversation_id":"...","step_index":15,"state":"ERROR","step_type":"tool","tool_name":"read_file","duration_seconds":0.02,"tool_info":{"name":"read_file","parameters":{"Path":"/tmp/missing.txt"},"error":{"type":"TOOL_ERROR","message":"file does not exist"}}}}`
2. **Stdin for `build_oneshot_command` (`"-"` sentinel) (Resolved):**
   - `agy -p -` sent literal `"-"` as the prompt (exit `0`); `agy -p ""` failed (exit `1`, `empty prompt`).
   - `printf '...' | agy --output-format text --dangerously-skip-permissions --disable-slash-commands --settings '{"enableTerminalSandbox":false}' --input-format text` read stdin and printed clean plain text (`{"ok":true}`) with exit `0`.
   - **Command shape:** When `prompt_arg == "-"`, pass `--input-format text` (no `-p` flag) with `stdin(Stdio::piped())`. Otherwise pass `--print=<prompt_arg>` with `stdin(Stdio::null())`. No changes needed to `src/merge_judge.rs`.
3. **Error, timeout & signal shapes (Resolved):**
   - Invalid `--model` -> exit `1`, `result` event with `status: "ERROR"`, `conversation_id: ""`, `finished_reason: "error"`, `error: "invalid model selection..."` (no `init`).
   - Invalid `--effort` -> exit `1`, `result` event with `status: "ERROR"`, `conversation_id: ""`, `finished_reason: "error"`, `error: "invalid --effort..."` (no `init`).
   - `--print-timeout 2s` -> exit `3`, `init` + `user_input` + `result` with `status: "ERROR"`, `finished_reason: "print_timeout"`, stderr includes `AGY_ERROR: {...}`.
   - `SIGTERM` mid-tool -> exit `1`, gracefully emits `result` with `status: "ERROR"`, `error: "interrupted"`, `finished_reason: "interrupted"`, and partial `usage`, with zero surviving child processes.
4. **Session resume (`--conversation`) & unknown ID behavior (Resolved):**
   - Every live session emitted a standard UUID v4 `conversation_id` (so `Uuid::parse_str` across Gru works unchanged).
   - `--conversation <valid-uuid>` preserves `conversation_id`, retains full prior context, and continues `step_index` sequentially.
   - **Important:** `--conversation <unknown-uuid>` does **NOT** exit non-zero — it writes `warning: conversation "<uuid>" not found` to stderr, exits `0`, and silently starts a brand-new conversation with a new UUID. This makes the `session_established` guard in Section 4 critical (preventing silent fresh sessions on stale synthetic UUIDs) and means persisting `captured_session_id` on resumed runs too keeps the registry in sync if a conversation was ever pruned.
5. **Process names & signal cleanup (Resolved):**
   - `ps -eo pid,ppid,comm,args` during a live run shows `/opt/homebrew/Caskroom/antigravity-cli/1.5.18,.../antigravity --model ...`.
   - `process_names()` must return `&["antigravity", "agy"]` so `gru stop`'s `pgrep -f` matches both the resolved Caskroom binary and direct `agy` wrappers.
   - Embedded language server exits cleanly on `SIGTERM` (zero orphan processes).
6. **Sandbox & git worktree / `gh` compatibility (Resolved):**
   - Under default settings, `git commit` in a linked worktree pointing to an external bare repo and `gh auth status` both succeeded on attempt 1.
   - Under `--settings '{"enableTerminalSandbox":true}'`, `gh auth status` failed on attempt 1 (`open ~/.config/gh/config.yml: operation not permitted`) before retrying with sandbox bypass; external `~/.gru/repos/` gitdirs would similarly hit sandbox denials.
   - Passing `--settings '{"enableTerminalSandbox":false}'` on every headless command cleanly overrides user-global sandbox settings so `git commit` and `gh` succeed on attempt 1.
7. **Slash command expansion & `--settings` system prompt (Resolved):**
   - Confirmed via `docs/cli/reference.md`: no system-prompt key exists in `settings.json` -> `build_interactive_command` stays `None`.
   - Without `--disable-slash-commands`, `--print='/help'` was intercepted locally (`command_result` event, `num_turns: 0`). With `--disable-slash-commands`, it was delivered to the model as normal prompt text. Always pass `--disable-slash-commands` on headless invocations.
8. **Model list format (`agy models`) (Resolved):**
   - Slugs follow kebab-case: e.g. `gemini-4-neon-high`, `gemini-4-neon-xhigh`, `gemini-4-carbon-medium`, `gemini-3.8-flash-medium`, `claude-sonnet-5-5-high`, `claude-opus-5-5-high`, `gpt-oss-120b-medium`.

### Verified Headless Command Shapes (`src/antigravity_backend.rs`)

- **Fresh autonomous (`build_command` & `build_ci_fix_command`):**
  ```text
  agy --output-format stream-json --dangerously-skip-permissions --disable-slash-commands \
    --settings '{"enableTerminalSandbox":false}' [--model <m>] [--effort <e>] --print=<prompt>
  ```
- **Autonomous resume (`build_resume_command`):**
  ```text
  agy --conversation <uuid> --output-format stream-json --dangerously-skip-permissions --disable-slash-commands \
    --settings '{"enableTerminalSandbox":false}' [--model <m>] [--effort <e>] --print=<prompt>
  ```
- **Oneshot (`build_oneshot_command`):**
  - If `prompt_arg == "-"`:
    ```text
    agy --output-format text --dangerously-skip-permissions --disable-slash-commands \
      --settings '{"enableTerminalSandbox":false}' [--model <m>] [--effort <e>] --input-format text
    ```
    (with `stdin(Stdio::piped())`)
  - Otherwise:
    ```text
    agy --output-format text --dangerously-skip-permissions --disable-slash-commands \
      --settings '{"enableTerminalSandbox":false}' [--model <m>] [--effort <e>] --print=<prompt_arg>
    ```
    (with `stdin(Stdio::null())`)
- **Interactive attach (`build_interactive_resume_command`):**
  ```text
  agy --conversation <uuid> [--model <m>] [--effort <e>]
  ```
  (with inherited stdio, `yolo_args() = vec!["--dangerously-skip-permissions"]`)

---

## 4. Session Handling (`conversation_id` Capture, Persistence, and Resume)

### Why Antigravity Differs from Claude and Pi

- Gru currently generates `let session_id = Uuid::new_v4()` **before** spawning the agent in `src/commands/fix/worktree.rs:74,103`, `src/commands/prompt.rs:902,685`, `src/commands/review.rs:143,167`, and `src/commands/rebase.rs:822` (note: `rebase.rs` is stateless and currently hardcodes `DEFAULT_AGENT`, so PR 4 does not need to touch it).
- `agy` ignores pre-assigned IDs on fresh sessions and assigns its own UUID v4 `conversation_id` in the `init` NDJSON event, then accepts `--conversation <id>` on resume. Because `agy --conversation <unknown-uuid>` silently starts a brand-new conversation with exit `0` instead of failing loudly (verified in PR 0), tracking whether a real `conversation_id` was established is essential.

### Recommended Architecture

1. **Capture in `AntigravityBackend`:**
   - Store `captured_session_id: Mutex<Option<String>>` on `AntigravityBackend`.
   - When `parse_events()` parses `{"event":"init","conversation_id":"<uuid>",...}`, store the UUID in `captured_session_id`.
   - Add **defaulted** methods to `AgentBackend` (`src/agent.rs`) so existing backends need no edits:
     - `fn captured_session_id(&self) -> Option<String> { None }`
     - `fn reset_session(&self) {}` (called alongside `backend.reset_usage()` in `src/agent_runner.rs:222`)
     - `fn assigns_session_id(&self) -> bool { false }`

2. **Propagate immediately during streaming with awaited, fallible persistence (no detached thread):**
   - **Avoid mirroring `MinionRegistry::pid_callback`:** `pid_callback` (`src/minion_registry.rs:1128-1157`) fires and forgets on a detached `std::thread::spawn`. That is tolerable for PIDs (which `src/commands/fix/agent.rs:272` synchronously overwrites on exit), but for `session_id` + `session_established`, a detached OS thread can race with process exit on short runs (`gru prompt`, fast failures) and be killed before writing `~/.gru/state/minions.json` — and would make async unit tests in `src/agent_runner.rs` flaky.
   - Instead, because `run_agent_with_stream_monitoring` (`src/agent_runner.rs:198-205`) is already `async` (and awaits `log_event(...).await?` per event), accept an optional **fallible async** callback (e.g., `on_session_id: Option<Box<dyn FnOnce(String) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send>>` or a small `StreamCallbacks` struct) that awaits `with_registry(...)` directly when `init` is parsed.
   - After `backend.parse_events(trimmed)` in the stream loop (`src/agent_runner.rs:340-355`), if `on_session_id.is_some()` and `let Some(sid) = backend.captured_session_id()`, take and `.await?` the callback immediately so it fires once. Returning `Err` from `on_session_id` routes through the runner's existing `stream_result` error cleanup (`src/agent_runner.rs:383-391`, which kills the child and returns the error) rather than silently continuing execution with a stale synthetic UUID on disk.
   - Also return `captured_session_id: Option<String>` on `AgentRunResult` (`src/agent_runner.rs:111-114`) so callers can cleanly update in-memory state without re-querying the backend.
   - **Scope of durability guarantee:** Once the awaited registry write completes (before Gru reads further stream events or exits), the real `conversation_id` is durably persisted in `~/.gru/state/minions.json` so subsequent timeouts, stuck-kills, mid-run `SIGKILL`s, or fast exits still leave the real ID on disk. Note that awaiting the callback pauses Gru's stream reader, not the already-running `agy` child: a narrow crash window remains between `agy` starting the conversation and the registry write finishing, during which a `SIGKILL` of Gru can still leave the synthetic UUID with `session_established == Some(false)` on disk.

3. **Update `MinionRegistry` (`src/minion_registry.rs`) and pre-`init` crash recovery:**
   - Add an async helper `persist_captured_session_id(minion_id: String, session_id: String) -> Result<()>` (backed by `with_registry(...)`) that updates `info.session_id = session_id` and `info.session_established = Some(true)` in `~/.gru/state/minions.json`, propagating any registry I/O or lock error.
   - **Pre-`init` crash guard and backend-aware establishment check:** In `src/commands/fix/worker.rs:39-43`, `OrchestrationPhase::RunningAgent` is written *before* the agent starts, and handled pre-`init` failures (non-zero exit, error, timeout) mark `orchestration_phase = OrchestrationPhase::Failed` (`src/commands/fix/worker.rs:84-132`). Because `OrchestrationPhase` derives `Ord` (`Failed > RunningAgent`), both `worker.rs:34-37` (`if *start_phase > OrchestrationPhase::RunningAgent`) and `resume.rs:367-375` (`if start_phase == OrchestrationPhase::Failed`) would skip the agent phase before ever reaching `use_resume`, while an unguarded `RunningAgent` resume would pass Gru's synthetic UUID to `agy --conversation <uuid>`.
     - Add `#[serde(default)] pub(crate) session_established: Option<bool>` to `MinionInfo` (`src/minion_registry.rs:591-679`): initialize to `None` for pre-assigned backends (`!backend.assigns_session_id()`) and `Some(false)` when `backend.assigns_session_id()` is true, flipping to `Some(true)` once `init` is persisted.
     - **Backend-aware `is_session_established(backend, session_established)` helper (covers PR 3 -> PR 5 upgrade):**
       - When `backend.assigns_session_id()` is `false` (Claude, Codex, Pi): established iff `session_established != Some(false)` (preserving backwards compatibility with legacy `None` entries).
       - When `backend.assigns_session_id()` is `true` (Antigravity): established iff `session_established == Some(true)`. This ensures that any pre-PR-4 Antigravity registry entries created if PR 3 ships ahead of PR 4/5 (which hold synthetic UUIDs with `session_established: None`) are treated as unestablished rather than passed to `agy --conversation`.
     - **Reject unestablished `review` resumes before normalization:** `review` Minions are ephemeral (`src/commands/review.rs:246-248`) and only store a 200-char prompt preview in `MinionInfo.prompt`, so they cannot be cleanly retried from scratch via `gru resume`. If `command == "review"` and `!is_session_established(backend, wt_ctx.session_established)`, fail fast in `resume.rs` *before* phase normalization with a clear error telling the user to re-run `gru review`.
     - **Normalize unestablished `Failed` phases before phase-skipping checks (for `do`/`fix` and `prompt`):** When `!is_session_established(backend, wt_ctx.session_established)` and `start_phase` is `RunningAgent` or `Failed`, compute `effective_phase = OrchestrationPhase::Setup` in the callers (`run_worker` in `src/commands/fix/mod.rs:222` and `run_resume_pipeline` in `src/commands/resume.rs:328`) and pass `&effective_phase` to **both** `run_agent_phase` (`src/commands/fix/worker.rs:34-37`) and `create_pr_phase` (`src/commands/fix/worker.rs:149`), as well as `resume.rs:368`'s `Failed` short-circuit (so PR creation is not skipped after a recovered `Failed` run). Set `use_resume = *effective_phase > OrchestrationPhase::Setup && is_session_established(backend, wt_ctx.session_established)` so both hard-killed (`RunningAgent`) and handled (`Failed`) pre-`init` crashes retry with a fresh `build_command`.
     - **Command-aware fresh-start retry for `gru prompt` vs `do`/`fix`:** Extend `run_agent_phase` / `run_agent_session` (currently `worker.rs:25-33`, `agent.rs:114-132`) to accept `command: &str` (or a fresh-start prompt override from `resume.rs`) and `resume_prompt: Option<&str>`. Falling back blindly to `run_agent_session` (`src/commands/fix/agent.rs:122`) on a crashed `gru prompt` Minion would render the `do` prompt template instead of the original custom prompt and would drop any `gru resume --prompt` instructions. When retrying an unestablished session (`use_resume == false`):
       - For `command == "prompt"`, reload the original prompt from `wt_ctx.minion_dir.join("prompt.txt")` (written at `src/commands/prompt.rs:862-865`, falling back to `info.prompt` if absent) and append any `resume_prompt` additional instructions.
       - For `"do"` / `"fix"`, build `build_full_prompt` and append `resume_prompt` if provided.

4. **Update in-memory `WorktreeContext.session_id` for in-process review responses:**
   - **Easy-to-miss trap:** In `gru do`, `src/commands/fix/mod.rs:202-212` constructs `wt_ctx` once before `run_agent_phase`, and later passes the same `&wt_ctx.session_id` into `monitor_pr_phase` -> `invoke_agent_for_reviews` (`src/commands/fix/monitor.rs:1146,1243`).
   - If `wt_ctx.session_id` is not updated in memory when `init` arrives, in-process PR review responses during the same `gru do` run will pass the stale pre-generated UUID to `agy --conversation`.
   - **Fix:** Propagate `AgentRunResult.captured_session_id` through `AgentResult` (`src/commands/fix/types.rs:72-74`) and update `wt_ctx.session_id` (and `wt_ctx.session_established = Some(true)`) in `src/commands/fix/mod.rs:225` and `src/commands/resume.rs:329` (or pass `&mut WorktreeContext` into `run_agent_phase`). Also guard `invoke_agent_for_reviews` (`src/commands/fix/agent.rs:475-503`) with `is_session_established` so any pre-PR-4 `MonitoringPr` entry woken after upgrading to PR 5 fails clearly instead of passing a synthetic UUID to `agy --conversation`. Finally, because `invoke_agent_for_reviews` has its own `run_agent_with_stream_monitoring` call (L488) and currently returns only `Result<()>`, wire awaited `on_session_id` persistence into it and return `Result<Option<Uuid>>` (or mutate `&mut Uuid`) so `monitor.rs` (`handle_new_reviews` / `handle_new_issue_comments`) updates its active session ID before the next response if a pruned conversation silently receives a replacement UUID.

5. **Complete call-site inventory (`session_established` init, propagation, and persistence):**
   - Verified in PR 0 that `agy`'s `conversation_id` is always a valid UUID v4, so `Uuid::parse_str(&info.session_id)` in `src/commands/resume.rs:184`, `src/commands/attach.rs:158`, and `src/commands/fix/mod.rs:202,485` works unchanged.
   - **Initialize `session_established` when constructing `MinionInfo`:**
     - `src/commands/fix/worktree.rs:22-118`: `setup_worktree` currently accepts `agent_name: &str`, not `&dyn AgentBackend`; pass `&dyn AgentBackend` (or a `session_established: Option<bool>` flag derived from `backend.assigns_session_id()`).
     - `src/commands/prompt.rs:675-701, 771`: `build_minion_registry_info` (`register_and_run_agent` resolves `backend` right above it at L771).
     - `src/commands/review.rs:143-182`: `handle_review` resolves `backend` at L29 and registers a Minion with a synthetic UUID.
   - **Wire awaited `on_session_id` persistence into every Minion-backed stream runner call:**
     - `src/commands/fix/agent.rs:223` (`run_agent_session_inner` — covers both fresh and resumed sessions, keeping the registry updated if `agy` ever assigns a new conversation ID)
     - `src/commands/fix/agent.rs:488` (`invoke_agent_for_reviews` — persists any replacement conversation ID assigned when resuming a pruned conversation, and propagates it back to `monitor.rs` before the next review/comment round)
     - `src/commands/prompt.rs:807` (`register_and_run_agent`, which advertises `gru resume <minion_id>` at L746)
     - `src/commands/review.rs:235` (`handle_review` — required so `gru attach <review-minion>` passes the real `agy` conversation ID rather than the synthetic UUID once attach support ships)
   - **Propagate `info.session_established` into `WorktreeContext`:**
     - `src/commands/resume.rs:265-271`
     - `src/commands/fix/mod.rs:206-212` (`run_worker`, which executes phases 3–5 for `gru do`)
     - `src/commands/fix/mod.rs:489-495` (`gru do` auto-resume path)

---

## 5. Configuration (`[agent.antigravity]`)

### Struct & Validation (`src/config.rs`)

Follow the `[agent.pi]` pattern (`src/config.rs:110-133`):

- Add constant:
  ```rust
  pub(crate) const ANTIGRAVITY_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
  ```
- Add struct `AntigravityAgentConfig` with `#[derive(Debug, Clone, Serialize, Deserialize, Default)]`:
  - `binary: Option<String>` — CLI binary override (defaults to `"agy"` on `$PATH`).
  - `model: Option<String>` — passed via `--model <model>` (`None` lets `agy` use its own default from `~/.gemini/antigravity-cli/settings.json`).
  - `effort: Option<String>` — passed via `--effort <level>` (`None` lets `agy` use its own default).
  - *Defer for V1:* Do not add `mode` (headless autonomous runs use `--dangerously-skip-permissions`) or `print_timeout` (Gru's `--timeout` + `AgentRunner` already manage wall-clock limits; keep `agy`'s default `0s`) unless probing reveals a concrete need.
- Add `#[serde(default)] pub(crate) antigravity: AntigravityAgentConfig` to `AgentConfig` (`src/config.rs:57-84`).
- Add validation in `LabConfig::validate_agent()` (`src/config.rs:1008-1109`):
  - Reject empty/whitespace `agent.antigravity.binary` (error message names `"agy"` as default).
  - Reject empty/whitespace `agent.antigravity.model`.
  - Reject `agent.antigravity.effort` not in `ANTIGRAVITY_EFFORT_LEVELS`.
- Update `LabConfig::default_config_toml()` (`src/config.rs:752-780`) with a commented `# [agent.antigravity]` block.

### Binary-Resolution Helper & `spawn_error_context` Fix

- In `src/agent_registry.rs` (after line 144), add:
  ```rust
  pub(crate) fn configured_antigravity_binary() -> String {
      crate::config::try_load_config()
          .and_then(|c| c.agent.antigravity.binary)
          .unwrap_or_else(|| "agy".to_string())
  }
  ```
- **Fix `spawn_error_context` (`src/agent.rs:210-227`):** Currently derives the `[agent.<key>]` config section from `backend.process_names()[0]`. Because Antigravity's binary is `agy` while its config section is `[agent.antigravity]`, add a defaulted trait method:
  ```rust
  fn config_key(&self) -> &str {
      self.process_names().first().copied().unwrap_or(self.name())
  }
  ```
  Override `config_key(&self) -> &str { "antigravity" }` on `AntigravityBackend` and have `spawn_error_context` call `backend.config_key()`. That decouples process matching (`&["agy", "antigravity"]`) from TOML section naming.

### `docs/config.example.toml` Update

- Update line 103 comment to list `"antigravity"` among options (`"claude", "codex", "pi", "antigravity"`).
- Add a commented `# [agent.antigravity]` section after `[agent.codex]` (`docs/config.example.toml:140-148`) documenting `binary`, `model` (noting `agy models`), and `effort` (`low|medium|high|xhigh|max`).
- Note: `config_example_parses()` (`src/config.rs:2692-2759`) runs `serde_ignored` over the uncommented example, so every key in `docs/config.example.toml` must match `AntigravityAgentConfig` exactly.

---

## 6. Interactive Mode (`gru chat`/`pm`/`tpm` vs `gru attach`)

Gru separates interactive mode into **two distinct trait methods**, and Antigravity's capabilities differ across them:

1. **`gru chat` / `gru pm` / `gru tpm` (`build_interactive_command`, `src/agent.rs:336-342`):**
   - **Recommendation: Return `None`** (same as Codex), causing `src/commands/chat.rs:60` and `src/commands/pm.rs:69` to return `interactive_unsupported_error()`.
   - **Rationale:** Confirmed in PR 0 (`agy --help` v1.5.18 and `docs/cli/reference.md`) that `agy` has **no `--system-prompt` flag and no system-prompt `settings.json` key**. Passing the role/project prompt via `-i`/`--prompt-interactive` is not equivalent — it submits a user turn immediately on startup (breaking `gru chat` when `initial_prompt` is `None`) and does not establish a system prompt. Revisit only if `agy` adds `--system-prompt` in a future release.

2. **`gru attach` (`build_interactive_resume_command`, `src/agent.rs:306-311`):**
   - **Recommendation: Return `None` in the initial MVP PR; implement `Some(...)` in the session-resume PR** once `conversation_id` capture is verified.
   - **Command shape when enabled:**
     ```text
     agy --conversation <conversation_id> [--model <model>] [--effort <effort>]
     ```
     with inherited stdio, `current_dir(worktree_path)`, `GH_HOST`, and `env_remove` of `GRU_RETRY_PARENT` / `GRU_CONFIG_PATH`.
   - **`yolo_args()`:** Return `vec!["--dangerously-skip-permissions"]` (verified in `agy --help`) so `gru attach --yolo` works seamlessly.
   - Note: In `src/commands/attach.rs:156-183`, if `!is_session_established(&*backend, info.session_established)` (covers both `Some(false)` pre-`init` crashes and pre-PR-4 `None` Antigravity entries), `attach` must call `revert_if_claimed().await` (matching L161 and L174, or check before `check_and_claim_session`) and fail with a clear message rather than launching `agy --conversation <synthetic-uuid>` (or leaving the registry stuck in `MinionMode::Interactive`).

---

## 7. Registry, CLI, and Documentation Edits Needed

| File | Required Changes |
|---|---|
| `src/antigravity_backend.rs` *(new)* | Implement `AntigravityBackend` (`AgentBackend`), command builders (using `--print=<prompt>` for safe flag parsing), NDJSON event parser, tool summary formatter, usage accumulation + `reset_usage`/`final_usage`, session-ID capture. |
| `src/main.rs` | Add `#[cfg(test)] mod antigravity_backend;` in PR 2 so backend tests compile and run, then make it unconditional (`mod antigravity_backend;`, near line 3) in PR 3. Update `--agent` help strings on `Do` (L158), `Review` (L260), and `Prompt` (L417) to include `antigravity`. Update `Chat` (L91), `Pm` (L105), `Tpm` (L119) help text from `"Codex has no interactive mode."` to e.g. `"Only claude and pi support interactive sessions."` |
| `src/agent.rs` | Add defaulted `config_key()` (used by `spawn_error_context` at L223). In session-capture PR, add defaulted `captured_session_id()`, `reset_session()`, and `assigns_session_id()`. |
| `src/agent_registry.rs` | Import `AntigravityBackend`. Add `"antigravity"` to `AVAILABLE_AGENTS` (L12). Extend `AgentOverrides` (L22-31), `construct_backend()` (L39-57), and `resolve_backend()` (L172-188 — load config for all backends). Add `configured_antigravity_binary()`. |
| `src/config.rs` | Add `ANTIGRAVITY_EFFORT_LEVELS`, `AntigravityAgentConfig`, `AgentConfig.antigravity`, `validate_agent()` checks, and `default_config_toml()` section. |
| `src/commands/stop.rs` | Add `&crate::agent_registry::configured_antigravity_binary()` to `agent_process_match_names()` (L177-183). Update hardcoded `vec!["claude", "codex", "pi", "gru"]` assertions and `assert_eq!(names.len(), 5)` checks in tests (L329-398; note `all_process_names()` sorts alphabetically, so `"agy"` / `"antigravity"` appear before `"claude"`). |
| `src/commands/init.rs` | Check `configured_antigravity_binary()` in `check_prerequisites()` (L143-166), print `✓ <bin> (Antigravity CLI)`, and include it in the "No agent backend found" warning. |
| `src/commands/fix/agent.rs` | Add verified `agy` edit/command tool names to `is_edit_tool()` (`edit_file`, `write_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`, `notebook_edit`, `sed_file`) and `is_command_tool()` (`run_command`) (L394-405). |
| `docs/config.example.toml` | Add `"antigravity"` to `[agent] default` comment and add `[agent.antigravity]` section (required by `CLAUDE.md:239` & CI test). |
| `docs/AGENTS.md` | Add Antigravity to Available Backends table, full Antigravity setup/usage/flags section, and Feature Comparison table. |
| `README.md` | Add Antigravity to intro (L13), Prerequisites (L137-140), Multi-Agent Support examples (L222-246), and Related Projects. |
| `CLAUDE.md` | Add `src/antigravity_backend.rs` to Module Structure (L110-116) and Multi-Agent Architecture (L188). |
| `docs/introduction.md`, `docs/GETTING_STARTED.md` | Update backend list at `docs/introduction.md:12` (and optionally `docs/GETTING_STARTED.md:132`). |

---

## 8. Test Plan

### Stream Parser & Command Builder Tests (`src/antigravity_backend.rs`)

Mirror `src/pi_backend.rs:652-1631` and `src/codex_backend.rs:504-1237`:

- **Metadata:** `name() == "antigravity"`, `config_key() == "antigravity"`, `process_names() == &["antigravity", "agy"]`, `install_url()`, `yolo_args()`.
- **Command builders:**
  - `build_command`: verifies binary, `--output-format stream-json`, `--dangerously-skip-permissions`, `--disable-slash-commands`, `--settings '{"enableTerminalSandbox":false}'`, `--print=<prompt>` (including a prompt starting with `-` / `---` / `/`), `--model` and `--effort` present when configured and omitted when `None`, `GH_HOST` (both `github.com` and GHE), and `env_remove` for `GRU_RETRY_PARENT` and `GRU_CONFIG_PATH`.
  - `build_ci_fix_command`: verifies statelessness (no `--conversation` flag) and stream-json / sandbox-override / disable-slash-commands flags.
  - `build_oneshot_command`: verifies plain-text output format (`--output-format text`), `--disable-slash-commands`, `--settings '{"enableTerminalSandbox":false}'`, `--input-format text` (with no `--print`) when `prompt_arg == "-"`, and `--print=<prompt>` when `prompt_arg != "-"`.
  - `build_resume_command`: verifies `--conversation <uuid>` + `--output-format stream-json` + `--disable-slash-commands` + `--settings '{"enableTerminalSandbox":false}'` + `--print=<prompt>`.
  - `build_interactive_resume_command`: verifies `--conversation <uuid>` with no `-p` / `--output-format`.
  - `build_interactive_command`: verifies `None`.
- **Recorded NDJSON fixture tests** (using real captured shapes from Section 3):
  - `init` -> `Started { usage: None }`, `captured_session_id() == Some(<uuid>)`, and `ModelInfo` when `init.model` is present (and absent when omitted).
  - `step_update` (`user_input`, `system_message`, `checkpoint`) -> no display events; `checkpoint` usage still folded into `accumulated_usage`.
  - `step_update` (`agent_response` `ACTIVE` deltas + `DONE`) -> `TextDelta` per chunk including final incremental `text_delta` on `DONE`, `MessageComplete { usage: None }` on `DONE`, and tool-calling `agent_response` `DONE` with no `text_delta`.
  - `step_update` (`tool`: `read_file`/`view_file`, `edit_file`/`write_file`/`write_to_file`, `run_command` success, `run_command` exit 1, and `state == "ERROR"` with `tool_info.error`) -> single `ToolUse` with formatted `input_summary` (no duplicate on repeated `ACTIVE` updates for same `step_index`) and `ToolResult { is_error }` — asserting `is_error: true` for **both** `state == "ERROR"` and `run_command` exit 1 (detected from the CLI-generated `"Command exited with code 1."` header), `is_error: false` when `"Command exited with code 1."` appears only in command stdout after `"Command output:"`, and empty content when `output` is omitted on `edit_file`/`write_file`.
  - `result` (`SUCCESS`) -> `Finished { usage }` with per-invocation delta (and `result.response` emitted as `TextDelta` only when zero prior `TextDelta`s were seen); non-success (`ERROR`, `print_timeout`, `interrupted`) -> `Error` (+ `Finished` if current-invocation usage is present).
  - Defensive parsing: malformed `usage` object does not drop `MessageComplete` / `Finished`; blank lines, non-JSON lines, and unknown `event`/`step_type` values (`command_result`, etc.) return empty vec.
- **Usage accounting & lifecycle:**
  - Full pipeline test feeding recorded multi-step NDJSON through `parse_events()` -> `agent_runner::accumulate_token_usage()`, asserting exact totals with **zero double-counting** (and verifying `thinking_tokens` is not added on top of `output_tokens`).
  - Resumed-session usage delta tests: (a) feed Turn 2 NDJSON where `step_update.usage` sums to Turn 2 only (`16855 in / 241 out / 12655 cache_read`) while `result.usage` reports cumulative Turn 1 + Turn 2 (`41918 in / 1131 out / 73533 cache_read`), asserting `Finished` emits only the Turn 2 delta (`16855 / 241 / 12655`); (b) feed a resumed run that emits zero `step_update.usage` objects before `result` (`num_turns == 2` / `step_index > 0`, with cumulative prior-turn `result.usage`), asserting `Finished { usage: None }` so historical tokens are never re-emitted; (c) exercise the exact `build_resume_command(...)` → `reset_usage()` → result-only exit (`num_turns <= 1`, no `step_update`) sequence, asserting `command_is_resume` survives `reset_usage()` and emits `Finished { usage: None }`, followed by `build_command(...)` / `build_ci_fix_command(...)` → `reset_usage()` restoring fresh-run fallback behavior.
  - `reset_usage()` / `reset_session()` clears all per-stream state (`accumulated_usage`, `saw_step_usage`, `saw_nonzero_step_index`, `seen_tool_steps`, `saw_text_delta`, and `captured_session_id`) across reused backend instances while preserving builder-owned `command_is_resume` — including a dedicated test verifying that retry #2+ reusing the same `AntigravityBackend` still emits `ToolUse` for repeated `step_index` values (`0`, `1`, `2`, ...) and still allows `result.response` fallback, as well as when a second invocation crashes before emitting `init`.
  - `final_usage()` recovers accumulated step usage when the stream hits EOF without a `result` event.

### Registry, Config, Runner & Integration Unit Tests

- **`src/agent_registry.rs`:** `test_resolve_antigravity`, update `test_resolve_unknown_fails` (L228), `test_resolve_backend_forwards_configured_antigravity_settings` (binary + model + effort), `configured_antigravity_binary()` fallback & override.
- **`src/config.rs`:** `[agent.antigravity]` absent defaults to `None`, valid section parses, empty `binary`/`model` rejected, invalid `effort` rejected, and `config_example_parses()` passes (PR 1); `[agent] default = "antigravity"` accepted (PR 3, once `"antigravity"` is added to `AVAILABLE_AGENTS`, which `validate_agent()` checks at `src/config.rs:1009`).
- **`src/agent.rs`:** `spawn_error_context` on `AntigravityBackend` cites `[agent.antigravity] binary` (not `[agent.agy]`) and includes `install_url`.
- **`src/commands/stop.rs`:** update default process-name tests (including alphabetical ordering with `"agy"`/`"antigravity"` before `"claude"` and `names.len()` assertions at L365, L372) + custom `[agent.antigravity] binary` basename test.
- **`src/commands/fix/agent.rs`:** `is_edit_tool` / `is_command_tool` / `detect_phase_transition` tests for `agy`'s tool names.
- **`src/agent_runner.rs`:** async tests with a stub backend emitting a captured session ID on `init`, verifying (a) the awaited `on_session_id` callback completes deterministically before `run_agent_with_stream_monitoring` returns (even on fast non-zero exits) and populates `AgentRunResult.captured_session_id`, and (b) returning `Err` from `on_session_id` triggers stream-error cleanup (kills child and returns `Err`).
- **`src/commands/fix/worker.rs` / `src/commands/resume.rs` / `src/commands/attach.rs`:** regression tests for (a) backend-aware `is_session_established` (`None` treated as established for pre-assigned backends and unestablished for `assigns_session_id()` backends), (b) pre-`init` crash recovery from both `OrchestrationPhase::RunningAgent` and `OrchestrationPhase::Failed`, (c) rejecting unestablished `review` Minion resumes before normalization, and (d) verifying a pre-`init` `gru prompt` retry reloads `prompt.txt` and preserves any additional `--prompt` resume instructions.

---

## 9. Risks & Mitigations

| Risk | Details | Mitigation |
|---|---|---|
| **Stuck detection on silent runs** | `src/agent_runner.rs` enforces `STREAM_TIMEOUT_SECS = 300` (5m per stdout line) (L19, L310-320). During a long shell command (`sleep 8`), `agy` emits one `ACTIVE` line when starting the tool and no intermediate heartbeats until `DONE`. Commands or `--effort xhigh\|max` reasoning exceeding 5m without output will trip `StreamTimeout`. | Document the 5m per-step silence caveat in `docs/AGENTS.md` (and consider a backend-configurable or raised stream timeout in a follow-up if needed). Keep `--print-timeout` at `0s` so `agy` doesn't race Gru's `--timeout`. |
| **Token usage double-counting & resumed cumulative totals** | `accumulate_token_usage` (`src/agent_runner.rs:401-439`) adds `MessageComplete.usage.output_tokens` AND all fields of `Finished.usage`. Furthermore, PR 0 proved `agy`'s `result.usage` is **cumulative across the entire conversation** (all prior turns included on `--conversation` resume), and `thinking_tokens` is a subset of `output_tokens`. | Emit `MessageComplete { usage: None }`, accumulate per-step `step_update.usage` for the current invocation, and emit that per-invocation delta on `Finished`—restricting the `result.usage` fallback to fresh conversations (`!command_is_resume && !saw_nonzero_step_index && result.num_turns <= 1`, with builder-owned `command_is_resume` preserved across `reset_usage()`) so zero-step resumed exits emit `usage: None`. Do not add `thinking_tokens` to `output_tokens`. |
| **Sandbox & git worktree writes** | Like Codex (`src/codex_backend.rs:182-190`), a Gru worktree's `.git` gitdir lives in `~/.gru/repos/owner/repo.git` (outside `checkout/`), and Minions must call `gh` over the network. PR 0 confirmed that user-global `enableTerminalSandbox: true` (or `agentMode: "auto"`) blocks `~/.config/gh/config.yml`. | Never pass `--sandbox`; always pass `--dangerously-skip-permissions` and `--settings '{"enableTerminalSandbox":false}'` (verified session-only, never saved) on headless invocations. |
| **Silent fallback on unknown `--conversation` ID** | PR 0 proved `agy --conversation <unknown-uuid>` exits `0` (printing only a stderr warning) and starts a brand-new conversation with a new UUID instead of failing loudly. | Enforce the `session_established` guard in `resume.rs`, `worker.rs`, `attach.rs`, and `invoke_agent_for_reviews`; persist `captured_session_id` from `init` on all resumed runs including `invoke_agent_for_reviews`, and propagate any replacement UUID back to `monitor.rs`. |
| **Shared `~/.gemini/antigravity-cli/` state & signal cleanup** | `agy` reads/writes `~/.gemini/antigravity-cli/` (`log/`, `installation_id`, `crashes/`) and runs an embedded language server in-process. PR 0 confirmed `SIGTERM` exits cleanly with zero orphaned processes. Under `gru lab` with `max_slots > 1`, concurrent `agy` processes share `~/.gemini/antigravity-cli/`. | Verified clean `SIGTERM` teardown; note multi-slot state sharing in `docs/AGENTS.md` if contention appears under `gru lab`. |
| **`-p` flag parsing & slash-command interception** | `-p` consumes the next argv token even if it looks like a flag (`-p --model ...` fails with exit 2); `-p -` sends literal `"-"`; without `--disable-slash-commands`, prompts starting with `/` are intercepted locally (`command_result`). | Always pass `--disable-slash-commands`, pass `--print=<prompt>` (attached with `=`) after all other flags, and use `--input-format text` (no `-p`) for the `"-"` stdin sentinel. |
| **Schema drift in `agy` NDJSON** | `agy` is actively evolving (v1.5.18). Strict deserialization of nested objects could drop terminal events (`DONE`, `result`). | Mirror `PiBackend`'s defensive pattern (`src/pi_backend.rs:363-368, 458-467`): deserialize optional nested `usage` / tool args via `serde_json::Value` and ignore unknown fields. |
| **`spawn_error_context` config-key mismatch** | `src/agent.rs:223-227` assumes `process_names()[0]` equals the TOML section name; `antigravity`/`agy` ordering shouldn't implicitly dictate config section naming. | Add defaulted `AgentBackend::config_key()` before registering `AntigravityBackend`. |

---

## 10. Step-by-Step PR Plan

1. **PR 0 — Protocol & CLI Capture Spike *(Completed 2026-11-29)*:**
   - Executed all 8 probe groups against live `agy` v1.5.18 and fetched `docs/cli/{reference,headless}.md`. Resolved tool schemas, `state == "ERROR"`, cumulative `result.usage` on resume, `--input-format text` stdin oneshot, `--disable-slash-commands`, `--settings '{"enableTerminalSandbox":false}'`, `process_names() = ["antigravity", "agy"]`, and UUID v4 `conversation_id` guarantees (see Sections 2 & 3).
2. **PR 1 — Config Schema *(can ship independently; ready now)*:**
   - Add `ANTIGRAVITY_EFFORT_LEVELS`, `AntigravityAgentConfig`, `AgentConfig.antigravity`, validation, `default_config_toml()`, `docs/config.example.toml` update (using verified `agy models` slug examples), and unit tests (`config.rs`, `config_example_parses`; defer testing `agent.default = "antigravity"` to PR 3 since `validate_agent()` checks `AVAILABLE_AGENTS`).
   - *Independent because:* adding an optional TOML table validated by `validate_agent()` compiles cleanly under `just lint` (`-D warnings`) without registering `"antigravity"` in `AVAILABLE_AGENTS` yet, and does not introduce any unused helpers.
3. **PR 2 — `AgentBackend::config_key()` & `src/antigravity_backend.rs` MVP *(ready now)*:**
   - Add defaulted `config_key()` to `AgentBackend` and use it in `spawn_error_context` (`src/agent.rs:223`).
   - Implement `src/antigravity_backend.rs` and declare `#[cfg(test)] mod antigravity_backend;` in `src/main.rs` so PR 2 compiles and executes all fixture-backed unit tests under `cargo test` (without triggering dead-code warnings on non-test builds). Include command builders (`build_command`, `build_oneshot_command` with `--input-format text` for `"-"`, `build_ci_fix_command`, each clearing `command_is_resume`), verified NDJSON parser (`init`/`step_update`/`result`, `state == "ERROR"`, non-zero `run_command` exit header -> `is_error: true`, `init.model`), tool summaries, per-invocation `TokenUsage` delta accumulation (with fresh-only `result.usage` fallback), per-stream state reset (`accumulated_usage`, `saw_step_usage`, `saw_nonzero_step_index`, `seen_tool_steps`, `saw_text_delta`) in `reset_usage()` (preserving builder-owned `command_is_resume`), `final_usage()`, and fixture-backed unit tests (including reused-instance `step_index` reset, `run_command` exit-1 `is_error: true`, and resumed-session delta + zero-step-usage tests). Return `None` from `build_resume_command`, `build_interactive_resume_command`, and `build_interactive_command` in this PR.
4. **PR 3 — Registration, CLI, `stop`/`init`, Phase Detection & Docs *(depends on PR 1 + PR 2; initial single-turn / no-watch milestone)*:**
   - Register `"antigravity"` in `src/agent_registry.rs` (`AVAILABLE_AGENTS`, `AgentOverrides`, `construct_backend`, `resolve_backend`) and add `configured_antigravity_binary()` (+ registry, binary-helper, and `agent.default = "antigravity"` config tests).
   - Change `#[cfg(test)] mod antigravity_backend;` to an unconditional `mod antigravity_backend;` and update `--agent` help strings in `src/main.rs`.
   - Wire `configured_antigravity_binary()` into `src/commands/stop.rs` and `src/commands/init.rs` (+ tests, including alphabetical ordering with `"agy"`, `"antigravity"` before `"claude"` and `names.len()` updates in `stop.rs`).
   - Add verified `agy` edit/command tool names (`edit_file`, `write_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`, `notebook_edit`, `sed_file`; `run_command`) to `is_edit_tool`/`is_command_tool` in `src/commands/fix/agent.rs` (+ tests).
   - Update `docs/AGENTS.md`, `README.md`, `CLAUDE.md`, `docs/introduction.md`, and `docs/GETTING_STARTED.md` (explicitly noting in `docs/AGENTS.md` that resume/attach/review responses are pending until PR 5 if PR 3 ships first).
   - *Milestone (scoped):* Fresh / non-resuming runs (`gru do --no-watch` for initial implementation and PR creation, `gru review`, `gru prompt`, CI auto-fix, and merge judge) work with `--agent antigravity`. Watched `gru do` PR review responses (including automated self-review), `gru lab` interruption/review resumes, `gru resume`, and `gru attach` require `build_resume_command` and land in PR 5.
5. **PR 4 — Backend-Assigned Session ID Capture Infrastructure *(can ship independently of PR 1-3; ready now)*:**
   - Add defaulted `captured_session_id()`, `reset_session()`, and `assigns_session_id()` to `AgentBackend` (`src/agent.rs`).
   - Wire an **awaited, fallible** (`Result<()>`) async `on_session_id` callback into `run_agent_with_stream_monitoring` (routing errors through stream-error cleanup) and return `captured_session_id: Option<String>` on `AgentRunResult` (`src/agent_runner.rs`).
   - Add `#[serde(default)] session_established: Option<bool>`, a backend-aware `is_session_established(backend, session_established)` helper (treating `None` as unestablished for `assigns_session_id()` backends so pre-PR-4 entries cannot pass synthetic UUIDs), and an async `persist_captured_session_id(...) -> Result<()>` helper (via `with_registry(...)`, not a detached thread) in `src/minion_registry.rs`.
   - Initialize `session_established` in `src/commands/fix/worktree.rs`, `src/commands/prompt.rs`, and `src/commands/review.rs`.
   - Persist captured session ID on `init` in `src/commands/fix/agent.rs` (`run_agent_session_inner` and `invoke_agent_for_reviews`), `src/commands/prompt.rs`, and `src/commands/review.rs`; propagate `session_established` into `WorktreeContext` in `src/commands/fix/mod.rs` (`run_worker` + auto-resume) and `src/commands/resume.rs`; refresh in-memory `WorktreeContext.session_id` after `run_agent_phase` and propagate any replacement UUID returned by `invoke_agent_for_reviews` back to `monitor.rs` before subsequent review/comment rounds; guard `invoke_agent_for_reviews` against unestablished sessions.
   - Reject unestablished `review` Minion resumes before normalization; compute `effective_phase` in `run_worker` and `run_resume_pipeline` and pass it to **both** `run_agent_phase` and `create_pr_phase` (plus `resume.rs:368`'s `Failed` check); extend `run_agent_phase` / `run_agent_session` so pre-`init` fresh-start retries are command-aware (reloading `prompt.txt` and preserving `--prompt` resume instructions for `gru prompt` Minions).
   - Add runner (success + callback-error cleanup), registry, backend-aware establishment, unestablished `review` rejection, `invoke_agent_for_reviews` replacement-UUID persistence/propagation, and pre-`init` crash recovery (`RunningAgent`, `Failed` including PR creation continuation, custom `gru prompt`) unit tests.
6. **PR 5 — Antigravity Resume & Interactive Attach *(depends on PR 3 + PR 4; full lifecycle milestone)*:**
   - Implement `captured_session_id()` / `reset_session()` / `assigns_session_id() -> true`, `build_resume_command` (`--conversation <id>` + `--output-format stream-json` + `--disable-slash-commands` + `--settings '{"enableTerminalSandbox":false}'` + `--print=<prompt>`, setting `command_is_resume = true`), `build_interactive_resume_command` (`--conversation <id>`), and `yolo_args()` (`["--dangerously-skip-permissions"]`) in `src/antigravity_backend.rs`.
   - Guard `src/commands/attach.rs` using `!is_session_established(&*backend, info.session_established)` — calling `revert_if_claimed().await` (or checking before `check_and_claim_session`) so failed attaches don't leave the Minion stuck in `MinionMode::Interactive`.
   - Perform a quick manual TTY smoke test of `gru attach` against a live Antigravity Minion.
   - Add unit tests (including the `build_resume_command` → `reset_usage()` → result-only exit sequence and subsequent fresh builder reset) and update `docs/AGENTS.md` Feature Comparison table to reflect full lifecycle support (`gru do` with PR monitoring/review responses, `gru lab`, `gru resume`, and `gru attach`).
7. **PR 6 *(Optional / Deferred)* — Interactive `gru chat`/`pm`/`tpm`:**
   - Only if `agy` adds a `--system-prompt` flag or `settings.json` system-prompt key in a future release: implement `build_interactive_command`, update `interactive_unsupported_error()` (`src/agent_registry.rs:152-159`), and update `src/main.rs` help text for `chat`/`pm`/`tpm`.

---

## Remaining Manual Smoke Test

- Interactive TTY smoke test of `agy --conversation <uuid>` via `gru attach` (deferred to PR 5, since interactive TUI rendering requires a real TTY). All headless protocol, stdin, error, timeout, signal, resume, worktree, and sandbox behaviors are verified.
