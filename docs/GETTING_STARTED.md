# Getting Started with Gru

This guide takes you from installing Gru to your first PR opened by a Minion. You'll start the Lab, hand it an issue, and watch a Minion work it.

## Prerequisites

You need:

1. **GitHub CLI** (`gh`), authenticated:
   ```bash
   brew install gh       # or see https://cli.github.com/
   gh auth login         # follow the prompts
   gh auth status        # confirm: "Logged in to github.com"
   ```

2. **Claude Code**, the default agent backend:
   ```bash
   npm install -g @anthropic-ai/claude-code
   claude --version      # confirm it's installed
   ```
   To use OpenAI Codex, Pi, Antigravity, or Barehand instead, see [Agent Backends](AGENTS.md).

3. **Rust** 1.73 or later, only if you build Gru from source.

## Install Gru

Download a prebuilt binary (macOS Apple Silicon shown; `x86_64-apple-darwin` and `x86_64-unknown-linux-gnu` are also on the [Releases page](https://github.com/fotoetienne/gru/releases/latest)):

```bash
curl -fL https://github.com/fotoetienne/gru/releases/latest/download/gru-aarch64-apple-darwin.tar.gz | tar xz
sudo mv gru /usr/local/bin/
gru --version   # prints the version number
```

Or build from source:

```bash
git clone https://github.com/fotoetienne/gru.git
cd gru
cargo install --path .
gru --version
```

`cargo install` puts the binary at `~/.cargo/bin/gru`. Make sure `~/.cargo/bin` is on your `$PATH`.

## Initialize a repo

Tell Gru about the repo you want it to work on:

```bash
gru init owner/repo
```

This does three things:

- Creates a bare git mirror at `~/.gru/repos/owner/repo.git/`. Minions work in worktrees created from it, so your own checkout is never touched.
- Creates the `gru:*` labels in the repo.
- Adds `owner/repo` to `daemon.repos` in `~/.gru/config.toml`, creating the file if needed.

`gru init` stops with an error if `gh` isn't installed, `gh` isn't authenticated, or the mirror can't be cloned. Other problems show up as warnings, and `gru init` keeps going. A successful `gru init` doesn't mean the Lab can run Minions, so read the warnings before starting it:

- **No agent backend found:** none of `claude`, `codex`, `pi`, or `agy` (or a configured `[agent.<name>].binary`) is installed. Install one before starting the Lab, or every Minion it spawns will fail. The check passes if any backend is installed, so also make sure the one in `agent.default` (`claude` unless you changed it) is installed.
- **Can't add the repo to `daemon.repos` because the host has no dot** (such as `localhost`): there's no matching `[github_hosts.<name>]` entry. Add one (see [GitHub Enterprise Setup](GHES_SETUP.md) for the format) and run `gru init` again.
- **Couldn't read or update the config:** fix `~/.gru/config.toml` (often a TOML syntax error) and run `gru init` again.
- **Failed to create labels:** you probably need write access to the repo.

Rerunning `gru init` is safe.

Run `gru init` once per repo. Run it from inside a clone of the repo and you can leave off `owner/repo`.

## Start the Lab

```bash
gru lab
```

The Lab prints its settings and the repos it's watching, then polls them for issues labeled `gru:todo`. It polls right away, then every 30 seconds, backing off to 5 minutes while there's nothing to do. It runs in the foreground, so leave this terminal open and use another one for the next steps. The Lab itself is what runs in the foreground. Each Minion it starts runs as its own process and keeps going if you stop the Lab (see [Stop the Lab](#stop-the-lab)).

By default the Lab runs up to 2 Minions at once. To change that and other settings, see [Lab Mode](LAB.md).

## Hand it an issue

Gru works on any open issue labeled `gru:todo`. Start with something small and well scoped, such as a bug fix or a docs update with clear acceptance criteria.

The usual way is to have an agent file the issue. In a Claude Code (or other agent) session where you've talked through the change, ask:

> File this as a GitHub issue in owner/repo, labeled `gru:todo`. Include the acceptance criteria we discussed.

To use an existing issue instead, add the label yourself:

```bash
gh issue edit 42 --add-label "gru:todo" --repo owner/repo
```

On its next poll, which can take up to 5 minutes on an idle Lab, the Lab terminal shows the Lab claiming the issue and spawning a Minion. On GitHub, the issue's label changes from `gru:todo` to `gru:in-progress`.

## Watch the Minion

From your second terminal:

```bash
gru status
```

```
MINION AGENT  REPO       ISSUE TASK PR  BRANCH               MODE                 UPTIME TOKENS
M001   claude owner/repo #42   do   -   minion/issue-42-M001 running (autonomous) 2m     -
```

To follow what the agent is doing, stream its events:

```bash
gru logs M001
```

`gru logs` replays recent events and then follows new ones. Press Ctrl-C to stop watching; the Minion keeps running.

To take over the session interactively, run `gru attach M001`. Attaching stops the autonomous run. When you exit, Gru asks whether to resume autonomous monitoring. If you say yes, the Minion keeps running in that terminal, as it does with `gru resume`, so Ctrl-C or closing the terminal stops it (both `gru` and the agent receive the signal). That's different from `gru do` (once its worker has started) and `gru logs`, where Ctrl-C only stops your view, and from the Lab, where Ctrl-C stops the Lab but leaves its Minions running. If you stop it while the agent is working, a running Lab resumes it later as an interrupted Minion. If you stop it while it's polling the PR, Gru treats monitoring as finished, so run `gru resume M001` to pick it up again. A running Lab only wakes it for a new review or merge conflict. See [Restarts](LAB.md#restarts) for the details.

## See the PR

When the agent is done, it reviews its own changes, commits, and Gru opens a PR. The issue's label changes to `gru:done`, and `gru status` shows the PR number.

```bash
gh pr view 43 --repo owner/repo --web
```

The Minion keeps working on the PR after it opens. It posts a review of its own, fixes CI failures, answers review comments, and rebases when the base branch moves. Review the PR and leave comments as you would for a teammate; the Minion responds to them.

Gru doesn't merge the PR unless it's labeled `gru:auto-merge`. Without the label, you merge it. To have Gru merge PRs once they pass its readiness checks, see [Auto-merge](LAB.md#auto-merge). While a Minion is monitoring the PR, an LLM merge judge also has to clear it. PRs no Minion is attached to merge once the readiness checks pass and no requested review is pending.

After PRs merge or close, remove their worktrees:

```bash
gru clean
```

It keeps the worktree of a stopped Minion while its PR and its issue are open, even with `--force`. Without `--force`, it also keeps a worktree with uncommitted or unpushed work, one in which a rebase, merge, cherry-pick, revert or bisect is in progress, and one with a detached `HEAD` whose PR is open. It lists what it kept and why.

## Stop the Lab

Press Ctrl-C in the Lab terminal. Running Minions keep working. The next time you start `gru lab`, it picks up where they left off. See [Restarts](LAB.md#restarts).

## Run a single issue

`gru do` runs one Minion without the Lab. The Minion goes through the same lifecycle, and `gru do` streams its progress to your terminal:

```bash
gru do 42                                        # from inside the repo
gru do https://github.com/owner/repo/issues/42   # from anywhere
```

`gru do` claims the issue and sets up the worktree itself, then starts a background worker and streams its progress. Once the worker has started, Ctrl-C stops the stream, not the Minion. Use `gru stop M001` to stop it. If you press Ctrl-C while `gru do` is still starting up, the worker may or may not have been launched yet, so run `gru status` to check, and `gru stop <id>` if it's running.

## Next steps

- [Lab Mode](LAB.md): configuration, dependencies between issues, auto-merge, and what happens when a Minion gets stuck.
- [Concepts](CONCEPTS.md): the mental model behind Minions, worktrees, and labels.
- [Agent Backends](AGENTS.md): use Codex, Pi, Antigravity, or Barehand instead of Claude Code.
- [GitHub Enterprise Setup](GHES_SETUP.md): run Gru against GitHub Enterprise Server.
- [`config.example.toml`](config.example.toml): every config option, annotated.
