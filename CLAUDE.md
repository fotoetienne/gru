# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Gru is a local-first LLM agent orchestrator that autonomously works on GitHub issues using Claude Code. It manages "Minions" (agent sessions) that claim issues, implement fixes, create PRs, and respond to reviews.

**Current Phase:** V1 - Basic delegation to Claude Code CLI
**Language:** Rust
**Architecture:** Single binary, GitHub as state store, git worktrees for isolation

## Build & Development Commands

```bash
# Build
just build

# Build with release optimizations
just build-release

# Run tests
just test

# Run tests with output
just test-verbose

# Run linter (with warnings as errors)
just lint

# Automatically fix clippy lints where possible
just fix-clippy

# Format code
just fmt

# Check formatting without modifying
just fmt-check

# Run all checks (format + lint + compile check + test)
just check

# Install locally
just install

# Clean build artifacts
just clean

# Show project information
just info
```

## Pre-commit Hooks

The project uses git hooks from `.githooks/` that automatically run:
- Code formatting check (`just fmt-check`)
- Linting (`just lint`)
- Tests (`just test`)
- Branch protection (blocks commits to main)
- TODO/FIXME warnings (non-blocking)

`just lint` and `just test` remember the files they passed for (`.githooks/run-check`), and the hook skips them if the commit has exactly those files. Running `cargo` directly isn't remembered. So use the `just` commands before committing.

**To enable hooks:**
```bash
git config core.hooksPath .githooks
```

**When pre-commit hooks fail:**
1. Fix the issues using the suggested commands (e.g., `just fmt` or `just fix-clippy`)
2. **Review the diff** with `git diff` to see what changed
3. **Stage the fixed files selectively** with `git add <files>`
4. Never use `git add .` or `git add -A` - always stage files explicitly
5. Example workflow:
   ```bash
   git commit -m "Fix bug"
   # Pre-commit hook fails with formatting errors
   just fmt
   git diff              # Review what changed
   git add src/main.rs   # Stage only the files you want to commit
   git commit -m "Fix bug"
   ```

**To bypass in emergencies:**
```bash
git commit --no-verify
```

## Code Architecture

### Module Structure

- `src/main.rs` - CLI entry point using Clap, defines commands: init, do, review, rebase, path, attach, resume, clean, status, stop, prompt, prompts, lab, chat, logs, tail, config, upgrade
- `src/commands/` - Command handlers
  - `fix/` - Handles `gru do`: directory module with submodules for worktree setup, agent execution, monitoring, PR creation, questions on the issue, and resolution
  - `review.rs` - Delegates PR review to Claude CLI
  - `prompt.rs` - Ad-hoc prompt execution (literal or from prompt files)
  - `prompts.rs` - Lists available prompt files
  - `status.rs` - Lists active Minions from registry
  - `clean.rs` - Removes merged/closed worktrees (`clean/submodules.rs` checks that nothing in their submodules would be lost)
  - `path.rs` - Resolves Minion worktree paths
  - `attach.rs` - Attach terminal to a running Minion
  - `resume.rs` - Resume a stopped Minion
  - `stop.rs` - Stop a running Minion: signals its worker and everything it started, waits, and records it as stopped only once they have ended (`stop/processes.rs` finds the processes; also used by `attach.rs`)
  - `rebase.rs` - Rebase a Minion branch onto base
  - `lab.rs` - Daemon mode (polls for issues, spawns Minions)
  - `init.rs` - Initialize workspace for a repo
  - `chat.rs` - Interactive chat with a Minion
  - `logs.rs` - View Minion log files
  - `tail.rs` - Tail Minion event streams
  - `config_check.rs` - `gru config check`: validates the config file, reports unknown keys, shows the resolved agents
  - `upgrade.rs` - Install the latest GitHub release (`cargo install` or prebuilt binary swap)
  - `child_process.rs` - Child process management utilities
