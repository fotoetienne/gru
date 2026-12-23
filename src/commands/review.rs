use crate::agent::AgentEvent;
use crate::agent_registry;
use crate::agent_runner::{
    run_agent_with_stream_monitoring, session_id_persister, EXIT_CODE_SIGNAL_TERMINATED,
};
use crate::ci;
use crate::git;
use crate::github;
use crate::minion;
use crate::minion_registry::{
    initial_session_established, with_registry, MinionInfo as RegistryMinionInfo, MinionMode,
    MinionRegistry, OrchestrationPhase,
};
use crate::minion_resolver;
use crate::pr_monitor::ExistingComments;
use crate::pr_state::PrState;
use crate::progress::{ProgressConfig, ProgressDisplay};
use crate::prompt_loader;
use crate::prompt_renderer::{render_pr_template, PromptContext};
use crate::tmux::TmuxGuard;
use crate::url_utils::{parse_pr_info, PrInfo};
use crate::workspace;
use anyhow::{Context, Result};
use chrono::Utc;
use std::env;
use std::path::Path;
use uuid::Uuid;

/// Handles the review command by setting up workspace and spawning autonomous Claude agent with stream parsing
/// Returns the exit code from the claude process
///
/// `agent` is the explicit `--agent` value. When `None`, the agent comes from
/// the config for the PR's repo (`[repos."<spec>"] agent`, then
/// `[github_hosts.<name>] agent`, then `[agent] default`) — for
/// `gru review <minion-id>` too, so a Minion can be reviewed by a different
/// agent than the one that wrote it.
pub(crate) async fn handle_review(pr_arg: Option<String>, agent: Option<String>) -> Result<i32> {
    // Validate an explicit agent early, before any GitHub calls or side
    // effects (registry, worktree)
    agent_registry::validate_explicit_agent(agent.as_deref())?;

    // Resolve PR information from various input formats
    let pr_info = match pr_arg {
        None => resolve_pr_from_current_worktree().await?,
        Some(arg) => resolve_pr_from_arg(&arg).await?,
    };

    // `[repos.*]` is keyed by the repo the PR targets, not a fork's head repo.
    let agent_name = agent_registry::agent_name_for_target(
        agent.as_deref(),
        Some((&pr_info.host, &pr_info.base_owner, &pr_info.base_repo)),
    );
    let PrInfo {
        owner: head_owner,
        repo: head_repo,
        pr_num,
        branch,
        host,
        base_owner,
        base_repo,
        url: pr_url,
    } = pr_info;
    let agent = agent_registry::resolve_agent(&agent_name)?;

    // Rename tmux window for the review
    let _tmux_guard = TmuxGuard::new(&format!("gru:review:#{}", pr_num));

    println!(
        "🔍 Setting up workspace for {}/{}#{} (branch: {})",
        base_owner, base_repo, pr_num, branch
    );

    // Initialize workspace
    let workspace = workspace::Workspace::new().context("Failed to initialize Gru workspace")?;

    // Generate minion ID for registry tracking
    let minion_id =
        minion::generate_minion_id().context("Failed to generate Minion ID for review")?;
    // Hold the per-minion lock from before the workspace exists until this
    // process exits, so `gru clean` / `gru do` see the minion as live during
    // setup and before the agent's PID is recorded (issue #977).
    let _minion_lock =
        crate::minion_lock::MinionLock::try_acquire(&minion_id).context("Failed to lock Minion")?;

    // Only the worktree uses the head repository, including reuse of a fork's worktree.
    let bare_path = workspace
        .repos()
        .join(&head_owner)
        .join(format!("{}.git", head_repo));
    let git_repo = git::GitRepo::new(&head_owner, &head_repo, &host, bare_path);

    // Ensure bare repository is cloned/updated
    println!("📦 Ensuring repository is cloned...");
    git_repo
        .ensure_bare_clone()
        .await
        .with_context(|| format!("Failed to clone or update repository for PR {}", pr_num))?;

    // Fetch PR details and linked issue before acquiring the startup barrier so
    // network calls never hold the barrier open.
    let pr_num_u64: u64 = pr_num
        .parse()
        .with_context(|| format!("Invalid PR number: '{}'", pr_num))?;
    let pr_details = match fetch_pr_details(&base_owner, &base_repo, &host, pr_num_u64).await {
        Ok(details) => Some(details),
        Err(e) => {
            log::warn!("Failed to fetch PR details: {e:#}. Using fallback prompt.");
            None
        }
    };

    let linked_issue = find_issue_for_pr(&base_owner, &base_repo, &host, &pr_num)
        .await
        .unwrap_or_else(|e| {
            log::warn!(
                "Warning: Failed to fetch linked issue for PR #{}: {:#}",
                pr_num,
                e
            );
            None
        });

    // Hold the shared clean barrier while checking for and reusing an existing
    // worktree so `gru clean` cannot delete it before our own registry entry is
    // written (issue #1032). Dropped before `fetch_branch` if we create a new
    // worktree, then re-acquired after the fetch through creation and registration.
    let startup_guard = crate::minion_lock::CleanBarrier::enter_startup_async().await?;
    let existing_worktree = git_repo
        .find_worktree_for_branch(&branch)
        .await
        .context("Failed to check for existing worktree")?
        .filter(|p| p.exists());

    let (minion_dir, checkout_path, startup_guard) = if let Some(existing_path) = existing_worktree
    {
        println!(
            "♻️  Reusing existing worktree at: {}",
            existing_path.display()
        );
        // For existing worktrees, detect the layout (new vs legacy)
        // If checkout_path == existing_path, it's legacy (minion_dir is the same)
        // If existing_path ends in "checkout", the parent is minion_dir
        let minion_dir = if existing_path
            .file_name()
            .map(|n| n == "checkout")
            .unwrap_or(false)
        {
            existing_path
                .parent()
                .unwrap_or(&existing_path)
                .to_path_buf()
        } else {
            existing_path.clone()
        };
        (minion_dir, existing_path, Some(startup_guard))
    } else {
        drop(startup_guard);
        // No existing worktree, fetch the branch and create one
        println!("🔄 Fetching PR branch: {}", branch);
        git_repo
            .fetch_branch(&branch)
            .await
            .with_context(|| format!("Failed to fetch PR branch '{}'", branch))?;

        // Re-acquire the shared clean barrier after fetching and hold it
        // through worktree creation and registration so `gru clean` cannot
        // delete an ancestor directory underneath the new checkout (#1032).
        let startup_guard = crate::minion_lock::CleanBarrier::enter_startup_async().await?;
        let repo_name = github::repo_slug(&head_owner, &head_repo);
        let minion_dir = workspace
            .work_dir(&repo_name, &minion_id)
            .context("Failed to compute minion directory path")?;

        let checkout_path = minion_dir.join("checkout");

        // Ensure the minion directory exists
        tokio::fs::create_dir_all(&minion_dir)
            .await
            .context("Failed to create minion directory")?;

        println!("🌿 Creating worktree for branch: {}", branch);
        git_repo
            .checkout_worktree(&branch, &checkout_path)
            .await
            .with_context(|| format!("Failed to checkout worktree for PR {}", pr_num))?;

        (minion_dir, checkout_path, Some(startup_guard))
    };

    // Generate a unique session ID for conversation continuity
    let session_id = Uuid::new_v4();

    // Build the review prompt using the template system
    let review_prompt = build_review_prompt(
        &base_owner,
        &base_repo,
        &pr_num,
        &pr_url,
        pr_details.as_ref(),
        &checkout_path,
        &minion_id,
    );

    // Register minion in registry (worktree field stores the minion_dir)
    let now = Utc::now();
    let registry_info = RegistryMinionInfo {
        repo: github::repo_slug(&base_owner, &base_repo),
        issue: linked_issue,
        command: "review".to_string(),
        prompt: review_prompt.chars().take(200).collect(),
        started_at: now,
        branch: branch.clone(),
        worktree: minion_dir.clone(),
        status: "active".to_string(),
        pr: Some(pr_num.clone()),
        session_id: session_id.to_string(),
        pid: None,
        pid_start_time: None,
        mode: MinionMode::Autonomous,
        last_activity: now,
        orchestration_phase: OrchestrationPhase::RunningAgent,
        token_usage: None,
        agent_name: agent.backend_name.clone(),
        agent_profile: agent.profile_name.clone(),
        timeout_deadline: None,
        attempt_count: 0,
        no_watch: false,
        last_review_check_time: None,
        pr_merged: false,
        wake_reason: None,
        quota_paused_until: None,
        quota_targets: Vec::new(),
        archived_at: None,
        pending_review_sha: None,
        session_established: initial_session_established(&*agent.backend),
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
        no_questions: false,
    };

    // Register the Minion (spawn_blocking to avoid holding lock during review)
    let minion_id_clone = minion_id.clone();
    with_registry(move |registry| registry.register(minion_id_clone, registry_info)).await?;
    // Our own registry entry (and held `_minion_lock`) now protects the checkout.
    drop(startup_guard);

    // Explicit reviews always post, but let the user know when this commit
    // already has a review from this gh account. Automated self-reviews are
    // deduplicated before spawning in `fix/monitor.rs`, so this normally only
    // fires for explicit runs. HEAD is the local checkout, which may lag the
    // PR's remote head for a reused worktree; that matches what the agent reviews.
    let head_sha = ci::get_head_sha(&checkout_path).await;
    let (host_ref, owner_ref, repo_ref, pr_ref) = (&host, &base_owner, &base_repo, &pr_num);
    if let Some(notice) = existing_review_notice(head_sha, |sha| async move {
        // The notice is informational, so lookup failures are logged at debug
        // level rather than surfaced as warnings.
        github::check_gru_review_for_sha(host_ref, owner_ref, repo_ref, pr_ref, &sha)
            .await
            .unwrap_or_else(|e| {
                log::debug!("Existing-review lookup failed: {:#}", e);
                false
            })
    })
    .await
    {
        println!("{}", notice);
    }

    println!("🤖 Launching autonomous review agent...\n");

    // Create progress display for review
    let config = ProgressConfig {
        minion_id: minion_id.clone(),
        issue: match linked_issue {
            Some(n) => n.to_string(),
            None => format!("PR {}", pr_num),
        },
        quiet: false,
    };
    let progress = std::sync::Arc::new(ProgressDisplay::new(config));

    // Build the command with flags for autonomous stream-json output
    let backend = agent.backend;
    let cmd = backend.build_command(&checkout_path, &session_id, &review_prompt, &host);

    // Record child PID on spawn; mode is already set to Autonomous at registration.
    let on_spawn = MinionRegistry::pid_callback(minion_id.clone(), None);

    // Run agent with stream monitoring (no timeout for reviews)
    let progress_cb = std::sync::Arc::clone(&progress);
    let output_callback = move |event: &AgentEvent| {
        progress_cb.handle_event(event);
    };

    let run_result = run_agent_with_stream_monitoring(
        cmd,
        &*backend,
        &minion_dir,
        None,
        Some(output_callback),
        Some(on_spawn),
        Some(session_id_persister(minion_id.clone())),
    )
    .await;

    // Best-effort cleanup: clear PID, set mode to Stopped, save token usage, and
    // mark orchestration phase as terminal. Review is ephemeral (does not support
    // resume), so we always move to Completed/Failed to prevent the lab daemon from
    // attempting to resume a finished review.
    let exit_ok = run_result.as_ref().is_ok_and(|r| r.status.success());
    let token_usage = run_result.as_ref().ok().map(|r| r.token_usage.clone());
    let cleanup_id = minion_id.clone();
    let _ = with_registry(move |registry| {
        registry.update(&cleanup_id, |info| {
            info.clear_pid();
            info.mode = MinionMode::Stopped;
            info.set_phase(if exit_ok {
                OrchestrationPhase::Completed
            } else {
                OrchestrationPhase::Failed
            });
            if let Some(usage) = token_usage {
                info.token_usage = Some(usage);
            }
        })
    })
    .await;

    // Now check if there was a stream error (after cleanup)
    let agent_run = run_result?;
    let status = agent_run.status;

    // Log token usage
    if agent_run.token_usage.total_tokens() > 0 {
        log::info!(
            "📊 Token usage: {}",
            agent_run.token_usage.display_compact()
        );
    }

    // Finish the progress display
    if status.success() {
        progress.finish_with_message(&format!("✅ Review complete for PR #{}", pr_num));
    } else {
        progress.finish_with_message(&format!("❌ Review failed for PR #{}", pr_num));
    }

    // Return the exit code from the agent process
    // Use 128 for signal terminations to follow shell conventions
    Ok(status.code().unwrap_or(EXIT_CODE_SIGNAL_TERMINATED))
}

