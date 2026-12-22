use crate::git;
use crate::github;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Represents a discovered worktree
#[derive(Debug, Clone)]
pub(crate) struct Worktree {
    /// Path to the worktree directory
    pub(crate) path: PathBuf,
    /// Branch name associated with this worktree. Empty if `HEAD` is detached, as
    /// during a rebase, unless the caller fills it in from the registry.
    pub(crate) branch: String,
    /// Repository identifier (e.g., "owner/repo")
    pub(crate) repo: String,
    /// GitHub hostname (e.g., "github.com" or "ghe.example.com")
    pub(crate) host: String,
    /// Path to the bare repository
    pub(crate) bare_repo_path: PathBuf,
    /// PR number from the registry, set for adopted Minions (`gru adopt`).
    /// Their branches have human-chosen names that earlier PRs may have used
    /// too, so PR state checks query this PR directly instead of matching by
    /// head branch name.
    pub(crate) pr_number: Option<String>,
    /// Linked issue from the registry, set alongside `pr_number` for adopted
    /// Minions. Display only (see `display_issue_number`); state checks
    /// don't use it.
    pub(crate) registry_issue: Option<u64>,
}

/// Status of a worktree indicating whether it can be cleaned
#[derive(Debug, PartialEq)]
pub(crate) enum WorktreeStatus {
    /// Branch has no unmerged commits relative to the base branch (either fully
    /// merged or freshly created with no new commits yet)
    Merged,
    /// PR was merged on GitHub (e.g., squash merge where commit hashes differ)
    PrMerged,
    /// Associated GitHub issue is closed
    IssueClosed,
    /// Branch has been deleted on remote
    RemoteDeleted,
    /// Minion process is stopped (no live process in registry)
    MinionStopped,
    /// Worktree is still active and should not be cleaned
    Active,
}

impl Worktree {
    /// Extract issue number from branch name.
    ///
    /// Splits the branch by `/`, then looks for a segment starting with `issue-`
    /// and parses the number immediately after the prefix. This correctly handles
    /// branches like `minion/issue-42-M001` and avoids false positives on
    /// branches like `issue-fix-42`.
    ///
    /// Returns `None` for adopted Minions (`pr_number` set): their branch names
    /// are chosen by people, so an `issue-N` segment needn't be the linked
    /// issue. Their cleanup is decided by the PR's state alone.
    pub(crate) fn extract_issue_number(&self) -> Option<u32> {
        if self.pr_number.is_some() {
            return None;
        }
        self.branch.split('/').find_map(|segment| {
            segment
                .strip_prefix("issue-")
                .and_then(|rest| rest.split('-').next())
                .and_then(|num_str| num_str.parse().ok())
        })
    }

    /// Issue number for display: the registry's linked issue for adopted
    /// Minions, otherwise the one parsed from the branch name.
    pub(crate) fn display_issue_number(&self) -> Option<u64> {
        self.registry_issue
            .or_else(|| self.extract_issue_number().map(u64::from))
    }

    /// Check if the worktree's branch has been merged into the base branch
    pub(crate) async fn check_merged(&self, base_branch: &str) -> Result<bool> {
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args([
                "-C",
                &self.bare_repo_path.to_string_lossy(),
                "branch",
                "--merged",
                base_branch,
                "--list",
                &self.branch,
            ])
            .output()
            .await
            .context("Failed to check if branch is merged")?;

        Ok(!output.stdout.is_empty())
    }

    /// Check if the associated GitHub issue is closed
    pub(crate) async fn check_issue_closed(&self) -> Result<Option<bool>> {
        let issue_num = match self.extract_issue_number() {
            Some(num) => num,
            None => return Ok(None),
        };

        // Skip invalid issue numbers (e.g., #0 from ad-hoc prompts)
        if issue_num == 0 {
            return Ok(None);
        }

        let child = github::gh_cli_command(&self.host)
            .kill_on_drop(true)
            .args([
                "issue",
                "view",
                &issue_num.to_string(),
                "--json",
                "state",
                "--jq",
                ".state",
                "--repo",
                &self.repo,
            ])
            .output();

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(github::GH_TIMEOUT_SECS),
            child,
        )
        .await
        .with_context(|| format!("Timed out checking issue #{} status", issue_num))?
        .context("Failed to check issue status")?;

