# Lab Mode

`gru lab` is the main way to run Gru. It is a daemon that runs in the foreground of your terminal. Stopping it with Ctrl-C leaves its Minions running (see [Restarts](#restarts)). It polls your repos for issues labeled `gru:todo`, claims each unblocked one, and spawns a Minion to carry it from issue to merged PR. This page is the reference for how the Lab behaves. For a first run, see [Getting Started](GETTING_STARTED.md).

## Start the Lab

`gru init owner/repo` adds the repo to `daemon.repos` in `~/.gru/config.toml`, so after that you can start the Lab with no arguments:

```bash
gru lab
```

Leave it running in a terminal. It prints a line each time it claims an issue, resumes a Minion, or wakes one up.

### Configuration

The Lab reads the `[daemon]` section of `~/.gru/config.toml`:

```toml
[daemon]
repos = ["owner/frontend", "owner/backend"]
max_slots = 2               # Minions running at the same time
build_jobs = 8              # compile jobs of all Minions together (default: CPU cores)
poll_interval_secs = 30     # base polling interval
poll_interval_max_secs = 300
label = "gru:todo"          # label that marks an issue as ready
```

When a poll finds nothing to do, the interval doubles each cycle up to `poll_interval_max_secs`. It drops back to `poll_interval_secs` when the Lab spawns a Minion, all slots are full, or [disk space is low](#low-disk-space).

The same section holds the retry and recovery limits described under [When things go wrong](#when-things-go-wrong). [`config.example.toml`](config.example.toml) documents every field.

New Minions use `[agent] default`, a per-host agent from `[github_hosts.<name>]`, or a per-repo agent from `[repos."<spec>"]`. The most specific one wins:

```toml
[github_hosts.corp]
host = "ghe.corp.com"
agent = "claude"    # every repo on this host

[repos."owner/backend"]
agent = "codex"     # a built-in backend or an [agent.profiles.<name>] profile
```

At startup the Lab lists each repo with its agent (`• owner/backend (agent: codex)`). It warns when a `[repos.*]` key has the same owner/repo as a `daemon.repos` entry but a different host, which usually means a GHES repo was written as `"corp/svc"` instead of `"corp:corp/svc"`. A `[repos.*]` entry doesn't add a repo to polling. See [Per repository](AGENTS.md#per-repository) and [Per host](AGENTS.md#per-host).

The Lab reads `config.toml` once at startup. Restart it after editing the file.

Check the file first with `gru config check`. It validates it like the Lab does at startup, without starting anything or contacting GitHub, and lists the agent, backend, binary and model for each repo:

```bash
gru config check                  # $GRU_CONFIG_PATH, or else ~/.gru/config.toml
gru config check --config <path>  # the file you pass to `gru lab --config`
```

It exits with 1 if the file is missing, has an error, or contains a key Gru doesn't know (a typo such as `daemon.max_slotz`, or a setting your version doesn't support yet). An agent binary that can't be found is only a warning. `gru lab` itself ignores `GRU_CONFIG_PATH`, so if you have it set, pass `--config ~/.gru/config.toml` to check the Lab's default file.

The Lab logs a warning for each unknown key at startup and ignores it, except in `[repos.*]` and `[agent.profiles.*]`, where it refuses to start.

### Flags

Flags override the config file for one run:

| Flag | Effect |
|---|---|
| `--repos owner/a,owner/b` | Repos to watch, instead of `daemon.repos` |
| `--slots N` | Maximum concurrent Minions, instead of `max_slots` |
| `--poll-interval SECS` | Base polling interval, instead of `poll_interval_secs` |
| `--no-resume` | Don't resume interrupted Minions or ones whose question was answered, and don't wake up exited ones |
| `--stop-minions` | On shutdown, signal the processes this Lab started (see [Restarts](#restarts) for what that stops) |
| `--config PATH` | Read a config file other than `~/.gru/config.toml` (Minions still read `merge.confidence_threshold` from `~/.gru/config.toml`; see [Auto-merge](#auto-merge)) |

## How the Lab picks issues

On each poll, the Lab works in this order:

1. Marks Minions that have exited, but whose PR has a new review or a merge conflict, to be woken up.
2. Starts retries queued for Minions that exited with an error.
3. Resumes interrupted Minions and the ones marked in step 1.
4. Claims new `gru:todo` issues.

While [disk space is low](#low-disk-space), the Lab does none of this. Steps 2 to 4 only use free slots. A slot is taken by any running Minion on the machine, including Minions started with `gru do` and Minions left running by an earlier Lab. When all `max_slots` are busy, the Lab waits for the next poll.

Within a repo, issues with a `priority:critical` label go first, then `priority:high`, then `priority:medium`, then unlabeled issues, then `priority:low`. Claiming an issue swaps `gru:todo` for `gru:in-progress`.

## Dependencies

The Lab skips an issue that has open blockers and checks it again on the next poll. When a blocker's PR merges and closes the blocker, the blocked issue becomes eligible.

Gru reads blockers from GitHub's native issue dependencies ("blocked by" relationships). To set one with `gh`, pass the blocker's internal issue ID, not its number:

```bash
gh api repos/owner/repo/issues/102/dependencies/blocked_by \
  -F issue_id="$(gh api repos/owner/repo/issues/101 --jq .id)"
```

When the dependencies API isn't available (GitHub Enterprise Server versions without it, or an API error), Gru falls back to a line in the issue body:

```markdown
**Blocked by:** #101, #102
```

The fallback has these limits:

- Only the first line after the marker is read.
- Each issue needs a `#` prefix. Bare numbers are ignored.
- Cross-repo references (`owner/repo#123`) are skipped.
- When the native API answers, the body line is ignored, even if the API returns no blockers.
- Listed issues that are closed no longer block. If an issue's state can't be looked up, it still blocks.

`gru do` warns about open blockers but runs anyway. Pass `--ignore-deps` to skip the warning.

## Labels

| Label | Applies to | Meaning |
|---|---|---|
| `gru:todo` | Issue | Ready for a Minion to pick up |
| `gru:in-progress` | Issue | Claimed by a Minion |
| `gru:done` | Issue | PR opened; the Minion keeps monitoring it |
| `gru:failed` | Issue | The Minion failed: a resumed agent exited with an error, resume attempts ran out, or the Lab found an expired `--timeout` deadline when resuming |
| `gru:blocked` | Issue | Needs a human; see [When things go wrong](#when-things-go-wrong) |
| `gru:waiting` | Issue or PR | The Minion asked a question and is paused; see [`gru:waiting`](#gruwaiting) |
| `gru:auto-merge` | Issue or PR | Merge the PR automatically when it's ready |
| `gru:ready-to-merge` | PR | All merge-readiness checks pass |
| `gru:needs-human-review` | PR | The merge judge wants a human to look |

`gru init` creates all of these labels in the repo.

## What a Minion does with its PR

After the agent commits, it runs a code-reviewer subagent and addresses what it finds. Gru then opens the PR and the Minion monitors it:

1. **Self-review.** The Minion posts a review on its own PR, then addresses that review like any other.
2. **Polling.** It polls the PR right away, then waits 60 seconds, doubling the wait each time nothing happens, up to 5 minutes. Any event resets the wait. Each poll checks, in order, for new reviews, new PR comments, merge conflicts, and failed CI checks, then for merge readiness.
3. **Reviews and comments.** New review feedback or PR comments from maintainers and trusted bots go back to the agent, which pushes fixes and replies (see [Whose feedback counts](#whose-feedback-counts)). The exception is a GitHub Copilot review that recommends approval with no open issues, inline comments, or caveats: the Minion skips it, and it doesn't count as a round of review feedback.
4. **Merge conflicts.** The Minion rebases onto the base branch, resolves conflicts, and force-pushes.
5. **CI failures.** The failing logs go back to the agent, up to 2 fix attempts.
6. **Merge readiness.** When the PR passes the checks below, it gets `gru:ready-to-merge`. If it also has `gru:auto-merge`, the merge judge runs.

The Minion stops when the PR merges or closes, when it queues an auto-merge (see [Auto-merge](#auto-merge)), and after 24 hours of monitoring.

### Whose feedback counts

In a public repo anyone can comment on a PR, so Minions act only on feedback from:

- **Owners, members and collaborators** of the repo, going by the `author_association` that GitHub reports. Other Minions are included, since they post from a maintainer's account.
- **Trusted bots.** Copilot's reviewer always is one. To add others, list their account names under `[agent]` in `~/.gru/config.toml`:

  ```toml
  [agent]
  trusted_bots = ["coderabbitai"]
  ```

  A change takes effect with the next poll. Whatever a listed bot writes reaches your agents, so leave out bots that repeat what other people wrote. Its approval counts toward merging, too. Feedback that was skipped before a bot was listed isn't picked up later.

This applies to PR comments, reviews and inline comments. Anything by other authors is skipped, whatever its text says: it starts no agent, uses no review round, doesn't wake a finished Minion, and isn't shown to the merge judge. A change request by such an author doesn't block the merge, and an approval doesn't count as one. Gru logs once who wrote it, and doesn't reply on GitHub. If GitHub doesn't report the author's association, the feedback is skipped too.

To have a Minion act on an outside comment, ask for it in a comment of your own, and say there what you want done.

If Gru itself posts from a GitHub App's account, add that account to `trusted_bots`. Otherwise its Minions' self-reviews are skipped too, they don't count for merge readiness, and the merge judge may overlook a new comment because it takes it for one of Gru's own.

### Merge readiness

A PR is ready to merge when all of these hold:

- It isn't a draft.
- Every check run has completed with `success`, `skipped`, or `neutral`, and the combined commit status (if the repo uses legacy statuses) is `success`. A PR with no checks and no statuses passes.
- No reviewer [whose feedback counts](#whose-feedback-counts) has an outstanding change request. Only that reviewer's later approval, or a dismissal of the review, clears one; a later comment-only review doesn't.
- Someone whose feedback counts has approved the PR, or the PR author has left a review. The second case covers the Minion's self-review, since GitHub doesn't let the PR author approve their own PR.
- GitHub reports no merge conflicts.

## Auto-merge

Gru merges only PRs labeled `gru:auto-merge`. There are two ways to set it:

- **On the issue, before the Lab claims it.** The Minion reads the issue's labels when it starts and copies `gru:auto-merge` to the PR it opens. If you add the label to the issue after the Minion has started, the running Minion doesn't see it. The label is copied to the PR the next time the Minion is resumed, whether by `gru resume`, the Lab resuming it after an interruption, or the Lab waking it up for a review or conflict.
- **On the PR, at any time.** `gru adopt --auto-merge` also sets it.

Gru doesn't judge or merge a PR while a review someone requested is still pending, and it checks again right before merging. A requested person or team holds the PR until they review or the request is removed. A requested Copilot review holds it for 30 minutes at most; after that Gru comments on the PR that the review never arrived and continues. If a review is requested while the PR is in the merge queue on Gru's behalf, Gru takes it out. Waiting for a review doesn't count as one of the judge's waits. (A GitHub auto-merge that Gru already enabled isn't cancelled, because the Minion has stopped monitoring by then.)

How the PR merges depends on whether a Minion is still monitoring it.

**A Minion is monitoring the PR.** When the PR is ready to merge, the Minion asks an LLM merge judge whether it is safe. The judge answers merge, wait, or escalate, with a confidence score from 1 to 10. `merge.confidence_threshold` (default 8) goes into the judge's prompt as the score it needs before it answers merge. The Minion always reads it from `~/.gru/config.toml`, even when the Lab was started with `--config`. Gru acts on the answer and doesn't compare the score to the threshold itself. When the answer is merge, the Minion runs `gh pr merge --squash --auto` and stops monitoring, even if GitHub holds the merge for required checks or a merge queue. From then on, the PR gets no CI fixes or review replies from that run. If the merge is still pending and the PR gets a new review or merge conflict, the Lab can wake the Minion up (see [Restarts](#restarts)). The judge can also ask to wait and re-check later. If the judge escalates, asks to wait 3 times in a row, or fails 3 times in a row, the PR gets `gru:needs-human-review` and a comment explaining why. The judge doesn't run again until a human removes that label.

**What the judge sees.** The judge gets every unresolved review thread in full, with its replies and the current code around it, and is told to check each reply against that code. Resolved threads are left out, and so are comments by people [whose feedback doesn't count](#whose-feedback-counts). If the open threads don't fit in its prompt, Gru escalates the PR instead of judging part of the feedback. A thread doesn't have to be resolved on GitHub for the PR to merge, unless the repo requires it: Gru never resolves threads itself, so in a repo that requires resolved threads, someone has to resolve them before the PR can merge.

**When GitHub won't merge.** If the repo has auto-merge turned off and the PR still has unmet requirements, or a direct merge finds the PR `BLOCKED`, Gru logs why, including the number of unresolved threads when the base branch requires them to be resolved. It then checks from time to time and tries the merge again only once the PR is no longer blocked. To let GitHub hold merges until requirements are met, turn on "Allow auto-merge" in the repo's settings.

**The judge runs without tools.** The judge's prompt contains untrusted PR titles, bodies, diffs, and comments, so Gru starts the agent in its most restricted mode and passes no permission-bypass flag. Claude Code runs with `--tools ""`, hooks disabled, and from a fresh empty temp directory (so the checkout's `CLAUDE.md` isn't loaded), and Pi with `--no-tools --no-extensions --no-skills`: neither can run commands or read files. Disabling Pi extensions also removes model providers that come from an extension, so if your Pi provider is one, the judge fails (and escalates after repeated failures); set `review_agent` to a different backend for that repo. Codex runs with its shell tool disabled (`features.shell_tool=false`), user MCP servers and web search turned off, `--sandbox read-only`, and `approval_policy="never"`. A managed Codex install can still inject MCP tools that these overrides don't remove. Antigravity (`agy`) has no switch that removes its tools, so it runs from a fresh empty temp directory instead of the checkout, with `--sandbox --mode plan` and without `--dangerously-skip-permissions`. Because `plan` mode may still allow read-only commands, `--sandbox` does the real confining there: the judge can read files but shouldn't be able to write or reach the network. Barehand runs with `--no-tools`, also from a fresh empty temp directory: the model is offered no tools, and a tool call it makes anyway fails the run without being executed. `post_turn` hooks from your own `~/.barehand/config.json` still run. The Lab's sweep and a Minion's monitor use the same judge command. Gru also truncates the judge's `reasoning` to 2000 characters before posting it, which limits what an injected judge could leak.

**No Minion is monitoring the PR.** Every 5 minutes the Lab sweeps open PRs labeled `gru:auto-merge`. It skips any PR that a running Minion in the local registry is attached to, any PR whose Minion is `Failed` (Gru couldn't push its commits, so a human needs to look), any PR whose Minion still has work to do (not finished, including one being adopted, interrupted or waiting for the Lab to resume it, holding its per-Minion lock, paused for agent quota, or holding an unfinished quota-interrupted response), and any PR labeled `gru:needs-human-review`. A Minion that finished without merging (it gave up monitoring) doesn't block the sweep, so its PR is merged once it's ready. The one exception is a finished Minion whose checkout still holds uncommitted edits or unpushed commits; the sweep leaves that PR alone If such a Minion stopped and GitHub still has an auto-merge or queue entry on the PR, the sweep cancels it when a merge policy applies or the PR changes a policy file, since no monitor is left to check it. It also escalates (or, in observe mode, reports) such a PR if it changes a policy file. This leaves PRs that never had a Minion, such as one you labeled yourself, and PRs whose Minion record was removed or archived. An archived record doesn't block the sweep, so archiving a Minion hands its PR to the sweep. For each of these, it runs the merge-readiness checks. In a repo without a merge policy, if they pass, it queues `gh pr merge --squash --auto` without running the judge. Archiving never bypasses a merge policy: in a repo with one, and for any PR that changes a policy file, the sweep applies the same policy checks as a Minion's monitor (see below).

### Merge policy

Write merge rules in prose in a `MERGE_POLICY.md` file (looked up in `.github/`, then the repo root, then `docs/`), for example "docs-only changes can auto-merge" or "anything touching `migrations/` needs a human". The file must be a regular text file (not a symlink, and not inside a symlinked `.github/` or `docs/` directory) of at most 20 KB. A symlinked `.github/` or `docs/` is fine when its target has no `MERGE_POLICY.md`: Gru follows the link to check. If the target has one, or the link can't be checked, Gru treats the policy as unreadable and doesn't merge. The lookup is case-sensitive, but the check for PRs that change a policy file isn't: a PR adding `docs/merge_policy.md` is escalated even though Gru would never read that file as a policy. Only the three `MERGE_POLICY.md` paths are protected this way. A PR that edits Gru's config or the judge's prompt files goes through the judge like any other change, so cover those with `CODEOWNERS` if they live in the repo. The judge reads it from the default branch, so a PR can't loosen its own rules, and cites the rule it relied on in its verdict. The policy adds to the readiness checks and never overrides them. When a policy applies, Gru merges the approved commit directly instead of enabling GitHub auto-merge, so a later push can't merge without being judged. A `gru:auto-merge` PR that changes `MERGE_POLICY.md` always gets `gru:needs-human-review`, as soon as Gru sees it, even while it's a draft, failing CI, or unapproved. These rules apply the same way whether a Minion's monitor or the Lab's sweep handles the PR. Failure reporting differs: when the policy or the PR's changed files can't be read, a Minion's monitor counts a judge failure and, after repeated failures, escalates the PR (or, in observe mode, reports it in a comment). The Lab's sweep instead skips the PR, cancels any GitHub merge, and retries on the next sweep without labeling or commenting, so a PR the sweep handles stays unmerged until the input can be read.

Because a policy has to hold, Gru cancels any GitHub auto-merge request or merge-queue entry on a `gru:auto-merge` PR in a policy repo, including one a maintainer enabled, unless the PR carries `gru:needs-human-review`. To override the judge, add `gru:needs-human-review` first and then merge by hand, enable auto-merge, or use the merge queue: Gru never cancels a merge requested after the hold was added. On a PR without `gru:auto-merge`, Gru leaves an auto-merge or merge-queue entry a maintainer set up alone, unless Gru itself is escalating the PR.

Repos without a `MERGE_POLICY.md` keep their merge behavior, with a few differences that all err toward not merging. Gru lists each ready PR's changed files, one extra API call per PR per check or sweep. If that listing fails, Gru cancels any GitHub auto-merge. A Minion's monitor counts it as a judge failure, so repeated failures escalate the PR; the Lab's sweep skips the PR and retries on the next sweep, without labeling or commenting. A PR that adds a `MERGE_POLICY.md` is always escalated for human review. In these repos Gru still uses GitHub auto-merge, which also takes commits pushed after it was enabled. Gru catches a later push that adds a policy file on its next check and cancels the merge, but if the new commit has no required checks to wait for, GitHub can merge it first. To enforce the hand-merge rule on GitHub's side, list the policy file in `CODEOWNERS` and require code-owner review.

When a policy applies, Gru merges through the REST merge API (or the merge queue) instead of `gh pr merge --auto`. Gru's own checks cover the head and base, labels, CI, approval and draft status, but not every branch protection rule or ruleset, such as required conversation resolution, signed commits or required deployments. GitHub enforces those for ordinary tokens, and a token that is an admin or a ruleset bypass actor would skip them. So right before a direct merge, Gru also reads the PR's `mergeStateStatus` and merges only on `CLEAN` or `HAS_HOOKS`. `BLOCKED`, `BEHIND`, `DIRTY`, `UNSTABLE`, `DRAFT` and `UNKNOWN` hold the merge, and Gru retries while the head is unchanged. `BLOCKED` is let through only when the base branch has a merge queue, since GitHub reports it for queue-only branches. On a queue branch Gru always enqueues the PR and never calls the REST merge endpoint, so a bypass token can't skip the queue; Gru then enqueues the PR and GitHub applies its rules to the queue entry. On queue branches the `BLOCKED` exception means a bypass token is not fully covered, and a bypass-capable token can still skip rules that `mergeStateStatus` doesn't reflect, so prefer a Lab token with no bypass rights on policy repos.

To trial a policy, set `policy_mode = "observe"` under `[merge]` in `~/.gru/config.toml`: the judge then posts the verdict it would have reached, once per head commit, without merging or labeling, so PRs in that repo wait for you to merge them. The setting applies to every repo the Lab watches; there is no per-repo override yet, so you can't observe a new policy in one repo while enforcing another. A Minion reads `[merge]` on its own, so a mistake elsewhere in the config doesn't change the mode; if `[merge]` itself can't be read, the Minion uses observe mode.

## When things go wrong

Gru stops and asks for help instead of looping. There are four outcomes.

### `gru:blocked`

The issue gets `gru:blocked` and a comment when:

- CI still fails after 2 auto-fix attempts. An attempt that runs out of time (20 minutes) gets a 10-minute follow-up run to finish what it left in the worktree. If that fails too, Gru asks for help right away. The comment on the PR says what is left in the worktree and where.
- GitHub refuses to start CI jobs because of the account's billing (a failed payment or a spending limit). There is nothing to fix in the code, so no agent runs. One comment on the PR gives GitHub's reason; the issue gets only the label. Once billing is in order, rerun the failed checks: when they pass, Gru removes `gru:blocked` from the PR and the issue and goes on, and if they really fail, the usual auto-fix starts. Gru doesn't rerun the checks itself, and it doesn't merge the PR until this is over.
- The agent gets stuck, or hits the `--timeout` passed to `gru do`. Stuck means no output for 5 minutes (10 while waiting on the model, including through a subagent) with the agent's processes idle too, or no output but blank lines for 20 minutes even if its processes are busy. A long, silent build or test run keeps the agent alive up to that 20-minute cap. Work done by a background daemon the agent didn't start itself (a Docker build, a warm Gradle daemon) isn't visible to Gru, so it doesn't count as activity. This applies to resumed runs too.
- The agent finishes without making any commits.
- The agent leaves uncommitted changes to tracked files. Gru hands them back to the agent once; if any are still there, it doesn't create a PR. Commit, stash or discard any edits that aren't the Minion's, then run `gru resume <id>` to continue the agent's session.
- Gru can't push the Minion's commits to the PR. The PR also gets `gru:needs-human-review`, so the auto-merge sweep won't merge it without the fix.
- A `gru do` process started by the Lab fails more than `daemon.max_retry_attempts` times (default 3). This includes setup errors and workers that record a failed phase. The Lab retries with backoff before giving up, unless the issue already has `gru:done`, `gru:failed`, `gru:blocked`, or `gru:waiting`.
- The issue sits in `gru:in-progress` with no live Minion. Once the issue hasn't been updated for `daemon.recovery_threshold_mins` (default 30), the Lab resets it to `daemon.label` (`gru:todo` by default). The clock runs from the issue's last update on GitHub, so any activity on it, including a comment, starts the wait over. The Lab checks every 5 minutes and skips the first check after it starts, so a reset can come several minutes after the threshold. After `daemon.auto_recovery.max_resets` resets (default 2) within `window_hours` (default 2), the next one marks it `gru:blocked` instead. The Lab keeps this reset count in memory, so restarting the Lab starts the count over.

To retry, fix what the comment describes, remove `gru:blocked`, and add `gru:todo` again. For a failed push, run `gru resume <id>` once the branch is sorted out. After a stuck or timed-out agent, `gru resume <id>` continues its session. If the `--timeout` deadline from `gru do` has passed, add `--timeout <duration>` to give it more time. That also moves the stored deadline, so the Lab can resume the Minion until then.

`gru resume` picks up from the phase the Minion failed in, and `--prompt "..."` adds instructions for the agent. If the agent phase is already finished, `--prompt` is an error, because the agent wouldn't see it.

If the agent finishes with commits it didn't push, Gru continues its session once and asks it to finish its review, push and describe the PR. If the branch still isn't pushed, the Minion fails. `gru resume <id>` then runs the agent again (and accepts `--prompt`), unless you have pushed the branch yourself: in that case it goes on to create the PR. Gru doesn't push such a branch itself, even if a later run fails, because the agent may not have finished reviewing its commits. It comments on the issue that they are only in the Minion's worktree.

The Minion removes `gru:blocked` from the issue when it creates a PR and marks the issue `gru:done`. While monitoring the PR, it removes the label in two cases: its own CI auto-fix succeeds, or the PR has `gru:auto-merge` and passes every merge-readiness check. If you fix CI yourself on a PR without `gru:auto-merge`, the label stays, so remove it by hand. The Minion only remembers that it applied the label for the rest of that run. If it is resumed or woken up later, it won't remove the label in either case. The label for refused CI jobs is an exception: Gru remembers it across restarts and removes it on any PR once the checks pass or the PR is merged, and the Lab does so if the Minion has stopped, even with `--no-resume`. If the issue was put back to work meanwhile, its labels stay as they are.

### `gru:failed`

The issue gets `gru:failed` when:

- In a Minion the Lab resumed, the agent exits with a non-zero status. Resumed Minions don't go through the retry queue, so this happens on the first failed resume. Other errors in a resumed run, such as a failure while creating the PR, end the run without changing labels (except the `gru:blocked` cases above). The issue stays `gru:in-progress` until the recovery scan resets it.
- The Lab finds a Minion to resume after it has been resumed more than `daemon.max_resume_attempts` times (default 3) without making progress. The Lab posts a comment and labels the issue.
- The Lab finds a Minion to resume whose `gru do --timeout` deadline has passed. The Lab posts a comment and labels the issue.

Outside the Lab, when a `gru do` Minion's agent exits with a non-zero status, the issue gets `gru:failed` right away. A stuck or timed-out agent gets `gru:blocked` instead, as above. If you run `gru resume` yourself, without `--timeout`, after a Minion's `--timeout` deadline has passed, Gru marks the Minion failed in its registry but doesn't change the issue's labels.

### `gru:waiting`

When an issue leaves a decision open and a wrong guess would be costly, the Minion can stop and ask. Gru posts the question as an issue comment and moves the issue from `gru:in-progress` to `gru:waiting`. The agent process exits, so a waiting Minion uses no tokens and no slot. Its worktree (including uncommitted changes) and its session are kept, and the Lab starts nothing else on the issue. `gru status` shows the Minion as `waiting (question)`, and `gru clean` keeps its worktree until the issue is closed.

To continue, answer in a comment. On its next poll with a free slot, the Lab resumes the Minion's session with the question and every reply so far in its prompt. Only an answer from an owner, member or collaborator of the repo resumes it; comments by other people are passed on as background, and those by bots or Gru itself are ignored. The replies are also logged in `events.jsonl`.

If no owner, member or collaborator answers within 30 minutes, the Lab resumes the Minion on its next poll with a free slot, and it goes ahead with the default it named in the question. Gru records that assumption in a comment on the issue ("No answer after 30 min; proceeding with the default: ...") and in `events.jsonl`. An answer posted after the timeout but before the resume starts still counts. To change the timeout, set `question_timeout` under `[agent]` in `~/.gru/config.toml`, for example to `"2h"`, or to `0` or `"none"` to wait indefinitely, and restart the Lab. The timeout applies once per question: if that resume fails, the Minion waits for a comment. It doesn't apply after you gave the Minion input with `gru resume --prompt` or `gru attach`, since that may have been the answer.

If that resume fails, the issue stays `gru:waiting` and Gru comments with the reason. The Lab tries again once a maintainer posts another comment. If the question's own comment was deleted, the Lab can't match answers to it; it says so on the issue once, and you continue with `gru resume <id> --prompt "..."`.

Gru posts from your account and recognizes its own comments by a signature or a hidden tag. If your own tools or agents comment on issues, have them end the comment with the line `<!-- gru -->`, or the Lab takes it for an answer.

Without a running Lab (or with `--no-resume`), answer and run `gru resume <id>`, which passes on the replies in the same way, or pass the answer with `gru resume <id> --prompt "..."`. Without an answer, a Minion you resume goes with the default it named in the question right away, and Gru says so on the issue. Resuming puts the issue back to `gru:in-progress`; if that fails, the Minion keeps waiting. Changing the labels by hand doesn't continue it: the Lab sets `gru:waiting` again. To start over instead, run `gru do <issue> --force-new`. Resuming after a question doesn't count toward `max_resume_attempts`. If the Minion was started with `--timeout`, its deadline keeps running while it waits; once it has passed, the Lab can't continue it, with or without an answer: add `--timeout <duration>` to `gru resume` or `gru do`.

**On the PR.** While a Minion handles reviews, comments or failed CI checks, it asks on the PR instead, and Gru labels the PR `gru:waiting`. Until the question is settled, the Minion handles nothing else on that PR, including new reviews and conflicts, and Gru doesn't merge it: neither the merge judge nor the auto-merge sweep, and an auto-merge already enabled on GitHub is cancelled.

What the agent had committed when it asked is pushed. Uncommitted changes stay in its worktree until after the answer, and `gru clean` keeps that worktree until the PR is merged or closed, even if the issue is closed. The label comes off once the work that followed the answer (or the default) is pushed.

What happens next depends on the answer:

- **A maintainer answers** in a PR comment (not in a review): the Minion's monitoring process, which checks about once a minute, passes the answer to the agent and goes on as usual.
- **Nobody with a say answers within `question_timeout`:** the Minion goes ahead with its default, as on an issue. Gru first records the assumption in a comment on the PR (if it can't, it tries again about a minute later) and in `events.jsonl`. An answer that arrives before the agent starts still counts, and Gru corrects the comment with another one. The timeout applies once per question, and not after you used `gru attach` while the question was open. With `question_timeout` set to `0` or `"none"`, the PR waits indefinitely. For questions on a PR, a change of the setting takes effect without restarting anything.
- **The agent fails** on the answer or the default: Gru says so on the PR and tries again after another comment.
- **The question's comment was deleted** and Gru can't find the replies: it says so and handles the PR as usual again.

If the monitoring process has ended:

- **Its monitoring time ran out:** the Lab wakes the Minion once there is an answer or `question_timeout` is over. Without the Lab, run `gru resume <id>`, which starts monitoring again.
- **The Minion couldn't push its commits:** the Lab doesn't look for an answer. The comment about that says to run `gru resume <id>`.

If the Minion's `--timeout` deadline passes while the question is open, the Minion isn't failed, but it doesn't go ahead with its default either, and Gru says so on the PR. While the monitoring process is running, an answer still continues the work. After that, run `gru resume <id> --timeout <duration>`, which continues with the answer, or with the default if there is none.

A Minion can ask at most 3 questions, on the issue and the PR together. After that it goes with its best guess. To turn questions off, use `gru do --no-questions`, or set `questions = false` under `[agent]`, `[github_hosts.<name>]` or `[repos."<spec>"]` in `~/.gru/config.toml`. The Minion learns how to ask from the built-in `do` prompt; a custom `.gru/prompts/do.md` needs `{{ question_instructions }}` where those instructions should go.

### The Minion stops monitoring without a label change

In these cases the Minion stops monitoring the PR and labels stay as they are:

- The PR gets more than 5 rounds of review feedback, or more than 5 rounds of PR comments.
- A rebase can't resolve the merge conflicts.
- Monitoring reaches 24 hours.
- The Minion queues an auto-merge and GitHub hasn't merged the PR yet.
- The GitHub API fails 10 polls in a row. Rate-limit errors don't count toward this; the Minion waits 5 minutes and keeps monitoring.

If a rebase failed, the Minion posts an escalation comment on the PR. If reviews are left unaddressed when it stops, it posts a comment saying so, with the `gru resume <id>` command that restarts it.

The PR then waits for you. If the Lab is running, a later review or merge conflict wakes the Minion up again (see below), as long as its resume count is below `max_resume_attempts`. If the PR is labeled `gru:auto-merge`, the auto-merge sweep merges it once it's ready and passes any merge policy (for example after a human approves it or CI goes green), unless it's labeled `gru:needs-human-review` or its Minion is `Failed`.

## Disk space

### Merged worktrees

One hour after a Minion's PR has merged, the Lab removes the Minion's worktree, its local branch and its entry in the registry, as `gru clean` would. To change the wait, set `clean_worktrees_grace_mins` under `[daemon]`. While [disk space is low](#low-disk-space), the Lab doesn't wait. To turn this off, set `clean_worktrees = false`.

This is only for merged PRs. Run `gru clean` for worktrees whose PR or issue was closed, whose remote branch is gone, or whose Minion stopped without a merged PR.

The checks are those of `gru clean` without `--force`, a little stricter. The worktree stays if:

- its Minion, or another one that uses it, is running or waiting for an answer
- it has uncommitted changes, including changes to tracked files such as `Cargo.lock` that `gru clean` ignores
- the Lab still has to remove `gru:blocked` or `gru:waiting` from its PR or issue
- its branch has commits that aren't in the merged PR, even if they are on another branch
- another branch than the PR's is checked out
- a rebase, merge, cherry-pick, revert or bisect is in progress
- a submodule has uncommitted changes, commits that aren't on any remote-tracking branch, an unfinished rebase or merge, or worktrees of its own. In a shallow submodule, git doesn't record pushes to other branches; `git fetch origin <branch>:refs/remotes/origin/<branch>` there does
- a nested repository was committed without an entry in `.gitmodules`, so its files may exist nowhere else
- the Minion's directory has files that Gru didn't create
- the Lab can't check one of these, for example because the remote can't be reached

The Lab then logs the reason once, tries again less and less often, down to every 30 minutes, and meanwhile deletes only the build output (see below).

The Minion's event log, `events.jsonl`, moves to `~/.gru/archive/<minion-id>/`. If that fails, the worktree stays. Archived logs are deleted after 30 days; `archived_log_retention_days` under `[daemon.logs]` changes that, and 0 keeps them. `gru clean` itself archives nothing.

After the removal, `gru resume`, `gru attach` and `gru logs` no longer find the Minion.

The cleanup runs in the background and doesn't delay polling. If you stop the Lab while it removes a worktree, it waits up to 10 seconds for that to finish. If that isn't enough, or you force the exit with a second Ctrl-C, git still deletes the checkout, and the next Lab removes the rest.

### Build output

Each Minion builds in its own worktree, which for a Rust repo can take 4 to 15 GB. When a Minion's PR has merged and its process has ended, the Lab deletes the build output from its worktree right away. The rest of the worktree, the logs and the branch stay until the [whole worktree is removed](#merged-worktrees).

The Lab looks for merged PRs at startup and then about every 5 minutes. It checks a worktree whose PR hasn't merged, or that has no build output, less and less often, down to every 30 minutes, so the deletion can come that much later. It covers every Minion in the local registry, including those started with `gru do`. Without a running Lab, build output stays until `gru clean`.

A directory is deleted only if all of these hold:

- Git ignores it.
- It has no tracked files.
- It isn't a symlink.
- It contains a valid [`CACHEDIR.TAG`](https://bford.info/cachedir/) file. Cargo writes one in `target/`; some other tools mark their caches the same way. `node_modules/`, for example, has none and stays.

Build output below an ignored directory counts too: with `/build` ignored, a marked `build/target` is deleted and the rest of `build` stays. Other git repositories inside an ignored directory are left alone.

The Lab asks the GitHub host that the checkout's `origin` points to. If that isn't github.com or a host in your config, the build output stays, and the Lab logs a warning.

The worktree of a Minion that is running, waiting for an answer, or whose PR isn't merged is never touched. To turn this off, set `clean_build_output = false` under `[daemon]`.

### Low disk space

Before the Lab starts or resumes a Minion, it checks the free space on the disk that holds `~/.gru`. Below `min_free_disk_gb` (under `[daemon]`, default 10; 0 turns the check off), it starts, resumes and wakes up nothing. It says so once in its log and continues by itself on the first poll that finds enough space. Meanwhile it keeps polling every `poll_interval_secs`. If the free space can't be measured, the Lab waits too.

The check only looks at the space that is free right now, not at what running Minions are still going to use. Set the minimum to about `max_slots` times the size of one build: with 2 slots and builds of 15 GB, that is 30. The default of 10 is too low for large Rust repos.

Issues keep their labels meanwhile, and retries stay queued, so the pause uses up no retry or resume attempts. A `--timeout` deadline from `gru do` keeps running, though: if it passes during the pause, an interrupted Minion fails as described under [`gru:failed`](#grufailed). Running Minions continue, and the Lab still deletes build output and removes merged worktrees, without waiting for the grace period. To make room yourself, run `gru clean`. On a completely full disk, the Lab may not be able to create the lock files it needs for that, and logs a warning. Free a little space by hand then.

`gru status` shows the pause too. It checks the disk itself, with the setting in `~/.gru/config.toml`. For a Lab started with another `--config`, run `GRU_CONFIG_PATH=<file> gru status`.

## Restarts

- **Ctrl-C stops the Lab, not the Minions.** Running Minions keep working on their own. A second Ctrl-C exits immediately.
- **`--stop-minions`** sends SIGTERM (then SIGKILL after 5 seconds) to the `gru` processes this Lab started, and nothing else:
  - For a Minion the Lab resumed, that's the `gru resume` process running it.
  - For a newly claimed issue, it's a `gru do` that only streams progress. The background worker doing the work, in its own session, keeps running.
  - The agent process (`claude`, `codex`, or `pi`) that a `gru` process started isn't signalled, so an agent in the middle of a turn can keep running after its `gru` process exits.
  - Minions started by hand or by an earlier Lab aren't touched.
- **`gru stop <id>`** stops the Minion's worker (or `gru resume` process), its agent, and everything they started, whatever phase the Minion is in. It sends SIGTERM and waits up to 10 seconds for them to end. With `--force` it sends SIGKILL.
  - The Minion counts as stopped only once they have all ended. If something is still running, `gru stop` lists it, exits with an error, and leaves the Minion recorded as running.
  - If it can't tell whether a process is the Minion's (its working directory can't be read), it says so and exits with an error too, without signalling that process.
  - Other Minions, and sessions you started yourself in another directory, aren't touched.
  - Tools that detached from an agent before it ended (a build daemon, for example) aren't looked for, since other Minions may be using them.
  - **A running Lab resumes it.** A Minion stopped mid-work counts as interrupted (see below).
  - **Held PRs.** A Minion stopped mid-work keeps its PR away from the auto-merge sweep until the Lab resumes it or it finishes. If the Lab isn't running or the Minion has used up `max_resume_attempts`, it never finishes and the PR stays held until you resume or archive the Minion. To hold a PR for good, remove `gru:auto-merge` or add `gru:needs-human-review`.
- **`gru resume` runs in the foreground.** A Minion you resume yourself, or with the auto-resume prompt after `gru attach`, runs in that terminal. Ctrl-C there goes to the whole foreground process group, which includes the agent, so it stops both. Any other way of ending that `gru resume` process, such as `kill <pid>`, can leave the agent running. `gru stop <id>` stops both. What happens next depends on the phase:
  - **While the agent is working** (implementing, or creating the PR), Ctrl-C kills the process partway through. A running Lab resumes the Minion as interrupted on a later poll.
  - **While the Minion is polling the PR**, Ctrl-C ends monitoring cleanly, and Gru records the Minion as finished (`Completed`). The Lab won't resume it as interrupted. It only wakes it up for a new review or merge conflict. To continue right away, run `gru resume <id>` again.
- **Interrupted Minions resume.** On startup and on each poll, the Lab resumes Minions whose process died partway through. Each resume adds one to the Minion's resume count, and the count goes back to zero whenever the Minion finishes handling a round of reviews or PR comments. Once the count passes `max_resume_attempts`, the Lab labels the issue `gru:failed` instead of resuming it.
- **Exited Minions wake up.** If a Minion has already exited and its PR gets a new review from a maintainer or trusted bot, or a merge conflict, the Lab starts it again to respond or rebase. If it left a question open on the PR, only an answer wakes it. Each Minion is checked at most every 5 minutes, and only while its resume count is below `max_resume_attempts`. Since handling a round of feedback resets the count, a Minion that keeps making progress keeps getting woken up.
- **Orphaned issues reset.** An issue left in `gru:in-progress` with no live Minion goes back to `gru:todo` once it has gone `recovery_threshold_mins` without an update (see [`gru:blocked`](#grublocked)).
- **Questions continue once answered or timed out.** See [`gru:waiting`](#gruwaiting).

`--no-resume` turns off resuming and wake-ups.

## Filing issues from an agent session

You don't need to write issues by hand. Any agent that can run `gh` can file them. Work out the change in a conversation, then ask:

> File this as a GitHub issue in owner/repo, labeled `gru:todo`. Include the acceptance criteria we discussed.

For multi-step work, ask for blocked-by relationships so Minions take the issues in order:

> File this as three GitHub issues in owner/repo, labeled `gru:todo`. The API change goes first; the CLI and docs issues are each blocked by it. Use GitHub's native blocked-by relationship.

To have the PRs merge without you:

> Label all three `gru:auto-merge` as well.

If the agent doesn't know how to set a blocked-by relationship, give it the `gh api` call from [Dependencies](#dependencies).

Small, focused issues with clear acceptance criteria give a Minion the best chance of getting it right on the first try.

## Watching the Lab

```bash
gru status          # list Minions
gru status M001     # details for one Minion
gru logs M001       # event stream
gru attach M001     # take over a Minion's session interactively
```

The Lab also writes its own output, with full timestamps, to `~/.gru/state/logs/lab.log`. The file rotates at 10 MB and keeps 5 files (`lab.log`, `lab.log.1`, ...). Each Minion worker logs to its own file in the same directory (`<owner>-<repo>-issue-<n>.log` or `resume-<id>.log`); on startup the Lab deletes worker logs older than 30 days, except those of running Minions. Change these limits under `[daemon.logs]` in `config.toml`.

`gru mcp install` registers Gru as an MCP server in Claude Code, so the session you file issues from can also check on the Minions working them.