/// Resolves PR information from the current worktree directory
/// Reads the .gru_pr_state.json file to get the PR number
async fn resolve_pr_from_current_worktree() -> Result<PrInfo> {
    // Detect current directory as git repository
    let current_dir = env::current_dir().context("Failed to get current directory")?;

    // Check if we're in a git repository
    git::detect_git_repo().await.context(
        "Not in a git repository. Run from a Minion worktree or provide a PR number/URL/Minion ID.",
    )?;

    // Try to load PR state from current directory
    let pr_state = PrState::load(&current_dir)
        .context("Failed to check for PR state file")?
        .context(
            "No PR state found in current directory. This doesn't appear to be a Minion worktree.\n\
             Try: gru review <pr-number> or gru review <minion-id>",
        )?;

    // Get PR info from the PR number
    get_pr_info_from_number(&pr_state.pr_number).await
}

/// Resolves PR information from a user-provided argument
/// Handles Minion IDs, issue numbers, PR numbers, and URLs
async fn resolve_pr_from_arg(arg: &str) -> Result<PrInfo> {
    let mut errors = Vec::new();

    // Strategy 1: Try as Minion ID (only if it looks like one — avoids
    // unnecessary registry/filesystem I/O for URLs and PR numbers)
    let looks_like_minion =
        arg.len() >= 2 && arg.starts_with('M') && arg[1..].chars().all(|c| c.is_alphanumeric());
    if looks_like_minion {
        match resolve_pr_from_minion_id(arg).await {
            Ok(pr_info) => return Ok(pr_info),
            Err(e) => errors.push(format!("Minion ID '{}': {:#}", arg, e)),
        }
    }

    // Strategy 2: Try as PR number or URL (existing behavior)
    let host_registry = crate::config::load_host_registry();
    match parse_pr_info(arg, &host_registry).await {
        Ok(pr_info) => return Ok(pr_info),
        Err(e) => errors.push(format!("PR number/URL '{}': {:#}", arg, e)),
    }

    // Strategy 3: Fallback - try as issue number
    if let Ok(issue_num) = arg.parse::<u64>() {
        match find_pr_for_issue(issue_num).await {
            Ok(pr_num) => match get_pr_info_from_number(&pr_num).await {
                Ok(pr_info) => return Ok(pr_info),
                Err(e) => errors.push(format!(
                    "Issue #{}: Found PR but failed to get info: {:#}",
                    issue_num, e
                )),
            },
            Err(e) => errors.push(format!("Issue #{}: {:#}", issue_num, e)),
        }
    }

    anyhow::bail!(
        "Could not resolve '{}' to a PR.\n\nAttempted strategies:\n{}",
        arg,
        errors
            .iter()
            .map(|e| format!("  • {}", e))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// Resolves PR information from a Minion ID
async fn resolve_pr_from_minion_id(minion_id: &str) -> Result<PrInfo> {
    let minion = minion_resolver::resolve_minion(minion_id).await?;

    // Load PR state from the minion's worktree
    let pr_state = PrState::load(&minion.worktree_path)
        .context("Failed to check for PR state file in Minion worktree")?
        .context(format!(
            "Minion {} doesn't have a PR yet. The Minion may still be working on the issue.",
            minion_id
        ))?;

    // Resolve the PR against the Minion's own repo (its checkout's origin),
    // not whatever repo the caller happens to be in.
    let host_registry = crate::config::load_host_registry();
    let remote_url = git::origin_url_in(&minion.checkout_path())
        .await
        .with_context(|| format!("Failed to read the git remote of Minion {}", minion_id))?;
    let (host, owner, repo) = git::parse_github_remote(&remote_url, &host_registry)
        .with_context(|| format!("Minion {} remote is not a GitHub URL", minion_id))?;
    github::record_gh_endpoint_from_remote(&remote_url, &host_registry);
    let pr_url = minion_pr_url(
        &github::gh_endpoint(&host),
        &owner,
        &repo,
        &pr_state.pr_number,
    )?;
    parse_pr_info(&pr_url, &host_registry).await
}

/// PR web URL for a Minion's repo, so `parse_pr_info` targets that repo
/// (`--repo owner/repo` on that host) regardless of the caller's CWD.
fn minion_pr_url(endpoint: &str, owner: &str, repo: &str, pr_num: &str) -> Result<String> {
    pr_num
        .parse::<u64>()
        .with_context(|| format!("Invalid PR number format: '{}'", pr_num))?;
    Ok(format!(
        "https://{}/{}/{}/pull/{}",
        endpoint, owner, repo, pr_num
    ))
}

/// Fetches PR information given a PR number
async fn get_pr_info_from_number(pr_num: &str) -> Result<PrInfo> {
    // Validate that pr_num is actually a number to provide better error messages
    pr_num
        .parse::<u64>()
        .with_context(|| format!("Invalid PR number format: '{}'", pr_num))?;

    // Use parse_pr_info which fetches metadata from GitHub
    let host_registry = crate::config::load_host_registry();
    parse_pr_info(pr_num, &host_registry).await
}

/// Finds a PR number associated with an issue number
/// Uses gh CLI to search for PRs that link to the issue
async fn find_pr_for_issue(issue_num: u64) -> Result<String> {
    // Detect repo from current directory to pick gh vs ghe
    git::detect_git_repo()
        .await
        .context("Failed to detect git repository")?;
    let host_registry = crate::config::load_host_registry();
    let remote_url = git::get_github_remote(&host_registry)
        .await
        .context("Failed to get GitHub remote")?;
    let (host, det_owner, det_repo) = git::parse_github_remote(&remote_url, &host_registry)
        .context("Failed to parse GitHub remote URL")?;
    github::record_gh_endpoint_from_remote(&remote_url, &host_registry);
    let repo_full = github::repo_slug(&det_owner, &det_repo);
    // Safe: issue_num is validated as u64 by the type system, which can only contain digits.
    // This prevents command injection as the format string will never contain shell metacharacters.
    let output = github::gh_cli_command(&host)
        .args([
            "pr",
            "list",
            "--repo",
            &repo_full,
            "--search",
            &format!("linked:issue#{}", issue_num),
            "--json",
            "number",
            "--limit",
            "1",
        ])
        .output()
        .await
        .context("Failed to execute gh pr list. Is GitHub CLI installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "Failed to search for PRs linked to issue #{}: {}",
            issue_num,
            stderr
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value =
        serde_json::from_str(&stdout).context("Failed to parse gh pr list output")?;

    // Check if we got any results
    let prs = json.as_array().context("Expected array from gh pr list")?;

    if prs.is_empty() {
        anyhow::bail!("No PR found linked to issue #{}", issue_num);
    }

    let pr_num = prs[0]["number"]
        .as_u64()
        .context("PR number is not a valid integer")?;

    Ok(pr_num.to_string())
}

/// Finds issue numbers linked to a PR
/// Uses gh CLI to fetch issues that this PR closes/fixes
/// Returns the first linked issue number, or None if no issues are linked
async fn find_issue_for_pr(
    owner: &str,
    repo: &str,
    host: &str,
    pr_num: &str,
) -> Result<Option<u64>> {
    let repo_full = github::repo_slug(owner, repo);
    // Safe: pr_num is already validated as a number earlier in the call chain
    let output = github::gh_cli_command(host)
        .args([
            "pr",
            "view",
            pr_num,
            "--repo",
            &repo_full,
            "--json",
            "closingIssuesReferences",
            "--jq",
            ".closingIssuesReferences[0].number",
        ])
        .output()
        .await
        .context("Failed to execute gh pr view. Is GitHub CLI installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!(
            "Warning: Failed to fetch linked issues for PR #{}: {}",
            pr_num,
            stderr
        );
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();

    // If the output is "null" or empty, no issue is linked
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(None);
    }

    // Parse the issue number
    trimmed
        .parse::<u64>()
        .map(Some)
        .context("Failed to parse issue number from PR")
        .or_else(|e| {
            log::warn!("Warning: {:#}", e);
            Ok(None)
        })
}

/// Details about a PR used for prompt rendering
struct PrDetails {
    title: String,
    body: String,
    review_comments: ExistingComments,
}

/// Fetches a PR's title, body and review comments from GitHub for prompt rendering
/// via gh CLI.
async fn fetch_pr_details(owner: &str, repo: &str, host: &str, pr_num: u64) -> Result<PrDetails> {
    let info = github::get_pr_via_cli(owner, repo, host, pr_num)
        .await
        .context("Failed to fetch PR details via gh CLI")?;
    let number = pr_num.to_string();
    Ok(PrDetails {
        review_comments: ExistingComments::fetch(host, owner, repo, &number).await,
        title: info.title,
        body: info.body.unwrap_or_default(),
    })
}

/// Returns the notice to print when HEAD already has a review from this gh account.
///
/// Fails open: returns `None` if HEAD can't be resolved, without calling
/// `has_review`. The caller's `has_review` should return `false` on lookup errors.
async fn existing_review_notice<F, Fut>(head_sha: Result<String>, has_review: F) -> Option<String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let sha = head_sha.ok()?;
    if has_review(sha.clone()).await {
        Some(format!(
            "ℹ️  This account already reviewed {}; posting another review",
            sha
        ))
    } else {
        None
    }
}

/// Builds the review prompt using the prompt template system.
///
/// Loads the "review" prompt template (built-in or overridden via `.gru/prompts/review.md`),
/// builds a `PromptContext` from the PR details, and renders the template.
/// Falls back to `/pr_review <pr_url>` when PR details are unavailable or no prompt is found.
fn build_review_prompt(
    owner: &str,
    repo: &str,
    pr_num: &str,
    pr_url: &str,
    details: Option<&PrDetails>,
    worktree_path: &Path,
    minion_id: &str,
) -> String {
    let Some(details) = details else {
        return format!("/pr_review {}", pr_url);
    };

    let prompt_template = match prompt_loader::resolve_prompt("review", Some(worktree_path)) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("Failed to load review prompt: {e:#}, using /pr_review fallback");
            None
        }
    };

    let template_content = match prompt_template {
        Some(ref p) => &p.content,
        None => {
            log::warn!(
                "No 'review' prompt found (built-in or override), using /pr_review fallback"
            );
            return format!("/pr_review {}", pr_url);
        }
    };

    let mut prompt_ctx = PromptContext::new();
    prompt_ctx.pr_number = pr_num.parse().ok();
    prompt_ctx.pr_title = Some(details.title.clone());
    prompt_ctx.pr_body = Some(details.body.clone());
    prompt_ctx.repo_owner = Some(owner.to_string());
    prompt_ctx.repo_name = Some(repo.to_string());
    prompt_ctx.worktree_path = Some(worktree_path.to_path_buf());
    prompt_ctx.minion_id = Some(minion_id.to_string());

    let variables = prompt_ctx.to_variables();
    render_pr_template(template_content, variables, Some(&details.review_comments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_minion_pr_url_targets_minion_repo() {
        assert_eq!(
            minion_pr_url("ghe.corp.com:8443", "org", "svc", "12").unwrap(),
            "https://ghe.corp.com:8443/org/svc/pull/12"
        );
        // A ported GHES endpoint round-trips to the canonical host and repo.
        let mut config = crate::config::LabConfig::default();
        config.github_hosts.insert(
            "corp".to_string(),
            crate::config::GhHostConfig {
                host: "ghe.corp.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        let ghe = crate::config::HostRegistry::from_config(&config);
        let parsed = crate::url_utils::parse_github_url(
            &minion_pr_url("ghe.corp.com:8443", "org", "svc", "12").unwrap(),
            &ghe,
        )
        .unwrap();
        assert_eq!(parsed.host, "ghe.corp.com");
        assert_eq!(
            (parsed.owner.as_str(), parsed.repo.as_str(), parsed.number),
            ("org", "svc", 12)
        );
        // The URL form makes parse_pr_info pass `--repo org/svc` to gh.
        let hosts = crate::config::HostRegistry::from_config(&crate::config::LabConfig::default());
        let parsed = crate::url_utils::parse_github_url(
            &minion_pr_url("github.com", "o", "r", "5").unwrap(),
            &hosts,
        )
        .unwrap();
        assert_eq!(
            (parsed.owner.as_str(), parsed.repo.as_str(), parsed.number),
            ("o", "r", 5)
        );
        assert!(minion_pr_url("github.com", "o", "r", "abc").is_err());
    }

    #[test]
    fn test_build_review_prompt_with_details() {
        let tmp = tempfile::tempdir().unwrap();
        let details = PrDetails {
            review_comments: ExistingComments::by_maintainer(&["THE EXISTING COMMENTS"]),
            title: "Fix the widget".to_string(),
            body: "This PR fixes the broken widget".to_string(),
        };

        let prompt = build_review_prompt(
            "octocat",
            "hello-world",
            "456",
            "https://github.com/octocat/hello-world/pull/456",
            Some(&details),
            tmp.path(),
            "M042",
        );
        assert!(prompt.starts_with("# PR #456: Fix the widget"));
        assert!(prompt.contains("THE EXISTING COMMENTS"));
        assert!(prompt.contains("octocat/hello-world/pull/456"));
        assert!(prompt.contains("This PR fixes the broken widget"));
        assert!(prompt.contains("## 1. Fetch PR Details"));
        // Anti-duplication instruction with exit-code success criteria
        assert!(prompt.contains("EXACTLY ONE review"));
        assert!(prompt.contains("do not post duplicate reviews"));
        assert!(prompt.contains("exit code 0"));
        // No cross-session HEAD-SHA guard: explicit reviews always post (#942).
        // Automated self-reviews are deduplicated in Rust before spawning.
        assert!(!prompt.contains("commit_id == $sha"));
        assert!(!prompt.contains("cross-session guard"));
    }

    #[tokio::test]
    async fn test_existing_review_notice_when_reviewed() {
        let notice =
            existing_review_notice(
                Ok("abc123".to_string()),
                |sha| async move { sha == "abc123" },
            )
            .await;
        assert_eq!(
            notice.as_deref(),
            Some("ℹ️  This account already reviewed abc123; posting another review")
        );
    }

    #[tokio::test]
    async fn test_existing_review_notice_when_not_reviewed() {
        // Also covers lookup errors: the caller maps them to false.
        let notice = existing_review_notice(Ok("abc123".to_string()), |_| async { false }).await;
        assert!(notice.is_none());
    }

    #[tokio::test]
    async fn test_existing_review_notice_head_sha_error_skips_lookup() {
        let notice = existing_review_notice(Err(anyhow::anyhow!("no HEAD")), |_| async {
            panic!("review lookup must not run when HEAD is unavailable")
        })
        .await;
        assert!(notice.is_none());
    }

    #[test]
    fn test_build_review_prompt_without_details() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt = build_review_prompt(
            "octocat",
            "hello-world",
            "456",
            "https://github.com/octocat/hello-world/pull/456",
            None,
            tmp.path(),
            "M042",
        );
        assert_eq!(
            prompt,
            "/pr_review https://github.com/octocat/hello-world/pull/456"
        );
    }

    #[test]
    fn test_build_review_prompt_uses_template_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let details = PrDetails {
            review_comments: ExistingComments::by_maintainer(&["THE EXISTING COMMENTS"]),
            title: "Template test".to_string(),
            body: "Body content here".to_string(),
        };

        let prompt = build_review_prompt(
            "myorg",
            "myproject",
            "99",
            "https://github.com/myorg/myproject/pull/99",
            Some(&details),
            tmp.path(),
            "M042",
        );

        // Verify template variables were substituted
        assert!(!prompt.contains("{{ pr_number }}"));
        assert!(!prompt.contains("{{ pr_title }}"));
        assert!(!prompt.contains("{{ pr_body }}"));
        assert!(!prompt.contains("{{ repo_owner }}"));
        assert!(!prompt.contains("{{ repo_name }}"));

        // Verify the substituted values are present
        assert!(prompt.contains("99"));
        assert!(prompt.contains("Template test"));
        assert!(prompt.contains("Body content here"));
        assert!(prompt.contains("myorg"));
        assert!(prompt.contains("myproject"));
    }

    #[test]
    fn test_build_review_prompt_repo_override() {
        let tmp = tempfile::tempdir().unwrap();
        let prompts_dir = tmp.path().join(".gru").join("prompts");
        std::fs::create_dir_all(&prompts_dir).unwrap();

        // Create a custom review prompt that overrides the built-in
        std::fs::write(
            prompts_dir.join("review.md"),
            r#"---
description: Custom review
requires: [pr]
---
CUSTOM: Review PR #{{ pr_number }} - {{ pr_title }}"#,
        )
        .unwrap();

        let details = PrDetails {
            review_comments: ExistingComments::by_maintainer(&["THE EXISTING COMMENTS"]),
            title: "Custom test".to_string(),
            body: "Custom body".to_string(),
        };

        let prompt = build_review_prompt(
            "owner",
            "repo",
            "55",
            "https://github.com/owner/repo/pull/55",
            Some(&details),
            tmp.path(),
            "M042",
        );
        assert_eq!(prompt, "CUSTOM: Review PR #55 - Custom test");
    }
}