- `src/agent.rs` - AgentBackend trait and AgentEvent model for multi-agent support
- `src/agent_registry.rs` - Backend registration and resolution (maps agent names to backends)
- `src/agent_runner.rs` - Generic agent execution and monitoring (backend-agnostic)
- `src/claude_backend.rs` - Claude Code CLI backend implementation (implements AgentBackend)
- `src/codex_backend.rs` - OpenAI Codex CLI backend implementation (implements AgentBackend)
- `src/pi_backend.rs` - Pi CLI backend implementation (implements AgentBackend)
- `src/antigravity_backend.rs` - Antigravity (`agy`) CLI backend implementation (implements AgentBackend)
- `src/barehand_backend.rs` - Barehand CLI backend implementation (implements AgentBackend)
- `src/minion.rs` - Minion ID generation (monotonic counter, base36 format: M000, M001, etc.)
- `src/minion_registry.rs` - Persistent Minion tracking (`~/.gru/state/minions.json` with file locking)
- `src/minion_resolver.rs` - Resolve Minion by ID, issue number, or PR number
- `src/workspace.rs` - Manages `~/.gru/` directory structure (repos, work, archive, state)
- `src/git.rs` - Git operations (bare repos, worktrees, branch management)
- `src/claude_runner.rs` - Claude CLI command builders (constructs TokioCommand values for ClaudeBackend)
- `src/stream.rs` - Claude Code JSON stream parser (events: message_start, content_block_delta, etc.)
- `src/progress.rs` - Terminal progress display (spinner, tool status)
- `src/ci.rs` - CI monitoring, failure analysis, and auto-fix via Claude
- `src/check_source.rs` - Drops check runs superseded by a newer run of the same check; everything that judges check runs goes through it
- `src/pr_monitor.rs` - PR polling for reviews, CI status, and merge state
- `src/copilot_review.rs` - Recognizes Copilot reviews that approve and raise nothing, so they don't use a review round
- `src/feedback_trust.rs` - Whose PR feedback counts: maintainers by `author_association` and trusted bots by account; everything that reads PR feedback goes through it
- `src/pr_state.rs` - PR state persistence (`.gru_pr_state.json`)
- `src/worktree_scanner.rs` - Discovers and checks status of worktrees
- `src/github.rs` - GitHub API functions (gh CLI wrappers)
- `src/url_utils.rs` - Issue/PR URL parsing
- `src/config.rs` - TOML configuration loader (`~/.gru/config.toml`)
- `src/prompt_loader.rs` - Built-in and custom prompt file loading
- `src/prompt_renderer.rs` - `{{ variable }}` template rendering for prompts
- `src/text_buffer.rs` - Streaming text buffer with flush intervals
- `src/progress_comments.rs` - GitHub PR progress comment formatting
- `src/lab_log.rs` - Rotating `lab.log` file, tee logger, and old worker-log pruning for `gru lab`
- `src/labels.rs` - GitHub label constants and helpers (`gru:todo`, `gru:in-progress`, etc.)
- `src/file_lock.rs` - Atomic file locking utilities
- `src/log_viewer.rs` - Log viewing and streaming
- `src/merge_judge/` - LLM merge judge: `mod.rs` (evaluation, prompt, reconciliation), `state.rs` (typed `JudgeState` sub-states), `policy.rs`, `observe.rs`, `merge.rs`, `pending_review.rs` (holds judging and merging while a requested review is pending), `open_threads.rs` (unresolved review threads and their code for the prompt), `blocked.rs` (explains merges GitHub refuses until something changes, and checks for the change)
- `src/merge_readiness.rs` - PR merge readiness assessment
- `src/session_claim.rs` - Session/workspace claiming logic
- `src/version_check.rs` - Latest-release lookup and startup "new version available" notice
- `src/build_output.rs` - Deletes build output (ignored directories with a `CACHEDIR.TAG`) of Minions whose PR has merged; run in the background by `gru lab`
- `src/worktree_cleanup.rs` - Removes worktree, local branch and registry entry of Minions whose PR has merged, after a grace period, and archives their event logs; same background task as `build_output.rs`, same checks as `gru clean` (`remove_worktree` in `clean.rs`)
- `src/disk_space.rs` - Free-space check on the disk with `~/.gru`; below `daemon.min_free_disk_gb` the Lab starts no Minions
- `src/build_jobs.rs` - Limits builds and tests of all Minions together (`daemon.build_jobs`): lends machine-wide slots (file locks) to each agent run's builds through a GNU Make jobserver, and sets test thread variables
- `src/silence_watchdog.rs` - Decides when a silent agent is stuck (phase-aware idle limits, hard cap)
- `src/process_activity.rs` - CPU and disk usage sampling for an agent's process tree
- `src/shutdown.rs` - Process-wide shutdown signal; lets long sleeps (e.g. rate-limit backoff) return early on Ctrl-C
- `src/agent_quota.rs` - Agent usage-quota detection (reset-time parsing) and shared pause state (per backend, binary and model) used by `gru lab`, `gru status`, and auxiliary-run fallback

