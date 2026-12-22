//! Questions a Minion asks on its issue.
//!
//! The agent ends its turn with a `<gru-question>` block. Gru posts it as an
//! issue comment, labels the issue `gru:waiting`, and lets the worker exit. The
//! worktree and the agent session stay, so a resume continues from there.

use super::pr::truncate_message;
use super::types::{IssueContext, WorktreeContext};
use crate::agent::AgentEvent;
use crate::minion_registry::{with_registry, MinionInfo, OrchestrationPhase, MAX_QUESTIONS};
use anyhow::{Context, Result};
use tokio::time::Duration;

const OPEN_TAG: &str = "<gru-question>";
const CLOSE_TAG: &str = "</gru-question>";

/// How often to try posting a question, and the wait after each failure.
const POST_ATTEMPTS: u32 = 3;
const POST_RETRY_DELAY: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 });

/// Longest question to post. GitHub rejects comments over 65536 characters.
const MAX_QUESTION_CHARS: usize = 60_000;

/// Sent when the agent asks although it may not (any more).
pub(super) const REFUSAL_PROMPT: &str =
    "Gru didn't post your question: you can't ask questions on this issue (any more). Go with \
     the default you named, or your best guess, and finish the work. Mention the decision in \
     the PR description. Don't end your turn with another question.";

/// Added to the prompt of a resumed session that may not ask (any more).
pub(super) const NO_QUESTIONS_NOTE: &str =
    "Don't ask any more questions on the issue: if something is still open, go with your best \
     guess and mention the decision in the PR description.";

/// The question in the agent's final message, if it ends with one. The block
/// has to be the last thing in the message, so text that merely mentions the
/// tags doesn't count. A code fence around the block is tolerated.
pub(super) fn parse_question(message: &str) -> Option<String> {
    let message = message.trim_end();
    let message = message
        .strip_suffix("\n```")
        .map_or(message, str::trim_end)
        .strip_suffix(CLOSE_TAG)?;
    let (_, question) = message.rsplit_once(OPEN_TAG)?;
    let question = question.trim();
    (!question.is_empty()).then(|| question.to_string())
}

/// The `do` prompt's section on questions, or an empty string if the Minion
/// may not ask any.
pub(super) fn prompt_section(questions_left: u32) -> String {
    if questions_left == 0 {
        return String::new();
    }
    format!(
        "\
**Asking a question:** Make every decision you reasonably can yourself: naming, structure, tests, \
and anything the issue, the code or the docs settle. Ask only if the issue leaves a decision open \
and a wrong guess would be costly, such as a public API or data format, deleting data, or \
requirements that contradict each other.

To ask, leave your work as it is (uncommitted changes are kept) and end your turn with this block \
as the very last thing in your message:

{OPEN_TAG}
**Question:** the decision you need

**Options:**
1. first option
2. second option

**Context:** what you found and why the issue doesn't settle it

**Default:** what you would do without an answer
{CLOSE_TAG}

Leave out the options if there aren't any. Gru posts the block on the issue, so don't post it \
yourself, and continues this session later. This only works before the PR exists, not when you \
respond to reviews. Questions you can still ask: {questions_left}."
    )
}

/// The issue comment for question `n`. The hidden marker on its first line
/// lets later steps find the question and the answers after it.
/// `n` goes into the marker; `count` is how many questions were posted,
/// including this one.
fn question_comment(minion_id: &str, n: u32, count: u32, question: &str) -> String {
    format!(
        "<!-- gru:question minion_id={minion_id} n={n} -->\n\
         ❓ **Minion `{minion_id}` has a question** ({count} of at most {MAX_QUESTIONS})\n\n\
         {question}\n\n\
         ---\n\n\
         Work on this issue is paused. Answer in a comment, then run `gru resume {minion_id}` \
         to continue.{signature}",
        question = truncate_message(question, MAX_QUESTION_CHARS),
        signature = crate::progress_comments::minion_signature(minion_id),
    )
}

/// The continuation prompt for a Minion that stopped to ask a question.
pub(super) fn waiting_continuation_prompt(issue_num: u64) -> String {
    format!(
        "You stopped to ask a question on issue #{issue_num}. Unless you already have the \
         answer, read the comments posted after your question. If a maintainer answered it \
         (someone whose `author_association` in the GitHub API is OWNER, MEMBER or \
         COLLABORATOR), follow the answer; otherwise go with the default you named. Then \
         continue working on the issue where you left off: commit your work, push, and write \
         PR_DESCRIPTION.md when it is complete."
    )
}

/// Tells a new session about the question an earlier one asked: some backends
/// can finish a run without a session that can be resumed.
pub(super) fn fresh_start_note(minion_id: &str, issue_num: u64) -> String {
    format!(
        "\n\n## Your earlier question\n\n\
         An earlier session of yours worked on this issue and stopped to ask a question. The \
         worktree may already contain some of its work. The question is the latest comment on \
         issue #{issue_num} that contains `<!-- gru:question minion_id={minion_id} `. Before you \
         do anything else, read it and the comments posted after it. If a maintainer answered it \
         (someone whose `author_association` in the GitHub API is OWNER, MEMBER or \
         COLLABORATOR), follow the answer; otherwise go with the default named in the question."
    )
}

/// Reads the Minion's registry entry.
pub(super) async fn load_info(minion_id: &str) -> Result<MinionInfo> {
    let mid = minion_id.to_string();
    with_registry(move |reg| Ok(reg.get(&mid).cloned()))
        .await?
        .with_context(|| format!("Minion {minion_id} not found in registry"))
}

