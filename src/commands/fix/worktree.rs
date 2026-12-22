use super::types::{FixOptions, IssueContext, WorktreeContext};
use crate::agent_registry;
use crate::agent_runner::parse_timeout;
use crate::git;
use crate::minion;
use crate::minion_lock::MinionLock;
use crate::minion_registry::{
    initial_session_established, with_registry, MinionInfo, MinionMode, OrchestrationPhase,
};
use crate::workspace;
use anyhow::{Context, Result};
use chrono::Utc;
use uuid::Uuid;

/// Formats a branch name for a Minion working on an issue.
pub(super) fn format_branch_name(issue_num: Option<u64>, minion_id: &str) -> String {
    format!(
        "minion/issue-{}-{}",
        issue_num.map_or("none".to_string(), |n| n.to_string()),
        minion_id
    )
}

/// Sets up the workspace: generates minion ID, clones repo, creates worktree,
/// registers the minion in the registry. Returns the minion's lock, held since
/// before the worktree was created.
pub(super) async fn setup_worktree(
    ctx: &IssueContext,
    agent: &agent_registry::ResolvedAgent,
    opts: &FixOptions,
) -> Result<(WorktreeContext, MinionLock)> {
    let minion_id = minion::generate_minion_id().context("Failed to generate Minion ID")?;
    // Take the per-minion lock before any side effects so `gru clean` sees the
    // minion as live from the moment its worktree exists (issue #977). The
    // caller hands it to the worker.
    let minion_lock = MinionLock::try_acquire(&minion_id)
        .with_context(|| format!("Failed to lock new Minion {minion_id}"))?;
    println!("📋 Generated Minion ID: {}", minion_id);

    println!(
        "🚀 Setting up workspace for {}/{}#{}",
        ctx.owner,
        ctx.repo,
        ctx.issue_num.map_or("?".to_string(), |n| n.to_string())
    );

    let workspace = workspace::Workspace::new().context("Failed to initialize Gru workspace")?;

    let bare_path = workspace
        .repos()
        .join(&ctx.owner)
        .join(format!("{}.git", ctx.repo));
    let git_repo = git::GitRepo::new(&ctx.owner, &ctx.repo, &ctx.host, bare_path);

    println!("📦 Ensuring repository is cloned...");
    git_repo
        .ensure_bare_clone()
        .await
        .context("Failed to clone or update repository")?;

    let branch_name = format_branch_name(ctx.issue_num, &minion_id);
    println!("🌿 Creating worktree with branch: {}", branch_name);

    let repo_name = crate::github::repo_slug(&ctx.owner, &ctx.repo);
    let minion_dir = workspace
        .work_dir(&repo_name, &branch_name)
        .context("Failed to compute minion directory path")?;

    // Create checkout subdirectory for the git worktree
    let checkout_path = minion_dir.join("checkout");

    // Ensure the minion directory exists
    tokio::fs::create_dir_all(&minion_dir)
        .await
        .context("Failed to create minion directory")?;

    git_repo
        .create_worktree(&branch_name, &checkout_path)
        .await
        .context("Failed to create worktree")?;

    println!("📂 Workspace created at: {}", checkout_path.display());

    let session_id = Uuid::new_v4();
    let session_established = initial_session_established(&*agent.backend);

    // Register the Minion in the registry (worktree field stores the minion_dir)
    let now = Utc::now();
    let timeout_deadline = opts
        .timeout
        .as_deref()
        .map(parse_timeout)
        .transpose()
        .context("Invalid --timeout value")?
        .map(|dur| {
            chrono::TimeDelta::from_std(dur)
                .map_err(|_| anyhow::anyhow!("--timeout value is too large to represent"))
        })
        .transpose()?
        .map(|delta| now + delta);
    let registry_info = MinionInfo {
        repo: repo_name.clone(),
        issue: ctx.issue_num,
        command: "do".to_string(),
        prompt: format!(
            "/do {}",
            ctx.issue_num.map_or("?".to_string(), |n| n.to_string())
        ),
        started_at: now,
        branch: branch_name.clone(),
        worktree: minion_dir.clone(),
        status: "active".to_string(),
        pr: None,
        session_id: session_id.to_string(),
        pid: None,
        pid_start_time: None,
        mode: MinionMode::Autonomous,
        last_activity: now,
        orchestration_phase: OrchestrationPhase::Setup,
        token_usage: None,
        agent_name: agent.backend_name.clone(),
        agent_profile: agent.profile_name.clone(),
        timeout_deadline,
        attempt_count: 1,
        no_watch: opts.no_watch,
        last_review_check_time: None,
        pr_merged: false,
        wake_reason: None,
        quota_paused_until: None,
        quota_targets: Vec::new(),
        archived_at: None,
        pending_review_sha: None,
        session_established,
        failed_phase: None,
        run_dir: None,
        managed_checkout: None,
        questions_asked: 0,
        last_question_number: 0,
        answer_pending: false,
        branch_held_back: false,
        failed_answer: None,
        question_comment_id: None,
        input_since_question: false,
        pr_question: None,
        waiting_label_left: false,
        ci_refusal: None,
        stop_survivors: Vec::new(),
        answered_comments: Vec::new(),
        no_questions: opts.no_questions,
    };

    let minion_id_clone = minion_id.clone();
    with_registry(move |registry| registry.register(minion_id_clone, registry_info)).await?;

    println!("📝 Registered Minion {} in registry", minion_id);

    Ok((
        WorktreeContext {
            minion_id,
            branch_name,
            minion_dir,
            checkout_path,
            session_id,
            session_established,
        },
        minion_lock,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_branch_name() {
        assert_eq!(format_branch_name(Some(42), "M001"), "minion/issue-42-M001");
    }

    #[test]
    fn test_format_branch_name_large_issue() {
        assert_eq!(
            format_branch_name(Some(99999), "M1a2"),
            "minion/issue-99999-M1a2"
        );
    }

    #[test]
    fn test_format_branch_name_none_issue() {
        assert_eq!(format_branch_name(None, "M000"), "minion/issue-none-M000");
    }
}