### Key Architectural Decisions

**Minion Execution:** Each Minion spawns a Claude Code CLI process with stream JSON output:
```bash
claude --print \
  --verbose \
  --session-id <UUID> \
  --output-format stream-json \
  --dangerously-skip-permissions \
  --include-partial-messages \
  "<task prompt>"
```

**Key Flags Explained:**
- `--print`: Non-interactive mode (no TTY needed)
- `--verbose`: Include tool calls in output
- `--session-id`: Maintains conversation context across restarts
- `--output-format stream-json`: Real-time event stream following Anthropic Messages API streaming format
- `--dangerously-skip-permissions`: Autonomous operation (no approval prompts)
- `--include-partial-messages`: Get streaming updates for better progress tracking

**Stream Parsing:**
- Parse JSON events from Claude's stdout following Anthropic Messages API streaming format
- Event types: `message_start`, `content_block_start`, `content_block_delta`, `content_block_stop`, `message_delta`, `message_stop`, `error`, `ping`
- Real-time monitoring enables stuck detection and progress tracking
- Events logged to `events.jsonl` for debugging

**State Management:**
- **GitHub as source of truth** - Labels, comments, PRs provide complete state
- **Local state:** Persistent Minion registry at `~/.gru/state/minions.json` (atomic writes with file locking)
- **No SQLite** - Rebuild state from GitHub on restart
- **Minion IDs:** Stored in `~/.gru/state/next_id.txt` with file locking for atomicity

**Git Worktrees:**
- Each Minion works in isolated worktree under `~/.gru/work/`
- Bare repo mirrors: `~/.gru/repos/owner/repo.git`
- Branch naming: `minion/issue-<number>-<minion-id>` (e.g., `minion/issue-42-M001`)
- Worktree paths use branch names: `~/.gru/work/owner/repo/minion/issue-42-M001/`
- The actual git checkout lives at `minion_dir/checkout/` (legacy worktrees without `checkout/` subdir are auto-detected)
- Multiple minions can work sequentially on same issue (git manages locking)
- Worktrees are created from bare repos to avoid conflicts
- Stale worktrees are automatically force-removed if they exist

**Multi-Agent Architecture:**
- Pluggable agent backends via the `AgentBackend` trait (`src/agent.rs`)
- `AgentRegistry` resolves agent names to backend implementations
- Built-in backends: Claude Code CLI (`claude_backend.rs`), OpenAI Codex CLI (`codex_backend.rs`), Pi CLI (`pi_backend.rs`), Antigravity CLI (`antigravity_backend.rs`), Barehand CLI (`barehand_backend.rs`)
- `AgentRunner` provides backend-agnostic execution and monitoring

**Timeout & Stuck Detection** (constants in `silence_watchdog.rs`):
- While the agent prints nothing, Gru samples its process tree every 30 seconds; CPU or disk activity restarts the idle clock
- Idle limit: 5 minutes with no output and no process activity (`STREAM_TIMEOUT_SECS = 300`)
- Idle limit while waiting on the model or a subagent: 10 minutes (`MODEL_IDLE_TIMEOUT_SECS = 600`)
- Inactivity warning: 5 minutes (`INACTIVITY_WARNING_SECS = 300`)
- A build without a job slot (`build_jobs.rs`) needs no exception: it can always run one job, which counts as activity
- Hard cap: 20 minutes without an event, even if processes are busy (`INACTIVITY_STUCK_SECS = 1200`)
- Optional timeout flag: `gru do 42 --timeout 10m` (exits if task exceeds duration)