        if !output.status.success() {
            return Ok(None);
        }

        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(Some(state == "CLOSED"))
    }

    /// Check if the branch has been deleted on the remote.
    ///
    /// Uses `git ls-remote` to query the remote directly, avoiding
    /// `git fetch --prune` which fails with a scary "fatal: refusing to fetch"
    /// warning when the branch is checked out in an active worktree.
    pub(crate) async fn check_remote_deleted(&self) -> Result<bool> {
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args([
                "-C",
                &self.bare_repo_path.to_string_lossy(),
                "ls-remote",
                "--heads",
                "origin",
                &self.branch,
            ])
            .output()
            .await
            .context("Failed to check remote branch")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!(
                "ls-remote failed for branch '{}': {}",
                self.branch,
                stderr.trim()
            );
            // Be conservative on failure — assume branch still exists
            return Ok(false);
        }

        if !output.stdout.is_empty() {
            return Ok(false);
        }

        // ls-remote is empty: either the branch was deleted, or it was never pushed
        // (issue #983). Only report "deleted" when we have evidence it was pushed —
        // a PR (in any state) for this branch implies a push happened. On lookup
        // errors, propagate so callers fall back to the conservative default.
        remote_deleted_decision(true, self.has_any_pr().await)
    }

    /// Whether a PR in any state exists for this branch (evidence it was pushed).
    async fn has_any_pr(&self) -> Result<bool> {
        if let Some(pr) = &self.pr_number {
            // `gh pr view` succeeds for open, closed, and merged PRs alike.
            github::run_gh(
                &self.host,
                &["pr", "view", pr, "--repo", &self.repo, "--json", "number"],
            )
            .await?;
            return Ok(true);
        }
        Ok(self.count_prs_in_state("all").await? > 0)
    }

    /// Whether PR number `pr` of `repo` is in the given state.
    async fn is_pr_in_state(&self, repo: &str, pr: &str, state: &str) -> Result<bool> {
        let pr_state = github::run_gh(
            &self.host,
            &[
                "pr", "view", pr, "--repo", repo, "--json", "state", "--jq", ".state",
            ],
        )
        .await?;
        Ok(pr_state.trim().eq_ignore_ascii_case(state))
    }

    /// Count PRs in a given state for this branch on GitHub.
    ///
    /// Runs `gh pr list --state <state> --head <branch> --json number --jq length`,
    /// or, when `pr_number` is set, checks that one PR's state (0 or 1).
    ///
    /// # Error behavior
    /// - Failure to spawn the `gh` process propagates as `Err`.
    /// - Non-zero CLI exit (e.g., auth failure, network error) propagates as `Err`.
    ///   Callers decide the conservative default for their use case.
    async fn count_prs_in_state(&self, state: &str) -> Result<u64> {
        if let Some(pr) = &self.pr_number {
            return Ok(u64::from(self.is_pr_in_state(&self.repo, pr, state).await?));
        }
        if self.branch.is_empty() {
            // `gh` would count the PRs of every branch.
            return Ok(0);
        }
        let child = github::gh_cli_command(&self.host)
            .kill_on_drop(true)
            .args([
                "pr",
                "list",
                "--state",
                state,
                "--head",
                &self.branch,
                "--repo",
                &self.repo,
                "--json",
                "number",
                "--jq",
                "length",
            ])
            .output();

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(github::GH_TIMEOUT_SECS),
            child,
        )
        .await
        .with_context(|| format!("`gh pr list --state {}` timed out", state))?
        .with_context(|| format!("Failed to run `gh pr list --state {}`", state))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!(
                "`gh pr list --state {}` exited with {}: {}",
                state,
                output.status,
                stderr
            );
        }

        let count_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if count_str.is_empty() {
            return Ok(0);
        }

        Ok(count_str.parse().unwrap_or_else(|_| {
            log::warn!(
                "Unexpected output from 'gh pr list --jq length': {:?}",
                count_str
            );
            0
        }))
    }

    /// Check if a PR for this branch was merged on GitHub (handles squash merges)
    ///
    /// Squash merges create new commit hashes, so `git branch --merged` won't detect them.
    /// This method uses `gh pr list --state merged --head <branch>` to check GitHub directly.
    /// Callers should treat errors conservatively (i.e., assume the PR may not have been
    /// confirmed as merged).
    pub(crate) async fn check_pr_merged_on_github(&self) -> Result<bool> {
        Ok(self.count_prs_in_state("merged").await? > 0)
    }

    /// Head commit SHAs of the merged PR(s) for this branch on GitHub.
    ///
    /// Used to confirm a merged PR actually included the current local tip
    /// before the branch is deleted. Errors propagate; callers should keep the
    /// branch when the heads cannot be read.
    pub(crate) async fn merged_pr_head_oids(&self) -> Result<Vec<String>> {
        let out = if let Some(pr) = &self.pr_number {
            github::run_gh(
                &self.host,
                &[
                    "pr",
                    "view",
                    pr,
                    "--repo",
                    &self.repo,
                    "--json",
                    "headRefOid",
                    "--jq",
                    ".headRefOid",
                ],
            )
            .await?
        } else if self.branch.is_empty() {
            return Ok(Vec::new());
        } else {
            github::run_gh(
                &self.host,
                &[
                    "pr",
                    "list",
                    "--state",
                    "merged",
                    "--head",
                    &self.branch,
                    "--repo",
                    &self.repo,
                    "--json",
                    "headRefOid",
                    "--jq",
                    ".[].headRefOid",
                ],
            )
            .await?
        };
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Check if there is an open PR for this branch on GitHub.
    ///
    /// Used to prevent cleaning worktrees that have PRs under review.
    /// Callers should treat errors conservatively (i.e., assume an open PR may exist).
    pub(crate) async fn check_has_open_pr(&self) -> Result<bool> {
        Ok(self.count_prs_in_state("open").await? > 0)
    }

    /// Like [`Self::check_has_open_pr`], but also looks at `minion_prs`, the PRs
    /// (repo, number) that the registry has for this worktree's Minions. Their
    /// repo isn't `self.repo` if the branch is a fork's.
    pub(crate) async fn has_open_pr(&self, minion_prs: &[(String, String)]) -> Result<bool> {
        if self.check_has_open_pr().await? {
            return Ok(true);
        }
        for (repo, pr) in minion_prs {
            let checked = self.pr_number.as_ref() == Some(pr) && *repo == self.repo;
            if !checked && self.is_pr_in_state(repo, pr, "open").await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether [`Self::has_open_pr`] has anything to go by. A `gru prompt` in an
    /// existing checkout is registered without a branch or PR.
    pub(crate) fn can_look_up_prs(&self, minion_prs: &[(String, String)]) -> bool {
        !self.branch.is_empty() || self.pr_number.is_some() || !minion_prs.is_empty()
    }

    /// Determine the overall status of this worktree
    pub(crate) async fn status(&self, base_branch: &str) -> Result<WorktreeStatus> {
        if self.branch.is_empty() {
            // Everything below goes by the branch.
            return Ok(WorktreeStatus::Active);
        }

        // Check in order of priority

        // 1. Check if merged (git-level)
        // Note: check_merged() returns true for branches with no diverging commits,
        // including freshly created branches where the minion hasn't done any work yet.
        // Cross-check with issue state to avoid cleaning active worktrees.
        if self
            .check_merged(base_branch)
            .await
            .map_err(|e| {
                log::warn!("Warning: Failed to check if branch is merged: {:#}", e);
                e
            })
            .unwrap_or(false)
        {
            // Treat API errors (Err→None) and branches without issue numbers (Ok(None))
            // as "still open" — conservative: don't clean unless we have positive
            // confirmation the issue is done. Only Some(true) means explicitly closed.
            let issue_closed =
                matches!(self.check_issue_closed().await.unwrap_or(None), Some(true));
            if issue_closed {
                return Ok(WorktreeStatus::Merged);
            }
        }

        // 2. Check if PR was merged on GitHub (handles squash merges)
        if self
            .check_pr_merged_on_github()
            .await
            .map_err(|e| {
                log::warn!(
                    "Warning: Failed to check PR merge status on GitHub: {:#}",
                    e
                );
                e
            })
            .unwrap_or(false)
        {
            return Ok(WorktreeStatus::PrMerged);
        }

        // 3. Check if issue is closed
        if let Some(true) = self
            .check_issue_closed()
            .await
            .map_err(|e| {
                log::warn!("Warning: Failed to check issue status: {:#}", e);
                e
            })
            .unwrap_or(None)
        {
            return Ok(WorktreeStatus::IssueClosed);
        }

        // 4. Check if remote branch is deleted
        if self
            .check_remote_deleted()
            .await
            .map_err(|e| {
                log::warn!("Warning: Failed to check remote status: {:#}", e);
                e
            })
            .unwrap_or(false)
        {
            return Ok(WorktreeStatus::RemoteDeleted);
        }

        Ok(WorktreeStatus::Active)
    }
}

/// Decide "remote deleted" from an empty/non-empty `ls-remote` result and whether a PR
/// exists for the branch (push evidence). A missing remote ref only counts as deleted
/// when a PR proves the branch was pushed (issue #983); lookup errors propagate.
fn remote_deleted_decision(ls_remote_empty: bool, has_pr: Result<bool>) -> Result<bool> {
    if !ls_remote_empty {
        return Ok(false);
    }
    has_pr
}

/// Discover all worktrees in the given repos directory
pub(crate) async fn discover_worktrees(repos_dir: &Path) -> Result<Vec<Worktree>> {
    let mut worktrees = Vec::new();

    if !repos_dir.exists() {
        return Ok(worktrees);
    }

    // Load configured hosts once for all repos
    let host_registry = crate::config::load_host_registry();

    // Find all bare repositories recursively
    let bare_repos = find_bare_repos(repos_dir).await?;

    for bare_repo_path in bare_repos {
        // Extract repo name and host from git config
        let (host, repo_name) =
            match extract_repo_from_git_config(&bare_repo_path, &host_registry).await {
                Ok(result) => result,
                Err(e) => {
                    log::warn!(
                        "Warning: Failed to extract repo name from {}: {}",
                        bare_repo_path.display(),
                        e
                    );
                    continue;
                }
            };

        // List worktrees for this bare repo
        let output = Command::new("git")
            .args([
                "-C",
                &bare_repo_path.to_string_lossy(),
                "worktree",
                "list",
                "--porcelain",
            ])
            .output()
            .await;

        let output = match output {
            Ok(out) => out,
            Err(e) => {
                log::warn!(
                    "Warning: Failed to list worktrees for {}: {}",
                    bare_repo_path.display(),
                    e
                );
                continue;
            }
        };

        if !output.status.success() {
            log::warn!(
                "Warning: Failed to list worktrees for {}: {}",
                bare_repo_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            continue;
        }

        // Parse worktree list output
        let stdout = String::from_utf8_lossy(&output.stdout);
        let discovered = parse_worktree_list(&stdout, &repo_name, &host, &bare_repo_path);
        worktrees.extend(discovered);
    }

    Ok(worktrees)
}

/// Worktrees of a bare repo whose checkout is missing and whose `HEAD` is
/// detached. `git worktree prune` would drop their commits.
pub(crate) async fn missing_detached_worktrees(bare_repo: &Path) -> Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(bare_repo)
        .args(["worktree", "list", "--porcelain"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .context("Failed to run git worktree list")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git worktree list failed: {}", stderr.trim());
    }
    let list = String::from_utf8_lossy(&output.stdout);
    Ok(git::parse_porcelain_worktrees(&list)
        .into_iter()
        .filter(|entry| !entry.bare && entry.branch.is_none())
        // git goes by the `.git` file.
        .filter(|entry| !entry.path.join(".git").exists())
        .map(|entry| entry.path)
        .collect())
}

/// The worktree whose checkout is at `checkout`, or `None` if it has no branch
/// checked out. `repo` and `host` are those of its `origin`.
pub(crate) async fn worktree_at(
    checkout: &Path,
    repo: &str,
    host: &str,
) -> Result<Option<Worktree>> {
    let git = |dir: &Path, args: &[&str]| {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR");
        // With a broken `.git`, don't use a repository further up instead.
        if let Some(parent) = dir.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        let name = args[0].to_string();
        async move {
            let output = command.output().await.context("Failed to run git")?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("git {name} failed: {}", stderr.trim());
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
    };
    let real = checkout.canonicalize()?;
    let common_dir = git(&real, &["rev-parse", "--git-common-dir"]).await?;
    let bare_repo = real
        .join(common_dir.trim_end_matches('\n'))
        .canonicalize()?;
    let list = git(&bare_repo, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_worktree_list(&list, repo, host, &bare_repo)
        .into_iter()
        .filter(|worktree| !worktree.branch.is_empty())
        .find(|worktree| worktree.path.canonicalize().is_ok_and(|path| path == real)))
}

/// Recursively find all bare repositories in the given directory
async fn find_bare_repos(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut bare_repos = Vec::new();
    let mut dirs_to_scan = vec![dir.to_path_buf()];

    while let Some(current_dir) = dirs_to_scan.pop() {
        let mut entries = match tokio::fs::read_dir(&current_dir).await {
            Ok(entries) => entries,
            Err(e) => {
                log::warn!(
                    "Warning: Failed to read directory {}: {}",
                    current_dir.display(),
                    e
                );
                continue;
            }
        };

        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    log::warn!(
                        "Warning: Failed to read entry in {}: {}",
                        current_dir.display(),
                        e
                    );
                    break;
                }
            };
            let path = entry.path();

            let is_dir = entry
                .file_type()
                .await
                .map(|ft| ft.is_dir())
                .unwrap_or(false);
            if !is_dir {
                continue;
            }

            // Check if this is a bare repo using git rev-parse
            let is_bare = match Command::new("git")
                .args([
                    "-C",
                    &path.to_string_lossy(),
                    "rev-parse",
                    "--is-bare-repository",
                ])
                .output()
                .await
            {
                Ok(output) => {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).trim() == "true"
                }
                Err(_) => false,
            };

            if is_bare {
                bare_repos.push(path);
            } else {
                // Not a bare repo, so continue scanning deeper
                dirs_to_scan.push(path);
            }
        }
    }

    Ok(bare_repos)
}

