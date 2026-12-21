//! Observe-mode verdict comments (one per head, retried on failure).

use super::*;

pub(super) fn observe_marker(head_sha: &str) -> String {
    format!("{OBSERVE_MARKER_PREFIX}{head_sha} -->")
}

pub(super) fn format_observe_comment(
    head_sha: &str,
    response: &JudgeResponse,
    minion_id: Option<&str>,
) -> String {
    let verdict = match response.action {
        JudgeAction::Merge => "would merge",
        JudgeAction::Escalate => "would escalate for human review",
        JudgeAction::Wait(_) => "would wait",
    };
    format!(
        "{MERGE_READINESS_MARKER} (observe mode): {verdict}** — confidence {}/10\n\n{}{}\n\n\
         _`[merge] policy_mode = \"observe\"`: Gru took no merge or label action. \
         Evaluated at {}._\n{}{}",
        response.confidence,
        response.reasoning,
        format_policy_rule_citation(response),
        head_sha,
        observe_marker(head_sha),
        signature(minion_id),
    )
}

/// True if one of Gru's own comments already reports `head_sha`.
#[cfg(test)]
pub(super) fn observe_comment_present(comments: &str, head_sha: &str, bot_login: &str) -> bool {
    marker_present(comments, &observe_marker(head_sha), bot_login)
}

/// True if a comment by `bot_login` contains `marker`.
///
/// `comments` is one `[author_login, body]` JSON array per line. Comments by
/// anyone else are ignored, so pasting a marker into a comment can't suppress
/// Gru's own.
fn marker_present(comments: &str, marker: &str, bot_login: &str) -> bool {
    comments.lines().any(|line| {
        serde_json::from_str::<(String, String)>(line)
            .is_ok_and(|(login, body)| login == bot_login && body.contains(marker))
    })
}

/// Whether Gru already posted a comment containing `marker` on the PR.
pub(super) async fn own_comment_exists(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    marker: &str,
) -> Result<bool> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/issues/{pr_number}/comments?per_page=100");
    let bot_login = github::get_authenticated_user(host).await?;
    let comments = github::run_gh_with_retry(
        host,
        &[
            "api",
            &endpoint,
            "--paginate",
            "--jq",
            ".[] | [.user.login, .body] | @json",
        ],
    )
    .await?;
    Ok(marker_present(&comments, marker, &bot_login))
}

/// Observe mode: post the judge's hypothetical verdict, at most once per head
/// SHA. Wait verdicts are not posted since they are not decisions. Takes no
/// merge or label action.
pub(crate) async fn post_observe_verdict(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    state: &mut JudgeState,
    response: &JudgeResponse,
    minion_id: Option<&str>,
) {
    let Some(head_sha) = state.last_head_sha().map(str::to_string) else {
        return;
    };
    post_observe_verdict_at(
        host, owner, repo, pr_number, &head_sha, state, response, minion_id,
    )
    .await;
}

/// [`post_observe_verdict`] for an explicit head SHA, for verdicts reached
/// without [`evaluate`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_observe_verdict_at(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    head_sha: &str,
    state: &mut JudgeState,
    response: &JudgeResponse,
    minion_id: Option<&str>,
) {
    if matches!(response.action, JudgeAction::Wait(_)) {
        return;
    }
    let head_sha = head_sha.to_string();
    if state.observed_head_is(&head_sha) {
        return;
    }

    // Check the PR itself so restarts (and the lab sweeper, which may pick
    // up the PR later) don't post a second comment for the same head.
    let repo_full = github::repo_slug(owner, repo);
    match own_comment_exists(host, owner, repo, pr_number, &observe_marker(&head_sha)).await {
        Ok(true) => {
            state.mark_observed(head_sha);
            return;
        }
        Ok(false) => {}
        Err(e) => {
            log::warn!(
                "Failed to check for existing observe comment on PR #{}: {:#}",
                pr_number,
                e
            );
            state.defer_observe(head_sha, response.clone());
            return;
        }
    }

    let body = format_observe_comment(&head_sha, response, minion_id);
    match github::run_gh(
        host,
        &[
            "pr", "comment", pr_number, "--repo", &repo_full, "--body", &body,
        ],
    )
    .await
    {
        Ok(_) => {
            log::info!("Posted observe-mode verdict on PR #{}", pr_number);
            state.mark_observed(head_sha);
            state.note_own_comment();
        }
        Err(e) => {
            log::warn!(
                "Failed to post observe-mode verdict on PR #{}: {:#}",
                pr_number,
                e
            );
            state.defer_observe(head_sha, response.clone());
        }
    }
}

/// Retry posting an observe-mode verdict whose earlier post failed. Call
/// when the judge was skipped (`evaluate` returned `Ok(None)`), since the
/// judge won't produce the verdict again for an unchanged PR.
pub(crate) async fn retry_pending_observe(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    state: &mut JudgeState,
    minion_id: Option<&str>,
) {
    if let Some((head_sha, response)) = state.take_pending_observe() {
        post_observe_verdict_at(
            host, owner, repo, pr_number, &head_sha, state, &response, minion_id,
        )
        .await;
    }
}