### Design Philosophy

1. **Local-first** - Works offline except for GitHub API calls
2. **GitHub as database** - No separate state store
3. **Simple before clever** - Polling before webhooks, labels before state machines
4. **Autonomous agents** - Full lifecycle from claim to merge
5. **Single binary** - Easy deployment, no daemon dependencies

## Available Slash Commands

Located in `.claude/commands/`:

- `/do <issue# or URL>` - Work on an issue (run from worktree)
- `/setup-worktree <issue# or URL>` - Create git worktree for working on an issue
- `/decompose <issue# or URL>` - Break large issue into smaller sub-issues
- `/issue [description]` - Create a GitHub issue from description or context
- `/respond` - Respond to all comments/reviews on a PR
- `/pr_review <pr# or URL>` - Review a GitHub pull request
- `/rebase` - Rebase current branch onto default branch with intelligent conflict resolution
- `/next_issue` - Suggest next issue to work on based on priorities and dependencies

## Available Skills

Located in `.claude/skills/`:

- `agent-skills` - Helps create new Claude skills (templates, guidance, validation)
- `git-worktrees` - Git worktree management for Minion workspaces
- `git-rebase` - Intelligent git rebase with conflict resolution
- `project-manager` - Understands issue dependencies, critical path, helps prioritize work
- `product-manager` - Shapes features, writes PRDs/user stories, evaluates designs

## Testing Strategy

- **Unit tests:** Test individual functions and modules (e.g., minion ID generation, branch parsing)
- **Integration tests:** Test GitHub API interactions (may use mocks)
- **Pre-commit tests:** All tests must pass before commits are allowed
- Use `just test-verbose` for verbose test output with `--nocapture`

## Documentation Maintenance

When making changes, keep docs in sync:

- **Config fields:** When adding, removing, or renaming fields in `LabConfig` (or its nested structs in `src/config.rs`), update `docs/config.example.toml` to match. CI will fail if the example doesn't parse.
- **CLI commands:** When adding or removing CLI subcommands in `src/main.rs`, update the README.md command list. CI will fail if a non-hidden subcommand is missing from README.md.
- **Filesystem layout:** When changing the `~/.gru/` directory structure (paths in `src/workspace.rs`), update the Filesystem Layout section in this file.

## Important Implementation Notes

### Claude Code Integration
- Stream JSON output is the **primary** interface for monitoring Minions
- Session IDs maintain conversation context across restarts
- `--dangerously-skip-permissions` enables autonomous operation
- See `experiments/DMX_ANALYSIS.md` for approach comparison (CLI + Stream Parsing scored 0.735)