/// Records that the agent was told to look for the answer to its question.
pub(super) async fn clear_answer_pending(minion_id: &str) {
    let mid = minion_id.to_string();
    let result =
        with_registry(move |reg| reg.update(&mid, |info| info.answer_pending = false)).await;
    if let Err(e) = result {
        log::warn!("⚠️  Failed to record that Minion {minion_id} got its answer: {e:#}");
    }
}

/// Posts `question` on the issue and leaves the Minion waiting for an answer.
///
/// An error means the Minion isn't waiting: a resume continues its session and
/// it can ask again. An unposted question doesn't count towards the limit, but
/// its number isn't used again, so two comments never carry the same marker for
/// different questions. Failing to change the label is only a warning, because
/// the Lab's recovery scan sets it again.
pub(super) async fn ask(
    issue_ctx: &IssueContext,
    issue_num: u64,
    wt_ctx: &WorktreeContext,
    question: &str,
) -> Result<()> {
    let minion_id = &wt_ctx.minion_id;
    let mid = minion_id.clone();
    let (n, count) = with_registry(move |reg| {
        reg.update(&mid, |info| info.last_question_number += 1)?;
        Ok(reg.get(&mid).map_or((1, 1), |info| {
            (info.last_question_number, info.questions_asked + 1)
        }))
    })
    .await
    .context("Failed to record the question in the registry")?;

    post(
        issue_ctx,
        issue_num,
        &question_comment(minion_id, n, count, question),
    )
    .await?;

    let event = AgentEvent::Question {
        n,
        text: question.to_string(),
    };
    if let Err(e) = crate::agent_runner::log_event(&wt_ctx.minion_dir, &event).await {
        log::warn!("⚠️  Failed to log the question to events.jsonl: {e:#}");
    }

    let mid = minion_id.clone();
    with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.questions_asked = count;
            info.answer_pending = true;
            // Asking is progress, so earlier attempts no longer count towards
            // the Lab's `max_resume_attempts`.
            info.attempt_count = 0;
            info.set_phase(OrchestrationPhase::Waiting);
            info.last_activity = chrono::Utc::now();
        })
    })
    .await
    .context("Failed to record that the Minion is waiting for an answer")?;

    match crate::github::mark_issue_waiting_via_cli(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        issue_num,
    )
    .await
    {
        Ok(()) => println!(
            "🏷️  Updated issue #{issue_num} label to '{}'",
            crate::labels::WAITING
        ),
        Err(e) => log::warn!(
            "⚠️  Failed to apply '{}' label to issue #{issue_num}: {e:#}",
            crate::labels::WAITING
        ),
    }
    println!(
        "❓ Minion {minion_id} asked a question on issue #{issue_num} and is waiting for an \
         answer. Continue it with `gru resume {minion_id}`."
    );
    Ok(())
}

/// Posts the question comment, with a few attempts: it is the only place where
/// anyone sees the question.
async fn post(issue_ctx: &IssueContext, issue_num: u64, comment: &str) -> Result<()> {
    let mut attempt = 1;
    loop {
        let result = crate::github::post_comment_via_cli(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            issue_num,
            comment,
        )
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(e) if attempt < POST_ATTEMPTS => {
                log::warn!("⚠️  Failed to post the question, trying again: {e:#}");
                attempt += 1;
                tokio::time::sleep(POST_RETRY_DELAY).await;
            }
            Err(e) => {
                return Err(e.context(format!("Failed to post the question on issue #{issue_num}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_question_at_end_of_message() {
        let message = "I looked into it.\n\n<gru-question>\n**Question:** A or B?\n\n\
                       **Default:** A\n</gru-question>\n";
        assert_eq!(
            parse_question(message).as_deref(),
            Some("**Question:** A or B?\n\n**Default:** A")
        );
        let fenced = "Hm.\n```\n<gru-question>\nA or B?\n</gru-question>\n```\n";
        assert_eq!(parse_question(fenced).as_deref(), Some("A or B?"));
    }

    #[test]
    fn test_parse_question_uses_last_block() {
        let message = "<gru-question>\nold\n</gru-question>\n\n<gru-question>new</gru-question>";
        assert_eq!(parse_question(message).as_deref(), Some("new"));
    }

    #[test]
    fn test_parse_question_ignores_other_messages() {
        for message in [
            "",
            "All done.",
            "Which schema should I use?",
            "<gru-question>\n\n</gru-question>",
            "<gru-question>\nnever closed",
            "never opened\n</gru-question>",
            "<gru-question>\nA or B?\n</gru-question>\nNever mind, I went with A.",
            "I documented `<gru-question>` and `</gru-question>`.",
            "The block is `<gru-question>...</gru-question>`",
        ] {
            assert_eq!(parse_question(message), None, "{message:?}");
        }
    }

    #[test]
    fn test_prompt_example_is_a_valid_question() {
        let section = prompt_section(2);
        let end = section.find(CLOSE_TAG).unwrap() + CLOSE_TAG.len();
        assert!(parse_question(&section[..end])
            .unwrap()
            .contains("**Default:**"));
        assert!(section.ends_with("still ask: 2."), "{section}");
        assert_eq!(prompt_section(0), "");
    }

    #[test]
    fn test_question_comment_starts_with_marker() {
        let comment = question_comment("M042", 1, 1, "A or B?");
        assert!(
            comment.starts_with("<!-- gru:question minion_id=M042 n=1 -->\n"),
            "{comment}"
        );
        assert!(comment.contains("\n\nA or B?\n\n"), "{comment}");
        let long = question_comment("M042", 1, 1, &"é".repeat(70_000));
        assert!(long.chars().count() < 65_536);
    }
}
