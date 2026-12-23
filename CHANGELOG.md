# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `gru config check` (#1090) validates `~/.gru/config.toml`, reports unknown keys such as `daemon.max_slotz`, and shows the agent, backend, binary and model for each repo. `gru lab` now logs a warning at startup for each unknown key.
- Clarifying questions (#1055, #1056, #1058). A Minion that needs a human decision can ask on its issue; the issue then waits with the new `gru:waiting` label. Once an owner, member or collaborator answers in a comment, `gru lab` resumes the Minion with the answer; without the Lab, run `gru resume`. While it handles reviews or CI on its PR, it asks there instead; the PR is then labelled `gru:waiting` and isn't merged until the Minion has the answer. Turn it off with `gru do --no-questions` or `questions = false` in the config. Restart a running `gru lab` after upgrading: older versions can't read the registry entry of a waiting Minion.
- Agent quota pauses (#1005). When an agent reports its usage quota is exhausted, Gru pauses that backend until the reset instead of failing the issue. `gru lab` requeues the work for the reset without counting a retry attempt, Minions wait out the pause, and `gru status` lists paused agents. See `quota_fallback` and `quota_default_pause_mins` in `docs/config.example.toml`.

### Changed
- `gru do` and `gru resume` now exit with 1 when the agent exits with 3 or 4, which Gru reserves for "already running" and "quota exhausted" signals to `gru lab`. Scripts that matched those agent exit codes should check for 1 instead.
- An explicit `gru review` now posts a review even when the current HEAD already has one from this account, and prints a notice first. The built-in review prompt no longer tells the agent to skip in that case. Repos that override `.gru/prompts/review.md` with a copy of the old built-in prompt should remove its "cross-session guard" step. Automated self-reviews are still deduplicated before `gru review` is spawned (#942).

## [0.1.0] - 2026-03-19

Initial release of Gru, a local-first LLM agent orchestrator that autonomously works on GitHub issues using Claude Code.

### Added

#### Core
- `gru do` command for autonomous issue resolution — claims an issue, implements a fix, creates a PR, and responds to reviews
- Git worktree isolation — each Minion works in its own worktree under `~/.gru/work/`, created from bare repo mirrors
- Real-time stream parsing of Claude Code's JSON event stream (message lifecycle, tool calls, errors)
- Stuck detection with configurable inactivity thresholds (5-minute warning, 15-minute escalation)
- Monotonic Minion IDs in base36 format (M000, M001, ..., M0Z4)
- Persistent Minion registry (`~/.gru/state/minions.json`) with atomic file locking
- Token usage tracking (input, output, cache creation, cache read)

#### Lab Mode
- `gru lab` daemon for continuous repository monitoring and autonomous Minion spawning
- Configurable polling interval, concurrency slots, and target label
- Multi-repo watching in a single daemon process
- Auto-resume of interrupted Minions with per-session deduplication
- Wake-up scan for completed Minions with unaddressed reviews
- Graceful shutdown on SIGINT/SIGTERM with optional child process cleanup

#### PR Lifecycle
- CI monitoring with automatic failure classification (test, build, lint, format, timeout)
- CI auto-fix — invokes the agent with failure context, up to 2 retry attempts before escalating
- PR monitoring loop — polls for reviews, CI status, and merge state every 30 seconds
- Deterministic merge-readiness checks: not draft, CI passing, review approved, no conflicts
- LLM merge judge — evaluates whether review feedback was genuinely addressed before auto-merging
- `gru:auto-merge` label support with configurable confidence threshold
- Review response — detects changes-requested reviews and creates response comments
- Progress comments on PRs with YAML frontmatter for structured event tracking

#### Multi-Agent Backends
- Pluggable `AgentBackend` trait for backend-agnostic agent execution
- Claude Code CLI backend with session persistence across restarts
- OpenAI Codex CLI backend with event mapping to the shared `AgentEvent` model
- `AgentRegistry` for backend resolution (`--agent` flag on `gru do`, `gru review`, `gru prompt`)

#### Configuration
- TOML configuration at `~/.gru/config.toml` with daemon, agent, and merge sections
- GitHub Enterprise Server (GHES) support via named host definitions
- Named repo references (`"name:owner/repo"`) for enterprise hosts
- `gru init` command to set up workspace and create GitHub labels

#### Issue Management
- Issue dependency checking via GitHub's native dependencies API with body-text fallback
- `**Blocked by:** #X, #Y` body-text convention for declaring dependencies
- Label-driven state machine: `gru:todo` → `gru:in-progress` → `gru:done` / `gru:failed`
- Minion resolution by ID, issue number, or PR number

#### Developer Tools
- `gru attach` — open an interactive session on an existing Minion
- `gru resume` — resume a stopped Minion with optional additional instructions
- `gru chat` — interactive project-aware chat session
- `gru logs` — view Minion event streams with follow mode and raw JSONL output
- `gru status` — list active Minions from the registry
- `gru clean` — remove worktrees for merged or closed PRs
- `gru stop` — terminate a running Minion (SIGTERM or SIGKILL)
- `gru path` — resolve a Minion's worktree filesystem path
- `gru rebase` — rebase a Minion branch onto the base branch
- `gru prompt` — ad-hoc prompt execution with template variable support
- `gru prompts` — list available built-in and custom prompt files
- `gru review` — delegate PR review to an agent backend

[Unreleased]: https://github.com/fotoetienne/gru/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/fotoetienne/gru/releases/tag/v0.1.0
