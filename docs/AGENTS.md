# Agent Backends

Gru uses a pluggable agent architecture. Each backend implements the `AgentBackend` trait, which normalizes different CLI tools into a common event stream that Gru can monitor, log, and act on.

## Available Backends

| Backend | CLI Tool | Flag Value | Status |
|---------|----------|------------|--------|
| Claude Code | `claude` | `--agent claude` | Default |
| OpenAI Codex | `codex` | `--agent codex` | Supported |
| Pi | `pi` | `--agent pi` | Supported |
| Antigravity | `agy` | `--agent antigravity` | Supported |
| Barehand | `barehand` | `--agent barehand` | Supported |

## Agent Environment

Headless agents run with stdin closed, `GIT_TERMINAL_PROMPT=0`, and `CI=1`, so a command that would prompt fails instead of hanging. Some tools change other behavior when `CI` is set; for example, `pnpm install` defaults to a frozen lockfile. To choose a different value, set `CI` yourself (such as `CI=false`) in the environment you start Gru from.

## Claude Code (default)

[Claude Code](https://github.com/anthropics/claude-code) is the default backend.

### Install

```bash
npm install -g @anthropic-ai/claude-code
```

### Verify

```bash
claude --version
claude --help
```

### Configure

No configuration is required — Gru uses Claude Code by default. Optionally override the binary path or model in `~/.gru/config.toml`:

```toml
[agent.claude]
binary = "/usr/local/bin/claude"
model = "claude-opus-5-5"   # e.g. "claude-opus-5-5" or "sonnet"
```

Both keys are optional and independent. When `model` is unset, the Claude Code CLI uses its
own default. `model` applies to every Claude invocation Gru makes, including `gru chat` and
`gru pm`/`gru tpm`, not just `gru do`/`gru lab`.

Interactive sessions (`gru chat`, `gru pm`, `gru tpm`) use:

```bash
claude --system-prompt "<role/project prompt>" [--model <model>] [-- "<initial prompt>"]
```

### How Gru Uses It

Gru spawns Claude Code in non-interactive mode with stream JSON output:

```bash
claude --print --verbose --session-id <uuid> --output-format stream-json --dangerously-skip-permissions --include-partial-messages [--model <model>] "<prompt>"
```

Key flags:
- `--print` — non-interactive (prints to stdout and exits)
- `--verbose` — include tool calls in output
- `--output-format stream-json` — real-time event stream
- `--dangerously-skip-permissions` — autonomous operation
- `--session-id <uuid>` — maintain context across resumes
- `--model <model>` — only added when `[agent.claude]` sets `model` in config

## OpenAI Codex

[Codex CLI](https://github.com/openai/codex) is an alternative backend using OpenAI models.

### Install

```bash
npm install -g @openai/codex
```

### Authenticate

Set your OpenAI API key:

```bash
export OPENAI_API_KEY="sk-..."
```

### Verify

```bash
codex --version
codex --help
```

### How Gru Uses It

Gru spawns Codex with JSON output, no approval prompts, and no Codex sandbox:

```bash
codex exec --json --dangerously-bypass-approvals-and-sandbox [-m <model>] "<prompt>"
```

Resume support uses:

```bash
codex exec resume --last --json --dangerously-bypass-approvals-and-sandbox [-m <model>] "<prompt>"
```

This matches the Claude backend's `--dangerously-skip-permissions`. Codex's `workspace-write`
sandbox (what the old `--full-auto` flag selected, removed in Codex CLI 0.156) blocks network
access and writes outside the checkout, so Minions could not run `gh` or commit: a worktree's
gitdir lives in the bare repo under `~/.gru/repos/`, outside the checkout. Isolation comes from
the per-Minion git worktree, the same as for the other backends.

Note: Codex does not support interactive sessions. `gru attach` will not work with Codex minions, and `gru chat`/`gru pm`/`gru tpm --agent codex` fail with an explanatory error rather than spawning anything — the Codex CLI has no interactive entry point that accepts a custom system prompt. Codex also ignores the `session_id` parameter — it relies on its own session persistence for both new and resumed sessions.

Optionally override the binary path or model in `~/.gru/config.toml`:

```toml
[agent.codex]
binary = "/usr/local/bin/codex"
model = "gpt-6-sol"
```

Both keys are optional and independent. When `model` is set, Gru adds `-m <model>` to every
Codex invocation (new, resume, one-shot, and CI-fix). When it is unset, Gru passes nothing and
Codex uses the default from its own `~/.codex/config.toml`, so setting it here scopes the choice
to Gru without changing Codex's global default.

## Pi

[Pi](https://github.com/earendil-works/pi-mono) is a coding agent CLI (`pi`) with a pluggable
provider model — it supports many model providers, configured on the Pi side rather than by Gru.

This backend's event parsing (`src/pi_backend.rs`) was implemented and verified against a
particular Pi distribution's JSON event schema (`session`/`agent_start`, `turn_start`,
`tool_execution_start`/`_end` with `toolCallId`/`toolName`, `turn_end` usage, etc.). If your
`pi` resolves to a build with a different event shape, unrecognized lines are silently
skipped rather than erroring — so a mismatch shows up as missing tool/progress tracking, not
a crash. If progress output is empty or tool calls never appear, compare your `pi`'s
`--mode json` output against the event names above.

### Install

See [pi-mono](https://github.com/earendil-works/pi-mono) for install options (npm
`@earendil-works/pi-coding-agent`). Some environments distribute Pi through a wrapper or
internal package rather than a plain `pi` on `$PATH`; use `[agent.pi].binary` in
`~/.gru/config.toml` to point Gru at it. Model selection can also optionally be driven
from Gru's config — all of these keys live in the same `[agent.pi]` table:

```toml
[agent.pi]
binary = "/usr/local/bin/pi"
model = "anthropic/claude-sonnet-5"   # "provider/id", optionally with a ":<thinking>" suffix
thinking = "high"                     # off | minimal | low | medium | high | xhigh | max
```

Every key is optional and independent — set only the ones you need. Authentication
belongs to Pi's own configuration, not Gru's — Gru does not manage provider credentials.
When `model`/`thinking` are unset, Pi uses whatever it is already configured for.

### Verify

```bash
pi --version
pi --help
```

### How Gru Uses It

Gru spawns Pi in headless mode with JSON output:

```bash
pi -p --mode json --session-id <uuid> [--model <model>] [--thinking <level>] "<prompt>"
```

`--model`/`--thinking` are only added when `[agent.pi]` sets them in config, and are
always placed before the prompt argument in case Pi's `-p` positional is greedy.

Resume uses the same `--session-id` with a new prompt.

Interactive resume (for `gru attach`) drops `-p` and `--mode json`, keeping `--session-id`, since Pi's TUI supports resuming a session with full history — unlike Codex.

Fresh interactive sessions (`gru chat`, `gru pm`, `gru tpm`) use Pi's TUI with a custom system prompt:

```bash
pi --system-prompt "<role/project prompt>" --no-approve [--model <model>] [--thinking <level>] [-- "<initial prompt>"]
```

There is no `--dangerously-skip-permissions` equivalent for Pi; `bash` and `edit` tool calls run without approval prompts by default under `-p`.

## Antigravity

[Antigravity](https://antigravity.google/docs/install) ships a coding agent CLI, `agy`, backed by
Gemini models.

Antigravity supports the full Minion lifecycle: `gru do` (including PR monitoring, CI
auto-fix, and review responses), `gru lab`, `gru review`, `gru prompt`, `gru resume`, and
`gru attach` / `gru attach --yolo`. Only the fresh interactive sessions (`gru chat`,
`gru pm`, `gru tpm`) are unsupported; see [Sessions](#sessions).

### Install

Follow the [Antigravity install guide](https://antigravity.google/docs/install). Authentication
belongs to `agy`'s own configuration, not Gru's.

### Verify

```bash
agy --version
agy --help
```

### Configure

All keys are optional and independent:

```toml
[agent.antigravity]
binary = "/opt/homebrew/bin/agy"   # defaults to "agy" on $PATH
model = "<model slug>"             # see `agy models`; unset uses agy's own default
effort = "high"                    # low | medium | high | xhigh | max
```

When `model`/`effort` are unset, `agy` uses the defaults from
`~/.gemini/antigravity-cli/settings.json`.

### How Gru Uses It

Gru spawns `agy` in headless mode with NDJSON output:

```bash
agy --output-format stream-json --dangerously-skip-permissions --disable-slash-commands \
  --settings '{"enableTerminalSandbox":false}' [--model <m>] [--effort <e>] --print=<prompt>
```

Key flags:
- `--print=<prompt>` — headless mode. The prompt is attached with `=` and placed last, because
  `-p` consumes the next token even when it looks like a flag.
- `--disable-slash-commands` — without it, prompts starting with `/` are handled by the CLI
  and never reach the model.
- `--settings '{"enableTerminalSandbox":false}'` — overrides a global `enableTerminalSandbox`
  for this session only (never saved). The sandbox otherwise blocks `gh` config and the
  worktree's gitdir under `~/.gru/repos/`.
- `--dangerously-skip-permissions` — autonomous operation.

One-shot calls (such as the merge judge) use `--output-format text`; when the prompt comes
from stdin, Gru passes `--input-format text` instead of `--print`.

### Sessions

`agy` assigns its own `conversation_id` and reports it in its first (`init`) event; Gru's
pre-generated session ID is never passed. Gru records the reported ID in the Minion registry
and marks the session established. Resumes (`gru resume`, review responses, Lab
interruption/review wake-ups) continue that conversation:

```bash
agy --conversation <uuid> --output-format stream-json --dangerously-skip-permissions \
  --disable-slash-commands --settings '{"enableTerminalSandbox":false}' \
  [--model <m>] [--effort <e>] --print=<prompt>
```

`gru attach` opens `agy`'s TUI on the same conversation, with `--dangerously-skip-permissions`
appended under `--yolo`. The headless-only flags are left off, so the TUI uses your own
`agy` settings (including `enableTerminalSandbox`):

```bash
agy --conversation <uuid> [--model <m>] [--effort <e>]
```

The first time you attach to a Minion, `agy`'s TUI asks whether you trust the worktree folder,
even under `--yolo`. Answer yes to continue the conversation. Headless runs never show this
prompt.

If `agy` exits before emitting `init` (for example, an auth failure), there is no conversation
to continue, so Gru never passes a placeholder ID: `gru resume` restarts a `gru do` run
interrupted during the agent phase from scratch, while review responses, review-Minion
resumes, and `gru attach` fail with an error. Minions started before session capture existed are treated the same way.

Fresh interactive sessions (`gru chat`, `gru pm`, `gru tpm`) are not supported: `agy` has no
system-prompt flag or setting.

### Caveats

- **Silent steps.** `agy` emits one line when a tool step starts and another when it finishes,
  with nothing in between. Gru stops a silent agent after 5 minutes if its processes are idle too
  (10 minutes while it waits on the model), and after 20 minutes regardless. A single shell
  command that runs longer than 20 minutes, or that waits more than 5 minutes without using CPU
  or disk, will trip the limit. This applies to every headless run: initial `gru do`, review
  responses, CI auto-fix, and `gru lab` resumes.
- `ps` shows the process as `antigravity` (the Homebrew `agy` is a symlink), so `gru stop`
  matches both `agy` and `antigravity`, plus the basename of any `[agent.antigravity] binary`.
- On Linux, the Antigravity IDE binary is usually also named `antigravity`. `gru stop`'s
  scan for agents whose worker is already gone skips any `antigravity` process that lacks the
  flags Gru passes to `agy` (`--output-format` or `--conversation`), so an IDE with a Minion's
  worktree open is left alone. A `gru attach` TUI carries `--conversation`, so the scan
  does match it; that is intended, since it is the Minion's own agent process.
- Concurrent `agy` processes (e.g. `gru lab` with `max_slots > 1`) share
  `~/.gemini/antigravity-cli/`.

## Barehand

[Barehand](https://github.com/fotoetienne/barehand) is a minimal coding agent harness with a single
`bash` tool. It works with the Anthropic, OpenAI Responses, and OpenAI Chat Completions APIs.

Barehand supports every Gru command that runs an agent, including `gru attach`, `gru chat`,
`gru pm`, and `gru tpm`.

### Install

Build it from source by following the
[quick start](https://github.com/fotoetienne/barehand#quick-start), and put the binary on your
`$PATH`. Gru needs a version with `--json`, `--no-tools`, and `--append-system-prompt`. API keys and
custom headers belong to Barehand's own configuration (`barehand login`,
`~/.barehand/config.json`), not Gru's.

### Verify

```bash
barehand --version
barehand --help
```

### Configure

All keys are optional. Unset keys use the values from `~/.barehand/config.json`:

```toml
[agent.barehand]
binary = "/usr/local/bin/barehand"   # defaults to "barehand" on $PATH
provider = "anthropic"               # anthropic | openai-chat | openai-responses
model = "claude-opus-5-5"
effort = "high"                      # none | minimal | low | medium | high | xhigh | max
api_key_env = "ANTHROPIC_API_KEY"    # name of the variable, not the key
max_turns = 200                      # per run
max_cost = 5.0                       # USD per session

# Only for a proxy or a local server.
# api_base = "http://127.0.0.1:11434"
```

If you set `provider`, also set `model`, plus `api_base` and `api_key_env` if `[agent.barehand]` or
`~/.barehand/config.json` sets them for another provider. Those values are inherited separately, so
requests could otherwise go to the wrong endpoint.

`max_turns` and `max_cost` apply to every run except fresh interactive sessions. A headless run that
reaches one counts as failed. `max_cost` counts the whole session, including the runs before a
resume, and it needs a model whose price Barehand knows. Barehand saves both limits in the session,
so `gru attach` stays under them too: to continue a Minion that reached a limit, raise the value in
`config.toml` first. Removing it doesn't lift the saved limit.

### How Gru Uses It

Gru spawns Barehand in headless mode with JSONL output:

```bash
barehand --json [--provider <p>] [--model <m>] [--effort <e>] [--api-base <url>] \
  [--api-key-env <var>] [--max-turns <n>] [--max-cost <usd>] --prompt=<prompt>
```

The prompt is attached with `=` because `-p` rejects a value that starts with `-`. One-shot calls
leave out `--json`, and the merge judge adds `--no-tools` and sends its prompt on stdin
(`--prompt=-`). Barehand never asks for approval in headless mode, so `gru attach --yolo` adds no
flag.

Interactive sessions (`gru chat`, `gru pm`, `gru tpm`) use:

```bash
barehand --append-system-prompt "<role/project prompt>" [--model <m>] [-- "<initial prompt>"]
```

### Sessions

Barehand assigns its own session ID, such as `20261219-053045-6a118d`, and reports it in its first
event. Gru stores session IDs as UUIDs, so `gru status` shows that ID packed into one:

```text
20261219-053045-6a118d  →  20261219-0530-8450-8000-0000006a118d
```

`gru resume`, review responses, and `gru attach` unpack it and run `barehand --resume <session id>`.
If Barehand exits before it reports a session (for example, when the API key is missing), there is
nothing to continue, and Gru handles the Minion as described for
[Antigravity](#sessions).

### Caveats

- Barehand reads a repository's `AGENTS.md`, `CLAUDE.md`, and project skills only in folders you
  have trusted. Headless runs never ask, so in a Minion's worktree they are skipped unless
  `projects` in `~/.barehand/config.json` covers it. Use an absolute path there, such as
  `"/home/me/.gru/work": true`; `~` isn't expanded.
- Don't set `workdir` in `~/.barehand/config.json`. It overrides the directory Gru starts Barehand
  in, so Minions would leave their worktrees and the merge judge its empty directory. Gru checks
  for it before every run and `gru attach`, and refuses to start Barehand if it points elsewhere.
  `gru chat`, `gru pm`, and `gru tpm` aren't checked. If a binary override is a script that sets
  its own `BAREHAND_HOME`, Gru can't see that config.
- Barehand edits files through `bash`, so Gru can't tell an edit from any other command, and the
  Minion's phase in progress comments doesn't advance to implementing or testing.
- Barehand reports a command's output only when it finishes, so the silence limits described under
  [Antigravity caveats](#caveats) apply to long commands here too.

## Selecting a Backend

### Per-command

Use the `--agent` flag on any command that spawns an agent:

```bash
gru do 42 --agent codex
gru review 42 --agent codex
gru prompt my-prompt --agent codex
gru do 42 --agent antigravity
gru do 42 --agent barehand
gru chat --agent pi
gru pm --agent pi "write a PRD for hooks"
gru tpm --agent pi
```

### As default

`gru lab` has no `--agent` flag. Each Minion it spawns for a newly claimed issue uses the agent of the repo (see [Per repository](#per-repository)) or its host (see [Per host](#per-host)), else the default backend. Minions it resumes or wakes up keep the backend they started with, so changing the default doesn't affect them. Set the default in `~/.gru/config.toml`:

```toml
[agent]
default = "codex"
```

The `--agent` flag always overrides the config default.

### Per repository

To use a different agent in one repository, add a `[repos."<spec>"]` table. The value can be a built-in backend or a profile (see [Named profiles](#named-profiles)):

```toml
[daemon]
repos = ["fotoetienne/gru", "fotoetienne/barehand"]

[agent]
default = "claude"

[repos."fotoetienne/barehand"]
agent = "agy-high"
```

For new Minions and one-off commands the order is: `--agent` flag, then `[repos."<spec>"] agent`, then `[github_hosts.<name>] agent` (see [Per host](#per-host)), then `[agent] default`, then `claude`. Resumed Minions keep their recorded agent.

- Keys use the same formats as `daemon.repos`: `"owner/repo"` (github.com), `"name:owner/repo"` (a `[github_hosts.<name>]` host), or `"host/owner/repo"`. Matching ignores case and any `:port`, and a `web_url` hostname matches its API host. Two keys that name the same repository are a config error.
- A `[repos.*]` entry doesn't add the repo to `gru lab` polling, so you can set an agent for a repo you only use with `gru do`. It does register its host, so a GHES repo listed only here still resolves its host. That host hint applies to that exact repo only, never to the owner's other repos.
- For GHES repos, use the `"name:owner/repo"` or `"host/owner/repo"` form. A bare `"owner/repo"` key means github.com: it won't match the GHES repo's agent lookup, and if the checkout has a remote for that same repo on another host, Gru follows the remote and logs a warning rather than pointing `gh` at github.com. A remote for a different repo never overrides a `[repos.*]` key.
- The repo is found from the command's target: the issue for `gru do`, the PR for `gru adopt` and `gru review`, `--issue`/`--pr`, the `--worktree` checkout, or the current checkout's GitHub remote for `gru prompt`, and `--repo` or the current checkout for `gru chat`, `gru pm`, and `gru tpm`. When the repo or its host can't be determined, `[agent] default` applies.
- Automated self-reviews (the `gru review` a Minion runs on its own PR) follow the same rule, so they use the repo's or host's agent, not the agent the Minion was started with. A Minion started with `gru do --agent codex` in a repo set to `agy-high` is reviewed by `agy-high`.
- To review with a different agent than the one that implements, set `review_agent` (a built-in backend or profile) under `[agent]`, `[github_hosts.<name>]` or `[repos."<spec>"]`. The repo value wins, then the host's, then the global one. It applies to automated self-reviews (Gru passes `--agent <review_agent>` to `gru review`) and to the merge-readiness judge. Without it, the self-review uses the rule above (the repo's agent, else its host's, else `[agent] default`), while the merge judge in a live Minion uses that Minion's own agent. The auto-merge sweep for orphaned PRs also honors `review_agent`, and otherwise uses the agent that new Minions in the repo get. Review responses, where the Minion addresses comments, stay on the Minion's own agent because they continue its session. An explicit `gru review --agent` still wins. An unknown `review_agent` is a config error.
- `gru review` uses the repo the PR targets (the base repo, not a fork's head repo). `gru review <minion-id>` looks the PR up in the Minion's own repo, wherever you run it from, and uses that repo's agent rather than the one that wrote the PR, so one agent can review another's work.
- If two `[repos.*]` keys name the same `owner/repo` on different hosts, each still applies to its own host, but neither is used to guess the host for `gru chat`, `gru pm`, or `gru tpm`; the checkout's remote decides.
- `gru lab` prints each repo's agent at startup (`• fotoetienne/barehand (agent: agy-high)`) and warns when a `[repos.*]` key matches a `daemon.repos` entry's owner/repo on a different host (for example `[repos."corp/svc"]` next to `"corp:corp/svc"`). The Lab reads `config.toml` once, so restart it after editing.
- An explicit `--agent` is checked before any GitHub calls. If a `[repos.*]` entry is invalid (unknown host name, malformed key, unknown agent) or a `[github_hosts.*]` entry names an unknown agent, commands print a warning (even with `--quiet`) and fall back to `[agent] default`; `gru lab` refuses to start.

### Per host

To use one agent for every repository on a host, including repos you add later, set it on the host's `[github_hosts.<name>]` table. For example, to keep work and personal accounts apart with two [profiles](#named-profiles):

```toml
[github_hosts.mycompany]
host = "ghe.mycompany.com"
agent = "claude-work"

[agent]
default = "claude-personal"
```

- The table accepts `agent`, `review_agent` and `questions`, with the same meaning as in `[repos."<spec>"]`. All are optional.
- Each setting is looked up on its own: first in `[repos."<spec>"]`, then in `[github_hosts.<name>]`, then in `[agent]`. A repo entry that sets only `questions` still gets its `agent` from the host.
- It applies to every repo on the host, whether or not it is listed in `daemon.repos`, in `gru lab` and in the one-off commands above. Hosts match like `[repos.*]` keys do: ignoring case and any `:port`, and a `web_url` hostname counts as its API host.
- An entry with `host = "github.com"` sets the agent for all of github.com.
- An unknown agent is a config error, and so are two entries for the same host. Gru ignores a key it doesn't know, such as a misspelled `agent`, but logs a warning that names it.

### Named profiles

To keep several presets for the same backend (for example Antigravity at `high` vs `low` effort, or Claude with Opus vs Sonnet), define named profiles under `[agent.profiles.<name>]`:

```toml
[agent]
default = "claude"

[agent.antigravity]
binary = "/opt/homebrew/bin/agy"

[agent.profiles.agy-high]
backend = "antigravity"
model = "gemini-4-neon-high"
effort = "high"

[agent.profiles.claude-sonnet]
backend = "claude"
model = "sonnet"
```

A profile name works anywhere a backend name does: `[agent] default = "agy-high"`, `agent = "agy-high"` in `[repos."<spec>"]` or `[github_hosts.<name>]`, or `--agent claude-sonnet` on `gru do`, `gru adopt`, `gru review`, `gru prompt`, `gru chat`, `gru pm`, and `gru tpm`. The built-in names (`antigravity`, `barehand`, `claude`, `codex`, `pi`) always stay valid.

Rules:

- `backend` is required and must be a built-in backend.
- Optional fields are `binary` and `model` (any backend), `effort` (`antigravity` and `barehand`), `thinking` (`pi` only), `ci_fix_max_turns` (`claude` only, `>= 1`), and `provider`, `api_base`, `api_key_env`, `max_turns`, and `max_cost` (`barehand` only). A field the backend doesn't use is a config error.
- Unset fields inherit from `[agent.<backend>]` (`profile.field.or(base.field)`), so shared settings like `binary` live in one place. A profile can override a base field but can't unset it.
- For Pi profiles, the effective `model` and `thinking` (after inheritance) are checked together, so an inherited `model = "...:high"` can't conflict with a profile's `thinking`.
- Names must be non-empty, contain no whitespace, not start with `-`, and not match a built-in backend name. If a future Gru release adds a built-in backend whose name matches one of your profiles, you'll need to rename the profile.

Minions record both their backend and their profile. `gru resume`, `gru attach`, and `gru do` auto-resuming an interrupted Minion always use the recorded profile, even if you pass a different `--agent` or change the default (`gru do` prints a warning and suggests `--force-new`). If the recorded profile has since been deleted or now points at a different backend, Gru logs a warning and resumes with the recorded backend's base `[agent.<backend>]` settings. If the `[agent]` section of `config.toml` fails to parse or validate (for example, a typo in any profile), commands that run an agent stop with that error instead of quietly running with default settings; `gru stop` still works. Mistakes in other sections (`[daemon]`, `[merge]`, `[github_hosts.*]`) don't block agent commands, but the file must still be valid TOML. `gru status` shows the profile name in the `AGENT` column (`--verbose` shows `profile (backend)`), and the MCP `gru_status` tool keeps `agent` as the backend name and adds a `profile` field.

When a watched PR needs a rebase with conflicts, Gru resolves them with the Minion's own backend. Codex Minions are the exception and use Claude for that run, because Codex resumes the newest session in the checkout and a rebase session would replace the Minion's own.

The legacy `gru attach` fallback for Minions with no recorded session ID still uses the base `[agent.claude]` binary and model and ignores profiles.

## Feature Comparison

| Feature | Claude Code | Codex | Pi | Antigravity | Barehand |
|---------|-------------|-------|----|-------------|----------|
| Autonomous work (`gru do`) | Yes | Yes | Yes | Yes | Yes |
| PR review responses (watched `gru do`, `gru lab`) | Yes | Yes | Yes | Yes | Yes |
| PR review (`gru review`) | Yes | Yes | Yes | Yes | Yes |
| Custom prompts (`gru prompt`) | Yes | Yes | Yes | Yes | Yes |
| CI auto-fix | Yes | Yes | Yes | Yes | Yes |
| Session resume (`gru resume`) | Yes | Yes (non-interactive) | Yes | Yes | Yes |
| Interactive attach (`gru attach`) | Yes | No | Yes | Yes | Yes |
| Interactive sessions (`gru chat`, `gru pm`, `gru tpm`) | Yes | No | Yes | No | Yes |
| Token usage tracking | Yes | Yes | Yes | Yes | Yes |
| Stream monitoring | Yes | Yes | Yes | Yes | Yes |

## Adding a New Backend

To add a new agent backend:

1. Create `src/<name>_backend.rs` implementing the `AgentBackend` trait from `src/agent.rs`
2. Declare the module in `src/main.rs` with `mod <name>_backend;` (see the existing `mod claude_backend;` / `mod codex_backend;` lines) — without this, `crate::<name>_backend` doesn't exist and nothing else here will compile
3. Register it in `src/agent_registry.rs`:
   - Import the backend type
   - Add the name to `AVAILABLE_AGENTS`
   - Add a matching arm in `construct_backend()` — this is the single source of truth that both `resolve_backend()` and `all_process_names()` route through. **A name added to `AVAILABLE_AGENTS` without a `construct_backend` arm compiles fine but breaks at runtime in two different ways, neither of which is a clean error**: `resolve_backend()` passes the `AVAILABLE_AGENTS` check and then panics on the `.expect()` around `construct_backend`'s `None` result, while `all_process_names()` (used by `gru stop` to find agents whose worker is already gone) silently drops that backend's process names via its `filter_map` with no error at all. No compile error either way.
4. Map the backend's output format to `AgentEvent` variants in `parse_events()`
5. Update the `do` command's `--agent` help string in `src/main.rs` (`"Agent backend to use (claude, codex). Defaults to claude."`) — it enumerates backends by name but isn't derived from `AVAILABLE_AGENTS`, so a new backend added without touching it leaves `--help` output stale. The `review`/`prompt` commands' help (`"Agent backend to use (e.g., 'claude')."`) is a non-exhaustive example, not an enumeration, so it doesn't need updating for each new backend
6. If the backend supports interactive sessions, update the three `--agent` help strings for `chat`/`pm`/`tpm` in `src/main.rs` (they enumerate `"(barehand, claude, pi)"`) and the suggestion list in `interactive_unsupported_error()` (`src/agent_registry.rs`). Like the `do` command's help, all four are hand-maintained rather than derived from a capability query
7. (Optional) Implement `install_url()` so a "binary not found" spawn failure points at install instructions

The `AgentBackend` trait (`src/agent.rs`) currently has fourteen methods:
- `name()` — human-readable identifier
- `process_names()` — process name(s) by which `gru stop` recognizes an agent whose worker is already gone
- `build_command()` — construct the CLI command for a new session
- `parse_events()` — convert stdout lines to normalized `AgentEvent`s
- `build_resume_command()` — required to implement (no default body); return `None` from it if the backend doesn't support resume, `Some(...)` otherwise
- `build_interactive_resume_command()` — required to implement (no default body); return `None` from it to disable attach support
- `build_interactive_command()` — required to implement (no default body, deliberately mirroring `build_interactive_resume_command` so a new backend has to make an explicit choice); construct a fresh interactive session with a custom system prompt for `gru chat`/`gru pm`/`gru tpm`, or return `None` to opt out (callers then surface an actionable error naming the command and agent). Its `github_host` argument, when `Some`, must be set as `GH_HOST` on the command so `gh` inside the session targets the right GitHub instance (matching `build_interactive_resume_command`); when `None`, leave the variable alone so `gh` falls back to its own configuration rather than being pinned to a guess. If you implement it, also update the suggested-agent list in `interactive_unsupported_error()` (`src/agent_registry.rs`) — like the `do` command's `--agent` help, it enumerates backends by hand rather than deriving them
- `build_oneshot_command()` — construct a single-turn, plain-text command (e.g. for the merge-readiness judge)
- `build_ci_fix_command()` — construct a backend-specific streaming-event command (matching whatever format `parse_events()` expects, e.g. Claude's `stream-json` or Codex's JSONL) for stateless CI-fix invocations
- `yolo_args()` — (optional) CLI args to bypass interactive permission prompts for `gru attach --yolo`; defaults to an empty `Vec`
- `final_usage()` — (optional) recover backend-internal accumulated usage on stream EOF when no `Finished { usage: Some(_) }` was seen; defaults to `None`. See the token usage convention below (#914)
- `install_url()` — (optional) where to install the backend's CLI; appended to `spawn_error_context`'s message so a missing binary points at install docs. Defaults to `None`
- `reset_usage()` — (optional) clear backend-internal accumulated usage; called unconditionally by the runner before spawning each new invocation's process. No-op by default. See the token usage convention below (#914)
- `sanitize_oneshot_output()` — (optional) strip launcher/wrapper chatter from `build_oneshot_command`'s stdout before a consumer treats it as the agent's plain-text answer (see `PiBackend`). Identity by default

**Convention:** new trait methods should carry a default body so existing backends keep compiling without changes, as `yolo_args()` did when added in #911. `process_names()` broke this convention when added in #912 (no default body), which meant every existing backend had to be updated in the same change — do this deliberately, not by accident.

**Token usage convention (#914):** `accumulate_token_usage()` in `src/agent_runner.rs` reads different fields depending on the event: `Started` contributes input + both cache fields only (no `output_tokens`); `MessageComplete` contributes `output_tokens` only; `Finished` unconditionally contributes all four fields (input, output, both cache). If your backend reports input/cache usage per-turn rather than once at session start (as Pi and Codex do), do **not** add it to `MessageComplete`'s usage — that path is shared by every backend and would double-count or misattribute input tokens for backends that report them elsewhere (e.g. Claude's `Started` event). Instead, accumulate per-turn input/cache totals in backend-internal state (see `PiBackend`/`CodexBackend`'s `Mutex<TokenUsage>` field — safe without real concurrency since one backend instance drives one session's `parse_events()` calls sequentially) and emit the running totals once in a session-end `Finished` event, with `output_tokens: 0` in that event since output is already accumulated per-turn via `MessageComplete`. **A backend instance is reused across independent invocations** (e.g. the CI-fix retry loop in `src/ci.rs` drives multiple attempts through the same `&dyn AgentBackend`), so implement `AgentBackend::reset_usage()` to clear this state — `run_agent_with_stream_monitoring` calls it unconditionally before spawning each invocation's process. **Don't reset on a stream-start event instead** (Pi's `session`/`agent_start`, Codex's `thread.started`): a process that crashes or fails auth before ever emitting that event would leave a prior invocation's totals in place. **If your session-end event is inferred rather than confirmed against real CLI output** (as Codex's `thread.completed` currently is), also implement `AgentBackend::final_usage()` to return the same accumulated totals — `run_agent_with_stream_monitoring` calls it once the stream hits EOF if no `Finished { usage: Some(_) }` was observed, so a wrong event name degrades to "recovered a different way" instead of "silently zero".