/// Extract repository identifier and host from git config.
///
/// Uses `git config remote.origin.url` to get the actual repo URL and parses it
/// via `git::parse_github_remote` to avoid duplicating URL parsing logic.
///
/// Example: `https://github.com/owner/repo.git` -> `("github.com", "owner/repo")`
///
/// Returns `(host, "owner/repo")`.
async fn extract_repo_from_git_config(
    path: &Path,
    host_registry: &crate::config::HostRegistry,
) -> Result<(String, String)> {
    // Get remote.origin.url from git config
    let output = Command::new("git")
        .args(["-C", &path.to_string_lossy(), "config", "remote.origin.url"])
        .output()
        .await
        .context("Failed to run git config")?;

    if !output.status.success() {
        anyhow::bail!(
            "Failed to get remote.origin.url: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();

    let (host, owner, repo) = git::parse_github_remote(&url, host_registry)
        .context("Failed to parse repo from remote URL")?;
    github::record_gh_endpoint_from_remote(&url, host_registry);
    Ok((host, github::repo_slug(&owner, &repo)))
}

/// Parse git worktree list --porcelain output.
///
/// Delegates to `git::parse_porcelain_worktrees` for the actual parsing,
/// then enriches entries with repo metadata and filters out the bare repo itself.
/// Worktrees with a detached `HEAD` have an empty branch.
fn parse_worktree_list(
    output: &str,
    repo: &str,
    host: &str,
    bare_repo_path: &Path,
) -> Vec<Worktree> {
    git::parse_porcelain_worktrees(output)
        .into_iter()
        .filter(|entry| !entry.bare && entry.path != bare_repo_path)
        .map(|entry| Worktree {
            path: entry.path,
            branch: entry.branch.unwrap_or_default(),
            repo: repo.to_string(),
            host: host.to_string(),
            bare_repo_path: bare_repo_path.to_path_buf(),
            pr_number: None,
            registry_issue: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_issue_number() {
        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "issue-36".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), Some(36));

        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "gru/issue-42".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), Some(42));

        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "fix/issue-123".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), Some(123));

        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "feature-branch".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), None);

        // Minion branch format: minion/issue-42-M001
        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "minion/issue-42-M001".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), Some(42));

        // Should NOT false-positive on "issue-fix-42"
        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "issue-fix-42".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: None,
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), None);

        // Adopted Minion: a human branch name that happens to look like a
        // Minion branch must not be trusted for the issue number.
        let wt = Worktree {
            path: PathBuf::from("/tmp/work"),
            branch: "fix/issue-5-wip".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: PathBuf::from("/tmp/repo.git"),
            pr_number: Some("12".to_string()),
            registry_issue: None,
        };
        assert_eq!(wt.extract_issue_number(), None);

        // Display uses the registry's linked issue for adopted Minions.
        let wt = Worktree {
            registry_issue: Some(7),
            ..wt
        };
        assert_eq!(wt.extract_issue_number(), None);
        assert_eq!(wt.display_issue_number(), Some(7));
    }

    /// Creates a git Command with GIT_DIR/GIT_WORK_TREE/GIT_INDEX_FILE cleared
    /// so tests work correctly even when run from a pre-commit hook.
    fn clean_git_cmd() -> Command {
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        cmd
    }

    /// Run a git command and assert it succeeds, including stderr in the
    /// failure message for easier debugging.
    async fn run_git(args: &[&str]) -> std::process::Output {
        let output = clean_git_cmd().args(args).output().await.unwrap();
        assert!(
            output.status.success(),
            "git {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        output
    }

    /// Set up a bare repo + working clone with an initial commit on main.
    /// Returns (bare_path, work_path).
    async fn setup_test_repo(base: &Path) -> (PathBuf, PathBuf) {
        let bare_path = base.join("test.git");
        std::fs::create_dir_all(&bare_path).unwrap();
        run_git(&[
            "init",
            "--bare",
            "--initial-branch=main",
            &bare_path.to_string_lossy(),
        ])
        .await;

        let work_path = base.join("work");
        run_git(&[
            "clone",
            &bare_path.to_string_lossy(),
            &work_path.to_string_lossy(),
        ])
        .await;

        let wl = work_path.to_string_lossy().to_string();
        run_git(&["-C", &wl, "config", "user.email", "test@test.com"]).await;
        run_git(&["-C", &wl, "config", "user.name", "Test"]).await;

        std::fs::write(work_path.join("file.txt"), "hello").unwrap();
        run_git(&["-C", &wl, "add", "file.txt"]).await;
        run_git(&["-C", &wl, "commit", "-m", "initial"]).await;
        run_git(&["-C", &wl, "push", "origin", "main"]).await;

        (bare_path, work_path)
    }

    /// Verify that `check_merged()` returns true for a freshly created branch
    /// that has no diverging commits. This is the root cause of #591: branches
    /// with no new work are technically "merged" by git's definition, but should
    /// not be cleaned if the associated issue is still open.
    #[tokio::test]
    async fn test_check_merged_returns_true_for_fresh_branch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (bare_path, work_path) = setup_test_repo(temp_dir.path()).await;
        let wl = work_path.to_string_lossy().to_string();

        // Create a new branch (no new commits) and push it
        run_git(&["-C", &wl, "checkout", "-b", "minion/issue-42-M001"]).await;
        run_git(&["-C", &wl, "push", "origin", "minion/issue-42-M001"]).await;

        let wt = Worktree {
            path: work_path,
            branch: "minion/issue-42-M001".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: bare_path,
            pr_number: None,
            registry_issue: None,
        };

        // A fresh branch with no diverging commits IS "merged" by git's definition
        let merged = wt.check_merged("main").await.unwrap();
        assert!(
            merged,
            "Fresh branch with no new commits should be reported as merged by git"
        );
    }

    /// Verify that `check_merged()` returns false when the branch has diverging commits.
    #[tokio::test]
    async fn test_check_merged_returns_false_for_diverged_branch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (bare_path, work_path) = setup_test_repo(temp_dir.path()).await;
        let wl = work_path.to_string_lossy().to_string();

        // Create branch with a new commit
        run_git(&["-C", &wl, "checkout", "-b", "minion/issue-99-M002"]).await;
        std::fs::write(work_path.join("new_file.txt"), "new work").unwrap();
        run_git(&["-C", &wl, "add", "new_file.txt"]).await;
        run_git(&["-C", &wl, "commit", "-m", "new work"]).await;
        run_git(&["-C", &wl, "push", "origin", "minion/issue-99-M002"]).await;

        let wt = Worktree {
            path: work_path,
            branch: "minion/issue-99-M002".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: bare_path,
            pr_number: None,
            registry_issue: None,
        };

        let merged = wt.check_merged("main").await.unwrap();
        assert!(
            !merged,
            "Branch with unmerged commits should not be reported as merged"
        );
    }

    /// A branch present on the remote is never "remote deleted".
    #[tokio::test]
    async fn test_check_remote_deleted_false_when_branch_on_remote() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (bare_path, work_path) = setup_test_repo(temp_dir.path()).await;
        let wl = work_path.to_string_lossy().to_string();
        run_git(&["-C", &wl, "checkout", "-b", "minion/issue-1-M001"]).await;

        // `check_remote_deleted()` runs `ls-remote origin` inside the bare repo, so the
        // bare repo needs its own origin that holds the branch.
        let remote_path = temp_dir.path().join("remote.git");
        run_git(&[
            "init",
            "--bare",
            "--initial-branch=main",
            &remote_path.to_string_lossy(),
        ])
        .await;
        run_git(&[
            "-C",
            &bare_path.to_string_lossy(),
            "remote",
            "add",
            "origin",
            &remote_path.to_string_lossy(),
        ])
        .await;
        run_git(&[
            "-C",
            &wl,
            "push",
            &remote_path.to_string_lossy(),
            "minion/issue-1-M001",
        ])
        .await;

        let wt = Worktree {
            path: work_path,
            branch: "minion/issue-1-M001".to_string(),
            repo: "owner/repo".to_string(),
            host: "github.com".to_string(),
            bare_repo_path: bare_path,
            pr_number: None,
            registry_issue: None,
        };
        assert!(!wt.check_remote_deleted().await.unwrap());
    }

    #[test]
    fn test_remote_deleted_decision() {
        // Ref still on remote: never deleted, regardless of PR.
        assert!(!remote_deleted_decision(false, Ok(true)).unwrap());
        // Missing ref, no PR (never pushed, #983): not deleted.
        assert!(!remote_deleted_decision(true, Ok(false)).unwrap());
        // Missing ref, PR exists (was pushed): deleted.
        assert!(remote_deleted_decision(true, Ok(true)).unwrap());
        // PR lookup failure propagates so callers stay conservative.
        assert!(remote_deleted_decision(true, Err(anyhow::anyhow!("gh failed"))).is_err());
    }

    #[test]
    fn test_parse_worktree_list() {
        let output = "worktree /Users/test/.gru/repos/owner_repo.git\nHEAD 1234567890abcdef\nbare\n\nworktree /Users/test/.gru/work/owner/repo/issue-36\nHEAD abcdef1234567890\nbranch refs/heads/issue-36\n\n";
        let bare_path = PathBuf::from("/Users/test/.gru/repos/owner_repo.git");
        let worktrees = parse_worktree_list(output, "owner/repo", "github.com", &bare_path);

        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0].branch, "issue-36");
        assert_eq!(worktrees[0].repo, "owner/repo");
        assert_eq!(worktrees[0].host, "github.com");
        assert_eq!(
            worktrees[0].path,
            PathBuf::from("/Users/test/.gru/work/owner/repo/issue-36")
        );
    }

    #[test]
    fn test_parse_worktree_list_keeps_detached_head() {
        // git resolves symlinks, so the bare repo's path may differ from ours.
        let output = "worktree /private/repos/r.git\nbare\n\nworktree /work/issue-36\nHEAD abcdef1234567890\ndetached\n\n";
        let bare_path = PathBuf::from("/repos/r.git");
        let worktrees = parse_worktree_list(output, "owner/repo", "github.com", &bare_path);
        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0].path, PathBuf::from("/work/issue-36"));
        assert_eq!(worktrees[0].branch, "");
    }
}
