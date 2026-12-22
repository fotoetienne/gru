//! Questions the agent asks while it handles reviews, comments and CI.
//!
//! The question goes on the PR, which is labelled `gru:waiting`. Until a
//! maintainer replies, the monitor handles nothing else on the PR and the merge
//! judge holds it. The question is kept in the registry, so a restarted monitor
//! goes on waiting; if the monitor's time runs out first, the Lab wakes the
//! Minion once there is an answer.

use super::*;
use crate::commands::fix::agent::{invoke_agent_for_reviews, ReviewRun};
use crate::minion_registry::{with_registry, MinionInfo, PrQuestion};
use crate::pr_monitor::PrWakeState;
use question::Replies;

/// How often to look for an answer.
const ANSWER_POLL_UNITS: u32 = 60;

/// How many questions the Minion may still ask; none if the registry can't be
/// read.
pub(super) async fn questions_left(ctx: &MonitorContext<'_>) -> u32 {
    match question::load_info(&ctx.wt_ctx.minion_id).await {
        Ok(info) => info.questions_left(),
        Err(e) => {
            log::warn!("⚠️  Failed to read the Minion's questions: {e:#}");
            0
        }
    }
}

/// The Minion's open question on its PR, and the comments it got as answers.
pub(super) async fn load(minion_id: &str) -> (Option<PrQuestion>, Vec<String>) {
    match question::load_info(minion_id).await {
        Ok(info) => (info.pr_question, info.answered_comments),
        Err(e) => {
            log::warn!("⚠️  Failed to check for an open question: {e:#}");
            (None, Vec::new())
        }
    }
}

pub(super) async fn is_open(minion_id: &str) -> bool {
    load(minion_id).await.0.is_some()
}

/// Runs the agent on `prompt` about the PR. If it ends its turn with a question,
/// posts that on the PR and sets `state.question`. If it may not ask (any more),
/// tells it once to go on without.
///
/// Returns the session ID the backend reported, if any.
pub(super) async fn respond(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    mut prompt: String,
) -> Result<Option<Uuid>> {
    let left = questions_left(ctx).await;
    prompt.push_str(&question::pr_prompt_section(left));
    let ReviewRun { captured, question } = run_agent(state, ctx, &prompt).await?;
    let Some(text) = question else {
        return Ok(captured);
    };
    if left > 0 {
        state.record_session_id(ctx.wt_ctx, captured);
        ask(state, ctx, &text).await?;
        return Ok(captured);
    }
    println!("❓ Ignoring the agent's question: it may not ask (any more)");
    state.record_session_id(ctx.wt_ctx, captured);
    let again = run_agent(state, ctx, question::PR_REFUSAL_PROMPT).await?;
    Ok(again.captured.or(captured))
}

async fn run_agent(
    state: &MonitorLoopState,
    ctx: &MonitorContext<'_>,
    prompt: &str,
) -> Result<ReviewRun> {
    let (session_id, session_established) = state.active_session(ctx.wt_ctx);
    invoke_agent_for_reviews(
        ctx.backend,
        ctx.wt_ctx,
        &session_id,
        session_established,
        prompt,
        ctx.timeout_opt,
        &ctx.issue_ctx.host,
    )
    .await
}

/// Posts the agent's question on the PR; the monitor then waits for the answer.
pub(super) async fn ask(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    text: &str,
) -> Result<()> {
    let pr_num = pr_num(ctx)?;
    state.question = Some(question::ask_on_pr(ctx.issue_ctx, pr_num, ctx.wt_ctx, text).await?);
    label_waiting(ctx).await;
    Ok(())
}

fn pr_num(ctx: &MonitorContext<'_>) -> Result<u64> {
    let pr = ctx.pr_number;
    pr.parse().with_context(|| format!("Bad PR number '{pr}'"))
}

/// Labels the PR `gru:waiting`. A failure is only a warning:
/// [`wait_for_answer`] puts a missing label back.
async fn label_waiting(ctx: &MonitorContext<'_>) {
    if let Err(e) = set_label(ctx, true).await {
        log::warn!("⚠️  {e:#}");
    }
}

async fn set_label(ctx: &MonitorContext<'_>, waiting: bool) -> Result<()> {
    let issue = ctx.issue_ctx;
    pr_monitor::set_waiting_label(
        &issue.host,
        &issue.owner,
        &issue.repo,
        ctx.pr_number,
        waiting,
    )
    .await
}

