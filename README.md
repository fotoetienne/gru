# Gru

[![CI](https://github.com/fotoetienne/gru/actions/workflows/ci.yml/badge.svg)](https://github.com/fotoetienne/gru/actions/workflows/ci.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Docs](https://img.shields.io/badge/docs-fotoetienne.github.io%2Fgru-blue.svg)](https://fotoetienne.github.io/gru/)

**File a GitHub issue. Gru turns it into a merged PR.**

Gru Lab is a local daemon that watches your repos for issues labeled `gru:todo`. For each one it spawns a Minion, a coding agent in its own git worktree, which implements the change, opens a PR, fixes CI failures, answers review comments, and rebases until the PR is ready to merge. You stay in GitHub, or in whatever LLM session you were already using to think through the work.

![Animated terminal demo: claude -p files two gru:todo issues, the second blocked by the first. gru lab spawns a Minion for the first issue, then for the second once its blocker merges, and gru status shows the second Minion working](https://raw.githubusercontent.com/fotoetienne/gru/main/docs/demo.gif)

Gru is **agent-agnostic**. It ships with backends for [Claude Code](https://github.com/anthropics/claude-code), [OpenAI Codex](https://github.com/openai/codex), [Pi](https://github.com/earendil-works/pi-mono), [Antigravity](https://antigravity.google/docs/install), and [Barehand](https://github.com/fotoetienne/barehand), and its pluggable architecture makes it straightforward to add more.

## The Workflow

1. **Talk it through.** Work out the problem in a chat with Claude Code, Codex, or any agent that can run `gh`.
2. **File issues.** Ask the agent to file one or more GitHub issues labeled `gru:todo`. For multi-step work, ask it to set blocked-by relationships so Minions pick the issues up in order. [docs/LAB.md](docs/LAB.md#filing-issues-from-an-agent-session) has example prompts.
3. **Let the Lab run.** `gru lab` claims each unblocked issue and works it to a PR. When a PR merges and closes its issue, the next issue in the chain becomes eligible.

```
you + an LLM ──▶ issues labeled gru:todo ──▶ gru lab ──▶ Minions ──▶ PRs ──▶ merged
```

## What a Minion Does

Each issue gets its own Minion, which carries the work from issue to merge:

- **Implements and tests** the change in an isolated git worktree, so your own checkout is never touched
- **Reviews its own work** with a code-reviewer subagent before opening the PR, then posts a review on the PR and addresses what it finds
- **Fixes CI failures** by feeding the logs back to the agent (up to 2 attempts before escalating)
- **Responds to review comments** from the repo's maintainers and trusted review bots
- **Rebases and resolves merge conflicts** when the base branch moves
- **Merges** when the PR is labeled `gru:auto-merge` and an LLM merge judge decides it's safe; otherwise it waits for you

## 🚀 Quick Start

```bash
# Install (macOS Apple Silicon — see Installation for other platforms)
curl -fL https://github.com/fotoetienne/gru/releases/latest/download/gru-aarch64-apple-darwin.tar.gz | tar xz
sudo mv gru /usr/local/bin/

# Initialize a repo: creates a bare mirror and the gru:* labels, and adds it to the Lab config
gru init owner/repo

# Start the Lab (gru init added the repo to ~/.gru/config.toml)
gru lab
```

`gru lab` runs in the foreground. Leave it running, and from another terminal or GitHub, hand it work: ask your agent to file an issue labeled `gru:todo`, or add the label to an existing issue.

## 🧪 Lab Mode

`gru init` adds the repo to `daemon.repos` in `~/.gru/config.toml`, so `gru lab` with no arguments watches every repo you've initialized. Set `max_slots` in the `[daemon]` section to run more than 2 Minions at once.

While it runs, the Lab skips issues with open blockers, wakes Minions up when their PR gets a new review or a merge conflict, merges `gru:auto-merge` PRs once they're ready (with an LLM merge judge while a Minion is monitoring the PR, and always when the repo has a `MERGE_POLICY.md`), and resumes interrupted Minions after a restart. When a Minion can't make progress, it labels the issue `gru:blocked` or `gru:failed` and leaves a comment instead of looping.

[docs/LAB.md](docs/LAB.md) covers the configuration and flags, dependencies, the label reference, both auto-merge paths, merge policies, the failure paths, restart behavior, and example prompts for filing issues from an agent session.

## 👀 Watching Minions

Each agent session is a "Minion." Track and control them with:

```bash
gru status              # List all active Minions
gru status M001         # Details for a specific Minion
gru logs M001           # View event stream
gru attach M001         # Attach terminal to a running Minion
gru stop M001           # Stop a running Minion
gru resume M001         # Resume a stopped Minion (runs in this terminal; Ctrl-C stops it)
gru rebase M001         # Rebase a Minion's branch onto latest base
gru path M001           # Print the Minion's worktree path
gru clean               # Remove worktrees for merged/closed PRs
```

```
MINION AGENT  REPO       ISSUE TASK PR  BRANCH               MODE                 UPTIME TOKENS
M001   claude owner/repo #42   do   #43 minion/issue-42-M001 running (autonomous) 5h     68 in / 16.1k out
M002   codex  owner/repo #44   do   -   minion/issue-44-M002 running (autonomous) 2m     -
```

### MCP Server

Gru can run as an MCP server, so the same LLM session you file issues from can check on the Minions working them:

```bash
gru mcp install      # Register in ~/.claude.json
gru mcp uninstall    # Remove from ~/.claude.json
gru mcp              # Start the stdio server (invoked by Claude)
```

Once installed, Claude Code sessions can query Minion status, read Minion logs, and look up Gru guides without leaving the conversation.

## 📦 Installation

### Prerequisites

- [GitHub CLI](https://cli.github.com/) (`gh`), authenticated
- At least one agent backend:
  - [Claude Code](https://github.com/anthropics/claude-code) (default) — `npm install -g @anthropic-ai/claude-code`
  - [OpenAI Codex](https://github.com/openai/codex) (optional) — `npm install -g @openai/codex`
  - [Pi](https://github.com/earendil-works/pi-mono) (optional) — see [docs/AGENTS.md](docs/AGENTS.md)
  - [Antigravity](https://antigravity.google/docs/install) (optional) — `agy` CLI; see [docs/AGENTS.md](docs/AGENTS.md)
  - [Barehand](https://github.com/fotoetienne/barehand) (optional) — `barehand` CLI; see [docs/AGENTS.md](docs/AGENTS.md)

### Download a Prebuilt Binary

Grab the latest release from [GitHub Releases](https://github.com/fotoetienne/gru/releases/latest):

```bash
# Set target: aarch64-apple-darwin, x86_64-apple-darwin, or x86_64-unknown-linux-gnu
TARGET=aarch64-apple-darwin

# Download binary and checksum
curl -fLO "https://github.com/fotoetienne/gru/releases/latest/download/gru-${TARGET}.tar.gz"
curl -fLO "https://github.com/fotoetienne/gru/releases/latest/download/gru-${TARGET}.tar.gz.sha256"

# Verify checksum
sha256sum --check "gru-${TARGET}.tar.gz.sha256" 2>/dev/null \
  || shasum -a 256 --check "gru-${TARGET}.tar.gz.sha256"

# Install
tar xzf "gru-${TARGET}.tar.gz"
sudo mv gru /usr/local/bin/
```

### Install from Source

Requires [Rust](https://rustup.rs/) 1.73 or later.

```bash
git clone https://github.com/fotoetienne/gru.git
cd gru
cargo install --path .
```

The `gru` binary is installed to `~/.cargo/bin/gru`. Make sure `~/.cargo/bin` is on your `$PATH`.

### Upgrading

```bash
gru upgrade           # Install the latest release
gru upgrade --check   # Only report; exits 10 if a newer version is available
gru upgrade --force   # Reinstall the latest release even if up to date
```

`gru upgrade` installs the latest [GitHub release](https://github.com/fotoetienne/gru/releases/latest). If `gru` lives in `~/.cargo/bin`, it rebuilds from the release tag with `cargo install`; otherwise it downloads the prebuilt binary for your platform, verifies it against the release's SHA-256 checksum, and replaces the current binary in place. If the binary lives in a root-owned directory like `/usr/local/bin`, it saves the verified binary and prints the `sudo install` command to finish. Your existing install is left untouched if anything fails.

For a detailed walkthrough, see [docs/GETTING_STARTED.md](docs/GETTING_STARTED.md).

## 🛠️ Other Commands

### Run a single issue

`gru do` runs one Minion outside the Lab. The Minion goes through the same lifecycle (worktree, PR, CI, reviews) as a background worker, and `gru do` streams its progress to your terminal. Once the worker has started, Ctrl-C only stops the stream; use `gru stop <id>` to stop the Minion. If you interrupt `gru do` while it's still starting up, check `gru status` to see whether the worker was launched.

```bash
gru do 42                                        # By issue number (from within the repo)
gru do https://github.com/owner/repo/issues/42   # By URL (from anywhere)
gru do 42 --timeout 30m                          # With a timeout
gru do 42 --discuss                              # Review the prompt before launching
gru do 42 --no-questions                         # Never pause to ask a question
```

### Hand off your own PR

`gru adopt` gives a PR you wrote yourself (by hand or in an interactive agent session) to a Minion. The Minion checks out the PR's branch and skips implementation: it fixes CI failures, responds to review comments and rebases on conflicts until the PR merges. You can keep pushing to the branch. The agent only commits; Gru does the pushing, pulling in your commits first and refusing to push if that would drop any of them. When the PR conflicts with the base branch, Gru rebases the whole branch (your commits included) and force-pushes, so run `git pull --rebase` before pushing again.

```bash
gru adopt 43                                       # By PR number (from within the repo)
gru adopt https://github.com/owner/repo/pull/43    # By URL (from anywhere)
gru adopt 43 --auto-merge                          # Merge once readiness checks pass
```

The PR must link an issue (`Fixes #42`), come from a branch in the same repo (not a fork), and be authored by you. Pass `--any-author` to adopt someone else's PR. `gru clean` removes the worktree after merge but never deletes the remote branch.

On adoption the Minion treats review comments posted after the PR's latest commit as new, so on a long-running PR its first round may revisit threads you already resolved.

### Review PRs

```bash
gru review 42
gru review https://github.com/owner/repo/pull/42
```

### Interactive Chat

```bash
gru chat
gru chat --repo owner/repo
```

### Product Manager / TPM

Interactive sessions for shaping work before it becomes issues:

```bash
gru pm                                 # Interactive product manager session
gru pm "write a PRD for hooks feature" # Start with a prompt
gru tpm                                # Interactive TPM session
gru tpm "what's the critical path?"    # Start with a prompt
```

### Custom Prompts

```bash
gru prompt my-prompt --issue 42
gru prompts                        # List available prompts
```

## 🤖 Multi-Agent Support

Gru is not tied to any single AI backend. Set a default in `~/.gru/config.toml`; the Lab uses it for every Minion it spawns:

```toml
[agent]
default = "codex"
```

Or pick one per command with `--agent`:

```bash
gru do 42 --agent codex     # OpenAI Codex
gru do 42 --agent pi        # Pi
gru do 42 --agent antigravity  # Antigravity
gru do 42 --agent barehand     # Barehand
gru review 42 --agent codex
gru prompt my-prompt --agent codex
gru chat --agent pi         # Interactive sessions: claude, pi, or barehand only
gru pm --agent pi
gru tpm --agent pi
```

Provider authentication and model selection for Pi are configured on Pi's own side, not
Gru's — Gru optionally forwards `[agent.pi].model`/`.thinking` if set, but otherwise Pi
uses whatever it is already configured for. See [docs/AGENTS.md](docs/AGENTS.md) for setup details and feature comparison.

## ⚙️ Configuration

All configuration lives in `~/.gru/config.toml`. Everything is optional — Gru works out of the box with sensible defaults.

Copy the annotated example to get started:

```bash
cp docs/config.example.toml ~/.gru/config.toml
```

Check the file after editing it:

```bash
gru config check                  # Validate it, report unknown keys, show each repo's agent
gru config check --config <path>  # Check another file
```

Key options: watched repos, polling intervals, concurrency slots, default agent backend, merge confidence threshold, and GitHub Enterprise Server hosts. See [docs/config.example.toml](docs/config.example.toml) for the full reference.

## How It Works

1. `gru init owner/repo` creates a bare git mirror at `~/.gru/repos/` and the `gru:*` labels, and adds the repo to `daemon.repos`
2. `gru lab` polls for `gru:todo` issues, skips any with open blockers, and claims the rest (`gru:todo` → `gru:in-progress`)
3. Each Minion gets an isolated worktree under `~/.gru/work/`, so your own checkout is never touched
4. The agent reads the issue, explores the code, makes changes, and runs tests, while Gru monitors it via streaming JSON
5. After committing, the agent spawns a `code-reviewer` subagent to check for correctness, security, conventions, and test coverage, and addresses what it finds before the PR is created
6. Gru opens a PR, watches CI, and feeds failures back to the agent for auto-fix (up to 2 attempts before escalating)
7. Review comments and merge conflicts wake the Minion to respond or rebase
8. With `gru:auto-merge`, the monitoring Minion asks an LLM merge judge whether the PR is safe to merge; otherwise it waits for you
9. Labels track issue state on GitHub: `gru:in-progress` while the Minion works, `gru:done` once the PR is open, `gru:waiting` while a question it asked on the issue or PR is open, `gru:failed` or `gru:blocked` when it needs help

## 🗺️ Roadmap

V1 is feature-complete: Lab mode, autonomous issue fixing, worktree isolation, issue dependencies, CI monitoring, PR lifecycle management, multi-agent backends, and Minion management.

Future plans include multi-Lab coordination (V2), a web UI (V3), RAG embeddings and learned prioritization (V4), and multi-repo orchestration (V5). See [docs/DESIGN.md](docs/DESIGN.md) for the full architecture vision.

## 🤝 Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for dev setup, build commands, testing, and PR workflow.

## License

[Apache License, Version 2.0](LICENSE)

## Related Projects

- [Claude Code](https://github.com/anthropics/claude-code) — CLI for Claude
- [OpenAI Codex](https://github.com/openai/codex) — CLI for OpenAI models
- [Antigravity](https://antigravity.google/docs/install) — `agy` CLI for Gemini models
- [Barehand](https://github.com/fotoetienne/barehand) — minimal harness for Anthropic and OpenAI-compatible APIs
- [Emdash](https://github.com/generalaction/emdash) — Orchestration layer supporting 15+ agent CLIs
- [Code Conductor](https://github.com/ryanmac/code-conductor) — Parallel Claude Code sub-agents with GitHub-native orchestration
- [Beads](https://github.com/steveyegge/beads) — Git-backed issue tracker with persistent agent memory
- [Worktree CLI](https://github.com/agenttools/worktree) — Git worktree management for coding agents
- [Vibe Kanban](https://www.vibekanban.com/) — Local orchestration with kanban-style task management
- [Cowork](https://support.claude.com/en/articles/13345190-getting-started-with-cowork) — Claude Desktop autonomous task execution

---

<p align="center">made with ❤️ by <a href="https://github.com/fotoetienne/gru">gru</a></p>
