# Gru

[![CI](https://github.com/fotoetienne/gru/actions/workflows/ci.yml/badge.svg)](https://github.com/fotoetienne/gru/actions/workflows/ci.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/fotoetienne/gru/blob/main/LICENSE)

**File a GitHub issue. Gru turns it into a merged PR.**

Gru Lab is a local daemon that watches your repos for issues labeled `gru:todo`. For each one it spawns a Minion, a coding agent in its own git worktree, which implements the change, opens a PR, fixes CI failures, answers review comments, and rebases until the PR is ready to merge. You stay in GitHub, or in whatever LLM session you were already using to think through the work.

![Animated terminal demo: claude -p files two gru:todo issues, the second blocked by the first. gru lab spawns a Minion for the first issue, then for the second once its blocker merges, and gru status shows the second Minion working](./demo.gif)

Gru ships with backends for [Claude Code](https://github.com/anthropics/claude-code), [OpenAI Codex](https://github.com/openai/codex), [Pi](https://github.com/earendil-works/pi-mono), [Antigravity](https://antigravity.google/docs/install), and [Barehand](https://github.com/fotoetienne/barehand). See [Agent Backends](AGENTS.md).

## The Workflow

1. **Talk it through.** Work out the problem in a chat with Claude Code, Codex, or any agent that can run `gh`.
2. **File issues.** Ask the agent to file one or more GitHub issues labeled `gru:todo`. For multi-step work, ask it to set blocked-by relationships so Minions pick the issues up in order.
3. **Let the Lab run.** `gru lab` claims each unblocked issue and works it to a PR. When a PR merges and closes its issue, the next issue in the chain becomes eligible.

```
you + an LLM ──▶ issues labeled gru:todo ──▶ gru lab ──▶ Minions ──▶ PRs ──▶ merged
```

## Where to go next

- [Getting Started](GETTING_STARTED.md): install Gru, start the Lab, and get your first PR.
- [Concepts](CONCEPTS.md): Minions, worktrees, labels, and the lifecycle of a PR.
- [Lab Mode](LAB.md): configuration, dependencies, auto-merge, failure paths, and restarts.
- [GitHub Enterprise Setup](GHES_SETUP.md): running against GitHub Enterprise Server.
- [GitHub repository](https://github.com/fotoetienne/gru), [releases](https://github.com/fotoetienne/gru/releases/latest), and [contributing guide](https://github.com/fotoetienne/gru/blob/main/CONTRIBUTING.md).