/// While a question is open: looks for an answer once and either hands it to the
/// agent or sleeps until the next look. `None` if no question is open.
pub(super) async fn wait_for_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    let question = state.question.clone()?;
    if crate::shutdown::global().is_triggered() {
        return Some(handle_interrupted(ctx));
    }
    Some(match look_for_answer(state, ctx, question).await {
        Ok(action) => action,
        Err(e) => handle_monitor_error(state, ctx, e).await,
    })
}

async fn look_for_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    question: PrQuestion,
) -> Result<LoopAction> {
    let issue = ctx.issue_ctx;
    let repo = (&*issue.host, &*issue.owner, &*issue.repo);
    let (pr_state, labelled) =
        pr_monitor::get_waiting_state(repo.0, repo.1, repo.2, ctx.pr_number).await?;
    if !pr_state.is_open() {
        state.question = None;
        save(ctx, |info| info.pr_question = None).await;
        if let Err(e) = set_label(ctx, false).await {
            log::warn!("⚠️  {e:#}");
        }
        return Ok(match pr_state {
            PrWakeState::Merged => handle_merged(state, ctx),
            _ => handle_closed(state, ctx),
        });
    }
    if !labelled {
        label_waiting(ctx).await;
    }
    merge_upkeep(state, ctx).await;

    let replies =
        Replies::fetch_on_pr(repo, pr_num(ctx)?, &ctx.wt_ctx.minion_id, &question).await?;
    state.consecutive_errors = 0;
    let answered = replies.latest_answer(question.failed_answer).is_some();
    // An answer waits for the agent's quota too.
    if !answered || crate::agent_quota::backend_paused_until(ctx.backend).is_some() {
        return Ok(sleep_until_next_look(state, ctx).await);
    }
    // First, so the label never stays on a PR nobody waits for.
    set_label(ctx, false).await?;
    Ok(pass_on_answer(state, ctx, question, &replies).await)
}

async fn sleep_until_next_look(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    sleep_with_timeout(MONITOR_SLEEP_UNIT * ANSWER_POLL_UNITS, state, ctx)
        .await
        .unwrap_or(LoopAction::Continue)
}

/// Continues the agent's work with the replies to its question. If that run
/// fails, the question stays open, and the agent gets another try once there is
/// a newer reply (or, if its quota ran out, after the reset).
async fn pass_on_answer(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    mut question: PrQuestion,
    replies: &Replies,
) -> LoopAction {
    println!(
        "💬 The question on PR #{} was answered; continuing...\n",
        ctx.pr_number
    );
    replies.log(&ctx.wt_ctx.minion_dir).await;
    let minion_id = &ctx.wt_ctx.minion_id;
    let mut prompt = question::pr_answer_prompt(ctx.pr_number, minion_id, replies);
    prompt.push_str(&pr_monitor::format_push_safety_note(
        &ctx.wt_ctx.branch_name,
    ));
    let session_start = Utc::now() - chrono::Duration::minutes(1);
    // The run may ask another question.
    state.question = None;
    let result = respond(state, ctx, prompt).await;
    remove_duplicate_replies(ctx, session_start).await;

    let result = match result {
        Ok(captured) => {
            state.record_session_id(ctx.wt_ctx, captured);
            let ids = replies.node_ids();
            state.answered_comments.extend(ids.clone());
            let next = state.question.clone();
            save(ctx, move |info| {
                info.pr_question = next;
                info.answered_comments.extend(ids);
                info.attempt_count = 0;
            })
            .await;
            Ok(())
        }
        Err(e) => {
            if e.downcast_ref::<ResponseQuotaPaused>().is_none() {
                log::warn!("⚠️  The agent couldn't continue with the answer: {e:#}");
                question.failed_answer = Some(replies.latest_id());
                let comment = question::failed_pr_answer_comment(minion_id, &format!("{e:#}"));
                post_comment(ctx, &comment).await;
            }
            state.question = Some(question.clone());
            save(ctx, move |info| info.pr_question = Some(question)).await;
            label_waiting(ctx).await;
            Err(e)
        }
    };
    let pushed = push_agent_commits(ctx).await;

    match result {
        Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some() => {
            handle_response_quota(state, ctx, &e, pushed, "the answer to its question").await
        }
        _ if !pushed => {
            println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            LoopAction::Break
        }
        Err(_) => sleep_until_next_look(state, ctx).await,
        Ok(()) => LoopAction::Continue,
    }
}