### GitHub Integration
- Never stage files with `git add -A` - always be explicit
- Authentication priority: `gh` CLI token (`gh auth token`), then `GRU_GITHUB_TOKEN` env var as fallback
- Labels drive state machine: `gru:todo` → `gru:in-progress` → `gru:done`/`gru:failed` (`gru:waiting` while a Minion's question is open, on the issue or the PR)
- Comments use YAML frontmatter for structured events
- Issue/PR parsing supports both numbers (when in repo) and full GitHub URLs

### PR Feedback from Outsiders
- Only comments, reviews and inline comments by `OWNER`, `MEMBER`, `COLLABORATOR`, or a trusted bot (`[agent] trusted_bots`, plus Copilot's reviewer) count. `TrustedAuthors` in `feedback_trust.rs` decides by what GitHub reports about the author, never by the text: anybody can copy a Minion's signature or a Gru marker
- `FeedbackFilter` adds the log line (`warn`, once per item and process). Check trust before looking at signatures
- It applies to the monitor (GraphQL and REST), the Lab's wake scan, merge readiness, and the merge judge's comment counts, prompt and open threads. New code that reads PR feedback has to use it too
- Prompts of agents that may read comments themselves include `reading_comments_note()` (`{{ reading_comments_note }}` in prompt files), which names the trusted bots. The `review` prompt gets the comments from Gru, already filtered (`{{ review_comments }}`)

### Issue Dependencies
- **Body-text convention:** Use `**Blocked by:** #X, #Y` in issue bodies to declare dependencies
  - Must be on a single line (only the first line after the marker is parsed)
  - Use `#` prefix for issue numbers (bare numbers are ignored)
  - Cross-repo references (`owner/repo#123`) are skipped with a warning
  - Example: `**Blocked by:** #10, #20, #30`
- **Two-layer checking:** The native GitHub dependencies API is called first; body parsing is the fallback when the API is unavailable
- **Native API resolution:** API result is authoritative when available (200). Body text is sole source on 404 (GHES)
- **Mutually exclusive:** When the API returns a result (even an empty list), it is the sole source of truth — body-text blockers are not merged in. Body parsing is only used when the API is unavailable
- **GHES compatibility:** When the native dependencies API returns 404, Gru falls back to body-text parsing only. No functionality is lost — body-text deps work identically
- **Error handling:** 403/500/502/503 errors are logged as warnings and cause fallback to body parsing (same as 404). If body has blockers, each is looked up and only open ones (or ones whose lookup failed) block. If body has no blockers, the issue is treated as unblocked
- **`gru do` behavior:** Warns about open blockers but proceeds (user explicitly chose the issue). Use `--ignore-deps` to suppress
- **`gru:waiting` label:** Not used for dependencies. It marks an issue whose Minion asked a question (see Clarifying Questions). For github.com, the native API provides `is:blocked` visibility. For GHES without native deps, body-text dependencies have no GitHub UI representation
- **Implementation:** `src/dependencies.rs` — see `plans/ISSUE_DEPENDENCIES_PRD.md` for full design

### Clarifying Questions
- The agent ends its turn with a `<gru-question>` block; `src/commands/fix/question.rs` parses it, posts it with a hidden `<!-- gru:question minion_id=M042 n=1 -->` marker, and moves the issue from `gru:in-progress` to `gru:waiting`
- The Minion's phase becomes `Waiting`: not active (the Lab doesn't resume it) and not terminal (`gru resume` and `gru do` continue its session). `gru clean` and the archive TTL leave it alone while the issue is open
- `answer_pending` in the registry outlives the `Waiting` phase: it is cleared only when an agent run that was told to look for the answer succeeds, so an interrupted resume doesn't lose the question
- At most `MAX_QUESTIONS` (3) posted questions per Minion (failed posts don't count, but their marker number isn't reused). Past that, or with `gru do --no-questions` / `questions = false` in the config, Gru ignores the block and tells the agent once to go on with its best guess
- `gh` rejects removing a label the repo doesn't have, so issue state transitions in `github.rs` read the issue's labels first and remove only those present, including a leftover `gru:waiting`
- A resume that can't take `gru:waiting` off the issue stops before the agent starts, and the Minion stays `Waiting`
- Each poll, `resume_answered_minions` in `lab.rs` reads the comments on the issues of waiting Minions and spawns `gru resume` once a maintainer (`OWNER`, `MEMBER`, `COLLABORATOR`) replied to the latest question. The question is found by its comment ID (`question_comment_id` in the registry), because anyone can copy the marker. `Replies` in `question.rs` leaves out bots and Gru's own comments, which are recognized by their content (`is_gru_comment`), since Gru posts from its user's account
- `run_agent_phase` puts the question and the replies into the prompt and logs them as `Answer` events, whoever started the resume. If that agent run fails, the Minion goes back to `Waiting` with a comment instead of `Failed`. The Lab reports resumes that fail before the agent runs. `failed_answer` in the registry keeps it from retrying until there is a newer reply. If the Lab can't post that comment, it holds the Minion back with a growing delay (`report_holds` in `retry_queue.rs`)
- If no maintainer replied within `[agent] question_timeout` (default 30 minutes; `0` or `"none"` turns it off), the Lab resumes the Minion the same way, with the question's comment ID in place of a reply's, so `failed_answer` makes the timeout apply once per question
- `gru resume` reads the replies again, so a late one still counts. Without a maintainer's reply, `Replies::record` logs a `NoAnswer` event and posts the default once, with a `<!-- gru:no-answer ... -->` marker. This also applies to a resume by hand, but not after input through `--prompt` or `gru attach` (`input_since_question` in the registry), which may have been the answer
- If the replies can't be read or that comment can't be posted, even after retries, the resume stops before the agent starts, and the Minion stays `Waiting`
- If the question's comment is gone, the Lab says so once, with a `<!-- gru:question-missing ... -->` marker that later polls look for
- Agents that comment on issues with `gh` themselves have to end the comment with `<!-- gru -->`, or it counts as an answer
- The Lab starts nothing else on an issue whose latest Minion is `Waiting`, whatever its labels, and puts `gru:waiting` back
- Once the PR exists (review and comment responses, CI fixes), `src/commands/fix/monitor/pr_question.rs` posts the block on the PR and labels the PR `gru:waiting`. The phase stays `MonitoringPr`; `pr_question` in the registry marks the open question, and both kinds count toward `MAX_QUESTIONS`
- While `pr_question` is set, the monitor loop only looks for the answer (`wait_for_answer`). A CI fix that asks ends with `CiQuestion` from `ci.rs`; the answer goes to the Minion's own session
- A PR question times out after `question_timeout` too, counted from `asked_at` in `pr_question`. `look_for_answer` posts the default with the `gru:no-answer` marker, reads the comments again (a late reply still counts, and a `gru:late-answer` comment then corrects the record), checks `timeout_deadline` again, and only then starts the agent; if it can't post, it tries again at the next look. The Lab wakes a `Completed` Minion for it (`PrAnswer::TimedOut`), and the woken monitor does the rest; both read the current config file (`question_timeout_in_worker`), so they agree on the timeout. The question's comment ID goes into `failed_answer` if that run fails, so this applies once per question. A look that ends in waiting, or a failed run, resets `attempt_count`, so the Lab can still wake the Minion for a later answer. `gru attach` turns it off for the open question (`other_input`)
- If a PR question can't be posted, a response goes on without an answer (`PR_REFUSAL_PROMPT`), and later CI fixes of that monitor may not ask (`ci_question_failed`). A CI fix may not ask either if the Minion has no session that could get the answer
- A passed `timeout_deadline` doesn't fail a Minion with an open question (`waits_for_answer`). For a PR question the Lab keeps it `Completed`, says so once per answer (`report_expired_on_pr`), and `--timeout` on a resume clears `failed_answer` so the same answer is passed on. A question that times out after the deadline is reported the same way, also by a running monitor (once per question, with a `gru:question-expired` marker), which still passes on answers
- `gru:waiting` stays on the PR until the answer run succeeded and its commits are pushed; `waiting_label_left` in the registry keeps the monitor and the Lab retrying its removal. If the registry can't be read, a question may be open, so the monitor stops
- Maintainers' replies passed to the agent are kept in `answered_comments` by node ID (GraphQL polls have no numeric ID), so they aren't delivered again as new PR comments
- `gru:waiting` holds the merge judge (`has_open_question` in `merge_judge/mod.rs`), and `minion_has_pr_entry` keeps the sweep off the PR. The Lab wakes a `Completed` Minion with an open PR question only for an answer, or when the question timed out

### Worktree Management
- Worktree paths use branch names as directory paths (e.g., `minion/issue-42-M001/`)
- Create from bare repos to avoid conflicts
- Stale worktrees are automatically force-removed if they exist
- Multiple minions can work on same issue sequentially (git handles locking)
- Remove worktrees from outside (not from within themselves)
- Use `gh pr merge --auto` to avoid checkout conflicts on merge
- Post-merge cleanup: remove worktree + delete branch from bare repo
- git removes a worktree with submodules only with `--force`, and then checks nothing itself. So the Lab, and `gru clean` without `--force`, first run `check` in `src/commands/clean/submodules.rs`, and again once they hold the clean barrier. The worktree stays if one of the submodules has
  - commits on no remote-tracking branch (local branches, detached `HEAD`, stash)
  - uncommitted changes. Each one's status is read by itself, as that of the worktree can leave them out
  - files that `git status` doesn't check for changes (`git update-index --assume-unchanged` or `--skip-worktree`), whether they changed or not
  - a rebase, merge or the like in progress, which may have set work aside that neither the status nor a ref shows
  - worktrees of its own (`git worktree add` in the submodule)
- It also stays if a nested repository was committed without an entry in `.gitmodules` (that may be the only place its files exist), if the directory of a submodule has files but no `.git` (it isn't initialized, or was dropped), whatever they are, or if any of this can't be checked. `gru clean --force` removes it in all these cases
- "Submodules" includes nested ones, those whose repository is inside the checkout, and those that the checked-out commit doesn't have any more, as long as their repository is in `modules` in the git directory. If another repository has taken the place of a dropped one, that is checked too
- Limits of the check for commits: the Lab trusts remote-tracking branches here, although it doesn't for the worktree's own branch, because submodules have no PR to go by. Tags are ignored, so a commit that only a local tag has is lost, and a submodule pinned to a commit that is on no remote branch (only on a tag, for example) keeps the worktree. In shallow clones, the commits in git's `shallow` file count as pushed, because they were fetched. With a depth of 1 (`shallow = true`) that includes the pinned one, but with a higher depth only its oldest fetched ancestor, so a submodule pinned behind its branch then keeps the worktree. Shallow submodules are clones of a single branch, in which `git push` creates no remote-tracking branch for others, so pushed work keeps the worktree until `git fetch origin <branch>:refs/remotes/origin/<branch>`. Commits that only the reflog has are lost, as in the worktree itself. If the checkout is already gone, `modules` isn't checked
- Other limits: a record of a submodule's worktree that was deleted by hand keeps the worktree until `git worktree prune` in the submodule. If a commit moved a submodule and git left the old checkout behind, changes in that one are found only if git doesn't ignore its path

### Error Handling
- Retry with exponential backoff for transient failures
- CI auto-fix: max 2 agent runs (`MAX_CI_FIX_ATTEMPTS` in `ci.rs`), then escalate. CI is checked again after the last one's push, and CI timeouts have their own limit (`MAX_CI_TIMEOUTS`)
- Jobs that GitHub refused to start over billing are recognized by their check run's annotation (`find_refusal` in `ci.rs`). They start no agent and count no attempt, even if other checks really failed. `src/commands/fix/monitor/ci_refusal.rs` comments on the PR once and sets `gru:blocked`. `ci_refusal` in the registry is saved before that and records what was done, so a restarted monitor or the Lab does what is missing; it also keeps the number of fix runs so far. Gru looks again every 5 minutes, never reruns the jobs, and removes the labels once the checks have run. If no monitor runs, `reconcile_refused_ci` in `lab.rs` does this, also with `--no-resume` or for a Minion that can't be woken any more. While `ci_refusal` is set, the PR isn't merged by the monitor or the sweep. The issue goes back to `gru:done` only if it is still `gru:blocked` and no newer Minion works on it. If the annotations can't be read, the failure counts as an ordinary one
- A CI fix that times out (20 minutes) and leaves commits, uncommitted changes to tracked files, or a merge in progress gets one follow-up run (10 minutes, `CI_FIX_FOLLOW_UP_TIMEOUT_SECS`) to finish or undo it, which doesn't count as an attempt. If uncommitted changes or a merge are still there after that, Gru escalates; commits alone are pushed, and CI checks them. Every CI escalation comment says what is left in the worktree; Gru never discards or commits it.
- Leftover work is compared per file (staged and working copy) with the worktree before the first fix run (`LeftoverWork` in `ci.rs`), so other people's edits don't count
- While a follow-up run is unfinished, `.gru_ci_follow_up.json` in the Minion directory records it. If the agent's quota or a restart cuts it off, the monitor loop runs it again (`continue_ci_follow_up`), and until then Gru doesn't push, rebase or merge the PR
- Ctrl-C while the monitor waits for or fixes CI ends monitoring, and no agent is started any more
- PR monitor API retries: max 5 attempts (`DEFAULT_MAX_RETRIES` in `pr_monitor.rs`)
- Escalate via comments with `gru:blocked` label
- CI failures analyzed and auto-fixed when possible
- Proper context in error messages using `anyhow::Context`

### Async/Await Patterns
- Use Tokio for async runtime (`#[tokio::main]`)
- Async file operations with `tokio::fs`
- Async process spawning with `tokio::process::Command`
- Async stream parsing with `AsyncBufReadExt`
- Timeout support with `tokio::time::timeout`

### Code Quality
- All code must pass `cargo clippy --all-targets -- -D warnings`
- Format with `cargo fmt --all`
- Avoid `#[allow(dead_code)]` for public APIs - only use during development
- Use `anyhow::Result` for error handling
- Use `Context` trait to add context to errors

## Filesystem Layout

```
~/.gru/
├── repos/              # Bare git repositories
│   └── owner/
│       └── repo.git/       # incl. gru-clean.lock (per-repo `gru clean` flock)
├── work/               # Active Minion workspaces
│   └── owner/
│       └── repo/
│           └── minion/
│               └── issue-42-M001/      # Minion directory (metadata)
│                   ├── events.jsonl     # Stream events log
│                   ├── .gru_pr_state.json  # PR state
│                   ├── .gru_ci_follow_up.json  # CI fix whose follow-up run isn't done
│                   ├── PR_DESCRIPTION.md   # PR description (when ready)
│                   └── checkout/        # Git worktree (repo files)
│                       ├── .git
│                       ├── src/
│                       └── Cargo.toml
├── state/              # Local state
│   ├── next_id.txt     # Minion ID counter
│   ├── minions.json    # Persistent Minion registry
│   ├── minions.json.lock  # Registry file lock
│   ├── logs/           # Lab and worker logs
│   │   ├── lab.log     # `gru lab` output (rotated: lab.log.1, lab.log.2, ...)
│   │   └── <owner>-<repo>-issue-<n>.log, resume-<id>.log  # Per-worker logs, pruned after 30 days
│   ├── minions/        # Per-Minion advisory lockfiles (issue #865)
│   │   ├── <minion_id>.lock     # Held for lifetime of owning worker/resume/attach process
│   │   └── <minion_id>.cleanup  # Extra lock `gru clean` holds while deleting a minion (marks cleanup vs live owner)
│   ├── build_jobs/     # Slots for compile jobs, shared by all Minions (issue #1087)
│   │   ├── <n>.lock    # Locked by the worker whose agent's builds use the slot; the jobserver pipe itself is in the temp directory
│   │   └── wanted.lock # Locked (shared) while a run with a build has no slot, so that others give some back
│   └── agent_quota/    # Agent quota pauses (issue #1005)
│       ├── <backend>-<model>-<hash>.json  # {"backend", "binary", "model", "until", "message", "limited_by"}; ignored once expired.
│       │                                  # <model> is "all" for a general limit, or "setting_..." for agents with that `model` setting; <hash> covers backend, binary and model
│       └── <backend>-<model>-<hash>.lock  # Serializes updates of that pause
└── archive/            # Event logs of Minions whose merged worktree the Lab removed; deleted after 30 days
    └── <minion_id>/
        └── events.jsonl
```

**Path concepts:**
- **`minion_dir`** — top-level minion directory for metadata. What `workspace.work_dir()` returns.
- **`checkout_path`** — `minion_dir/checkout/`. The actual git worktree where Claude runs.
- Legacy worktrees (no `checkout/` subdir) are auto-detected at runtime.

## Future Phases

- **V2:** Multi-Lab coordination, distributed locking via GitHub Projects, ACP integration
- **V3:** Tower web UI, WebSocket live updates, OAuth auth
- **V4:** Issue dependency DAG, RAG embeddings, learned prioritization
- **V5:** Multi-repo orchestration, cost accounting, notifications

See `docs/DESIGN.md` for full architecture and `docs/DECISIONS.md` for quantitative decision analysis.
