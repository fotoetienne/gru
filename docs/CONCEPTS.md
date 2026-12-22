# Gru Concepts

Gru runs AI agents that autonomously fix GitHub issues end-to-end. Here is the mental model.

---

## Minions

A **Minion** is one agent session working one issue, with a unique ID (M000, M001, M002…). The Lab spawns a Minion for each `gru:todo` issue it claims, and the Minion carries the issue the rest of the way: it implements the change, opens a PR, fixes CI failures, responds to review comments, and rebases until the PR merges.

If a Minion fails and the issue is picked up again, a fresh Minion with a new ID takes over.

## Worktrees

Each Minion works in an isolated **git worktree** under `~/.gru/work/`. Your main working directory is never touched. Multiple Minions can work in parallel on different issues without stepping on each other.

```
~/.gru/work/owner/repo/minion/issue-42-M001/
└── checkout/   ← the actual git worktree
```

The worktree's branch is named `minion/issue-42-M001`. Worktrees persist after the PR merges; run `gru clean` to remove them. The Lab deletes only their [build output](LAB.md#build-output) earlier.

## Labels as State

GitHub labels are Gru's state machine. Gru looks for labels to decide what to do next.

**Issue labels:**

| Label | Meaning |
|---|---|
| `gru:todo` | Ready for a Minion to pick up |
| `gru:in-progress` | Claimed by a Minion, work underway |
| `gru:done` | PR opened; the Minion keeps monitoring it |
| `gru:failed` | The Minion failed: a resumed agent exited with an error, resume attempts ran out, or the Lab found an expired `--timeout` deadline when resuming |
| `gru:blocked` | Needs a human; the Minion left a comment saying why |
| `gru:waiting` | The Minion asked a question on the issue or PR and is paused; see [Questions](LAB.md#gruwaiting) |

**PR labels:**

| Label | Meaning |
|---|---|
| `gru:ready-to-merge` | All merge-readiness checks pass |
| `gru:auto-merge` | Merge the PR automatically when it's ready (can also go on the issue before it's claimed) |
| `gru:needs-human-review` | The merge judge wants a human to look |

Add `gru:todo` to an issue to queue it. Remove it to dequeue.

## GitHub as Database

Gru has no external database. Everything lives in GitHub:

- **Issues** are the task queue
- **Labels** are the state
- **PRs** are the output
- **Comments** are the logs

This means Gru's task state is visible in the GitHub UI, survives restarts, and requires no setup beyond `gh` auth. (Some local runtime metadata — Minion IDs, registry — lives under `~/.gru/state/`.)

## Lab Mode

`gru lab` is how Gru normally runs. It's a daemon that runs in your terminal (Minions it starts keep running if you stop it with Ctrl-C) and polls the repos in `daemon.repos` (every 30 seconds by default, backing off to 5 minutes when idle), skips issues with open blockers, and claims `gru:todo` issues up to `max_slots` (default 2) at a time.

```bash
gru lab   # watches all repos in ~/.gru/config.toml
```

`gru init owner/repo` adds a repo to `daemon.repos`. Besides claiming issues, the Lab resumes interrupted Minions, wakes up exited Minions when their PR gets a new review or merge conflict, and merges `gru:auto-merge` PRs that no Minion is attached to. [Lab Mode](LAB.md) has the details.

To run one issue without the Lab, use `gru do 42`. The Minion goes through the same lifecycle.

## Agent Backends

Gru's orchestration is backend-agnostic. The default backend is Claude Code CLI, but you can configure others (e.g., OpenAI Codex) in `~/.gru/config.toml`. The same lifecycle — claim, implement, PR, monitor, review — runs regardless of which LLM is doing the work.

## The Lifecycle

```
Issue labeled gru:todo
        │  (skipped while it has open blockers)
        ▼
Lab claims it (gru:in-progress) and spawns a Minion
        │
        ▼
Agent implements and tests the change in a worktree, then commits
        │
        ▼
code-reviewer subagent checks the commit; agent addresses findings
        │
        ▼
PR opened (gru:done)
        │
        ▼
Minion posts its own review on the PR
        │
        ▼
Minion polls the PR (backs off to 5m) ◄───────────────────────────┐
        │                                                         │
        ├─ new review or PR comment ──► agent fixes and replies ──┤
        │                                                         │
        ├─ merge conflict ──► rebase and force-push ──────────────┤
        │                                                         │
        ├─ CI failed ──► auto-fix (up to 2 attempts) ─────────────┤
        │                  still failing ──► gru:blocked,         │
        │                                    keep polling ────────┤
        │                  not started over billing ──►           │
        │                    gru:blocked until rerun, no fix ─────┤
        │                                                         │
        ├─ ready to merge ──► gru:ready-to-merge                  │
        │     no gru:auto-merge ──► wait for a human ─────────────┤
        │     gru:auto-merge ──► LLM merge judge                  │
        │         merge ──► gh pr merge --squash --auto,          │
        │                   Minion exits                          │
        │         wait ──► re-check later ────────────────────────┤
        │         escalate ──► gru:needs-human-review,            │
        │                      keep polling (judge skipped) ──────┘
        │
        └─ PR merged or closed ──► Minion exits
```

The Minion also stops monitoring, without changing labels, when:

- the PR gets more than 5 rounds of review feedback or more than 5 rounds of PR comments,
- a rebase can't resolve the merge conflicts,
- monitoring reaches 24 hours,
- it queues an auto-merge that GitHub holds (for required checks or a merge queue), or
- the GitHub API fails 10 polls in a row (rate-limit errors don't count).

[When things go wrong](LAB.md#when-things-go-wrong) has the full list of failure paths.

If a rebase failed, it posts an escalation comment on the PR. If reviews are left unaddressed when it stops, it posts a comment saying so, with the `gru resume` command to restart it. If the Lab is running, a later review or merge conflict wakes the Minion up again, while its resume count is below `max_resume_attempts`. The count goes back to zero each time the Minion finishes a round of reviews or PR comments.

A PR is ready to merge when it isn't a draft, every check has passed, skipped, or come back neutral, no reviewer has an outstanding change request (a later comment-only review doesn't clear one), it has an approval (or the author's own review), and GitHub reports no conflicts. For the full list of failure paths and what to do about each, see [When things go wrong](LAB.md#when-things-go-wrong).