async fn post_comment(ctx: &MonitorContext<'_>, body: &str) {
    let Ok(pr_num) = pr_num(ctx) else { return };
    let (host, owner, repo) = (
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
    );
    if let Err(e) = github::post_comment_via_cli(host, owner, repo, pr_num, body).await {
        log::warn!("⚠️  Failed to comment on PR #{pr_num}: {e:#}");
    }
}

/// Updates the Minion's registry entry. A failure is only a warning.
async fn save(ctx: &MonitorContext<'_>, change: impl FnOnce(&mut MinionInfo) + Send + 'static) {
    let mid = ctx.wt_ctx.minion_id.clone();
    let result = with_registry(move |reg| {
        reg.update(&mid, |info| {
            change(info);
            info.last_activity = Utc::now();
        })
    })
    .await;
    if let Err(e) = result {
        log::warn!("⚠️  Failed to update the open question in the registry: {e:#}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agent::test_support::ScriptBackend;
    use crate::minion_registry::test_support::minion_info;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const ASK: &str = r"printf '%s\n' 'say:Hm.\n<gru-question>\nA or B?\n</gru-question>'";
    const COMMIT: &str = "echo more >> file.txt; git commit -qam work";

    /// PR #9 of `o/r` with M001's branch checked out and pushed to a local
    /// remote. Runs only in the child of `run_in_child`, which has its own HOME.
    struct Fixture {
        home: PathBuf,
        backend: ScriptBackend,
        issue_ctx: IssueContext,
        wt_ctx: WorktreeContext,
    }

    impl Fixture {
        async fn new(change: fn(&mut MinionInfo)) -> Self {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
            for role in ["AUTHOR", "COMMITTER"] {
                std::env::set_var(format!("GIT_{role}_NAME"), "t");
                std::env::set_var(format!("GIT_{role}_EMAIL"), "t@example.com");
            }
            std::fs::write(
                home.join("gh"),
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue comment"*) echo "https://github.com/o/r/pull/9#issuecomment-10" ;;
    *issues/9/labels*DELETE*) rm -f "$HOME/waiting" ;;
    *issues/9/labels*) : > "$HOME/waiting" ;;
    *issues/9/comments*) cat "$HOME/comments" ;;
    *autoMergeRequest*)
        echo '{"data":{"repository":{"pullRequest":{"id":"PR_1","isInMergeQueue":false,"autoMergeRequest":{"enabledAt":"2026-01-01T00:00:00Z"},"mergeQueueEntry":null,"labels":{"nodes":[]},"timelineItems":{"nodes":[]}}}}}' ;;
    *pulls/9" "*)
        labels=; [ -f "$HOME/waiting" ] && labels='{"name":"gru:waiting"}'
        merged=false; [ -f "$HOME/merged" ] && merged=true
        echo '{"state":"open","merged":'$merged',"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z","labels":['"$labels"']}' ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(home.join("gh"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::fs::write(home.join("comments"), "").unwrap();

            let minion_dir = home.join("minion");
            let checkout = minion_dir.join("checkout");
            std::fs::create_dir_all(&checkout).unwrap();
            std::fs::write(checkout.join("file.txt"), "one\n").unwrap();
            let info = MinionInfo {
                repo: "o/r".to_string(),
                pr: Some("9".to_string()),
                worktree: minion_dir.clone(),
                ..minion_info()
            };
            let branch = info.branch.clone();
            let remote = home.join("remote.git");
            let remote = remote.to_str().unwrap();
            for args in [
                &["init", "-q", "--bare", remote][..],
                &["init", "-q"],
                &["checkout", "-qb", &branch],
                &["add", "file.txt"],
                &["commit", "-qm", "init"],
                &["remote", "add", "origin", remote],
                &["push", "-q", "origin", &branch],
            ] {
                let out = crate::git::git_output(&checkout, args).await.unwrap();
                assert!(out.status.success(), "{args:?}: {out:?}");
            }
            with_registry(move |reg| {
                reg.register("M001".to_string(), info)?;
                reg.update("M001", change)
            })
            .await
            .unwrap();
            Self {
                backend: ScriptBackend::new(
                    &format!(
                        "printf '%s\\n' \"$PROMPT\" >> \"$HOME/prompts\"; cd '{}'; . \"$HOME/agent.sh\"",
                        checkout.display()
                    ),
                    false,
                ),
                home,
                issue_ctx: IssueContext {
                    owner: "o".to_string(),
                    repo: "r".to_string(),
                    host: "github.com".to_string(),
                    issue_num: Some(42),
                    details: None,
                },
                wt_ctx: WorktreeContext {
                    minion_id: "M001".to_string(),
                    branch_name: branch,
                    minion_dir,
                    checkout_path: checkout,
                    session_id: Uuid::new_v4(),
                    session_established: None,
                },
            }
        }

        fn ctx(&self) -> MonitorContext<'_> {
            MonitorContext {
                backend: &self.backend,
                judge_backend: None,
                issue_ctx: &self.issue_ctx,
                wt_ctx: &self.wt_ctx,
                pr_number: "9",
                timeout_opt: None,
                monitor_timeout: Duration::from_secs(7200),
            }
        }

        fn agent(&self, script: &str) {
            std::fs::write(self.home.join("agent.sh"), script).unwrap();
        }

        /// The prompts the agent got since the last call.
        fn prompts(&self) -> String {
            let path = self.home.join("prompts");
            let prompts = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = std::fs::remove_file(path);
            prompts
        }

        fn gh_calls(&self) -> String {
            std::fs::read_to_string(self.home.join("gh.calls")).unwrap_or_default()
        }

        fn labelled(&self) -> bool {
            self.home.join("waiting").exists()
        }

        fn add_comment(&self, id: u64, association: &str, body: &str) {
            let comment = serde_json::json!({
                "id": id, "node_id": format!("IC_{id}"), "body": body, "author": "alice",
                "author_type": "User", "association": association,
            });
            let path = self.home.join("comments");
            let comments = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, format!("{comments}{comment}\n")).unwrap();
        }

        async fn info(&self) -> MinionInfo {
            question::load_info("M001").await.unwrap()
        }

        /// Whether the remote branch has everything the checkout has committed.
        async fn pushed(&self) -> bool {
            let mut tips = Vec::new();
            for rev in ["HEAD".to_string(), self.wt_ctx.branch_name.clone()] {
                let dir = match rev.as_str() {
                    "HEAD" => self.wt_ctx.checkout_path.clone(),
                    _ => self.home.join("remote.git"),
                };
                let out = crate::git::git_output(&dir, &["rev-parse", &rev]).await;
                tips.push(out.unwrap().stdout);
            }
            tips[0] == tips[1]
        }

        async fn look(&self, state: &mut MonitorLoopState) -> Option<LoopAction> {
            wait_for_answer(state, &self.ctx()).await
        }

        /// Hands the PR comment `node_id` to the agent like the monitor does.
        async fn handle_comment(&self, state: &mut MonitorLoopState, node_id: &str) {
            let comment = serde_json::json!({
                "id": 0, "node_id": node_id, "body": "Please rename it",
                "user": {"login": "alice"}, "created_at": Utc::now(),
            });
            let comments = vec![serde_json::from_value(comment).unwrap()];
            let now = Utc::now();
            let action = handle_new_issue_comments(state, &self.ctx(), comments, now).await;
            assert!(matches!(action, LoopAction::Continue));
            assert_eq!(state.review_baseline, Some(now));
        }
    }

    fn new_state() -> MonitorLoopState {
        MonitorLoopState::new(Utc::now(), 8, PolicyMode::Observe)
    }

    fn ran_in_child(test: &str) -> bool {
        let test = format!("commands::fix::monitor::pr_question::tests::{test}");
        github::fake_gh::run_in_child(&test, &[]).is_some()
    }

    #[tokio::test]
    async fn test_question_pauses_pr_until_answered() {
        if ran_in_child("test_question_pauses_pr_until_answered") {
            return;
        }
        let fx = Fixture::new(|_| {}).await;
        let mut state = new_state();
        fx.agent(&format!("{COMMIT}; {ASK}"));
        fx.handle_comment(&mut state, "IC_1").await;

        assert!(fx.prompts().contains("Questions you can still ask: 3"));
        let gh = fx.gh_calls();
        assert!(
            gh.contains("issue comment 9 --repo o/r --body <!-- gru:question minion_id=M001 n=1"),
            "{gh}"
        );
        assert!(gh.contains("\nA or B?\n"), "{gh}");
        assert!(gh.contains("disablePullRequestAutoMerge"), "{gh}");
        assert!(fx.labelled());
        assert!(fx.pushed().await, "finished commits don't wait");
        let info = fx.info().await;
        assert_eq!(info.questions_asked, 1);
        assert_eq!(info.question_comment_id, None, "nothing asked on the issue");
        assert_eq!(info.pr_question, state.question);
        assert_eq!(state.question.as_ref().unwrap().comment_id, Some(10));

        // A restarted monitor goes on waiting, and puts a missing label back.
        let mut state = new_state();
        (state.question, state.answered_comments) = load("M001").await;
        std::fs::remove_file(fx.home.join("waiting")).unwrap();
        fx.add_comment(9, "OWNER", "Before the question");
        fx.add_comment(11, "NONE", "I'd say A");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert_eq!(fx.prompts(), "", "no maintainer answered");
        assert!(fx.labelled());

        // The agent fails on the answer: it waits for another one.
        fx.agent("echo draft >> file.txt; exit 7");
        fx.add_comment(12, "OWNER", "Take B");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert!(fx.prompts().contains("alice (OWNER) wrote:\n\n> Take B"));
        assert!(fx.gh_calls().contains("gru:resume-failed"));
        assert!(fx.labelled());
        let failed = fx.info().await.pr_question.unwrap().failed_answer;
        assert_eq!(failed, Some(12));
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        assert_eq!(fx.prompts(), "", "not again for the same answer");

        fx.agent(COMMIT);
        fx.add_comment(13, "OWNER", "B, and try again");
        assert!(matches!(
            fx.look(&mut state).await,
            Some(LoopAction::Continue)
        ));
        let prompt = fx.prompts();
        assert!(prompt.contains("Your question was:\n\n> A or B?"));
        assert!(prompt.contains("> B, and try again"), "{prompt}");
        assert!(!prompt.contains("Before the question"), "{prompt}");
        assert!(!fx.labelled());
        assert!(fx.pushed().await);
        assert_eq!(state.question, None);
        assert!(fx.look(&mut state).await.is_none());
        let info = fx.info().await;
        assert_eq!(info.pr_question, None);
        assert_eq!(info.answered_comments, ["IC_11", "IC_12", "IC_13"]);

        // The answer isn't handled again as a new comment.
        fx.handle_comment(&mut state, "IC_13").await;
        assert_eq!(fx.prompts(), "");
        fx.handle_comment(&mut state, "IC_14").await;
        assert!(fx.prompts().contains("Please rename it"));
    }

    /// The answer can lead to another question, which counts too.
    #[tokio::test]
    async fn test_answer_can_lead_to_another_question() {
        if ran_in_child("test_answer_can_lead_to_another_question") {
            return;
        }
        let fx = Fixture::new(|info| info.questions_asked = 1).await;
        let mut state = new_state();
        fx.agent(ASK);
        ask(&mut state, &fx.ctx(), "Which one?").await.unwrap();
        fx.add_comment(11, "OWNER", "The first");
        fx.look(&mut state).await;
        let info = fx.info().await;
        assert_eq!(info.questions_asked, 3);
        assert_eq!(info.pr_question.as_ref().unwrap().text, "A or B?");
        assert_eq!(info.pr_question, state.question);
        assert_eq!(info.answered_comments, ["IC_11"]);
        assert!(fx.labelled());

        // Merged by hand meanwhile.
        std::fs::write(fx.home.join("merged"), "").unwrap();
        let action = fx.look(&mut state).await;
        assert!(matches!(action, Some(LoopAction::Break)));
        assert!(matches!(state.terminal_result, Some(MonitorResult::Merged)));
        assert_eq!(fx.info().await.pr_question, None);
        assert!(!fx.labelled());
    }

    #[tokio::test]
    async fn test_question_over_the_limit_is_refused_once() {
        if ran_in_child("test_question_over_the_limit_is_refused_once") {
            return;
        }
        let fx = Fixture::new(|info| info.questions_asked = 3).await;
        let mut state = new_state();
        fx.agent(ASK);
        fx.handle_comment(&mut state, "IC_1").await;
        let prompts = fx.prompts();
        assert!(prompts.contains("Don't end your turn with a question"));
        assert_eq!(prompts.matches("Gru didn't post your question").count(), 1);
        assert_eq!(state.question, None);
        assert!(!fx.gh_calls().contains("gru:question"));
        assert!(!fx.labelled());
    }
}
